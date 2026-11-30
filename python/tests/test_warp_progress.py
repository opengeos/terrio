"""Progress, cancellation and callback exception handling in terrio.warp."""

import numpy as np
import pytest

import terrio
from terrio.errors import CancelledError


@pytest.fixture
def source():
    values = np.arange(256, dtype="float32").reshape(16, 16)
    return terrio.Raster.from_array(values, (0, 1, 0, 16, 0, -1), crs="EPSG:3857")


def test_warp_progress_is_monotonic_and_scoped(source, tmp_path):
    seen = []
    dst = tmp_path / "result.tif"

    def progress(fraction):
        seen.append(fraction)
        assert not dst.exists()
        if fraction == 0:
            # A nested call has its own progress state.
            nested = []
            terrio.warp(source, progress=nested.append)
            assert nested[0] == 0 and nested[-1] == 1

    out = terrio.warp([source, source], str(dst), progress=progress)
    assert seen[0] == 0 and seen[-1] == 1
    assert 0.5 in seen
    assert seen == sorted(seen)
    np.testing.assert_array_equal(out.read(1), source.read(1))
    np.testing.assert_array_equal(terrio.open_raster(str(dst)).read(1), source.read(1))
    assert terrio.warp(source).width == source.width


@pytest.mark.parametrize("stop", [0, 0.5, 1])
def test_warp_progress_cancels_before_writing(source, tmp_path, stop):
    dst = tmp_path / "result.tif"
    if stop == 0:
        dst.write_bytes(b"existing output")
    seen = []

    def progress(fraction):
        seen.append(fraction)
        return 1 if fraction < stop else 0

    with pytest.raises(CancelledError):
        terrio.warp([source, source], str(dst), progress=progress)
    assert seen[-1] == stop
    if stop == 0:
        assert dst.read_bytes() == b"existing output"
    else:
        assert not dst.exists()


@pytest.mark.parametrize("during_truth_test", [False, True])
def test_warp_preserves_callback_exception(source, tmp_path, during_truth_test):
    dst = tmp_path / "result.tif"
    failure = ValueError("callback failed")

    class BrokenTruth:
        def __bool__(self):
            raise failure

    def progress(fraction):
        if fraction == 1:
            if during_truth_test:
                return BrokenTruth()
            raise failure
        return None

    with pytest.raises(ValueError) as caught:
        terrio.warp(source, str(dst), init=source, progress=progress)
    assert caught.value is failure
    assert not dst.exists()


@pytest.mark.parametrize("stop", [0, 1])
def test_warp_vrt_cancels_before_publishing(source, tmp_path, stop):
    src = tmp_path / "source.tif"
    dst = tmp_path / "result.vrt"
    source.write(str(src))
    dst.write_bytes(b"existing output")
    seen = []

    def progress(fraction):
        seen.append(fraction)
        return fraction < stop

    with pytest.raises(CancelledError):
        terrio.warp(src, str(dst), progress=progress)
    assert seen == ([0] if stop == 0 else [0, 1])
    assert dst.read_bytes() == b"existing output"


def test_warp_vrt_progress_ends_before_lazy_reads(source, tmp_path):
    src = tmp_path / "source.tif"
    dst = tmp_path / "result.vrt"
    source.write(str(src))
    seen = []

    def progress(fraction):
        assert not dst.exists()
        seen.append(fraction)

    out = terrio.warp(src, str(dst), progress=progress)
    assert seen == [0, 1]
    np.testing.assert_array_equal(out.read(1), source.read(1))
    assert seen == [0, 1]


def test_warp_progress_cancels_lazy_path_before_replacing_the_source(source, tmp_path):
    path = tmp_path / "source.tif"
    source.write(str(path))
    original = path.read_bytes()
    seen = []

    def progress(fraction):
        seen.append(fraction)
        return fraction < 1

    with pytest.raises(CancelledError):
        terrio.warp(path, str(path), ts=(8, 8), progress=progress)
    assert seen[0] == 0 and seen[-1] == 1
    assert path.read_bytes() == original
