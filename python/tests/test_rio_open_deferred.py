"""A TIFF's layout, colors and metadata are worked out at their first use, not to read pixels."""

import os
import signal
from concurrent.futures import ThreadPoolExecutor

import numpy as np
import pytest

from terrio import rio
from terrio.rio import _tiff
from terrio.rio import io as rio_io


@pytest.fixture
def tagged(tmp_path):
    """The path of a tiled GeoTIFF with dataset and band metadata."""
    path = tmp_path / "tagged.tif"
    profile = dict(driver="GTiff", width=64, height=48, count=2, dtype="uint16", nodata=7)
    with rio.open(
        path, "w", tiled=True, blockxsize=16, blockysize=16, compress="zstd", **profile
    ) as dst:
        dst.write(np.arange(2 * 48 * 64, dtype="uint16").reshape(2, 48, 64))
        dst.update_tags(SOURCE="a & b")
        dst.set_band_description(2, "second")
        dst.scales = (0.5, 2.0)
    return path


def _described(ds):
    return ds.tags(), ds.descriptions, ds.scales, ds.block_shapes, ds.compression, ds.colorinterp


def test_a_read_leaves_the_metadata_to_its_first_use(tagged, monkeypatch):
    calls = []
    describe = _tiff._describe

    def counted(*args, **kwargs):
        calls.append(1)
        describe(*args, **kwargs)

    monkeypatch.setattr(_tiff, "_describe", counted)
    with rio.open(tagged) as ds:
        assert ds.nodata == 7
        assert ds.read(1)[0, 5] == 5
        assert ds.read(1, out_shape=(24, 32)).shape == (24, 32)
        assert calls == []
        assert ds.tags()["SOURCE"] == "a & b"
        assert ds.descriptions == (None, "second")
        assert ds.scales == (0.5, 2.0)
        assert ds.block_shapes == [(16, 16)] * 2
        assert calls == [1]


def test_the_metadata_is_the_files_as_it_was_opened(tagged):
    with rio.open(tagged) as ds:
        expected = _described(ds)
    ds = rio.open(tagged)
    # Neither the file nor the dataset has to be there still.
    ds.read(1)
    ds.close()
    tagged.unlink()
    assert ds.block_shapes == expected[3]
    assert ds.descriptions == expected[1]


def test_threads_that_ask_first_together_get_all_of_it(tagged):
    with rio.open(tagged) as ds:
        expected = _described(ds)
    for _ in range(20):
        with rio.open(tagged) as ds, ThreadPoolExecutor(4) as pool:
            for got in pool.map(lambda _, ds=ds: _described(ds), range(4)):
                assert got == expected


@pytest.mark.skipif(not hasattr(os, "fork"), reason="needs fork")
@pytest.mark.filterwarnings("ignore:.*fork:DeprecationWarning")
def test_a_process_forked_while_a_thread_describes_a_file_describes_its_own(tagged):
    with rio.open(tagged) as ds, rio_io._DESCRIBING:
        child = os.fork()
        if child == 0:
            status = 1
            try:
                signal.alarm(20)
                status = 0 if ds.tags()["SOURCE"] == "a & b" else 2
            finally:
                os._exit(status)
    assert os.waitpid(child, 0)[1] == 0


def test_the_gdal_release_reproduced_is_the_one_at_opening(tagged):
    for release, checked in (("3.12", False), ("3.13", True)):
        with rio.Env(TERRIO_GDAL_COMPAT=release):
            ds = rio.open(tagged)
        other = "3.13" if release == "3.12" else "3.12"
        with ds, rio.Env(TERRIO_GDAL_COMPAT=other):
            assert (ds.structure.layout_path is not None) == checked


def test_a_sidecars_metadata_is_over_the_files(tagged):
    sidecar = tagged.with_name(tagged.name + ".aux.xml")
    sidecar.write_text(
        '<PAMDataset><PAMRasterBand band="1"><Description>aux</Description>'
        "<NoDataValue>9</NoDataValue></PAMRasterBand></PAMDataset>"
    )
    with rio.open(tagged) as ds:
        assert ds.nodata == 9
        assert ds.descriptions == ("aux", "second")


def test_the_dataset_items_that_name_a_band_are_that_bands(tagged):
    with rio.open(tagged, "r+") as ds:
        ds.update_tags(**{"BAND_1#x": "y", "TERRIO#BAND_1_DESCRIPTION": "first"})
    with rio.open(tagged) as ds:
        assert ds.tags(1) == {"x": "y"}
        assert ds.descriptions == ("first", "second")


def test_a_file_opened_to_update_keeps_its_metadata(tagged):
    with rio.open(tagged, "r+") as ds:
        ds.update_tags(MORE="1")
    with rio.open(tagged) as ds:
        assert ds.tags()["SOURCE"] == "a & b"
        assert ds.tags()["MORE"] == "1"
        assert ds.scales == (0.5, 2.0)
