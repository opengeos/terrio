"""Progress, cancellation and callback exception handling in terrio.warp."""

import numpy as np
import pytest

import terrio
from terrio.errors import CancelledError


@pytest.fixture
def source():
    """Create a small georeferenced raster for warp callbacks.

    Returns:
        Raster containing sequential Float32 values in Web Mercator.
    """
    values = np.arange(256, dtype="float32").reshape(16, 16)
    return terrio.Raster.from_array(values, (0, 1, 0, 16, 0, -1), crs="EPSG:3857")


def test_warp_progress_is_monotonic_and_scoped(source, tmp_path):
    """Check monotonic reporting and independent nested callback state.

    Args:
        source: Georeferenced source raster.
        tmp_path: Temporary directory for the destination.
    """
    seen = []
    dst = tmp_path / "result.tif"

    def progress(fraction):
        """Record progress and verify nested calls leave the outer call intact.

        Args:
            fraction: Completed fraction of the outer warp.
        """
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
    """Check cancellation preserves an existing destination or creates none.

    Args:
        source: Georeferenced source raster.
        tmp_path: Temporary directory for the destination.
        stop: Progress fraction at which to cancel.
    """
    dst = tmp_path / "result.tif"
    if stop == 0:
        dst.write_bytes(b"existing output")
    seen = []

    def progress(fraction):
        """Continue until the selected cancellation fraction.

        Args:
            fraction: Completed fraction of the warp.

        Returns:
            One to continue, or zero to cancel.
        """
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
    """Check callback and return-value exceptions propagate unchanged.

    Args:
        source: Georeferenced source raster.
        tmp_path: Temporary directory for the destination.
        during_truth_test: Whether evaluating the callback result raises.
    """
    dst = tmp_path / "result.tif"
    failure = ValueError("callback failed")

    class BrokenTruth:
        def __bool__(self):
            """Raise the original callback failure during truth testing.

            Raises:
                ValueError: The saved callback exception.
            """
            raise failure

    def progress(fraction):
        """Fail at completion, directly or through the returned object's truth test.

        Args:
            fraction: Completed fraction of the warp.

        Returns:
            A value whose truth test fails, or None before completion.

        Raises:
            ValueError: The saved failure when direct exception testing is selected.
        """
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
    """Check cancelling VRT planning leaves an existing destination untouched.

    Args:
        source: Georeferenced source raster.
        tmp_path: Temporary directory for source and destination files.
        stop: Planning fraction at which to cancel.
    """
    src = tmp_path / "source.tif"
    dst = tmp_path / "result.vrt"
    source.write(str(src))
    dst.write_bytes(b"existing output")
    seen = []

    def progress(fraction):
        """Record planning progress and cancel at the selected fraction.

        Args:
            fraction: Completed fraction of VRT planning.

        Returns:
            Whether planning should continue.
        """
        seen.append(fraction)
        return fraction < stop

    with pytest.raises(CancelledError):
        terrio.warp(src, str(dst), progress=progress)
    assert seen == ([0] if stop == 0 else [0, 1])
    assert dst.read_bytes() == b"existing output"


def test_warp_vrt_progress_ends_before_lazy_reads(source, tmp_path):
    """Check a published VRT never invokes its planning callback during reads.

    Args:
        source: Georeferenced source raster.
        tmp_path: Temporary directory for source and destination files.
    """
    src = tmp_path / "source.tif"
    dst = tmp_path / "result.vrt"
    source.write(str(src))
    seen = []

    def progress(fraction):
        """Record planning progress before the VRT is published.

        Args:
            fraction: Completed fraction of VRT planning.
        """
        assert not dst.exists()
        seen.append(fraction)

    out = terrio.warp(src, str(dst), progress=progress)
    assert seen == [0, 1]
    np.testing.assert_array_equal(out.read(1), source.read(1))
    assert seen == [0, 1]


def test_warp_progress_cancels_lazy_path_before_replacing_the_source(source, tmp_path):
    """Check cancelling a lazy warp preserves its source at the destination path.

    Args:
        source: Georeferenced source raster.
        tmp_path: Temporary directory for the shared source and destination path.
    """
    path = tmp_path / "source.tif"
    source.write(str(path))
    original = path.read_bytes()
    seen = []

    def progress(fraction):
        """Record warp progress and cancel before the result is written.

        Args:
            fraction: Completed fraction of the warp.

        Returns:
            Whether the warp has not reached its publication boundary.
        """
        seen.append(fraction)
        return fraction < 1

    with pytest.raises(CancelledError):
        terrio.warp(path, str(path), ts=(8, 8), progress=progress)
    assert seen[0] == 0 and seen[-1] == 1
    assert path.read_bytes() == original
