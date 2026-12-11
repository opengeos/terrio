"""`sparse_ok=True`: a GeoTIFF leaves out its blocks whose pixels are all nodata (or 0).

Such a block has an offset and a byte count of 0 (`BLOCK_OFFSET_x_y` and `BLOCK_SIZE_x_y` in the
TIFF metadata domain), and terrio reads its pixels as nodata (or 0), whoever wrote the file. A
block is left out only if it reads the same with the file's `.aux.xml` as without it. A COG
writes every tile, and warns that it does.
"""

import struct
import warnings

import numpy as np
import pytest
from test_remote_reads import Server

import terrio
import terrio.rio as rio
from terrio.rio.windows import Window


def _sparse(path, overviews=None):
    """Writes a 300 x 200 uint16 GeoTIFF of nodata 7 but for a window of 1s, leaving out the
    blocks never written, and returns its pixels."""
    expected = np.full((1, 200, 300), 7, "uint16")
    expected[:, 5:55, 10:110] = 1
    with rio.open(
        path,
        "w",
        driver="GTiff",
        width=300,
        height=200,
        count=1,
        dtype="uint16",
        nodata=7,
        tiled=True,
        blockxsize=64,
        blockysize=64,
        compress="deflate",
        sparse_ok=True,
    ) as dst:
        dst.write(expected[:, 5:55, 10:110], window=Window(10, 5, 100, 50))
        if overviews:
            dst.build_overviews(overviews)
    return expected


def _leave_out(path, ifd):
    """Sets the offsets and byte counts of every block of the `ifd`-th image of a classic
    little-endian TIFF to 0, as a writer leaving them all out does."""
    with open(path, "r+b") as f:
        data = f.read()
        assert data[:4] == b"II*\0"
        (at,) = struct.unpack_from("<I", data, 4)
        for _ in range(ifd):
            (n,) = struct.unpack_from("<H", data, at)
            (at,) = struct.unpack_from("<I", data, at + 2 + 12 * n)
        (n,) = struct.unpack_from("<H", data, at)
        for entry in range(at + 2, at + 2 + 12 * n, 12):
            tag, kind, count = struct.unpack_from("<HHI", data, entry)
            if tag in (273, 279, 324, 325):
                size = count * {3: 2, 4: 4}[kind]
                f.seek(entry + 8 if size <= 4 else struct.unpack_from("<I", data, entry + 8)[0])
                f.write(bytes(size))


@pytest.mark.parametrize("limit", ["1000000000", "1000"], ids=["in-memory", "in-a-file"])
@pytest.mark.parametrize("nodata", [None, 7], ids=["without-nodata", "nodata"])
@pytest.mark.parametrize(
    "layout",
    [dict(tiled=True, blockxsize=64, blockysize=32), dict(blockysize=8)],
    ids=["tiles", "strips"],
)
def test_blocks_never_written_are_left_out(tmp_path, monkeypatch, layout, nodata, limit):
    """Below and above the in-memory limit (written whole, or in rows); the file reads back
    whole and by window, and with `terrio.open_raster`, eagerly or lazily."""
    monkeypatch.setenv("TERRIO_RIO_IN_MEMORY_LIMIT", limit)
    path = tmp_path / "out.tif"
    profile = dict(driver="GTiff", width=300, height=200, count=2, dtype="uint16", nodata=nodata)
    expected = np.full((2, 200, 300), nodata or 0, "uint16")
    expected[:, 5:55, 10:110] = 1
    with rio.open(path, "w", compress="deflate", sparse_ok=True, **profile, **layout) as dst:
        dst.write(np.ones((2, 50, 100), "uint16"), window=Window(10, 5, 100, 50))
        bh, bw = dst.block_shapes[0]
    blocks = [(x, y) for y in range(-(-200 // bh)) for x in range(-(-300 // bw))]
    with rio.open(path) as src:
        offsets = {
            (x, y): src.get_tag_item(f"BLOCK_OFFSET_{x}_{y}", "TIFF", bidx=1) for x, y in blocks
        }
        sizes = {(x, y): src.get_tag_item(f"BLOCK_SIZE_{x}_{y}", "TIFF", bidx=1) for x, y in blocks}
        np.testing.assert_array_equal(src.read(), expected)
        np.testing.assert_array_equal(
            src.read(window=Window(5, 3, 290, 190)), expected[:, 3:193, 5:295]
        )
    touched = {(x, y) for y in range(5 // bh, -(-55 // bh)) for x in range(10 // bw, -(-110 // bw))}
    assert {b for b in blocks if sizes[b] != "0"} == touched
    assert {b for b in blocks if offsets[b] != "0"} == touched
    np.testing.assert_array_equal(terrio.open_raster(str(path)).read(), expected)
    np.testing.assert_array_equal(terrio.open_raster(str(path), lazy=True).read(), expected)


@pytest.mark.parametrize("limit", ["1000000000", "1000"], ids=["in-memory", "in-a-file"])
def test_a_complex_block_is_left_out_only_if_both_parts_are_0(tmp_path, monkeypatch, limit):
    """Catches a complex block left out on its real parts alone: one whose imaginary parts hold
    data is kept. Complex samples (`complex64`, GDAL's CFloat32) are left out when both their
    parts are 0, written whole or in rows."""
    monkeypatch.setenv("TERRIO_RIO_IN_MEMORY_LIMIT", limit)
    path = tmp_path / "out.tif"
    expected = np.zeros((1, 64, 192), "complex64")
    expected[0, 10, 70] = 1j
    expected[0, 20, 140] = 1
    profile = dict(driver="GTiff", width=192, height=64, count=1, dtype="complex64")
    with rio.open(
        path, "w", tiled=True, blockxsize=64, blockysize=64, sparse_ok=True, **profile
    ) as dst:
        dst.write(expected)
    with rio.open(path) as src:
        sizes = [src.get_tag_item(f"BLOCK_SIZE_{x}_0", "TIFF", bidx=1) for x in range(3)]
        np.testing.assert_array_equal(src.read(), expected)
    assert [size == "0" for size in sizes] == [True, False, False]
    np.testing.assert_array_equal(terrio.open_raster(str(path)).read(), expected)


def test_a_complex_band_nodata_fills_both_parts_of_a_block_left_out(tmp_path):
    """Catches a read by window filling the imaginary parts of a complex block left out with
    something else than the whole read does: a band's nodata from the `.aux.xml` (here added
    after writing, as another writer may) fills both parts of its samples, read by window
    (`terrio.rio`, `open_raster(lazy=True)`) as read whole (`open_raster`)."""
    path = tmp_path / "out.tif"
    values = np.zeros((1, 64, 128), "complex64")
    values[0, 10, 70] = 1 + 2j
    profile = dict(driver="GTiff", width=128, height=64, count=1, dtype="complex64")
    with rio.open(
        path, "w", tiled=True, blockxsize=64, blockysize=64, sparse_ok=True, **profile
    ) as dst:
        dst.write(values)
    _band_nodata_sidecar(path, [5])
    whole = terrio.open_raster(str(path)).read()
    assert whole[0, 0, 0] == 5 + 5j and whole[0, 10, 70] == 1 + 2j
    with rio.open(path) as src:
        np.testing.assert_array_equal(src.read(), whole)
        np.testing.assert_array_equal(src.read(window=Window(0, 0, 64, 64)), whole[:, :64, :64])
    np.testing.assert_array_equal(terrio.open_raster(str(path), lazy=True).read(), whole)


@pytest.mark.parametrize("masked", [False, True], ids=["in-rows", "whole"])
def test_a_cog_warns_once_that_it_writes_every_tile(tmp_path, masked):
    """Written in rows, or whole (with a mask)."""
    with pytest.warns(UserWarning, match="SPARSE_OK is not supported for COGs") as record:
        with rio.open(
            tmp_path / "out.tif",
            "w",
            driver="COG",
            width=64,
            height=64,
            count=1,
            dtype="uint8",
            sparse_ok=True,
        ) as dst:
            dst.write(np.ones((64, 64), "uint8"), 1)
            if masked:
                dst.write_mask(True)
    assert sum("SPARSE_OK" in str(w.message) for w in record) == 1


def test_blocks_left_out_read_as_nodata_over_http(tmp_path):
    """Read by range (`terrio.rio`, `open_raster(lazy=True)`), or downloaded whole and then read
    (`open_raster`)."""
    expected = _sparse(tmp_path / "out.tif")
    terrio.clear_http_cache()
    server = Server(tmp_path)
    try:
        url = f"{server.url}/out.tif"
        with rio.open(url) as src:
            np.testing.assert_array_equal(src.read(), expected)
            np.testing.assert_array_equal(
                src.read(window=Window(5, 3, 290, 190)), expected[:, 3:193, 5:295]
            )
        np.testing.assert_array_equal(terrio.open_raster(url, lazy=True).read(), expected)
        np.testing.assert_array_equal(terrio.open_raster(url).read(), expected)
    finally:
        server.close()
        terrio.clear_http_cache()


@pytest.mark.parametrize("limit", ["1000000000", "1000"], ids=["in-memory", "in-a-file"])
def test_an_update_reads_the_blocks_left_out_as_nodata(tmp_path, monkeypatch, limit):
    """An `r+` update, its pixels held in memory or in a file, which it reads whole or by slabs
    of rows."""
    monkeypatch.setenv("TERRIO_RIO_IN_MEMORY_LIMIT", limit)
    path = tmp_path / "out.tif"
    expected = _sparse(path)
    expected[:, 150:160, 250:260] = 3
    with rio.open(path, "r+") as dst:
        dst.write(expected[:, 150:160, 250:260], window=Window(250, 150, 10, 10))
    with rio.open(path) as src:
        np.testing.assert_array_equal(src.read(), expected)


def test_blocks_left_out_of_an_overview_read_as_nodata(tmp_path):
    """Read decimated, or at the overview's level. terrio writes overviews whole: every block of
    the overview is left out here afterwards, as another writer may leave them out."""
    path = tmp_path / "out.tif"
    expected = _sparse(path, overviews=[2])
    _leave_out(path, 1)
    nodata = np.full((1, 100, 150), 7, "uint16")
    with rio.open(path) as src:
        np.testing.assert_array_equal(src.read(), expected)
        np.testing.assert_array_equal(src.read(out_shape=(1, 100, 150)), nodata)
    with rio.open(path, overview_level=0) as src:
        np.testing.assert_array_equal(src.read(), nodata)


def _band_nodata_sidecar(path, values):
    """Writes the `.aux.xml` beside `path` that gives band `i + 1` the nodata `values[i]`."""
    bands = "".join(
        f'<PAMRasterBand band="{b}"><NoDataValue>{v}</NoDataValue></PAMRasterBand>'
        for b, v in enumerate(values, 1)
        if v is not None
    )
    with open(f"{path}.aux.xml", "w") as f:
        f.write(f"<PAMDataset>{bands}</PAMDataset>")


def _reads(path, url, monkeypatch):
    """`path` read with its `.aux.xml` (local reads), without it (sidecars disabled), and over
    HTTP (by range, or downloaded whole)."""
    reads = {}
    for sidecar in ("", "EMPTY_DIR"):
        with monkeypatch.context() as m:
            if sidecar:
                m.setenv("TERRIO_DISABLE_READDIR_ON_OPEN", sidecar)
            with rio.open(path) as src:
                reads[f"rio {sidecar}"] = src.read()
                reads[f"rio window {sidecar}"] = src.read(window=Window(5, 3, 290, 190))
            reads[f"eager {sidecar}"] = terrio.open_raster(str(path)).read()
            reads[f"lazy {sidecar}"] = terrio.open_raster(str(path), lazy=True).read()
    with rio.open(url) as src:
        reads["rio, HTTP"] = src.read()
    reads["lazy, HTTP"] = terrio.open_raster(url, lazy=True).read()
    reads["eager, HTTP"] = terrio.open_raster(url).read()
    return reads


@pytest.mark.parametrize(
    ("writer", "nodata", "sidecar", "left_out"),
    [
        ("dataset", 7, ("source", [7, 9]), False),
        ("dataset", None, ("source", [7, None]), False),
        ("rio", 7, ("output", [9, 9]), True),
        ("rio, rows", 7, ("output", [9, 9]), False),
        ("rio, rows", 7, ("output", [7, 7]), True),
        ("GeoTiffWriter", 7, ("output", [9, 9]), False),
    ],
    ids=[
        "bands-7-9",
        "bands-7-none",
        "stale-sidecar-rewritten",
        "stale-sidecar-kept-in-rows",
        "sidecar-kept-in-rows-agrees",
        "stale-sidecar-kept-by-GeoTiffWriter",
    ],
)
def test_a_block_is_left_out_only_if_it_reads_the_same_with_the_sidecar(
    tmp_path, monkeypatch, writer, nodata, sidecar, left_out
):
    """Catches a block left out that reads otherwise than the block written, on any read path.

    A band's nodata from the `.aux.xml` fills its blocks left out on local reads; reads without
    the sidecar fill the file's nodata tag (or 0). So `SPARSE_OK` writes every block, with a
    warning, when the two differ for a band: bands of different nodata written by
    `write_raster_dataset` (band 1 or band 2 of a left-out block reads 7, 9 or 0 for 0 or 7),
    or a sidecar left beside the path by an earlier file, which writers in rows keep (the whole
    writer rewrites its nodata). Blocks are still left out where the two agree."""
    # Block (0, 0) holds 7 in both bands, block (1, 0) holds 0, the others 1.
    values = np.ones((2, 200, 300), "uint16")
    values[:, :64, :64] = 7
    values[:, :64, 64:128] = 0
    profile = dict(driver="GTiff", width=300, height=200, count=2, dtype="uint16", nodata=nodata)
    blocks = dict(tiled=True, blockxsize=64, blockysize=64)
    co = {"TILED": "YES", "BLOCKXSIZE": "64", "BLOCKYSIZE": "64"}
    where, band_nodata = sidecar
    if where == "source":
        with rio.open(tmp_path / "src.tif", "w", **profile, **blocks) as dst:
            dst.write(values)
        _band_nodata_sidecar(tmp_path / "src.tif", band_nodata)
    for sparse in (False, True):
        path = tmp_path / ("sparse.tif" if sparse else "dense.tif")
        if where == "output":
            _band_nodata_sidecar(path, band_nodata)
        with warnings.catch_warnings(record=True) as record:
            warnings.simplefilter("always")
            if writer == "dataset":
                source = terrio.open_raster(str(tmp_path / "src.tif"))
                options = {**co, "SPARSE_OK": "YES"} if sparse else co
                source.write(str(path), driver="GTiff", options=options)
            elif writer == "GeoTiffWriter":
                w = terrio.GeoTiffWriter(
                    str(path),
                    300,
                    200,
                    2,
                    "uint16",
                    (0.0, 1.0, 0.0, 0.0, 0.0, -1.0),
                    nodata=nodata,
                    options={**co, "SPARSE_OK": "YES"} if sparse else co,
                )
                w.write(values)
                w.close()
            else:
                limit = "1000" if writer == "rio, rows" else "1000000000"
                monkeypatch.setenv("TERRIO_RIO_IN_MEMORY_LIMIT", limit)
                with rio.open(path, "w", sparse_ok=sparse, **profile, **blocks) as dst:
                    dst.write(values)
        ignored = [w for w in record if "SPARSE_OK is ignored" in str(w.message)]
        assert len(ignored) == (1 if sparse and not left_out else 0)
    with rio.open(tmp_path / "sparse.tif") as src:
        sizes = {
            (x, y): src.get_tag_item(f"BLOCK_SIZE_{x}_{y}", "TIFF", bidx=1)
            for y in range(4)
            for x in range(5)
        }
    candidate = (0, 0) if nodata == 7 else (1, 0)
    assert {b for b, size in sizes.items() if size == "0"} == ({candidate} if left_out else set())
    terrio.clear_http_cache()
    server = Server(tmp_path)
    try:
        dense_reads = _reads(tmp_path / "dense.tif", f"{server.url}/dense.tif", monkeypatch)
        sparse_reads = _reads(tmp_path / "sparse.tif", f"{server.url}/sparse.tif", monkeypatch)
    finally:
        server.close()
        terrio.clear_http_cache()
    for read in dense_reads:
        np.testing.assert_array_equal(sparse_reads[read], dense_reads[read], err_msg=read)


def _tile_counts(path):
    """Returns `(total_tiles, stored_tiles)` from a little-endian TIFF/BigTIFF's TileByteCounts."""
    data = path.read_bytes()
    big = data[2:4] == b"\x2b\x00"
    ifd = struct.unpack("<Q" if big else "<I", data[8:16] if big else data[4:8])[0]
    count = struct.unpack("<Q" if big else "<H", data[ifd : ifd + (8 if big else 2)])[0]
    entry, start = (20, ifd + 8) if big else (12, ifd + 2)
    for i in range(count):
        e = data[start + i * entry : start + (i + 1) * entry]
        tag, kind = struct.unpack("<HH", e[:4])
        if tag == 325:
            n, value = struct.unpack("<QQ", e[4:]) if big else struct.unpack("<II", e[4:])
            size = {3: 2, 4: 4, 16: 8}[kind]
            code = {2: "H", 4: "I", 8: "Q"}[size]
            raw = e[12:] if big else e[8:]
            if n * size > len(raw):
                raw = data[value : value + n * size]
            counts = struct.unpack(f"<{n}{code}", raw[: n * size])
            return n, sum(1 for v in counts if v)
    raise ValueError("no TileByteCounts")


@pytest.mark.parametrize(
    ("side", "count", "dtype", "tile", "compress", "writes"),
    [
        (16384, 1, "uint8", 512, None, 0),
        (24576, 1, "uint8", 512, None, 0),
        (32768, 1, "uint8", 512, None, 1),
        (32768, 4, "uint16", 512, None, 0),
        (100000, 4, "uint16", 256, "deflate", 0),
        (100000, 4, "uint16", 256, "deflate", 2),
    ],
    ids=[
        "16k-below-limit-empty",
        "24k-empty",
        "32k-one-tile",
        "32k-4band-u16-empty",
        "100k-4band-u16-empty",
        "100k-4band-u16-two-tiles",
    ],
)
def test_large_sparse_geotiff_closes_without_materializing_unwritten_blocks(
    tmp_path, side, count, dtype, tile, compress, writes
):
    """Regression for #1626: sparse GeoTIFF close skips unwritten blocks both above and below
    `TERRIO_RIO_IN_MEMORY_LIMIT`, including 100,000 x 100,000 x 4 uint16 BigTIFFs."""
    path = tmp_path / "sparse.tif"
    kw = {"compress": compress} if compress else {}
    nodata = 9 if dtype == "uint16" else 0
    with rio.open(
        path,
        "w",
        driver="GTiff",
        width=side,
        height=side,
        count=count,
        dtype=dtype,
        nodata=nodata if dtype == "uint16" else None,
        tiled=True,
        blockxsize=tile,
        blockysize=tile,
        sparse_ok=True,
        **kw,
    ) as dst:
        if writes >= 1:
            dst.write(np.full((count, tile, tile), 7, dtype), window=Window(0, 0, tile, tile))
        if writes >= 2:
            # Bottom-right partial edge tile on a non-multiple-of-tile-size raster.
            dst.write(
                np.full((count, 100, 100), 42, dtype),
                window=Window(side - 100, side - 100, 100, 100),
            )
    expected_tiles = (-(-side // tile)) ** 2
    total, stored = _tile_counts(path)
    assert total == expected_tiles
    assert stored == writes

    with rio.open(path) as src:
        assert (src.width, src.height, src.count, src.dtypes[0]) == (side, side, count, dtype)
        w0 = src.read(window=Window(0, 0, tile, tile))
        assert np.all(w0 == (7 if writes >= 1 else nodata))
        w1 = src.read(window=Window(tile, 0, tile, tile))
        assert np.all(w1 == nodata)
        if writes >= 2:
            wc = src.read(window=Window(side - 100, side - 100, 100, 100))
            assert np.all(wc == 42)
            # Adjacent pixels inside the same corner tile that were never written hold nodata.
            wpad = src.read(window=Window(side - 150, side - 150, 50, 50))
            assert np.all(wpad == nodata)

    rasterio = pytest.importorskip("rasterio")
    from rasterio.windows import Window as RWindow

    with rasterio.open(path) as gdal_src:
        assert (gdal_src.width, gdal_src.height, gdal_src.count) == (side, side, count)
        np.testing.assert_array_equal(
            gdal_src.read(window=RWindow(0, 0, tile, tile)),
            np.full((count, tile, tile), 7 if writes >= 1 else nodata, dtype),
        )
        np.testing.assert_array_equal(
            gdal_src.read(window=RWindow(tile, 0, tile, tile)),
            np.full((count, tile, tile), nodata, dtype),
        )
        if writes >= 2:
            np.testing.assert_array_equal(
                gdal_src.read(window=RWindow(side - 100, side - 100, 100, 100)),
                np.full((count, 100, 100), 42, dtype),
            )


@pytest.mark.parametrize(
    "layout",
    [
        dict(tiled=True, blockxsize=64, blockysize=32, interleave="pixel"),
        dict(tiled=True, blockxsize=64, blockysize=32, interleave="band"),
        dict(blockysize=8, interleave="pixel"),
        dict(blockysize=8, interleave="band"),
    ],
    ids=["tiles-pixel", "tiles-band", "strips-pixel", "strips-band"],
)
@pytest.mark.parametrize(
    ("dtype", "nodata"),
    [("uint16", None), ("uint16", 7), ("float32", float("nan"))],
    ids=["u16-none", "u16-7", "f32-nan"],
)
@pytest.mark.parametrize("sparse_ok", [True, False], ids=["sparse", "dense"])
@pytest.mark.parametrize("with_mask", [False, True], ids=["unmasked", "masked"])
def test_spill_fast_path_layouts_masks_and_partial_bands(
    tmp_path, monkeypatch, layout, dtype, nodata, sparse_ok, with_mask
):
    """Covers tiled/striped, pixel/band interleave, nodata variants (0, non-zero, NaN),
    internal masks, sparse_ok on/off, partial edge blocks, single-band writes in planar layouts,
    and explicitly writing all-nodata blocks."""
    monkeypatch.setenv("TERRIO_RIO_IN_MEMORY_LIMIT", "1000")
    width, height = 150, 75
    fill = 0 if nodata is None else nodata
    expected = np.full((2, height, width), fill, dtype)
    # Write only band 1 in the first block row, and only band 2 in the final partial block row.
    expected[0, 2:20, 5:50] = 11
    expected[1, 66:75, 130:150] = 23
    mask = np.full((height, width), 255, "uint8")
    mask[10:25, 20:90] = 0
    path = tmp_path / "out.tif"
    with rio.open(
        path,
        "w",
        driver="GTiff",
        width=width,
        height=height,
        count=2,
        dtype=dtype,
        nodata=nodata,
        compress="deflate",
        sparse_ok=sparse_ok,
        **layout,
    ) as dst:
        dst.write(expected[0, 2:20, 5:50], 1, window=Window(5, 2, 45, 18))
        dst.write(expected[1, 66:75, 130:150], 2, window=Window(130, 66, 20, 9))
        # Explicitly write an all-nodata window in a middle block: sparse_ok must still omit it.
        dst.write(np.full((2, 10, 10), fill, dtype), window=Window(70, 35, 10, 10))
        if with_mask:
            dst.write_mask(mask)
        bh, bw = dst.block_shapes[0]

    with rio.open(path) as src:
        actual = src.read()
        if np.isnan(fill):
            np.testing.assert_array_equal(np.isnan(actual), np.isnan(expected))
            np.testing.assert_array_equal(
                actual[~np.isnan(expected)], expected[~np.isnan(expected)]
            )
        else:
            np.testing.assert_array_equal(actual, expected)
        if with_mask:
            np.testing.assert_array_equal(src.dataset_mask(), mask)
        n_by, n_bx = -(-height // bh), -(-width // bw)
        if sparse_ok and layout.get("interleave") == "band":
            # Band 1 only has non-nodata in block row 0; its last block row must be omitted.
            assert src.get_tag_item(f"BLOCK_SIZE_{n_bx - 1}_{n_by - 1}", "TIFF", bidx=1) == "0"
            assert src.get_tag_item(f"BLOCK_SIZE_{n_bx - 1}_{n_by - 1}", "TIFF", bidx=2) != "0"
            # Band 2 has no non-nodata in block (0, 0), so its block (0, 0) must be omitted.
            assert src.get_tag_item("BLOCK_SIZE_0_0", "TIFF", bidx=2) == "0"
            assert src.get_tag_item("BLOCK_SIZE_0_0", "TIFF", bidx=1) != "0"
        elif not sparse_ok:
            for bidx in (1, 2):
                for by in range(n_by):
                    for bx in range(n_bx):
                        assert src.get_tag_item(f"BLOCK_SIZE_{bx}_{by}", "TIFF", bidx=bidx) != "0"


def test_sparse_below_limit_readback_overviews_sidecar_and_nodata_mutation(tmp_path, monkeypatch):
    """Datasets between 1 MiB and `TERRIO_RIO_IN_MEMORY_LIMIT` with `sparse_ok=True` support `w+`
    read-back, `build_overviews`, late `.aux.xml` creation, raw Float32 PAM overrides,
    symlink/hardlink in-place overwrites, `MemoryFile`, and `dst.nodata` mutation after open."""
    # 2048 x 2048 uint8 = 4 MiB (> 1 MiB sparse spill threshold, < 512 MiB default limit).
    side = 2048
    path = tmp_path / "wplus.tif"
    with rio.open(
        path,
        "w+",
        driver="GTiff",
        width=side,
        height=side,
        count=1,
        dtype="uint8",
        nodata=5,
        tiled=True,
        blockxsize=256,
        blockysize=256,
        sparse_ok=True,
    ) as dst:
        dst.write(np.full((1, 256, 256), 9, "uint8"), window=Window(0, 0, 256, 256))
        np.testing.assert_array_equal(
            dst.read(window=Window(0, 0, 256, 256)), np.full((1, 256, 256), 9, "uint8")
        )
        np.testing.assert_array_equal(
            dst.read(window=Window(256, 256, 64, 64)), np.full((1, 64, 64), 5, "uint8")
        )
    assert _tile_counts(path) == (64, 1)

    # Late `.aux.xml` creation after sparse spill allocation falls back to whole writer and
    # rewrites the sidecar so blocks are still left out without warning.
    late_path = tmp_path / "late_sidecar.tif"
    with warnings.catch_warnings(record=True) as record:
        warnings.simplefilter("always")
        with rio.open(
            late_path,
            "w",
            driver="GTiff",
            width=side,
            height=side,
            count=1,
            dtype="uint8",
            nodata=7,
            tiled=True,
            blockxsize=256,
            blockysize=256,
            sparse_ok=True,
        ) as dst:
            assert dst._sparse_only_spill
            dst.write(np.full((1, 256, 256), 1, "uint8"), window=Window(0, 0, 256, 256))
            _band_nodata_sidecar(late_path, [9])
    assert not [w for w in record if "SPARSE_OK is ignored" in str(w.message)]
    assert _tile_counts(late_path) == (64, 1)
    assert "<NoDataValue>7</NoDataValue>" in (tmp_path / "late_sidecar.tif.aux.xml").read_text()

    # Raising TERRIO_RIO_IN_MEMORY_LIMIT after open on a size-driven spill keeps streaming and
    # preserves an existing `.aux.xml` sidecar.
    size_path = tmp_path / "size_spill.tif"
    _band_nodata_sidecar(size_path, [9])
    with monkeypatch.context() as mp:
        mp.setenv("TERRIO_RIO_IN_MEMORY_LIMIT", "1000")
        with warnings.catch_warnings(record=True) as record:
            warnings.simplefilter("always")
            with rio.open(
                size_path,
                "w",
                driver="GTiff",
                width=side,
                height=side,
                count=1,
                dtype="uint8",
                nodata=7,
                tiled=True,
                blockxsize=256,
                blockysize=256,
                sparse_ok=True,
            ) as dst:
                assert not dst._sparse_only_spill
                mp.setenv("TERRIO_RIO_IN_MEMORY_LIMIT", "1000000000")
    assert any("SPARSE_OK is ignored" in str(w.message) for w in record)
    assert "<NoDataValue>9</NoDataValue>" in (tmp_path / "size_spill.tif.aux.xml").read_text()

    # Raw Float32 nodata (0.1 cannot be represented exactly in float32) keeps the PAM override
    # whether passed at open or mutated before close.
    f32_path = tmp_path / "f32_pam.tif"
    with rio.open(
        f32_path,
        "w",
        driver="GTiff",
        width=1024,
        height=1024,
        count=1,
        dtype="float32",
        nodata=0.1,
        tiled=True,
        blockxsize=256,
        blockysize=256,
        sparse_ok=True,
    ) as dst:
        dst.write(np.ones((1, 256, 256), "float32"), window=Window(0, 0, 256, 256))
    assert (tmp_path / "f32_pam.tif.aux.xml").exists()
    with rio.open(f32_path) as src:
        assert src.nodata == pytest.approx(0.1, rel=0, abs=1e-12)

    f32_mut_path = tmp_path / "f32_pam_mut.tif"
    with rio.open(
        f32_mut_path,
        "w",
        driver="GTiff",
        width=1024,
        height=1024,
        count=1,
        dtype="float32",
        tiled=True,
        blockxsize=256,
        blockysize=256,
        sparse_ok=True,
    ) as dst:
        assert dst._sparse_only_spill
        dst.nodata = 0.1
    assert (tmp_path / "f32_pam_mut.tif.aux.xml").exists()
    with rio.open(f32_mut_path) as src:
        assert src.nodata == pytest.approx(0.1, rel=0, abs=1e-12)

    # Existing symlink / hardlink destinations stay on the in-place write path below the limit.
    target = tmp_path / "target.tif"
    target.write_bytes(b"old")
    link = tmp_path / "link.tif"
    link.symlink_to(target)
    with rio.open(
        link,
        "w",
        driver="GTiff",
        width=side,
        height=side,
        count=1,
        dtype="uint8",
        tiled=True,
        blockxsize=256,
        blockysize=256,
        sparse_ok=True,
    ) as dst:
        assert not dst._sparse_only_spill
        dst.write(np.full((1, 256, 256), 4, "uint8"), window=Window(0, 0, 256, 256))
    assert link.is_symlink()
    with rio.open(target) as src:
        assert np.all(src.read(window=Window(0, 0, 256, 256)) == 4)

    # build_overviews still works when sparse spill was allocated on open.
    ovr_path = tmp_path / "ovr.tif"
    with rio.open(
        ovr_path,
        "w",
        driver="GTiff",
        width=side,
        height=side,
        count=1,
        dtype="uint8",
        nodata=0,
        tiled=True,
        blockxsize=256,
        blockysize=256,
        sparse_ok=True,
    ) as dst:
        dst.write(np.full((1, 256, 256), 8, "uint8"), window=Window(0, 0, 256, 256))
        dst.build_overviews([2])
    with rio.open(ovr_path) as src:
        assert src.overviews(1) == [2]
        assert np.all(src.read(window=Window(0, 0, 256, 256)) == 8)

    # Mutating dst.nodata after open falls back cleanly so unwritten pixels keep open's fill (0).
    mut_path = tmp_path / "mut.tif"
    with rio.open(
        mut_path,
        "w",
        driver="GTiff",
        width=side,
        height=side,
        count=1,
        dtype="uint8",
        tiled=True,
        blockxsize=256,
        blockysize=256,
        sparse_ok=True,
    ) as dst:
        dst.nodata = 9
    with rio.open(mut_path) as src:
        assert src.nodata == 9.0
        assert np.all(src.read(window=Window(0, 0, 256, 256)) == 0)

    # MemoryFile with sparse_ok=True.
    with rio.MemoryFile() as mem:
        with mem.open(
            driver="GTiff",
            width=side,
            height=side,
            count=1,
            dtype="uint8",
            tiled=True,
            blockxsize=256,
            blockysize=256,
            sparse_ok=True,
        ) as dst:
            dst.write(np.full((1, 256, 256), 3, "uint8"), window=Window(0, 0, 256, 256))
        with mem.open() as src:
            assert np.all(src.read(window=Window(0, 0, 256, 256)) == 3)
            assert np.all(src.read(window=Window(256, 0, 256, 256)) == 0)


def test_geotiff_writer_write_fill_and_write_block_row(tmp_path):
    """Direct tests of `terrio.GeoTiffWriter.write_fill` and `write_block_row`."""
    path = tmp_path / "direct.tif"
    w = terrio.GeoTiffWriter(
        str(path),
        80,
        50,
        2,
        "uint16",
        (0.0, 1.0, 0.0, 0.0, 0.0, -1.0),
        nodata=7,
        compress="deflate",
        options={"TILED": "YES", "BLOCKXSIZE": "32", "BLOCKYSIZE": "16", "SPARSE_OK": "YES"},
    )
    assert w.block_shape == (16, 32)
    assert w.planes == 1
    tile0 = np.full((2, 16, 32), 42, "uint16")
    with pytest.raises(terrio.InvalidArgumentError, match="duplicate block"):
        w.write_block_row([(0, 0, tile0), (0, 0, tile0)])
    w.write_block_row([(0, 0, tile0)])
    assert w.rows_written == 16
    # Unaligned fill across block boundaries up to the final partial block row.
    w.write_fill(10)
    with pytest.raises(terrio.InvalidArgumentError):
        w.write_block_row([])
    w.write_fill(22)
    assert w.rows_written == 48
    # Final partial block row (2 rows) with right-edge tile (16 cols).
    edge = np.full((2, 2, 16), 99, "uint16")
    w.write_block_row([(0, 2, edge)])
    assert w.rows_written == 50
    w.close()

    assert _tile_counts(path) == (12, 2)
    with rio.open(path) as src:
        data = src.read()
        expected = np.full((2, 50, 80), 7, "uint16")
        expected[:, :16, :32] = 42
        expected[:, 48:50, 64:80] = 99
        np.testing.assert_array_equal(data, expected)


@pytest.mark.parametrize("dtype", ["complex64", "complex128", "complex_int16"])
@pytest.mark.parametrize("nodata", [None, 0.0, 5.0], ids=["none", "zero", "nonzero"])
def test_complex_spill_fast_path_and_fallback(tmp_path, monkeypatch, dtype, nodata):
    """Covers complex dtypes through the spill fast path (`nodata` None or `+0.0`, where both
    components equal `+0.0`) and fallback (`nodata=5.0`, where unwritten pixels hold `5 + 0j`)."""
    monkeypatch.setenv("TERRIO_RIO_IN_MEMORY_LIMIT", "1000")
    path = tmp_path / "complex_sparse.tif"
    buf_dtype = "complex64" if dtype in ("complex64", "complex_int16") else "complex128"
    fill = complex(0 if nodata is None else nodata, 0)
    expected = np.full((1, 128, 128), fill, buf_dtype)
    expected[0, 5:20, 10:30] = 3 + 4j
    with rio.open(
        path,
        "w",
        driver="GTiff",
        width=128,
        height=128,
        count=1,
        dtype=dtype,
        nodata=nodata,
        tiled=True,
        blockxsize=64,
        blockysize=64,
        compress="deflate",
        sparse_ok=True,
    ) as dst:
        dst.write(expected[:, 5:20, 10:30], window=Window(10, 5, 20, 15))
    total, stored = _tile_counts(path)
    assert total == 4
    # With nodata None or 0.0, both real and imag parts of unwritten tiles are +0.0, so 3 tiles
    # are omitted. With nodata 5.0, unwritten tiles hold 5 + 0j (imag != 5), so all 4 are stored.
    assert stored == (1 if nodata in (None, 0.0) else 4)
    with rio.open(path) as src:
        np.testing.assert_array_equal(src.read(), expected)
