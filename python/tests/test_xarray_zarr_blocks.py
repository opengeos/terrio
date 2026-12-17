"""`to_raster` to a new Zarr store, block by block: a dask array's blocks, or strips of rows.

The store must be the one the array written whole gives, byte for byte.
"""

import contextlib
import http.server
import os
import threading
import time
import warnings
import weakref

import numpy as np
import pytest

xr = pytest.importorskip("xarray")
pytest.importorskip("dask")

import dask  # noqa: E402

import terrio  # noqa: E402
import terrio.xarray as txr  # noqa: E402,F401
from terrio import _terrio  # noqa: E402
from terrio.rio.errors import RasterioIOError  # noqa: E402
from terrio.rio.io import DatasetWriter  # noqa: E402
from terrio.xarray import _writer  # noqa: E402
from terrio.xarray._io import TerrioArrayWrapper  # noqa: E402


def _array(bands, height, width, *, dtype="float32", flip_y=False, flip_x=False, nodata=None):
    """A georeferenced array of `bands` (None for a 2-D one), north-up unless flipped."""
    ys = 4100000.0 - 30.0 * (np.arange(height) + 0.5)
    xs = 500000.0 + 30.0 * (np.arange(width) + 0.5)
    if flip_y:
        ys = ys[::-1]
    if flip_x:
        xs = xs[::-1]
    shape = (height, width) if bands is None else (bands, height, width)
    values = (np.arange(np.prod(shape)) * 7 % 1013).reshape(shape).astype(dtype)
    dims = ("y", "x") if bands is None else ("band", "y", "x")
    coords = (
        {"y": ys, "x": xs} if bands is None else {"band": np.arange(1, bands + 1), "y": ys, "x": xs}
    )
    da = xr.DataArray(values, dims=dims, coords=coords, name="data")
    da = da.terrio.write_crs("EPSG:32631")
    if nodata is not None:
        da = da.terrio.write_nodata(nodata)
    return da


def _tree(path):
    """The files of a store with their bytes."""
    out = {}
    for root, _, names in os.walk(path):
        for name in names:
            full = os.path.join(root, name)
            with open(full, "rb") as f:
                # Keys use "/" on every platform, like the store's own chunk keys.
                out[os.path.relpath(full, path).replace(os.sep, "/")] = f.read()
    return out


def _written(tmp_path, name, da, **kw):
    path = str(tmp_path / name / "out.zarr")
    os.mkdir(tmp_path / name)
    if name != "whole":
        da.terrio.to_raster(path, **kw)
        return path
    # The reference: the array buffered, then written at once.
    with pytest.MonkeyPatch.context() as patch:
        patch.setattr(_writer, "_writes_zarr_blocks", lambda *_: False)
        patch.setattr(_terrio, "ZarrWriter", None)
        da.terrio.to_raster(path, **kw)
    return path


MATRIX = [
    # bands, size, chunks, flips, dtype, nodata, options
    (None, (70, 90), (32, 32), (False, False), "float32", None, {}),
    (3, (70, 90), (32, 64), (False, False), "uint16", 7, {"compress": "zstd"}),
    (1, (70, 90), (50, 50), (True, False), "float32", -9999.0, {"format": "ZARR_V3"}),
    (3, (70, 90), (16, 16), (True, True), "int16", None, {"format": "ZARR_V3", "compress": "gzip"}),
    (3, (300, 260), (100, 100), (False, True), "float32", -1.0, {"blocksize": "1,64,128"}),
    (None, (300, 260), (300, 260), (False, False), "uint8", 0, {"georeferencing_convention": "CF"}),
    (
        3,
        (40, 50),
        (20, 25),
        (False, False),
        "float32",
        None,
        {"georeferencing_convention": "SPATIAL_PROJ", "compress": "zstd", "zstd_level": 3},
    ),
    (
        1,
        (300, 260),
        (256, 100),
        (True, True),
        "float64",
        None,
        {"format": "ZARR_V2", "compress": "blosc"},
    ),
    (
        None,
        (300, 260),
        (64, 64),
        (False, False),
        "float32",
        None,
        {"compress": "zlib", "ZLIB_LEVEL": "9", "blocksize": "100,0"},
    ),
    (
        3,
        (300, 260),
        (3, 128, 100),
        (False, False),
        "float32",
        None,
        {"blocksize": "3,64,128", "format": "ZARR_V3"},
    ),
    (None, (70, 90), (32, 32), (False, False), "float32", float("nan"), {"format": "ZARR_V3"}),
    (1, (70, 90), (40, 40), (False, False), "int8", -5, {}),
    (None, (70, 90), (40, 40), (False, False), "uint32", 99, {"format": "ZARR_V3"}),
    (3, (70, 90), (40, 40), (False, False), "int64", 7, {"compress": "gzip"}),
    (None, (70, 90), (40, 40), (False, False), "float64", -1.5, {}),
    (3, (70, 90), (32, 32), (False, False), "uint8", None, {"blocksize": "1,512,512"}),
    (None, (300, 300), (100, 100), (False, False), "float32", None, {"overview_levels": "2,4"}),
    (
        3,
        (150, 130),
        (64, 64),
        (True, False),
        "uint16",
        0,
        {"overview_levels": "2,4", "overview_resampling": "average", "format": "ZARR_V3"},
    ),
    (
        1,
        (150, 130),
        (50, 50),
        (False, False),
        "float32",
        -1.0,
        {"overview_levels": "3", "overview_resampling": "cubic", "blocksize": "32,32"},
    ),
]


@pytest.mark.parametrize("bands,size,chunks,flips,dtype,nodata,options", MATRIX)
def test_blocks_give_the_store_of_the_whole_array(
    tmp_path, bands, size, chunks, flips, dtype, nodata, options
):
    da = _array(bands, *size, dtype=dtype, flip_y=flips[0], flip_x=flips[1], nodata=nodata)
    whole = _written(tmp_path, "whole", da, **options)
    lazy = da.chunk(dict(zip(da.dims[-len(chunks) :], chunks, strict=True)))
    assert dask.is_dask_collection(lazy.data)
    blocks = _written(tmp_path, "blocks", lazy, **options)
    assert _tree(blocks) == _tree(whole)


@pytest.mark.parametrize("bands,size,chunks,flips,dtype,nodata,options", MATRIX)
def test_strips_of_an_array_in_memory_give_the_store_of_the_whole_array(
    tmp_path, monkeypatch, bands, size, chunks, flips, dtype, nodata, options
):
    da = _array(bands, *size, dtype=dtype, flip_y=flips[0], flip_x=flips[1], nodata=nodata)
    whole = _written(tmp_path, "whole", da, **options)
    before = da.copy(deep=True)
    monkeypatch.setattr(_writer, "_STRIP_BYTES", 1)  # one row of chunks at a time
    monkeypatch.setattr(DatasetWriter, "write", None)  # nothing is buffered
    assert _tree(_written(tmp_path, "strips", da, **options)) == _tree(whole)
    xr.testing.assert_identical(da, before)
    assert da.encoding == before.encoding


def test_a_file_read_as_it_is_written_gives_its_pixels(tmp_path, monkeypatch):
    source = _array(3, 300, 260, dtype="uint16", nodata=7)
    source.terrio.to_raster(str(tmp_path / "source.tif"))
    monkeypatch.setattr(_writer, "_STRIP_BYTES", 1)
    rows = []
    read = TerrioArrayWrapper._getitem

    def counted(self, key):
        out = read(self, key)
        rows.append(out.shape[-2])
        return out

    for name, options in {"raw": {}, "masked": {"masked": True}}.items():
        lazy = txr.open_rasterio(str(tmp_path / "source.tif"), **options)
        with monkeypatch.context() as patch:
            patch.setattr(TerrioArrayWrapper, "_getitem", counted)
            path = _written(tmp_path, name, lazy, blocksize="1,64,64")
        assert rows == [64, 64, 64, 64, 44], "a strip at a time, each once"
        rows.clear()
        np.testing.assert_array_equal(txr.open_rasterio(path).values, source.values)


def test_a_dataset_is_written_block_by_block_like_the_array_of_its_variables(tmp_path):
    a, b = _array(None, 70, 90), _array(None, 70, 90) * 2
    ds = xr.Dataset({"a": a, "b": b.assign_attrs(long_name="b")})
    ds.terrio.to_raster(_written_path(tmp_path, "whole"))
    ds.chunk({"y": 32, "x": 32}).terrio.to_raster(_written_path(tmp_path, "blocks"))
    assert _tree(_written_path(tmp_path, "blocks")) == _tree(_written_path(tmp_path, "whole"))


def _written_path(tmp_path, name):
    os.makedirs(tmp_path / name, exist_ok=True)
    return str(tmp_path / name / "out.zarr")


def test_an_array_without_georeferencing_gives_the_store_of_the_whole_array(tmp_path):
    plain = xr.DataArray(np.arange(60 * 70, dtype="float32").reshape(60, 70), dims=("y", "x"))
    whole = _written(tmp_path, "whole", plain)
    blocks = _written(tmp_path, "blocks", plain.chunk({"y": 25, "x": 33}))
    assert _tree(blocks) == _tree(whole)


def test_blocks_read_back_through_terrio_and_zarr_python(tmp_path):
    zarr = pytest.importorskip("zarr")
    da = _array(3, 300, 260, nodata=-1.0)
    path = _written(tmp_path, "w", da.chunk({"y": 128, "x": 100}), compress="zstd")
    np.testing.assert_array_equal(txr.open_rasterio(path).values, da.values)
    np.testing.assert_array_equal(np.asarray(zarr.open_group(path, mode="r")["out"]), da.values)
    np.testing.assert_array_equal(
        np.asarray(xr.open_zarr(path, consolidated=True)["out"].values), da.values
    )


def test_a_failed_computation_removes_the_store_it_created(tmp_path):
    da = _array(None, 300, 300)

    def fail(block):
        if block[0, 0] > 0:
            raise RuntimeError("block failed")
        return block

    lazy = da.chunk({"y": 100, "x": 100}).copy(
        data=da.chunk({"y": 100, "x": 100}).data.map_blocks(fail, dtype="float32")
    )
    path = str(tmp_path / "fails.zarr")
    with pytest.raises(RuntimeError, match="block failed"):
        lazy.terrio.to_raster(path)
    assert not os.path.exists(path)
    # The rerun does not find a store in its way.
    da.chunk({"y": 100, "x": 100}).terrio.to_raster(path)
    assert os.path.isdir(path)


def test_blocks_still_being_written_when_a_computation_fails_do_not_bring_the_store_back(
    tmp_path, monkeypatch
):
    da = _array(None, 128, 128).chunk({"y": 64, "x": 64})
    entered = threading.Event()  # a block is in the writer
    release = threading.Event()  # the store is removed: let the blocks in the writer go on
    state = threading.Condition()
    inside = [0]

    def work(block, block_info=None):
        if block_info[0]["chunk-location"] == (0, 0):
            assert entered.wait(10)
            raise RuntimeError("block failed")
        return block

    original = _writer._ZarrBlocksTarget.__setitem__

    def held(self, key, item):
        with state:
            inside[0] += 1
        entered.set()
        try:
            assert release.wait(10)
            original(self, key, item)
        finally:
            with state:
                inside[0] -= 1
                state.notify_all()

    monkeypatch.setattr(_writer._ZarrBlocksTarget, "__setitem__", held)
    lazy = da.copy(data=da.data.map_blocks(work, dtype="float32", meta=np.empty((0, 0), "float32")))
    path = str(tmp_path / "late.zarr")
    # One worker per block, whatever the runner's CPU count: the failure and the writes overlap.
    with dask.config.set(scheduler="threads", num_workers=4):
        with pytest.raises(RuntimeError, match="block failed"):
            lazy.terrio.to_raster(path, format="ZARR_V3", blocksize="64,64")
    # The failure removed the store while at least one block was still waiting to be written.
    assert entered.is_set()
    release.set()
    with state:
        assert state.wait_for(lambda: inside[0] == 0, timeout=10)
    assert not os.path.exists(path)


def test_a_store_that_exists_is_refused_and_left_alone(tmp_path):
    da = _array(None, 100, 100).chunk({"y": 50, "x": 50})
    path = str(tmp_path / "there.zarr")
    da.terrio.to_raster(path)
    before = _tree(path)
    calls = []
    counted = da.copy(data=da.data.map_blocks(lambda b: calls.append(1) or b, dtype="float32"))
    calls.clear()  # dask calls the function once on an empty block to learn its type
    with pytest.raises(RasterioIOError, match="already exists"):
        counted.terrio.to_raster(path)
    assert _tree(path) == before
    assert not calls, "nothing is computed for a store that cannot be written"


def test_a_store_is_created_when_the_delayed_write_is_computed(tmp_path):
    da = _array(None, 100, 100).chunk({"y": 50, "x": 50})
    os.mkdir(tmp_path / "later")
    path = str(tmp_path / "later" / "out.zarr")
    delayed = da.terrio.to_raster(path, compute=False)
    assert not os.path.exists(path)
    delayed.compute()
    whole = _written(tmp_path, "whole", _array(None, 100, 100))
    assert _tree(path) == _tree(whole)


def test_overviews_of_a_dask_array_are_written_from_the_levels_written(tmp_path, monkeypatch):
    da = _array(None, 300, 300)
    lazy = da.chunk({"y": 100, "x": 100})
    options = {"overview_levels": "2,4"}
    finished = []
    finish = _terrio.ZarrWriter.finish
    monkeypatch.setattr(_terrio.ZarrWriter, "finish", lambda w: finished.append(1) or finish(w))
    blocks = _written(tmp_path, "blocks", lazy, **options)
    assert finished == [1]
    assert _tree(blocks) == _tree(_written(tmp_path, "whole", da, **options))
    assert any(name.startswith("ovr_4x") for name in _tree(blocks))


def test_a_level_in_its_own_group_is_written_block_by_block(tmp_path):
    da = _array(3, 300, 260)
    lazy = da.chunk({"y": 128, "x": 128})
    options = {"format": "ZARR_V3", "multiscales_layout": "LEVEL_GROUPS"}
    blocks = _written(tmp_path, "blocks", lazy, **options)
    assert _tree(blocks) == _tree(_written(tmp_path, "whole", da, **options))
    assert "0/out/c/0/0/0" in _tree(blocks)
    np.testing.assert_array_equal(txr.open_rasterio(blocks).values, da.values)


@pytest.mark.parametrize(
    "shard_size,flip_y,overviews", [("128", False, None), (0, False, None), ("128", True, "2,4")]
)
def test_shards_of_a_dask_array_are_written_shard_by_shard(
    tmp_path, monkeypatch, shard_size, flip_y, overviews
):
    # 0 is a shard of one chunk, not the absence of shards.
    da = _array(None, 300, 300, flip_y=flip_y)
    # Of 70 rows: rounded to the chunks, 64; to the shards of 128, 128.
    lazy = da.chunk({"y": 70, "x": 70})
    options = {"format": "ZARR_V3", "blocksize": "64,64", "shard_size": shard_size}
    if overviews:
        options["overview_levels"] = overviews
    shapes = []
    write_block = _terrio.ZarrWriter.write_block
    monkeypatch.setattr(
        _terrio.ZarrWriter,
        "write_block",
        lambda w, a, *at: shapes.append(a.shape) or write_block(w, a, *at),
    )
    blocks = _written(tmp_path, "blocks", lazy, **options)
    # The dask chunks are rounded to whole shards: of 128 rows, or of one 64-row chunk.
    unit = 128 if shard_size == "128" else 64
    assert shapes and all(s[1] == unit or s[1] == 300 % unit for s in shapes), shapes
    monkeypatch.undo()
    assert _tree(blocks) == _tree(_written(tmp_path, "whole", da, **options))
    assert "out/c/0/0" in _tree(blocks)
    if shard_size == "128":
        assert "out/c/0/3" not in _tree(blocks), "a shard file, not a chunk file"
    if overviews:
        assert "ovr_4x/out/c/0/0" in _tree(blocks)
    else:
        np.testing.assert_array_equal(txr.open_rasterio(blocks).values[0], da.values)


def test_a_sharded_writer_takes_blocks_of_whole_shards(tmp_path):
    w = _terrio.ZarrWriter(
        str(tmp_path / "w.zarr"),
        300,
        200,
        1,
        "uint8",
        (0.0, 1.0, 0.0, 200.0, 0.0, -1.0),
        options={"FORMAT": "ZARR_V3", "BLOCKSIZE": "32,32", "SHARD_SIZE": "64"},
    )
    assert (w.chunk_shape, w.block_shape) == ((1, 32, 32), (1, 64, 64))
    with pytest.raises(terrio.TerrioError, match="whole shards"):
        w.write_block(np.ones((1, 32, 64), "uint8"), 0, 0, 0)  # a whole chunk, half a shard
    w.write_block(np.ones((1, 8, 44), "uint8"), 0, 192, 256)  # the last shard, ragged
    w.remove()


def test_the_writer_refuses_blocks_that_are_not_whole_chunks(tmp_path):
    w = _terrio.ZarrWriter(
        str(tmp_path / "w.zarr"),
        300,
        200,
        1,
        "uint8",
        (0.0, 1.0, 0.0, 200.0, 0.0, -1.0),
        options={"BLOCKSIZE": "64,64"},
    )
    assert w.chunk_shape == w.block_shape == (1, 64, 64)
    block = lambda r, c: np.ones((1, r, c), "uint8")  # noqa: E731
    for args in [
        (block(64, 64), 0, 1, 0),  # starts inside a chunk
        (block(32, 64), 0, 32, 0),  # starts inside a chunk and ends on a boundary
        (block(63, 64), 0, 0, 0),  # ends inside a chunk that is not the last
        (block(64, 64), 0, 192, 0),  # ends past the array
        (block(64, 64).astype("uint16"), 0, 0, 0),  # another data type
        (block(64, 64), 1, 0, 0),  # another band
    ]:
        with pytest.raises(terrio.TerrioError):
            w.write_block(*args)
    w.write_block(block(8, 44), 0, 192, 256)  # the last chunks, ragged
    w.write_block(block(64, 300), 0, 0, 0)
    w.remove()
    assert not os.path.exists(tmp_path / "w.zarr")
    # A second removal is refused and leaves what was made at the path since.
    os.mkdir(tmp_path / "w.zarr")
    with pytest.raises(terrio.TerrioError, match="already removed"):
        w.remove()
    assert os.path.isdir(tmp_path / "w.zarr")


def test_a_writer_whose_warning_is_an_error_leaves_no_store(tmp_path):
    path = tmp_path / "w.zarr"
    with warnings.catch_warnings():
        warnings.simplefilter("error")
        with pytest.raises(UserWarning, match="UNKNOWN_OPTION"):
            _terrio.ZarrWriter(
                str(path),
                64,
                64,
                1,
                "uint8",
                (0.0, 1.0, 0.0, 64.0, 0.0, -1.0),
                options={"UNKNOWN_OPTION": "x"},
            )
    assert not path.exists()


def test_a_store_that_cannot_be_removed_after_a_failure_warns_and_keeps_the_error(
    tmp_path, monkeypatch
):
    class Unremovable:
        def __init__(self, writer):
            self.writer = writer

        def __getattr__(self, name):
            return getattr(self.writer, name)

        def remove(self):
            raise terrio.TerrioIOError("permission denied")

    original = DatasetWriter._start_zarr_blocks
    monkeypatch.setattr(
        DatasetWriter, "_start_zarr_blocks", lambda self: Unremovable(original(self))
    )

    def work(block):
        raise RuntimeError("block failed")

    da = _array(None, 64, 64).chunk({"y": 32, "x": 32})
    lazy = da.copy(data=da.data.map_blocks(work, dtype="float32", meta=np.empty((0, 0), "float32")))
    with pytest.warns(UserWarning, match="not removed: permission denied"):
        with pytest.raises(RuntimeError, match="block failed"):
            lazy.terrio.to_raster(str(tmp_path / "kept.zarr"), format="ZARR_V3")
    # With warnings as errors, the computation's error is still the one raised.
    with warnings.catch_warnings():
        warnings.simplefilter("error")
        with pytest.raises(RuntimeError, match="block failed"):
            lazy.terrio.to_raster(str(tmp_path / "kept2.zarr"), format="ZARR_V3")


def test_no_pixels_are_held_by_the_dataset(tmp_path, monkeypatch):
    da = _array(None, 300, 300).chunk({"y": 100, "x": 100})
    allocated = []
    original = DatasetWriter._allocate
    monkeypatch.setattr(
        DatasetWriter,
        "_allocate",
        lambda self, *a, **k: allocated.append(a) or original(self, *a, **k),
    )
    _written(tmp_path, "w", da)
    assert not allocated


def test_three_byte_bands_with_a_blocksize_write_without_a_warning(tmp_path):
    # GDAL's PHOTOMETRIC=RGB default for three Byte bands is a GeoTIFF option that no Zarr write
    # is given, and BLOCKSIZE is a Zarr option: warnings as errors fail neither write.
    da = _array(3, 70, 90, dtype="uint8")
    with warnings.catch_warnings():
        warnings.simplefilter("error")
        whole = _written(tmp_path, "whole", da, blocksize="1,32,32")
        blocks = _written(tmp_path, "blocks", da.chunk({"y": 32, "x": 32}), blocksize="1,32,32")
    assert _tree(blocks) == _tree(whole)


def test_overviews_asked_of_a_block_written_store_are_refused(tmp_path):
    path = str(tmp_path / "ovr.zarr")
    profile = {
        "driver": "Zarr",
        "width": 64,
        "height": 64,
        "count": 1,
        "dtype": "uint8",
        "transform": terrio.rio.Affine(1.0, 0.0, 0.0, 0.0, -1.0, 64.0),
    }
    rds = terrio.rio.open(path, "w", _zarr_blocks=True, **profile)
    rds.build_overviews([2])
    with pytest.raises(RasterioIOError, match="overviews are not written block by block"):
        rds.close()


def test_a_delayed_write_of_a_flipped_array_run_again_gives_the_same_store(tmp_path):
    import shutil

    da = _array(None, 100, 100, flip_y=True, flip_x=True)
    os.mkdir(tmp_path / "later")
    path = str(tmp_path / "later" / "out.zarr")
    delayed = da.chunk({"y": 50, "x": 50}).terrio.to_raster(path, compute=False)
    delayed.compute()
    shutil.rmtree(path)
    # As after a failed computation, which removes the store: the retry flips the grid again.
    delayed.compute()
    assert _tree(path) == _tree(_written(tmp_path, "whole", da))


def test_a_colormap_on_a_block_written_store_is_refused(tmp_path):
    profile = {
        "driver": "Zarr",
        "width": 64,
        "height": 64,
        "count": 1,
        "dtype": "uint8",
        "transform": terrio.rio.Affine(1.0, 0.0, 0.0, 0.0, -1.0, 64.0),
    }
    rds = terrio.rio.open(str(tmp_path / "cmap.zarr"), "w", _zarr_blocks=True, **profile)
    rds.write_colormap(1, {0: (0, 0, 0, 255), 1: (255, 0, 0, 255)})
    with pytest.raises(RasterioIOError, match="colormap or mask"):
        rds._start_zarr_blocks()
    with pytest.raises(RasterioIOError, match="colormap or mask"):
        rds.close()


@contextlib.contextmanager
def _bucket():
    """An S3 endpoint used through `Env`: its objects by path, the paths put, and those refused."""
    objects, puts, refused = {}, [], set()

    class Handler(http.server.BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, *args):
            pass

        def reply(self, status, body=b""):
            self.send_response(status)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            if self.command != "HEAD":
                self.wfile.write(body)

        def do_PUT(self):
            body = self.rfile.read(int(self.headers.get("Content-Length", "0")))
            signed = "Credential=key/" in self.headers.get("Authorization", "")
            if not signed or self.path in refused:
                return self.reply(403)
            puts.append(self.path)
            objects[self.path] = body
            self.reply(200)

        def do_GET(self):
            if "list-type=2" in self.path:
                key = next((f"<Contents><Key>{k[8:]}</Key></Contents>" for k in objects), "")
                page = f"<ListBucketResult><IsTruncated>false</IsTruncated>{key}</ListBucketResult>"
                return self.reply(200, page.encode())
            if self.path not in objects:
                return self.reply(404)
            self.reply(200, objects[self.path])

        do_HEAD = do_GET

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    try:
        with terrio.rio.Env(
            AWS_S3_ENDPOINT=f"127.0.0.1:{server.server_port}",
            AWS_HTTPS="NO",
            AWS_VIRTUAL_HOSTING="FALSE",
            AWS_ACCESS_KEY_ID="key",
            AWS_SECRET_ACCESS_KEY="secret",
            AWS_REGION="us-east-1",
        ):
            yield objects, puts, refused
    finally:
        server.shutdown()
        server.server_close()


def test_a_dask_array_is_written_to_s3_and_not_updated_there(tmp_path):
    """Blocks written from dask's threads reach the endpoint and credentials of the calling thread's
    `Env`; the store reads back, and opening it in `r+` uploads nothing beside it."""
    da = _array(3, 300, 200, dtype="uint16", nodata=0)
    with _bucket() as (objects, puts, _):
        da.chunk(y=100, x=70).terrio.to_raster("s3://bucket/out.zarr", compress="ZSTD")
        local = _written(tmp_path, "local", da, compress="ZSTD")
        assert {k[len("/bucket/out.zarr/") :]: v for k, v in objects.items()} == _tree(local)
        np.testing.assert_array_equal(terrio.open_raster("s3://bucket/out.zarr").read(), da)
        puts.clear()
        with pytest.raises(RasterioIOError, match="remote dataset is not updated"):
            with terrio.rio.open("s3://bucket/out.zarr", "r+") as dst:
                dst.write(dst.read(1), 1)
        assert not puts


@pytest.mark.parametrize("piece", [1, 5000, 10**9], ids=["a block", "a few blocks", "a strip"])
@pytest.mark.parametrize("source", ["memory", "file"])
@pytest.mark.parametrize(
    "bands,flips,dtype,nodata,options",
    [
        (None, (False, False), "float32", None, {"blocksize": "32,32"}),
        (3, (True, True), "uint16", 0, {"blocksize": "1,64,32", "compress": "zstd"}),
        (3, (False, False), "int16", -1, {"blocksize": "2,32,64"}),
        (
            None,
            (True, False),
            "uint16",
            None,
            {"blocksize": "16,16", "shard_size": "32,48", "format": "ZARR_V3"},
        ),
        (1, (False, False), "float32", -1.0, {"blocksize": "32,32", "overview_levels": "2"}),
    ],
)
def test_the_pieces_sent_to_s3_give_the_store_of_the_whole_array(
    tmp_path, monkeypatch, bands, flips, dtype, nodata, options, source, piece
):
    da = _array(bands, 150, 130, dtype=dtype, flip_y=flips[0], flip_x=flips[1], nodata=nodata)
    if source == "file":
        da.terrio.to_raster(str(tmp_path / "source.tif"))
        da = txr.open_rasterio(str(tmp_path / "source.tif"))
    whole = _written(tmp_path, "whole", da, **options)
    monkeypatch.setattr(_writer, "_STRIP_BYTES", 40_000)
    monkeypatch.setattr(_writer, "_PIECE_BYTES", piece)
    with _bucket() as (objects, puts, _):
        # GDAL's name of the same place.
        da.terrio.to_raster("/vsis3/bucket/out.zarr", **options)
        assert {k[len("/bucket/out.zarr/") :]: v for k, v in objects.items()} == _tree(whole)
        assert len(puts) == len(set(puts)), "each object once"


def test_a_piece_is_of_whole_blocks_and_no_larger_than_it_must():
    for block, shape, size in [
        ((1, 512, 512), (16384, 16384), 2),
        ((1, 1024, 1024), (16384, 16384), 4),
        ((1, 512, 512), (200, 1024, 1024), 4),
        ((4, 256, 256), (4, 5000, 700), 1),
    ]:
        rows, columns = _writer._piece_shape(block, shape, np.prod(shape[:-2]) * shape[-1] * size)
        assert rows % block[1] == 0 and columns % block[2] == 0
        piece = rows * columns * np.prod(shape[:-2]) * size
        assert piece <= max(_writer._PIECE_BYTES, block[1] * block[2] * np.prod(shape[:-2]) * size)


@pytest.mark.parametrize("shape", [(2048, 512), (2048, 8192), (40, 512, 64), (40, 512, 128)])
def test_a_strip_is_freed_before_the_next_one_is_read(monkeypatch, shape):
    class Store:
        block_shape = (1, 64, 64)
        samples = 0

        def write_block(self, block, *_):
            time.sleep(0.005)
            with lock:
                self.samples += block.size

    class Strip(np.ndarray):
        """An array that can be referenced weakly."""

    def read(window):
        assert not any(strip() is not None for strip in strips), "an earlier strip is held"
        strip = np.ones((*shape[:-2], window.height, window.width), "uint8").view(Strip)
        strips.append(weakref.ref(strip))
        return strip

    lock, strips, store = threading.Lock(), [], Store()
    row_bytes = int(np.prod(shape[:-2])) * shape[-1]
    monkeypatch.setattr(_writer, "_STRIP_BYTES", 128 * row_bytes)
    monkeypatch.setattr(_writer, "_PIECE_BYTES", 8 * 64 * 64)
    _writer._store_strips(store, shape, row_bytes, read, True)
    assert len(strips) > 1 and store.samples == np.prod(shape)


def test_a_piece_that_is_refused_fails_the_write_without_a_store(monkeypatch):
    monkeypatch.setattr(_writer, "_PIECE_BYTES", 1)
    with _bucket() as (objects, _, refused):
        refused.add("/bucket/out.zarr/out/c/1/1")
        with pytest.raises(terrio.TerrioError, match="403"):
            _array(None, 150, 130).terrio.to_raster(
                "s3://bucket/out.zarr", blocksize="32,32", format="ZARR_V3"
            )
        assert objects and "/bucket/out.zarr/zarr.json" not in objects
