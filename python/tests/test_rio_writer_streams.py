"""A GeoTIFF writer larger than `TERRIO_RIO_IN_MEMORY_LIMIT` writes its rows as they are completed.

Its file is the one the pixels held until the end give: the same writes to a dataset opened in
`w+`, which holds them, are the reference, whatever the order of the windows and whatever is set
after them.
"""

import itertools
import os
import random
import subprocess
import sys
import textwrap
import threading
from concurrent.futures import ThreadPoolExecutor

import numpy as np
import pytest

import terrio.rio as rio
from terrio.errors import ResourceLimitError
from terrio.rio import io as rio_io
from terrio.rio.enums import ColorInterp, Resampling
from terrio.rio.errors import RasterioIOError
from terrio.rio.transform import from_origin
from terrio.rio.windows import Window

WIDTH, HEIGHT = 150, 400
TILES = dict(tiled=True, blockxsize=64, blockysize=32)


@pytest.fixture
def routes(monkeypatch):
    """What the writers did: `sent` for rows sent, `stopped` for a return to the temporary file."""
    calls = []

    def spy(name, method):
        original = getattr(rio_io.DatasetWriter, method)

        def called(self, *args):
            calls.append(name)
            return original(self, *args)

        monkeypatch.setattr(rio_io.DatasetWriter, method, called)

    spy("sent", "_send_rows")
    spy("stopped", "_stop_stream")
    return calls


def grid(size, step):
    """Windows of `size` pixels every `step`, row after row, cut at the raster's sides."""
    return [
        Window(x, y, min(size, WIDTH - x), min(size, HEIGHT - y))
        for y, x in itertools.product(range(0, HEIGHT, step), range(0, WIDTH, step))
    ]


ALL = Window(0, 0, WIDTH, HEIGHT)
BLOCKS = grid(32, 32)
# Windows whose rows are all sent as they are completed.
IN_ORDER = {
    "blocks": BLOCKS,
    "block-bands": BLOCKS,
    "unaligned": grid(45, 45),
    "overlapping": grid(48, 24),
    "rows": [Window(0, y, WIDTH, min(37, HEIGHT - y)) for y in range(0, HEIGHT, 37)],
    "at-once": [ALL],
    "missing-at-the-end": BLOCKS[: len(BLOCKS) // 2],
}
# Windows for which the writer goes back to its temporary file.
NOT_IN_ORDER = {
    "bands-at-once": [ALL],
    "back-to-the-top": [*BLOCKS, Window(5, 3, 60, 70)],
    "holes": [w for i, w in enumerate(BLOCKS) if i % 7 != 3],
    "shuffled": random.Random(3).sample(BLOCKS, len(BLOCKS)),
}


def write(path, mode, profile, order, after):
    """Writes a raster in windows of new values, then sets what `after` names."""
    rng = np.random.default_rng(5)
    count, dtype = profile["count"], profile["dtype"]
    with rio.open(path, mode, driver="GTiff", width=WIDTH, height=HEIGHT, **profile) as dst:
        for w in (IN_ORDER | NOT_IN_ORDER)[order]:
            data = rng.integers(0, 200, (count, w.height, w.width)).astype(dtype)
            if "bands" in order:
                for b in range(count):
                    dst.write(data[b], b + 1, window=w)
            else:
                dst.write(data, window=w)
            data[...] = 0  # the caller's array is free again
            if after == "mask-by-window":
                dst.write_mask(np.arange(w.width) % 5 > 0, window=w)
        if after == "metadata":
            dst.crs = "EPSG:32631"
            dst.transform = from_origin(300000, 5000000, 10, 10)
            dst.nodata = 3
            dst.update_tags(model="a" * 3000)
            dst.update_tags(ns="run", id="7")
            dst.set_band_description(1, "class")
            dst.scales = [0.5] * count
            dst.colorinterp = [ColorInterp.undefined] * count
        if after == "colormap":
            dst.write_colormap(1, {1: (255, 0, 0, 255), 2: (0, 255, 0, 255)})
        if "mask-at-the-end" in after:
            mask = np.full((HEIGHT, WIDTH), 255, "uint8")
            mask[20:100, 30:90] = 0
            dst.write_mask(mask)
        if "overviews" in after:
            dst.build_overviews([2, 4], Resampling.average)


def contents(path):
    """What a file holds: pixels, masks, overviews, layout and metadata."""
    out = {}
    with rio.open(path) as src:
        levels = [None, *range(len(src.overviews(1)))]
    for level in levels:
        with rio.open(path, **({} if level is None else {"overview_level": level})) as src:
            out[level] = [src.read().tobytes(), src.dataset_mask().tobytes(), src.mask_flag_enums]
            out[level] += [repr(src.profile), src.descriptions, src.scales, src.colorinterp]
            out[level] += [src.tags(), src.tags(ns="run"), src.tags(ns="IMAGE_STRUCTURE")]
            out[level] += [src.colormap(1) if ColorInterp.palette in src.colorinterp else None]
    return out


def check(tmp_path, monkeypatch, profile, order, after=""):
    """`w`, whose rows are sent, and `w+`, whose pixels are held, make the same file."""
    size = WIDTH * HEIGHT * profile["count"] * np.dtype(profile["dtype"]).itemsize
    monkeypatch.setenv("TERRIO_RIO_IN_MEMORY_LIMIT", str(size * 9 // 10))
    held, sent = tmp_path / "held.tif", tmp_path / "sent.tif"
    write(held, "w+", profile, order, after)
    write(sent, "w", profile, order, after)
    assert contents(sent) == contents(held)
    if "mask" not in after or "overviews" in after:
        # The blocks of a mask, known at the end only, follow those of the image.
        assert sent.read_bytes() == held.read_bytes()
    assert sorted(p.name for p in tmp_path.iterdir()) == ["held.tif", "sent.tif"]


@pytest.mark.parametrize("order", [*IN_ORDER, *NOT_IN_ORDER])
@pytest.mark.parametrize(
    "layout",
    [TILES, {**TILES, "interleave": "band"}, {}, {"blockysize": 7}],
    ids=["tiles", "planar-tiles", "strips", "thin-strips"],
)
@pytest.mark.parametrize(
    "count,dtype,nodata", [(1, "uint8", None), (3, "uint8", 9), (2, "float32", -1.5)]
)
def test_rows_sent_as_they_are_completed_make_the_same_file(
    tmp_path, monkeypatch, routes, count, dtype, nodata, layout, order
):
    profile = dict(count=count, dtype=dtype, nodata=nodata, compress="deflate", **layout)
    check(tmp_path, monkeypatch, profile, order)
    if order in IN_ORDER:
        assert set(routes) == {"sent"}
    elif count > 1 or order != "bands-at-once":
        assert "stopped" in routes


@pytest.mark.parametrize("bits", [8, 16, 32, 64])
@pytest.mark.parametrize("kind", ["int", "uint", "float"])
def test_every_real_data_type_is_sent(tmp_path, monkeypatch, routes, kind, bits):
    if kind == "float" and bits < 32:
        pytest.skip("not a data type of GeoTIFFs written")
    profile = dict(count=2, dtype=f"{kind}{bits}", compress="zstd", **TILES)
    check(tmp_path, monkeypatch, profile, "blocks")
    assert set(routes) == {"sent"}


@pytest.mark.parametrize(
    "after",
    ["metadata", "mask-at-the-end", "mask-by-window", "overviews", "mask-at-the-end, overviews"],
)
@pytest.mark.parametrize("order", ["blocks", "at-once", "missing-at-the-end", "back-to-the-top"])
@pytest.mark.parametrize(
    "profile",
    [
        dict(count=3, dtype="uint8", compress="zstd", **TILES),
        dict(count=2, dtype="float32", compress="lzw", predictor=3, interleave="band", **TILES),
        dict(count=2, dtype="uint16", compress="deflate", predictor=2, zlevel=9, nodata=0),
        dict(count=4, dtype="uint8", **TILES),
        dict(count=2, dtype="uint8", alpha="yes", compress="packbits"),
        dict(count=2, dtype="int16", compress="deflate", nodata=-99, **TILES),
    ],
    ids=["zstd", "planar-lzw", "strips", "uncompressed", "alpha", "nodata"],
)
def test_what_is_set_after_the_pixels_is_in_the_file(
    tmp_path, monkeypatch, routes, profile, order, after
):
    check(tmp_path, monkeypatch, profile, order, after)
    assert "sent" in routes


@pytest.mark.parametrize("compress", ["deflate", "zstd", "none"])
@pytest.mark.parametrize(
    "option", [{"max_z_error": 2}, {"quality": 50}, {"webp_level": 40}, {"zlevel": 9}], ids=str
)
def test_an_option_of_another_compression_is_taken(tmp_path, monkeypatch, routes, compress, option):
    """As in a profile copied from a file of another compression."""
    profile = dict(count=1, dtype="uint8", compress=compress, **option, **TILES)
    check(tmp_path, monkeypatch, profile, "blocks", "metadata")
    assert set(routes) == {"sent"}


@pytest.mark.parametrize("after", ["", "overviews"])
@pytest.mark.parametrize(
    "options",
    [
        dict(compress="jpeg", quality=50),
        dict(compress="webp"),
        dict(compress="lerc", max_z_error=2),
    ],
    ids=["jpeg", "webp", "lerc"],
)
def test_lossy_compressions_hold_the_pixels(tmp_path, monkeypatch, routes, options, after):
    profile = dict(count=3, dtype="uint8", interleave="pixel", **options, **TILES)
    check(tmp_path, monkeypatch, profile, "blocks", after)
    assert routes == []


def test_a_color_table_set_after_the_pixels_is_in_the_file(tmp_path, monkeypatch, routes):
    profile = dict(count=1, dtype="uint8", compress="deflate", **TILES)
    check(tmp_path, monkeypatch, profile, "blocks", "colormap")
    assert set(routes) == {"sent"}


@pytest.fixture
def profile(monkeypatch):
    """A raster above the limit, a few rows of blocks of which can be held."""
    monkeypatch.setenv("TERRIO_RIO_IN_MEMORY_LIMIT", str(WIDTH * HEIGHT * 9 // 10))
    return dict(
        driver="GTiff", width=WIDTH, height=HEIGHT, count=1, dtype="uint8", compress="lzw", **TILES
    )


def test_threads_can_write_windows_at_the_same_time(tmp_path, profile, routes):
    expected = np.random.default_rng(1).integers(0, 255, (HEIGHT, WIDTH), "uint8")
    with rio.open(tmp_path / "out.tif", "w", **profile) as dst, ThreadPoolExecutor(8) as pool:
        list(pool.map(lambda w: dst.write(expected[w.toslices()], 1, window=w), BLOCKS))
    with rio.open(tmp_path / "out.tif") as src:
        np.testing.assert_array_equal(src.read(1), expected)


def test_a_file_being_replaced_is_there_until_the_new_one_is_complete(tmp_path, profile, routes):
    path = tmp_path / "out.tif"
    path.write_bytes(b"the old file")
    with rio.open(path, "w", **profile) as dst:
        for w in BLOCKS:
            dst.write(np.ones((1, w.height, w.width), "uint8"), window=w)
        assert "sent" in routes
        assert path.read_bytes() == b"the old file"
    with rio.open(path) as src:
        assert src.read().all()
    assert [p.name for p in tmp_path.iterdir()] == ["out.tif"]


@pytest.mark.parametrize(
    "error,raised",
    [
        (OSError("No space left"), RasterioIOError("No space left")),
        (KeyboardInterrupt("stop"), KeyboardInterrupt("stop")),
        (ResourceLimitError("limit"), ResourceLimitError("limit")),
    ],
    ids=["disk-full", "interrupted", "resource-limit"],
)
def test_a_write_that_fails_leaves_the_old_file_alone(tmp_path, profile, routes, error, raised):
    path = tmp_path / "out.tif"
    path.write_bytes(b"the old file")

    class Full:
        """A writer whose next rows fail, and no others: closing it would succeed."""

        def __init__(self, writer):
            self.writer = writer

        def write(self, rows, mask=None):
            if self.writer is not None:
                self.writer._discard()
                self.writer = None
                raise error
            os.close(os.open(dst._row_path, os.O_CREAT | os.O_WRONLY))

        def __getattr__(self, name):
            return lambda *args, **kwargs: None

    with pytest.raises(type(raised), match=str(raised)):  # noqa: SIM117
        with rio.open(path, "w", **profile) as dst:
            for i, w in enumerate(BLOCKS):
                if dst._row_writer is not None and i == len(BLOCKS) // 2:
                    dst._row_writer = Full(dst._row_writer)
                dst.write(np.ones((1, w.height, w.width), "uint8"), window=w)
    assert path.read_bytes() == b"the old file"
    assert [p.name for p in tmp_path.iterdir()] == ["out.tif"]


def test_a_writer_never_closed_leaves_no_file(tmp_path):
    script = textwrap.dedent(
        """
        import os, sys
        import numpy as np
        import terrio.rio as rio
        dst = rio.open(sys.argv[1], "w", driver="GTiff", width=4096, height=16384, count=1,
                       dtype="uint8", tiled=True, compress="lzw")
        dst.write(np.ones((1, 16384, 4096), "uint8"))
        print(len(os.listdir(os.path.dirname(sys.argv[1]))))
        """
    )
    env = {**os.environ, "TERRIO_RIO_IN_MEMORY_LIMIT": "60000000"}
    out = tmp_path / "out.tif"
    run = subprocess.run(
        [sys.executable, "-c", script, str(out)], capture_output=True, text=True, env=env
    )
    # The file being written, and on Windows also the spill file: `tempfile.TemporaryFile` keeps
    # a named file there, which is deleted when the process exits, while POSIX unlinks it at once.
    assert run.stdout.split() == ["2" if os.name == "nt" else "1"], run.stderr
    assert list(tmp_path.iterdir()) == []


def test_the_rows_held_stay_within_the_limit(tmp_path, monkeypatch, profile, routes):
    """Windows that leave rows incomplete one after the other: as many as fit are held."""
    held = []
    new = rio_io._RowStream._new

    def spy(self, rows):
        held.append((len(self.slabs) + 1) * WIDTH * self.rows * 2)
        return new(self, rows)

    monkeypatch.setattr(rio_io._RowStream, "_new", spy)
    with rio.open(tmp_path / "out.tif", "w", **profile) as dst:
        for y in range(0, HEIGHT, 32):
            h = min(32, HEIGHT - y)
            dst.write(np.ones((1, h, 64), "uint8"), window=Window(0, y, 64, h))
    assert routes == ["stopped"]
    assert 1 < len(held) and max(held) <= WIDTH * HEIGHT * 9 // 10
    with rio.open(tmp_path / "out.tif") as src:
        data = src.read(1)
    assert data[:, :64].all() and not data[:, 64:].any()


def test_a_window_written_while_the_stream_stops_is_kept(tmp_path, monkeypatch, profile, routes):
    """A thread goes back to rows sent; another writes to rows held while they are copied."""
    original, threads = rio_io._Spill.store, []

    def store(self, *args):
        if not threads:
            threads.append(threading.Thread(target=dst.write, args=(rest,), kwargs={"window": w}))
            threads[0].start()
            # It waits for the rows to be copied; without a wait it would be done here.
            threads[0].join(0.5)
        return original(self, *args)

    w = Window(70, 100, 80, 10)
    rest = np.full((1, 10, 80), 7, "uint8")
    with rio.open(tmp_path / "out.tif", "w", **profile) as dst:
        dst.write(np.ones((1, 100, WIDTH), "uint8"), window=Window(0, 0, WIDTH, 100))
        dst.write(np.ones((1, 10, 70), "uint8"), window=Window(0, 100, 70, 10))
        monkeypatch.setattr(rio_io._Spill, "store", store)
        dst.write(np.full((1, 1, 1), 5, "uint8"), window=Window(0, 0, 1, 1))
        threads[0].join()
    assert routes[-1] == "stopped" and "sent" in routes
    with rio.open(tmp_path / "out.tif") as src:
        data = src.read(1)
    assert data[0, 0] == 5 and (data[100:110, 70:] == 7).all() and (data[100:110, :70] == 1).all()


@pytest.mark.skipif(not hasattr(os, "fork"), reason="needs fork")
def test_a_fork_that_exits_leaves_the_file_of_its_parent(tmp_path):
    """A worker process started while the dataset is written, whose exit runs the finalizers."""
    script = textwrap.dedent(
        """
        import os, sys, weakref
        import numpy as np
        import terrio.rio as rio
        from terrio.rio.windows import Window
        out = sys.argv[1]
        with rio.open(out, "w", driver="GTiff", width=1024, height=1024, count=1, dtype="uint8",
                      tiled=True, blockxsize=128, blockysize=128, compress="lzw") as dst:
            dst.write(np.ones((1, 512, 1024), "uint8"), window=Window(0, 0, 1024, 512))
            assert len(os.listdir(os.path.dirname(out))) == 1
            child = os.fork()
            if not child:
                weakref.finalize._exitfunc()
                os._exit(0)
            os.waitpid(child, 0)
            dst.write(np.ones((1, 512, 1024), "uint8"), window=Window(0, 512, 1024, 512))
        with rio.open(out) as src:
            print(src.read().sum())
        """
    )
    env = {**os.environ, "TERRIO_RIO_IN_MEMORY_LIMIT": "1000000"}
    out = tmp_path / "out.tif"
    run = subprocess.run(
        [sys.executable, "-W", "ignore", "-c", script, str(out)],
        capture_output=True,
        text=True,
        env=env,
    )
    assert run.stdout.split() == [str(1 << 20)], run.stderr
    assert list(tmp_path.iterdir()) == [out]


def test_going_back_to_rows_sent_reads_them_a_slab_at_a_time(tmp_path, monkeypatch, profile):
    reads = []
    original = rio_io._Spill.store

    def store(self, bands, y, x, h, w, values):
        reads.append(h)
        return original(self, bands, y, x, h, w, values)

    def whole(path):
        raise AssertionError(f"{path} is read whole")

    monkeypatch.setattr(rio_io._terrio, "open", whole)
    with rio.open(tmp_path / "out.tif", "w", **profile) as dst:
        dst.write(np.ones((1, HEIGHT, WIDTH), "uint8"))
        monkeypatch.setattr(rio_io._Spill, "store", store)
        dst.write(np.full((1, 1, 1), 5, "uint8"), window=Window(0, 0, 1, 1))
        sent = reads[:-1]
    assert len(sent) > 1 and sum(sent) == HEIGHT
    monkeypatch.undo()
    with rio.open(tmp_path / "out.tif") as src:
        data = src.read(1)
    assert data[0, 0] == 5 and data.sum() == HEIGHT * WIDTH + 4


@pytest.mark.parametrize("bigtiff", [None, "IF_NEEDED", "if_needed", "IF_SAFER", "YES", "NO"])
@pytest.mark.parametrize(
    "size", [(60000, 60000, 256, 256), (32769, 64000, 32768, 16)], ids=["pixels", "whole-tiles"]
)
def test_an_uncompressed_file_near_4_gib_waits_for_its_mask(tmp_path, bigtiff, size):
    """Whether it is a BigTIFF is known at the end, unless the option says."""
    options = {} if bigtiff is None else {"BIGTIFF": bigtiff}
    size = dict(
        zip(("width", "height", "blockxsize", "blockysize"), size, strict=True),
        count=1,
        dtype="uint8",
    )
    dst = rio.open(tmp_path / "out.tif", "w", driver="GTiff", tiled=True, **size, **options)
    waits = (bigtiff or "IF_NEEDED").upper() == "IF_NEEDED"
    assert (dst._stream is None) == waits
    dst._dirty = False
    dst.close()


@pytest.mark.parametrize("order", ["shuffled", "columns"])
def test_windows_not_in_order_are_not_held_for_long(tmp_path, monkeypatch, routes, order):
    """Within the limit, but far from the first rows that are not complete."""
    width, height, step = 256, 8192, 64
    monkeypatch.setenv("TERRIO_RIO_IN_MEMORY_LIMIT", str(width * height - 1))
    most = []
    new = rio_io._RowStream._new

    def spy(self, rows):
        most.append((len(self.slabs) + 1) * self.rows)
        return new(self, rows)

    monkeypatch.setattr(rio_io, "_SLAB_BYTES", 1)
    monkeypatch.setattr(rio_io._RowStream, "_new", spy)
    windows = [
        Window(x, y, step, step) for x in range(0, width, step) for y in range(0, height, step)
    ]
    if order == "shuffled":
        random.Random(1).shuffle(windows)
    profile = dict(driver="GTiff", width=width, height=height, count=1, dtype="uint8", tiled=True)
    with rio.open(tmp_path / "out.tif", "w", blockxsize=step, blockysize=step, **profile) as dst:
        for w in windows:
            dst.write(np.ones((1, step, step), "uint8"), window=w)
    assert routes == ["stopped"]
    assert max(most, default=0) <= 6 * step
    with rio.open(tmp_path / "out.tif") as src:
        assert src.read().all()
