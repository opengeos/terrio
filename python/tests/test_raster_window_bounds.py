"""Window and srcwin bounds validation across Raster reads, convert and xyz."""

import numpy as np
import pytest

import terrio

GT = (0.0, 1.0, 0.0, 64.0, 0.0, -1.0)

OUT_OF_BOUNDS_WINDOWS = [
    ("right/bottom", (40, 40, 32, 32), "window 32x32 at (40, 40) is outside the 64x64 image"),
    ("left", (-8, 0, 32, 32), "window 32x32 at (-8, 0) is outside the 64x64 image"),
    ("top", (0, -8, 32, 32), "window 32x32 at (0, -8) is outside the 64x64 image"),
    ("negative width", (0, 0, -1, 4), "window -1x4 at (0, 0) is outside the 64x64 image"),
    ("negative height", (0, 0, 4, -1), "window 4x-1 at (0, 0) is outside the 64x64 image"),
    ("zero width", (0, 0, 0, 4), "window 0x4 at (0, 0) is outside the 64x64 image"),
    ("zero height", (0, 0, 4, 0), "window 4x0 at (0, 0) is outside the 64x64 image"),
    (
        "positive overflow",
        (1 << 100, 0, 32, 32),
        f"window 32x32 at ({1 << 100}, 0) is outside the 64x64 image",
    ),
    (
        "negative overflow",
        (-(1 << 100), 0, 32, 32),
        f"window 32x32 at ({-(1 << 100)}, 0) is outside the 64x64 image",
    ),
    ("huge digits overflow", (10**5000, 0, 32, 32), "is outside the 64x64 image"),
    (
        "numpy negative int",
        (np.int64(-8), np.int64(0), np.int64(32), np.int64(32)),
        "window 32x32 at (-8, 0) is outside the 64x64 image",
    ),
]

MALFORMED_WINDOWS = [
    (0, 0, 4),
    (0, 0, 4, 4, 1),
    "1234",
    b"1234",
    42,
    (0.5, 0, 4, 4),
    (0.0, 0.0, 4.0, 4.0),
    (True, 0, 4, 4),
    ("0", 0, 4, 4),
    (None, 0, 4, 4),
]


def _make_raster() -> terrio.Raster:
    """Create a 64x64 uint8 raster in memory.

    Returns:
        terrio.Raster: Single-band 64x64 raster.
    """
    data = np.arange(64 * 64, dtype=np.uint8).reshape(1, 64, 64)
    return terrio.Raster.from_array(data, GT, crs="EPSG:32633")


@pytest.mark.parametrize(("label", "window", "expected"), OUT_OF_BOUNDS_WINDOWS)
def test_in_memory_raster_read_and_mask_reject_out_of_bounds_window(
    label: str, window: tuple, expected: str
) -> None:
    raster = _make_raster()
    for call in (
        lambda: raster.read(window=window),
        lambda: raster.read_mask(window=window),
        lambda: raster._read_level_mask(window),
    ):
        with pytest.raises(terrio.InvalidArgumentError) as exc_info:
            call()
        assert isinstance(exc_info.value, ValueError), label
        assert expected in str(exc_info.value), label


@pytest.mark.parametrize("window", MALFORMED_WINDOWS)
def test_in_memory_raster_read_and_mask_reject_malformed_window(window: object) -> None:
    raster = _make_raster()
    with pytest.raises(terrio.InvalidArgumentError):
        raster.read(window=window)  # type: ignore[arg-type]
    with pytest.raises(terrio.InvalidArgumentError):
        raster.read_mask(window=window)  # type: ignore[arg-type]
    with pytest.raises(terrio.InvalidArgumentError):
        raster._read_level_mask(window)  # type: ignore[arg-type]


def test_raster_read_accepts_numpy_integer_window() -> None:
    raster = _make_raster()
    arr = raster.read(window=(np.int64(2), np.int64(3), np.int64(4), np.int64(5)))
    assert arr.shape == (1, 5, 4)


def test_lazy_raster_read_and_mask_reject_negative_windows(tmp_path) -> None:
    path = tmp_path / "masked.tif"
    raster = _make_raster()
    mask = np.full((64, 64), 255, dtype=np.uint8)
    mask[0, 0] = 0
    raster.write(str(path), mask=mask)
    terrio.add_overviews(str(path), [2])

    lazy = terrio.open_raster(str(path), lazy=True)
    assert lazy.is_lazy

    for label, window, expected in OUT_OF_BOUNDS_WINDOWS:
        for call in (
            lambda w=window: lazy.read(window=w),
            lambda w=window: lazy.read_mask(window=w),
            lambda w=window: lazy._read_level_mask(w),
        ):
            with pytest.raises(terrio.InvalidArgumentError) as exc_info:
                call()
            assert expected in str(exc_info.value), label

    for call in (
        lambda: lazy.read(window=(-4, 0, 8, 8), overview=0),
        lambda: lazy.read_mask(window=(-4, 0, 8, 8), overview=0),
        lambda: lazy._read_level_mask((-4, 0, 8, 8), overview=0),
    ):
        with pytest.raises(
            terrio.InvalidArgumentError, match=r"window 8x8 at \(-4, 0\) is outside the 32x32 image"
        ):
            call()

    with pytest.raises(terrio.InvalidArgumentError, match="no overview 99"):
        lazy.read(window=(-4, 0, 8, 8), overview=99)

    assert lazy.read(window=(0, 0, 8, 8)).shape == (1, 8, 8)
    got_mask = lazy.read_mask(window=(0, 0, 8, 8))
    assert got_mask is not None and got_mask.shape == (8, 8) and got_mask[0, 0] == 0


def test_convert_srcwin_rejects_negative_overflow_and_malformed_windows(tmp_path) -> None:
    src = tmp_path / "src.tif"
    _make_raster().write(str(src))

    for label, window, expected in OUT_OF_BOUNDS_WINDOWS:
        dst = tmp_path / f"out_{label.replace('/', '_').replace(' ', '_')}.tif"
        with pytest.raises(terrio.InvalidArgumentError) as exc_info:
            terrio.convert(str(src), str(dst), srcwin=window)
        assert expected in str(exc_info.value), label
        assert not dst.exists()

    for bad in ((0.5, 0, 4, 4), (True, 0, 4, 4), (0, 0, 4)):
        dst = tmp_path / "out_bad.tif"
        with pytest.raises(terrio.InvalidArgumentError):
            terrio.convert(str(src), str(dst), srcwin=bad)  # type: ignore[arg-type]
        assert not dst.exists()

    ok_dst = tmp_path / "ok.tif"
    terrio.convert(str(src), str(ok_dst), srcwin=(0, 0, 8, 8))
    assert terrio.open_raster(str(ok_dst)).shape == (1, 8, 8)


def test_xyz_srcwin_rejects_negative_overflow_and_malformed_windows(tmp_path) -> None:
    raster = _make_raster()
    src_path = tmp_path / "src.tif"
    raster.write(str(src_path))

    cases = [
        ((-8, 0, 32, 32), "srcwin -8 0 32 32 is outside the 64x64 raster"),
        ((0, -8, 32, 32), "srcwin 0 -8 32 32 is outside the 64x64 raster"),
        ((0, 0, -1, 4), "srcwin 0 0 -1 4 is outside the 64x64 raster"),
        ((0, 0, 4, -1), "srcwin 0 0 4 -1 is outside the 64x64 raster"),
        ((40, 40, 32, 32), "srcwin 40 40 32 32 is outside the 64x64 raster"),
        ((1 << 100, 0, 32, 32), f"srcwin {1 << 100} 0 32 32 is outside the 64x64 raster"),
        ((-(1 << 100), 0, 32, 32), f"srcwin {-(1 << 100)} 0 32 32 is outside the 64x64 raster"),
    ]
    for source in (raster, str(src_path)):
        for window, expected in cases:
            with pytest.raises(terrio.InvalidArgumentError) as exc_info:
                terrio.xyz(source, srcwin=window)
            assert expected in str(exc_info.value)

            out_file = tmp_path / "out.xyz"
            with pytest.raises(terrio.InvalidArgumentError) as exc_info:
                terrio.xyz(source, str(out_file), srcwin=window)
            assert expected in str(exc_info.value)
            assert not out_file.exists()

    for bad in ((0.5, 0, 4, 4), (True, 0, 4, 4), "1234"):
        with pytest.raises(terrio.InvalidArgumentError):
            terrio.xyz(raster, srcwin=bad)  # type: ignore[arg-type]

    assert len(terrio.xyz(raster, srcwin=(0, 0, 2, 2)).splitlines()) == 4
