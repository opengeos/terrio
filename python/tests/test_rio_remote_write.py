"""GeoTIFFs and COGs written to an object store by terrio.rio and xarray."""

import itertools

import numpy as np
import pytest
from test_xarray_zarr_blocks import _bucket

import terrio.rio
import terrio.rio.shutil
import terrio.xarray
from terrio.rio.errors import RasterioIOError
from terrio.rio.transform import from_origin

URL = "s3://bucket/dir/out.tif"
KEY = "/bucket/dir/out.tif"


def _source(path, bands=1):
    """A 700 by 600 GeoTIFF."""
    values = np.arange(bands * 600 * 700, dtype="uint32").reshape(bands, 600, 700) % 1000
    profile = {"driver": "GTiff", "width": 700, "height": 600, "count": bands, "dtype": "uint16"}
    place = {"crs": "EPSG:32631", "transform": from_origin(500000, 4600000, 10, 10), "nodata": 0}
    with terrio.rio.open(path, "w", **profile, **place) as dst:
        dst.write(values.astype("uint16"))
    return str(path)


def _create(source, dst, mask, **options):
    with terrio.rio.open(source) as src:
        profile, values = {**src.profile, **options}, src.read()
    with terrio.rio.open(dst, "w", **profile) as out:
        out.write(values)
        if mask:
            out.write_mask(np.tile([True, False], (600, 350)))


def _copy(source, dst, mask, **options):
    terrio.rio.shutil.copy(source, dst, **options)


def _xarray(source, dst, mask, **options):
    terrio.xarray.open_rasterio(source).terrio.to_raster(dst, **options)


def _dask(source, dst, mask, **options):
    pytest.importorskip("dask")
    terrio.xarray.open_rasterio(source, chunks=256).terrio.to_raster(dst, **options)


@pytest.mark.parametrize("held", [True, False], ids=["held", "larger than memory limit"])
@pytest.mark.parametrize("write", [_create, _copy, _xarray, _dask])
def test_an_object_holds_the_bytes_of_the_local_file(tmp_path, monkeypatch, write, held):
    if not held:
        monkeypatch.setenv("TERRIO_RIO_IN_MEMORY_LIMIT", "1000")
    spool = tmp_path / "spool"
    spool.mkdir()
    monkeypatch.setenv("TERRIO_TMPDIR", str(spool))
    masks = [False, True] if write is _create else [False]
    for driver, compress, bands, mask in itertools.product(
        ["GTiff", "COG"], ["deflate", "lerc"], [1, 3], masks
    ):
        source = _source(tmp_path / "in.tif", bands)
        local = tmp_path / "out.tif"
        local.unlink(missing_ok=True)
        write(source, str(local), mask, driver=driver, compress=compress)
        with _bucket() as (objects, puts, _):
            write(source, URL, mask, driver=driver, compress=compress)
            assert puts == [KEY], (driver, compress, bands, mask)
            assert objects[KEY] == local.read_bytes(), (driver, compress, bands, mask)
        assert not list(spool.iterdir())


@pytest.mark.parametrize("held", [True, False])
@pytest.mark.parametrize("driver", ["GTiff", "COG"])
def test_a_failed_write_keeps_the_object(tmp_path, monkeypatch, driver, held):
    if not held:
        monkeypatch.setenv("TERRIO_RIO_IN_MEMORY_LIMIT", "1000")
    source = _source(tmp_path / "in.tif")
    with _bucket() as (objects, puts, refused):
        objects[KEY] = b"old"
        refused.add(KEY)
        with pytest.raises(RasterioIOError, match="403"):
            _create(source, URL, False, driver=driver)
        refused.clear()
        # A mask asked beside the file would be a second object.
        monkeypatch.setenv("GDAL_TIFF_INTERNAL_MASK", "NO")
        with pytest.raises(RasterioIOError, match=r"\.msk"):
            _create(source, URL, True, driver=driver)
        assert objects == {KEY: b"old"}
        assert not puts


@pytest.mark.parametrize("write", [_create, _copy])
@pytest.mark.parametrize("name", ["GeoTiffWriter", "CogWriter"])
def test_an_interrupted_write_keeps_the_object(tmp_path, monkeypatch, name, write):
    """An interruption during the last rows, all written by then, sends and leaves nothing."""
    monkeypatch.setenv("TERRIO_RIO_IN_MEMORY_LIMIT", "1000")
    spool = tmp_path / "spool"
    spool.mkdir()
    monkeypatch.setenv("TERRIO_TMPDIR", str(spool))
    source = _source(tmp_path / "in.tif")
    writer = getattr(terrio._terrio, name)

    class Interrupted:
        def __init__(self, *args, **kwargs):
            self._writer = writer(*args, **kwargs)

        def __getattr__(self, attribute):
            return getattr(self._writer, attribute)

        def write(self, *args):
            self._writer.write(*args)
            if self._writer.rows_written == 600:
                raise KeyboardInterrupt

    monkeypatch.setattr(terrio._terrio, name, Interrupted)
    with _bucket() as (objects, puts, _):
        objects[KEY] = b"old"
        with pytest.raises(KeyboardInterrupt) as interruption:
            write(source, URL, False, driver="COG" if name == "CogWriter" else "GTiff")
        assert interruption.tb is not None  # It keeps the writer.
        assert not list(spool.iterdir())
        assert objects == {KEY: b"old"}
        assert not puts


def test_rows_are_written_to_an_object_once_complete():
    rows = np.ones((1, 20, 30), "uint8")
    args = (30, 40, 1, "uint8", (0, 1, 0, 0, 0, -1))
    with _bucket() as (objects, _, _):
        for writer in (terrio.GeoTiffWriter, terrio._terrio.CogWriter):
            objects.clear()
            w = writer(URL, *args)
            w.write(rows)
            with pytest.raises(terrio.InvalidArgumentError):
                w.close()
            assert not objects
            w = writer(URL, *args)
            w.write(rows)
            w.write(rows)
            w.close()
            assert list(objects) == [KEY]
            with pytest.raises(terrio.UnsupportedError, match="only local outputs"):
                writer("https://example.com/out.tif", *args)
