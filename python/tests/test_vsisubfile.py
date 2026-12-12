# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT
"""Regression tests for `/vsisubfile/` byte-range datasets and GRIB2 buffer detection."""

import http.server
import io
import json
import os
import re
import struct
import threading
import zipfile

import numpy as np
import pytest

import terrio
import terrio.rio as rio
from terrio.rio.windows import Window


def _grib2_message(value: int, nx: int = 360, ny: int = 181) -> bytes:
    """Build a synthetic GRIB2 message whose grid holds a constant value everywhere.

    Args:
        value: Constant grid value encoded in the message.
        nx: Number of columns.
        ny: Number of rows.

    Returns:
        bytes: Complete GRIB2 message bytes.
    """

    def u(size: int, v: int) -> bytes:
        return v.to_bytes(size, "big")

    sec1 = (
        u(4, 21)
        + bytes([1])
        + u(2, 7)
        + u(2, 0)
        + bytes([2, 1, 1])
        + u(2, 2026)
        + bytes([12, 1, 0, 0, 0, 0, 1])
    )
    grid = (
        bytes([6, 0])
        + u(4, 0)
        + bytes([0])
        + u(4, 0)
        + bytes([0])
        + u(4, 0)
        + u(4, nx)
        + u(4, ny)
        + u(4, 0)
        + u(4, 0xFFFFFFFF)
        + u(4, 90_000_000)
        + u(4, 0)
        + bytes([0x30])
        + u(4, 0x80000000 | 90_000_000)
        + u(4, 359_000_000)
        + u(4, 1_000_000)
        + u(4, 1_000_000)
        + bytes([0])
    )
    sec3 = u(4, 14 + len(grid)) + bytes([3, 0]) + u(4, nx * ny) + bytes([0, 0]) + u(2, 0) + grid
    product = (
        bytes([1, 1, 2, 0, 0])
        + u(2, 0)
        + bytes([0, 1])
        + u(4, 0)
        + bytes([103, 0])
        + u(4, 2)
        + bytes([255, 0])
        + u(4, 0)
    )
    sec4 = u(4, 9 + len(product)) + bytes([4]) + u(2, 0) + u(2, 0) + product
    sec5 = (
        u(4, 21)
        + bytes([5])
        + u(4, nx * ny)
        + u(2, 0)
        + struct.pack(">f", value)
        + u(2, 0)
        + u(2, 0)
        + bytes([16, 0])
    )
    sec6 = u(4, 6) + bytes([6, 255])
    sec7 = u(4, 5 + 2 * nx * ny) + bytes([7]) + bytes(2 * nx * ny)
    body = sec1 + sec3 + sec4 + sec5 + sec6 + sec7 + b"7777"
    return b"GRIB" + u(2, 0) + bytes([0, 2]) + u(8, 16 + len(body)) + body


def _start_range_server(payload: bytes):
    """Serve bytes over loopback HTTP with Range support and request logging.

    Args:
        payload: Raw file bytes to serve.

    Returns:
        tuple: (server, thread, base_url, requests_list) where each request entry is
            `(first, last, nbytes)`.
    """
    requests: list[tuple[int, int, int]] = []

    class Handler(http.server.BaseHTTPRequestHandler):
        def do_GET(self) -> None:
            m = re.fullmatch(r"bytes=(\d+)-(\d*)", self.headers.get("Range", ""))
            first = int(m.group(1)) if m else 0
            last = min(int(m.group(2)) if m and m.group(2) else len(payload) - 1, len(payload) - 1)
            if first >= len(payload):
                self.send_response(416)
                self.send_header("Content-Range", f"bytes */{len(payload)}")
                self.send_header("Content-Length", "0")
                self.end_headers()
                return
            body = payload[first : last + 1]
            requests.append((first, last, len(body)))
            self.send_response(206 if m else 200)
            if m:
                self.send_header("Content-Range", f"bytes {first}-{last}/{len(payload)}")
            self.send_header("Content-Length", str(len(body)))
            self.send_header("Accept-Ranges", "bytes")
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *args) -> None:
            pass

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    return server, thread, f"http://127.0.0.1:{server.server_port}", requests


def test_vsisubfile_grib2_reads_one_message_in_one_bounded_request(tmp_path, monkeypatch):
    """Open one GRIB2 message by byte range in a single bounded HTTP request and locally.

    Args:
        tmp_path: Temporary directory for the local GRIB2 fixture.
        monkeypatch: Pytest fixture for temporarily changing the working directory.
    """
    terrio.clear_http_cache()
    messages = [_grib2_message(k) for k in range(1, 201)]
    blob = b"".join(messages)
    offset = sum(len(m) for m in messages[:149])
    length = len(messages[149])
    assert length == 130_499

    server, thread, base, requests = _start_range_server(blob)
    try:
        url = f"{base}/forecast.grib2"
        sub_url = f"/vsisubfile/{offset}_{length},/vsicurl/{url}"
        with rio.open(sub_url) as ds:
            assert ds.count == 1
            assert ds.read(1)[0, 0] == 150.0
        assert len(requests) == 1
        assert sum(r[2] for r in requests) == length
        for lo, hi, _ in requests:
            assert lo >= offset and hi < offset + length

        # Opening another message of the same length must not collide in the band cache.
        requests.clear()
        off50 = sum(len(m) for m in messages[:49])
        len50 = len(messages[49])
        assert len50 == length
        with rio.open(f"/vsisubfile/{off50}_{len50},/vsicurl/{url}") as ds:
            assert ds.count == 1
            assert ds.read(1)[0, 0] == 50.0
        assert len(requests) == 1
        assert sum(r[2] for r in requests) == len50

        # Also works without a GRIB extension (`.bin`) and with `driver="GRIB"`.
        requests.clear()
        bin_url = f"{base}/container.bin"
        with rio.open(f"/vsisubfile/{offset}_{length},/vsicurl/{bin_url}", driver="GRIB") as ds:
            assert ds.count == 1
            assert ds.read(1)[0, 0] == 150.0
        for lo, hi, _ in requests:
            assert lo >= offset and hi < offset + length
        assert sum(r[2] for r in requests) == length

        # Omitting `_LENGTH` reads from offset to EOF (messages 199 and 200).
        requests.clear()
        off199 = sum(len(m) for m in messages[:198])
        with rio.open(f"/vsisubfile/{off199},/vsicurl/{url}") as ds:
            assert ds.count == 2
            assert ds.read(1)[0, 0] == 199.0
            assert ds.read(2)[0, 0] == 200.0
        for lo, hi, _ in requests:
            assert lo >= off199 and hi < len(blob)

        # Out-of-bounds offset fails cleanly (HTTP 416).
        with pytest.raises(rio.RasterioIOError, match="past the end"):
            rio.open(f"/vsisubfile/{len(blob) + 100}_100,/vsicurl/{url}")
    finally:
        server.shutdown()
        thread.join()

    # Local `/vsisubfile/` (relative path, path with comma, omitted length, and length 0).
    local_file = tmp_path / "forecast,2026.grib2"
    local_file.write_bytes(blob)
    # Change into tmp_path so os.path.relpath works on Windows when tmp_path and cwd are on
    # different drive letters (e.g. C: vs D: on GitHub Actions runners).
    with monkeypatch.context() as mp:
        mp.chdir(tmp_path)
        rel = os.path.relpath(local_file)
        with rio.open(f"/vsisubfile/{offset}_{length},{rel}") as ds:
            assert ds.count == 1
            assert ds.read(1)[0, 0] == 150.0
    with rio.open(f"/vsisubfile/{off50}_{len50},{local_file}") as ds:
        assert ds.count == 1
        assert ds.read(1)[0, 0] == 50.0
    off199 = sum(len(m) for m in messages[:198])
    for suffix in ("", "_0"):
        with rio.open(f"/vsisubfile/{off199}{suffix},{local_file}") as ds:
            assert ds.count == 2
            assert ds.read(2)[0, 0] == 200.0


def test_vsisubfile_embedded_cog_lazy_reads_and_no_sidecars(tmp_path):
    """Read an embedded COG lazily within `[offset, offset + length)` without sidecars.

    Args:
        tmp_path: Temporary directory for the COG and binary container.
    """
    terrio.clear_http_cache()
    cog_path = tmp_path / "inner.tif"
    arr = np.arange(512 * 512, dtype=np.float32).reshape(512, 512)
    with rio.open(
        str(cog_path),
        "w",
        driver="COG",
        width=512,
        height=512,
        count=1,
        dtype="float32",
        crs="EPSG:4326",
        transform=rio.Affine(1, 0, 0, 0, -1, 512),
        blocksize=128,
        compress="NONE",
    ) as dst:
        dst.write(arr, 1)
    tif_bytes = cog_path.read_bytes()
    prefix = b"P" * 100_000
    suffix = b"S" * 100_000
    blob = prefix + tif_bytes + suffix
    offset, length = len(prefix), len(tif_bytes)
    container = tmp_path / "container.bin"
    container.write_bytes(blob)

    # Plant conflicting sidecars beside the container; `/vsisubfile/` must ignore all of them.
    (tmp_path / "container.bin.aux.xml").write_text(
        "<PAMDataset><SRS>EPSG:3857</SRS>"
        '<PAMRasterBand band="1"><NoDataValue>999</NoDataValue></PAMRasterBand>'
        "</PAMDataset>"
    )
    with rio.open(
        str(tmp_path / "container.bin.msk"),
        "w",
        driver="GTiff",
        width=512,
        height=512,
        count=1,
        dtype="uint8",
    ) as msk:
        msk.write(np.zeros((512, 512), dtype="uint8"), 1)
    with rio.open(
        str(tmp_path / "container.bin.ovr"),
        "w",
        driver="GTiff",
        width=256,
        height=256,
        count=1,
        dtype="float32",
    ) as ovr:
        ovr.write(np.full((256, 256), -42.0, dtype="float32"), 1)

    win = Window(384, 384, 128, 128)
    expected = arr[384:512, 384:512]

    # Local subfile: lazy read, whole read, info, validate_cog, and sidecars ignored.
    local_sub = f"/vsisubfile/{offset}_{length},{container}"
    with rio.open(local_sub) as ds:
        np.testing.assert_array_equal(ds.read(1, window=win), expected)
        assert ds.crs.to_epsg() == 4326
        assert ds.nodata is None
        # Internal COG overviews are used, never the planted -42.0 external `.ovr` sidecar.
        ovr_preview = ds.read(1, out_shape=(256, 256))
        assert float(ovr_preview.min()) >= 0.0
        np.testing.assert_array_equal(
            ds.read_masks(1, window=win), np.full((128, 128), 255, dtype="uint8")
        )
    # Also confirm an un-overviewed GTiff subfile does not attach the planted `.ovr` sidecar.
    plain_tif = tmp_path / "plain.tif"
    with rio.open(
        str(plain_tif),
        "w",
        driver="GTiff",
        width=64,
        height=64,
        count=1,
        dtype="float32",
        crs="EPSG:4326",
        transform=rio.Affine(1, 0, 0, 0, -1, 64),
    ) as dst:
        dst.write(np.ones((64, 64), dtype="float32"), 1)
    plain_bytes = plain_tif.read_bytes()
    plain_container = tmp_path / "plain.bin"
    plain_container.write_bytes(b"A" * 512 + plain_bytes)
    (tmp_path / "plain.bin.ovr").write_bytes((tmp_path / "container.bin.ovr").read_bytes())
    with rio.open(f"/vsisubfile/512_{len(plain_bytes)},{plain_container}") as ds:
        assert ds.overviews(1) == []
    whole = terrio.open_raster(local_sub, lazy=False)
    np.testing.assert_array_equal(whole.read(1), arr)
    info = terrio.info(local_sub)
    assert info["size"] == [512, 512]
    is_valid, errors, _warnings = terrio.validate_cog(local_sub)
    assert is_valid is True and errors == []

    # Nested `/vsisubfile/`.
    outer_off = 40_000
    inner_off = offset - outer_off
    outer_len = length + inner_off + 1000
    nested = f"/vsisubfile/{inner_off}_{length},/vsisubfile/{outer_off}_{outer_len},{container}"
    with rio.open(nested) as ds:
        np.testing.assert_array_equal(ds.read(1, window=win), expected)

    # Remote HTTP subfile: lazy header + tile read inside `[offset, offset + length)`.
    server, thread, base, requests = _start_range_server(blob)
    try:
        sub_url = f"/vsisubfile/{offset}_{length},/vsicurl/{base}/container.bin"
        with rio.open(sub_url, driver="GTiff") as ds:
            assert len(requests) == 1
            actual = ds.read(1, window=win)
        np.testing.assert_array_equal(actual, expected)
        for lo, hi, _ in requests:
            assert lo >= offset and hi < offset + length
        transferred = sum(r[2] for r in requests)
        assert transferred < length // 4, (
            f"expected lazy read, transferred {transferred} of {length}"
        )
    finally:
        server.shutdown()
        thread.join()


def test_vsisubfile_vector_and_vsi_helpers(tmp_path):
    """Open an embedded GeoJSON vector and read/stat byte slices through `terrio.vsi_*`.

    Args:
        tmp_path: Temporary directory for the embedded vector container.
    """
    doc = json.dumps(
        {
            "type": "FeatureCollection",
            "features": [
                {
                    "type": "Feature",
                    "properties": {"name": "subfile-point"},
                    "geometry": {"type": "Point", "coordinates": [10.0, 20.0]},
                }
            ],
        }
    ).encode()
    blob = b"HEAD" * 64 + doc + b"TAIL" * 64
    offset, length = 256, len(doc)
    container = tmp_path / "payload.bin"
    container.write_bytes(blob)

    sub = f"/vsisubfile/{offset}_{length},{container}"
    assert terrio.vsi_stat(sub)["size"] == length
    assert terrio.vsi_read(sub) == doc

    ds = terrio.open(sub)
    assert len(ds.layers) == 1
    gj = ds.layers[0].to_geojson()
    if isinstance(gj, str):
        gj = json.loads(gj)
    assert gj["features"][0]["properties"]["name"] == "subfile-point"


@pytest.mark.parametrize("compression", [zipfile.ZIP_STORED, zipfile.ZIP_DEFLATED])
def test_vsisubfile_over_vsizip_member_sniffs_and_reads_slice(tmp_path, compression):
    """Open an embedded GRIB2 slice inside an extensionless `/vsizip/` member.

    Args:
        tmp_path: Temporary directory for the ZIP archive.
        compression: ZIP compression mode (stored or deflated).
    """
    msg = _grib2_message(91, nx=16, ny=8)
    member_bytes = b"Z" * 1024 + msg + b"T" * 1024
    archive_path = tmp_path / "bundle.zip"
    with zipfile.ZipFile(archive_path, "w", compression=compression) as zf:
        zf.writestr("payload.bin", member_bytes)

    sub = f"/vsisubfile/1024_{len(msg)},/vsizip/{archive_path}/payload.bin"
    assert terrio.vsi_read(sub) == msg
    with rio.open(sub, driver="GRIB") as ds:
        assert ds.driver == "GRIB"
        assert ds.count == 1
        assert ds.read(1)[0, 0] == 91.0


@pytest.mark.parametrize(
    "bad_path",
    [
        "/vsisubfile/abc,missing.grib2",
        "/vsisubfile/-1_10,missing.grib2",
        "/vsisubfile/10_-5,missing.grib2",
        "/vsisubfile/10_,missing.grib2",
        "/vsisubfile/,missing.grib2",
        "/vsisubfile/10_20",
        "/vsisubfile/10_20,",
        "/vsisubfile/18446744073709551615_1,missing.grib2",
    ],
)
def test_vsisubfile_rejects_malformed_specs(bad_path):
    """Reject malformed `/vsisubfile/` syntax cleanly across entry points.

    Args:
        bad_path: Malformed `/vsisubfile/` path specification.
    """
    with pytest.raises(Exception, match="not a valid /vsisubfile/"):
        terrio.open_raster(bad_path)


def test_grib2_memoryfile_and_bytesio_without_extension():
    """Open GRIB2 bytes from `io.BytesIO` and `MemoryFile` without specifying `ext=`.

    Covers both direct GRIB2 bytes and GRIB2 bytes preceded by a WMO bulletin header.
    """
    msg = _grib2_message(77, nx=16, ny=8)
    for payload in (msg, b"WMO_HEADER_0001\r\n" + msg):
        with rio.open(io.BytesIO(payload)) as ds:
            assert ds.driver == "GRIB"
            assert ds.count == 1
            assert ds.read(1)[0, 0] == 77.0
        with rio.open(io.BytesIO(payload), driver="GRIB") as ds:
            assert ds.read(1)[0, 0] == 77.0
        with rio.MemoryFile(payload) as mem, mem.open() as ds:
            assert ds.driver == "GRIB"
            assert ds.read(1)[0, 0] == 77.0
        with rio.MemoryFile(payload) as mem, mem.open(driver="GRIB") as ds:
            assert ds.read(1)[0, 0] == 77.0


def test_tiff_with_grib_marker_in_header_stays_tiff(tmp_path):
    """Do not misclassify a TIFF whose metadata embeds `GRIB...\\x02` within the first 1,024 bytes.

    Args:
        tmp_path: Temporary directory for creating the synthetic GeoTIFF.
    """
    tif_path = tmp_path / "tagged.tif"
    arr = np.arange(16, dtype=np.uint8).reshape(4, 4)
    with rio.open(
        str(tif_path),
        "w",
        driver="GTiff",
        width=4,
        height=4,
        count=1,
        dtype="uint8",
        crs="EPSG:4326",
        transform=rio.Affine(1, 0, 0, 0, -1, 4),
    ) as dst:
        dst.update_tags(DESCRIPTION="GRIB000\x02marker")
        dst.write(arr, 1)
    tif_bytes = tif_path.read_bytes()
    assert b"GRIB000\x02" in tif_bytes[:1024]

    with rio.open(io.BytesIO(tif_bytes)) as ds:
        assert ds.driver == "GTiff"
        np.testing.assert_array_equal(ds.read(1), arr)
    with rio.MemoryFile(tif_bytes) as mem, mem.open() as ds:
        assert ds.driver == "GTiff"
        np.testing.assert_array_equal(ds.read(1), arr)


def test_vsisubfile_local_overwrite_protection_preserves_data(tmp_path):
    """Overwriting a local container from a `/vsisubfile/` slice of it must not corrupt output.

    Args:
        tmp_path: Temporary directory for the embedded GeoTIFF container.
    """
    inner = tmp_path / "inner.tif"
    arr = np.arange(64 * 64, dtype=np.float32).reshape(64, 64)
    with rio.open(
        str(inner),
        "w",
        driver="GTiff",
        width=64,
        height=64,
        count=1,
        dtype="float32",
        crs="EPSG:4326",
        transform=rio.Affine(1, 0, 0, 0, -1, 64),
    ) as dst:
        dst.write(arr, 1)
    tif_bytes = inner.read_bytes()
    container = tmp_path / "container.bin"
    container.write_bytes(b"P" * 4096 + tif_bytes + b"S" * 4096)

    sub = f"/vsisubfile/4096_{len(tif_bytes)},{container}"
    terrio.convert(sub, str(container), format="GTiff")
    with rio.open(str(container)) as ds:
        np.testing.assert_array_equal(ds.read(1), arr)
