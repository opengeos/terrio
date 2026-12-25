"""`terrio.rio` datasets sent to other processes: a dataset is pickled as its path. rasterio's
cannot be pickled."""

import copy
import multiprocessing
import os
import pickle
import zipfile

import numpy as np
import pytest

import terrio.rio as rio
from terrio.rio.errors import RasterioIOError
from terrio.rio.io import DatasetReader, MemoryFile
from terrio.rio.transform import from_origin
from terrio.rio.vrt import WarpedVRT

DATA = np.arange(2 * 512 * 512, dtype=np.uint16).reshape(2, 512, 512)


@pytest.fixture
def path(tmp_path):
    path = tmp_path / "pickled é.tif"
    profile = {"driver": "GTiff", "width": 512, "height": 512, "count": 2, "dtype": "uint16"}
    grid = {"crs": "EPSG:32631", "transform": from_origin(4e5, 5e6, 10, 10), "nodata": 7}
    with rio.open(path, "w", tiled=True, **profile, **grid) as dst:
        dst.write(DATA)
    with rio.open(path, "r+") as dst:
        dst.build_overviews([2, 4])
    return path


def _window(dataset, column):
    return dataset.read(1, window=((0, 4), (column, column + 4)))


@pytest.mark.parametrize("protocol", range(pickle.HIGHEST_PROTOCOL + 1))
@pytest.mark.parametrize("options", [{}, {"driver": "GTiff"}, {"overview_level": 1}])
def test_a_dataset_is_opened_again(path, options, protocol):
    with rio.open(path, **options) as src:
        data = pickle.dumps(src, protocol)
        expected, profile, name = src.read(), src.profile, src.name
    assert len(data) < 1000  # The path, not the pixels.
    with pickle.loads(data) as again:
        assert (again.name, again.mode, again.closed) == (name, "r", False)
        assert again.profile == profile
        np.testing.assert_array_equal(again.read(), expected)


@pytest.mark.parametrize("copier", [copy.copy, copy.deepcopy])
def test_closing_a_copy_leaves_the_dataset_open(path, copier):
    with rio.open(path) as src:
        clone = copier(src)
        np.testing.assert_array_equal(clone.read(), DATA)
        clone.close()
        np.testing.assert_array_equal(src.read(), DATA)


@pytest.mark.parametrize("name", ["file://{0}/plain.tif", "zip://{0}/plain.zip!plain.tif"])
def test_the_path_can_have_a_scheme(tmp_path, path, name):
    path.rename(tmp_path / "plain.tif")
    with zipfile.ZipFile(tmp_path / "plain.zip", "w") as archive:
        archive.write(tmp_path / "plain.tif", "plain.tif")
    with rio.open(name.format(tmp_path)) as src, pickle.loads(pickle.dumps(src)) as again:
        # The absolute path is normalised: on Windows its separators are backslashes.
        scheme, _, rest = src.name.partition("://")
        assert again.name == scheme + "://" + rest.replace("/", os.sep)
        np.testing.assert_array_equal(again.read(), DATA)


@pytest.mark.parametrize("scheme", ["", "file://"])
def test_a_relative_path_is_that_of_the_directory_it_was_opened_from(
    path, monkeypatch, tmp_path, scheme
):
    path = path.rename(tmp_path / "plain.tif")
    monkeypatch.chdir(tmp_path)
    # A file of the same name in the directory of the worker is another file.
    (tmp_path / "other").mkdir()
    with rio.open(path) as whole, rio.open("other/plain.tif", "w", **whole.profile) as other:
        other.write(DATA + 1)
    with rio.open(scheme + path.name) as src:
        monkeypatch.chdir(tmp_path / "other")
        data = pickle.dumps(src)
        with pickle.loads(data) as again:
            assert again.name == scheme + os.path.join(tmp_path, path.name)
            np.testing.assert_array_equal(again.read(), DATA)
        if os.name != "nt":
            path.rename(tmp_path / "moved.tif")
            for moved in (data, pickle.dumps(src)):
                with pytest.raises(RasterioIOError):
                    pickle.loads(moved)
    if os.name == "nt":
        path.rename(tmp_path / "moved.tif")
        with pytest.raises(RasterioIOError):
            pickle.loads(data)


def test_a_relative_zip_archive_is_that_of_the_directory_it_was_opened_from(
    path, monkeypatch, tmp_path
):
    plain = path.rename(tmp_path / "plain.tif")
    with zipfile.ZipFile(tmp_path / "plain.zip", "w") as archive:
        archive.write(plain, "plain.tif")
    other = tmp_path / "other"
    other.mkdir()
    with rio.open(plain) as whole, rio.open(other / "plain.tif", "w", **whole.profile) as dst:
        dst.write(DATA + 1)
    with zipfile.ZipFile(other / "plain.zip", "w") as archive:
        archive.write(other / "plain.tif", "plain.tif")
    monkeypatch.chdir(tmp_path)
    with rio.open("zip://plain.zip!plain.tif") as src:
        monkeypatch.chdir(other)
        data = pickle.dumps(src)
        with pickle.loads(data) as again:
            assert again.name == f"zip://{os.path.join(tmp_path, 'plain.zip')}!plain.tif"
            np.testing.assert_array_equal(again.read(), DATA)
        if os.name != "nt":
            (tmp_path / "plain.zip").rename(tmp_path / "moved.zip")
            for moved in (data, pickle.dumps(src)):
                with pytest.raises(RasterioIOError):
                    pickle.loads(moved)
    if os.name == "nt":
        (tmp_path / "plain.zip").rename(tmp_path / "moved.zip")
        with pytest.raises(RasterioIOError):
            pickle.loads(data)


def test_only_what_opens_the_file_is_pickled(path):
    drivers = ["GTiff"]
    with DatasetReader(path, driver=drivers, unused=lambda: None) as src:
        drivers[0] = "PNG"
        with pickle.loads(pickle.dumps(src)) as again:
            np.testing.assert_array_equal(again.read(), DATA)


def test_worker_processes_read_a_dataset_opened_before(path):
    # `spawn` starts new interpreters, which get the dataset as a pickle.
    with rio.open(path) as src, multiprocessing.get_context("spawn").Pool(2) as pool:
        windows = pool.starmap(_window, [(src, column) for column in range(0, 512, 128)])
    for column, window in zip(range(0, 512, 128), windows, strict=True):
        np.testing.assert_array_equal(window, DATA[0, :4, column : column + 4])


def test_what_is_not_a_file_opened_for_reading_is_refused(path):
    with rio.open(path) as src:
        with WarpedVRT(src, crs="EPSG:4326") as vrt:
            with pytest.raises(TypeError, match="a WarpedVRT cannot be pickled"):
                pickle.dumps(vrt)
        with pytest.raises(TypeError, match="a WarpedVRT cannot be pickled"):
            pickle.dumps(vrt)
    with rio.open(path, "r+") as dst:
        with pytest.raises(TypeError, match="DatasetWriter cannot be"):
            pickle.dumps(dst)
    with pytest.raises(TypeError, match="DatasetWriter cannot be"):
        pickle.dumps(dst)
    with MemoryFile(path.read_bytes()) as memory:
        with memory.open() as src:
            with pytest.raises(TypeError, match="a dataset in memory cannot be pickled"):
                pickle.dumps(src)
        with pytest.raises(TypeError, match="a dataset in memory cannot be pickled"):
            pickle.dumps(src)
    with path.open("rb") as file, rio.open(file) as src:
        with pytest.raises(TypeError, match="a dataset in memory cannot be pickled"):
            pickle.dumps(src)
    src = rio.open(path)
    src.close()
    with pytest.raises(RasterioIOError, match="Dataset is closed"):
        pickle.dumps(src)
