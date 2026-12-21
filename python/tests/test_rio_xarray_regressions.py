"""Regression tests for terrio.rio, terrio.xarray, terrio.pyogrio, and binding bounds."""

from __future__ import annotations

import json
import os
import shutil
import sys

import numpy as np
import pytest
from affine import Affine

import terrio
import terrio.rio as rio
from terrio.rio import features as rio_features
from terrio.rio import io as rio_io
from terrio.rio.env import setenv
from terrio.rio.merge import merge as rio_merge
from terrio.rio.stack import stack as rio_stack
from terrio.rio.vrt import _Grid


def _write_gtiff(path, data: np.ndarray, transform: Affine, *, crs="EPSG:4326", nodata=None):
    """Write a small GeoTIFF fixture through the rasterio-compatible API.

    Args:
        path: Destination file path.
        data: Two-dimensional samples or a band-first array.
        transform: Pixel-to-world affine transform.
        crs: Coordinate reference system accepted by rio.open.
        nodata: Optional nodata value for the fixture.
    """
    if data.ndim == 2:
        data = data[np.newaxis, :, :]
    count, height, width = data.shape
    with rio.open(
        path,
        "w",
        driver="GTiff",
        height=height,
        width=width,
        count=count,
        dtype=data.dtype,
        crs=crs,
        transform=transform,
        nodata=nodata,
    ) as dst:
        dst.write(data)


def test_xarray_merge_arrays_2d_windowed_preserves_window_origin():
    """Clipping the top/left of a 2-D DataArray in merge_arrays must not sample from (0, 0)."""
    xarray = pytest.importorskip("xarray")
    import terrio.xarray as txr

    # 4x4 grid covering x=[0, 4], y=[0, 4] with distinct pixel values 0..15.
    arr = np.arange(16, dtype=np.float32).reshape(4, 4)
    da = xarray.DataArray(
        arr,
        dims=("y", "x"),
        coords={"y": [3.5, 2.5, 1.5, 0.5], "x": [0.5, 1.5, 2.5, 3.5]},
    )
    da.terrio.write_crs("EPSG:4326", inplace=True)
    da.terrio.write_transform(Affine(1.0, 0.0, 0.0, 0.0, -1.0, 4.0), inplace=True)

    # Request only the bottom-right 2x2 sub-region: x=[2, 4], y=[0, 2] -> rows 2..4, cols 2..4.
    merged = txr.merge_arrays([da], bounds=(2.0, 0.0, 4.0, 2.0))
    assert merged.shape == (2, 2)
    np.testing.assert_array_equal(merged.values, arr[2:4, 2:4])


def test_xarray_merge_duck_resizes_a_full_raster_without_a_window():
    """A full-raster read retains its transform when resizing through reprojection."""
    xarray = pytest.importorskip("xarray")
    from terrio.xarray._merge import RasterioDatasetDuck

    data = xarray.DataArray(
        np.arange(16, dtype=np.float32).reshape(4, 4),
        dims=("y", "x"),
        coords={"y": [3.5, 2.5, 1.5, 0.5], "x": [0.5, 1.5, 2.5, 3.5]},
    )
    data.terrio.write_crs("EPSG:4326", inplace=True)
    transform = Affine(1, 0, 0, 0, -1, 4)
    data.terrio.write_transform(transform, inplace=True)
    expected = data.terrio.reproject(
        "EPSG:4326", transform=transform * Affine.scale(2, 2), shape=(2, 2)
    )
    actual = RasterioDatasetDuck(data).read(window=None, out_shape=(1, 2, 2))
    np.testing.assert_array_equal(actual, expected.values.reshape(1, 2, 2))


def test_xarray_merge_duck_resizes_window_preserving_extent():
    """Resizing a window samples its entire extent rather than its upper-left corner."""
    xarray = pytest.importorskip("xarray")
    from terrio.rio.windows import Window
    from terrio.xarray._merge import RasterioDatasetDuck

    data = xarray.DataArray(
        np.arange(36, dtype=np.float32).reshape(6, 6),
        dims=("y", "x"),
        coords={"y": np.arange(5.5, 0, -1), "x": np.arange(0.5, 6)},
    )
    data.terrio.write_crs("EPSG:4326", inplace=True)
    data.terrio.write_transform(Affine(1, 0, 0, 0, -1, 6), inplace=True)
    actual = RasterioDatasetDuck(data).read(window=Window(1, 1, 4, 4), out_shape=(1, 2, 2))
    np.testing.assert_array_equal(actual, [[[14, 16], [26, 28]]])


def test_xarray_merge_arrays_2d_single_row_and_col():
    """Merging 2-D DataArrays resulting in 1-row or 1-col output must preserve 2-D dims."""
    xarray = pytest.importorskip("xarray")
    import terrio.xarray as txr

    arr = np.array([[10.0, 20.0, 30.0]], dtype=np.float32)
    da = xarray.DataArray(
        arr,
        dims=("y", "x"),
        coords={"y": [0.5], "x": [0.5, 1.5, 2.5]},
    )
    da.terrio.write_crs("EPSG:4326", inplace=True)
    da.terrio.write_transform(Affine(1.0, 0.0, 0.0, 0.0, -1.0, 1.0), inplace=True)

    merged = txr.merge_arrays([da])
    assert merged.dims == ("y", "x")
    assert merged.shape == (1, 3)
    np.testing.assert_array_equal(merged.values, arr)


def test_xarray_band_as_variable_preserves_single_row_dim(tmp_path):
    """open_rasterio(..., band_as_variable=True) must not drop length-1 y/x dims."""
    pytest.importorskip("xarray")
    import terrio.xarray as txr

    path = tmp_path / "one_row.tif"
    data = np.array([[[1.0, 2.0, 3.0]], [[4.0, 5.0, 6.0]]], dtype=np.float32)
    _write_gtiff(path, data, Affine(1.0, 0.0, 0.0, 0.0, -1.0, 1.0))

    ds = txr.open_rasterio(path, band_as_variable=True)
    assert ds["band_1"].dims == ("y", "x")
    assert ds["band_1"].shape == (1, 3)
    assert ds["band_2"].dims == ("y", "x")
    assert ds["band_2"].shape == (1, 3)


def test_warped_vrt_grid_rescaled_preserves_rotated_geotransform():
    """_Grid.rescaled must scale dX/drow (g[2]) by fy and dY/dcol (g[4]) by fx."""
    # Rotated transform: Affine(a, b, c, d, e, f) -> GDAL (c, a, b, f, d, e).
    a = Affine(2.0, 0.5, 100.0, -0.25, -3.0, 200.0)
    grid = _Grid(None, a.to_gdal(), 100, 100)
    rescaled = grid.rescaled(50, 25)  # fx = 2.0, fy = 4.0
    expected = (a * Affine.scale(2.0, 4.0)).to_gdal()
    np.testing.assert_allclose(rescaled.gt, expected, rtol=0.0, atol=1e-12)


def test_rio_merge_integer_indexes_and_nan_nodata(tmp_path):
    """rio.merge supports integer indexes >= 2 and masks NaN nodata when masked=True."""
    p1 = tmp_path / "s1.tif"
    d1 = np.array(
        [
            [[1.0, 2.0], [3.0, 4.0]],
            [[10.0, np.nan], [30.0, 40.0]],
        ],
        dtype=np.float32,
    )
    _write_gtiff(p1, d1, Affine(1.0, 0.0, 0.0, 0.0, -1.0, 2.0), nodata=float("nan"))

    out, _ = rio_merge([p1], indexes=2, masked=True)
    assert out.shape == (1, 2, 2)
    assert bool(out.mask[0, 0, 1]) is True
    assert bool(out.mask[0, 0, 0]) is False
    assert np.isnan(out.fill_value)
    assert np.isnan(out.filled()[0, 0, 1])
    assert float(out.data[0, 0, 0]) == 10.0
    assert float(out.data[0, 1, 1]) == 40.0


def test_rio_stack_keeps_caller_writer_open_and_masks_nan(tmp_path):
    """rio.stack masks NaN nodata and does not close a caller-owned DatasetWriter."""
    p1 = tmp_path / "a.tif"
    d1 = np.array([[[1.0, np.nan], [3.0, 4.0]]], dtype=np.float32)
    tf = Affine(1.0, 0.0, 0.0, 0.0, -1.0, 2.0)
    _write_gtiff(p1, d1, tf, nodata=float("nan"))

    stacked, _ = rio_stack([p1], masked=True)
    assert bool(stacked.mask[0, 0, 1]) is True
    assert bool(stacked.mask[0, 0, 0]) is False
    assert np.isnan(stacked.fill_value)
    assert np.isnan(stacked.filled()[0, 0, 1])

    dst_path = tmp_path / "out.tif"
    with rio.open(
        dst_path,
        "w",
        driver="GTiff",
        height=2,
        width=2,
        count=1,
        dtype="float32",
        crs="EPSG:4326",
        transform=tf,
        nodata=float("nan"),
    ) as writer:
        rio_stack([p1], dst_path=writer)
        assert not writer.closed


def test_rio_setenv_none_unsets_os_environ(monkeypatch):
    """setenv(KEY=None) outside an active Env unsets os.environ[KEY]."""
    key = "TERRIO_TEST_SETENV_UNSET_VAR"
    monkeypatch.setenv(key, "1")
    setenv(**{key: None})
    assert key not in os.environ


def test_rio_features_rasterize_accepts_linear_ring_north_up():
    """rio.features.rasterize burns LinearRing as a LineString boundary on north-up transforms."""
    ring = {
        "type": "LinearRing",
        "coordinates": [(0.5, 0.5), (3.5, 0.5), (3.5, 3.5), (0.5, 3.5), (0.5, 0.5)],
    }
    out = rio_features.rasterize(
        [(ring, 7)],
        out_shape=(4, 4),
        transform=Affine(1.0, 0.0, 0.0, 0.0, -1.0, 4.0),
        fill=0,
        dtype="uint8",
    )
    expected = np.array(
        [
            [7, 7, 7, 7],
            [7, 0, 0, 7],
            [7, 0, 0, 7],
            [7, 7, 7, 7],
        ],
        dtype=np.uint8,
    )
    np.testing.assert_array_equal(out, expected)


def test_pyogrio_write_linear_ring_and_multipoint_with_empty_member():
    """pyogrio._write serializes LinearRing as LineString and skips empty points in MultiPoint."""
    shapely = pytest.importorskip("shapely")
    shapely_geometry = pytest.importorskip("shapely.geometry")

    from terrio.pyogrio._write import _geometry

    ring = shapely_geometry.LinearRing([(0, 0), (1, 0), (1, 1), (0, 0)])
    parsed_ring = json.loads(_geometry(ring))
    assert parsed_ring["type"] == "LineString"
    assert len(parsed_ring["coordinates"]) == 4

    mp = shapely.from_wkt("MULTIPOINT (EMPTY, (1 2))")
    assert any(p.is_empty for p in mp.geoms)
    parsed_mp = json.loads(_geometry(mp))
    assert parsed_mp["type"] == "MultiPoint"
    assert parsed_mp["coordinates"] == [[1, 2]]


def test_binding_dimension_overflow_raises_value_error(tmp_path):
    """Overflowing band counts or resampled regions return ValueError instead of panicking."""
    from terrio import _terrio

    usize_bits = sys.maxsize.bit_length() + 1
    over_half_usize = (1 << (usize_bits - 1)) + 1
    gt = [0.0, 1.0, 0.0, 1.0, 0.0, -1.0]
    with pytest.raises(ValueError, match="overflow"):
        terrio.GeoTiffWriter(
            str(tmp_path / "ovf1.tif"),
            width=1,
            height=1,
            count=over_half_usize,
            dtype="complex64",
            transform=gt,
        )
    with pytest.raises(ValueError, match="overflow"):
        _terrio.CogWriter(
            str(tmp_path / "ovf2.tif"),
            width=1,
            height=1,
            count=over_half_usize,
            dtype="complex64",
            transform=gt,
        )
    arr = np.zeros((1, 2, 2), dtype=np.float32)
    with pytest.raises(ValueError, match="overflow"):
        _terrio.resampled_read(
            arr,
            (0, 0, over_half_usize, 2),
            "nearest",
            (2, 2),
            (0, 0, 2, 2),
            (0.0, 0.0, 2.0, 2.0),
            (2, 2),
            2,
            None,
            None,
            False,
        )


@pytest.mark.parametrize("cog", [False, True])
def test_row_writer_over_a_file_removes_its_stale_msk(tmp_path, cog):
    """A GeoTiffWriter or CogWriter replacing a file removes the `.msk` that masked the old one."""
    from terrio import _terrio

    gt = (0.0, 1.0, 0.0, 8.0, 0.0, -1.0)
    path = str(tmp_path / "o.tif")

    def write(target, value, cls=terrio.GeoTiffWriter):
        w = cls(target, 8, 8, 1, "uint8", gt)
        w.write(np.full((1, 8, 8), value, np.uint8))
        w.close()

    write(path + ".msk", 0)  # a mask that hides every pixel, beside no file
    write(path, 7, _terrio.CogWriter if cog else terrio.GeoTiffWriter)
    assert os.path.exists(path + ".msk"), "an orphan sidecar stays, as in GDAL"
    write(path, 9, _terrio.CogWriter if cog else terrio.GeoTiffWriter)
    assert not os.path.exists(path + ".msk")
    with rio.open(path) as src:
        assert src.read_masks(1).all()
        assert (src.read(1) == 9).all()


def test_row_writer_removes_the_msk_beside_its_file_after_a_chdir(tmp_path, monkeypatch):
    """A relative path is resolved when the writer is created, not when it finishes."""
    gt = (0.0, 1.0, 0.0, 8.0, 0.0, -1.0)
    (tmp_path / "a").mkdir()
    (tmp_path / "b").mkdir()

    def write(target, value):
        w = terrio.GeoTiffWriter(str(target), 8, 8, 1, "uint8", gt)
        w.write(np.full((1, 8, 8), value, np.uint8))
        w.close()

    for name in ("a/o.tif", "a/o.tif.msk", "b/o.tif.msk"):
        write(tmp_path / name, 0)
    monkeypatch.chdir(tmp_path / "a")
    w = terrio.GeoTiffWriter("o.tif", 8, 8, 1, "uint8", gt)
    w.write(np.full((1, 8, 8), 9, np.uint8))
    monkeypatch.chdir(tmp_path / "b")
    w.close()
    assert not (tmp_path / "a/o.tif.msk").exists()
    assert (tmp_path / "b/o.tif.msk").exists(), "another file's mask is kept"


@pytest.mark.parametrize("sidecars", [(), ("ovr",), ("msk.ovr",), ("ovr", "msk.ovr")])
@pytest.mark.parametrize("how", ["whole", "rows", "cog"])
def test_rio_overwrite_removes_the_old_files_external_overviews(
    tmp_path, monkeypatch, how, sidecars
):
    """A dataset created over a file removes its old `.ovr` and `.msk.ovr`, as GDAL does."""
    # "rows": a GeoTIFF above the in-memory limit, written in rows then renamed over the old file.
    monkeypatch.setenv("TERRIO_RIO_IN_MEMORY_LIMIT", "1" if how == "rows" else str(1 << 30))
    path = str(tmp_path / "o.tif")
    gt = (0.0, 1.0, 0.0, 64.0, 0.0, -1.0)
    terrio.create_raster(path, size=(64, 64), burn=[7])
    terrio.add_overviews(path, levels=[2], external=True)
    if "msk.ovr" in sidecars:
        shutil.copy(path + ".ovr", path + ".msk.ovr")
    if "ovr" not in sidecars:
        os.remove(path + ".ovr")
    with rio.open(path) as old:
        assert old.overviews(1) == ([2] if "ovr" in sidecars else [])
    with rio.open(
        path,
        "w",
        driver="COG" if how == "cog" else "GTiff",
        width=64,
        height=64,
        count=1,
        dtype="uint8",
        transform=Affine.from_gdal(*gt),
        crs="EPSG:4326",
    ) as dst:
        dst.write(np.full((1, 64, 64), 9, np.uint8))
    for ext in ("ovr", "msk.ovr"):
        assert not os.path.exists(f"{path}.{ext}"), f"{how}: stale .{ext} left"
    with rio.open(path) as src:
        assert src.overviews(1) == []
        assert (src.read(1) == 9).all()


def test_rio_overwrite_whose_overviews_cannot_be_removed_keeps_its_new_mask(tmp_path, monkeypatch):
    """A stale `.ovr` that cannot be removed fails the write after the new mask is in place."""
    # Written in rows to a temporary file renamed over the old one (a whole write removes the
    # old overviews in its writer).
    monkeypatch.setenv("GDAL_TIFF_INTERNAL_MASK", "NO")
    monkeypatch.setenv("TERRIO_RIO_IN_MEMORY_LIMIT", "1")
    path = str(tmp_path / "o.tif")
    terrio.create_raster(path, size=(64, 64), burn=[7])
    terrio.add_overviews(path, levels=[2], external=True)
    with open(path + ".msk", "wb") as f:
        f.write(b"old mask")
    remove = os.remove

    def refuse_ovr(p, *args, **kwargs):
        if str(p).endswith(".ovr"):
            raise PermissionError(p)
        return remove(p, *args, **kwargs)

    monkeypatch.setattr(os, "remove", refuse_ovr)
    gt = (0.0, 1.0, 0.0, 64.0, 0.0, -1.0)
    with pytest.raises(rio.RasterioIOError, match=r"\.ovr"):
        with rio.open(
            path,
            "w",
            driver="GTiff",
            width=64,
            height=64,
            count=1,
            dtype="uint8",
            transform=Affine.from_gdal(*gt),
            crs="EPSG:4326",
        ) as dst:
            dst.write(np.full((1, 64, 64), 9, np.uint8))
            dst.write_mask(np.full((64, 64), 255, np.uint8))
    monkeypatch.undo()
    with open(path + ".msk", "rb") as f:
        assert f.read(8) != b"old mask", "the new file was left with the old mask"


def test_rio_create_keeps_overviews_beside_no_file(tmp_path):
    """External overviews with no file beside them stay, as in GDAL."""
    path = str(tmp_path / "o.tif")
    for ext in (".ovr", ".msk.ovr"):
        (tmp_path / f"o.tif{ext}").write_bytes(b"orphan")
    with rio.open(
        path,
        "w",
        driver="COG",
        width=64,
        height=64,
        count=1,
        dtype="uint8",
        transform=Affine.from_gdal(0.0, 1.0, 0.0, 64.0, 0.0, -1.0),
        crs="EPSG:4326",
    ) as dst:
        dst.write(np.full((1, 64, 64), 9, np.uint8))
    assert (tmp_path / "o.tif.ovr").exists() and (tmp_path / "o.tif.msk.ovr").exists()


def test_rio_put_in_place_skips_remote_path_overview_removal(monkeypatch):
    """A remote output path does not remove local overview sidecars matching its URL text."""
    removed: list[str] = []
    monkeypatch.setattr(os.path, "isfile", lambda _p: True)
    monkeypatch.setattr(os, "remove", lambda p: removed.append(str(p)))
    dst = rio.open(
        "s3://bucket/o.tif",
        "w",
        driver="GTiff",
        width=8,
        height=8,
        count=1,
        dtype="uint8",
    )
    try:
        dst._put_in_place("s3://bucket/o.tif", None, existed=True)
    finally:
        dst._dirty = False
        dst.close()
    assert not [p for p in removed if p.endswith(".ovr")]


_OLD_PAM = (
    '<PAMDataset><Metadata><MDI key="OLD">yes</MDI></Metadata><PAMRasterBand band="1">'
    "<Description>old</Description><NoDataValue>5</NoDataValue><Offset>10</Offset><Scale>2</Scale>"
    '<Metadata><MDI key="STATISTICS_MEAN">42</MDI></Metadata></PAMRasterBand></PAMDataset>'
)


def _aux_case(path, mode, driver, nodata=None, dtype="uint8"):
    """Writes the 16 x 16 file of the aux tests; returns what a reader gets from it."""
    # The new pixels hold 5, the old sidecar's nodata.
    pixels = (np.arange(256) % 7).astype(dtype).reshape(1, 16, 16)
    kw = dict(driver=driver, width=16, height=16, count=1, dtype=dtype, nodata=nodata)
    kw["transform"] = Affine.from_gdal(0.0, 1.0, 0.0, 16.0, 0.0, -1.0)
    kw["crs"] = "EPSG:4326"
    with rio.open(path, mode, **({} if mode == "r+" else kw)) as dst:
        if mode != "r+":
            dst.update_tags(NEW="1")
            dst.update_tags(1, BAND="b")
            dst.set_band_description(1, "new")
        dst.write(pixels)
    return _aux_snapshot(path)


def _aux_snapshot(path):
    with rio.open(path) as r:
        return (
            r.nodatavals,
            r.scales,
            r.offsets,
            r.descriptions,
            r.tags(),
            r.tags(1),
            r.read().tolist(),
        )


@pytest.mark.parametrize("fail", [False, True])
@pytest.mark.parametrize("mode", ["w", "w+", "r+"])
@pytest.mark.parametrize("old_aux", [False, True])
@pytest.mark.parametrize("streamed", [False, True])
@pytest.mark.parametrize("driver", ["GTiff", "COG"])
def test_rio_overwrite_removes_the_old_files_aux_xml(
    tmp_path, monkeypatch, driver, streamed, old_aux, mode, fail
):
    """A write over a file reads back as one over no file, whatever its sidecar."""
    if mode == "r+" and driver == "COG":
        pytest.skip("a COG is not updated")
    monkeypatch.setenv("TERRIO_RIO_IN_MEMORY_LIMIT", "1" if streamed else str(1 << 30))
    fresh = str(tmp_path / "fresh.tif")
    path = str(tmp_path / "o.tif")
    aux = path + ".aux.xml"
    if mode != "r+":
        _aux_case(fresh, "w", driver)
    _aux_case(path, "w", driver)
    old = open(path, "rb").read()
    if old_aux:
        open(aux, "w").write(_OLD_PAM)
    if fail:
        if not streamed or mode == "r+":
            pytest.skip("only a streamed write over a file fails in its block loop")
        monkeypatch.setattr(rio_io.DatasetWriter, "_write_streaming", _raises)
        with pytest.raises(rio.RasterioIOError, match="block"):
            _aux_case(path, mode, driver)
        monkeypatch.undo()
        assert open(path, "rb").read() == old, "the old file is left"
        assert os.path.exists(aux) == old_aux, "its sidecar is left"
        return
    got = _aux_case(path, mode, driver)
    if mode == "r+":
        assert os.path.exists(aux) == old_aux, "an updated file keeps its sidecar"
    else:
        assert got == _aux_snapshot(fresh)
        assert not os.path.exists(aux)


def _raises(*args, **kwargs):
    raise RuntimeError("block loop failed")


def test_rio_overwrite_keeps_an_aux_xml_beside_no_file(tmp_path, monkeypatch):
    """A sidecar with no file beside it stays, as in GDAL."""
    monkeypatch.setenv("TERRIO_RIO_IN_MEMORY_LIMIT", "1")
    path = str(tmp_path / "o.tif")
    open(path + ".aux.xml", "w").write(_OLD_PAM)
    _aux_case(path, "w", "GTiff")
    assert os.path.exists(path + ".aux.xml")


@pytest.mark.parametrize("old_aux", [False, True])
def test_rio_whole_write_over_a_file_keeps_the_new_aux_xml(tmp_path, monkeypatch, old_aux):
    """A whole write's own sidecar (raw Float32 nodata) is the new one, over an old one."""
    monkeypatch.setenv("TERRIO_RIO_IN_MEMORY_LIMIT", str(1 << 30))
    path = str(tmp_path / "o.tif")
    _aux_case(path, "w", "GTiff", dtype="float32")
    if old_aux:
        open(path + ".aux.xml", "w").write(_OLD_PAM)
    got = _aux_case(path, "w", "GTiff", nodata=0.1, dtype="float32")
    assert got[0] == (0.1,)
    assert got[1:3] == ((1.0,), (0.0,))
    assert "OLD" not in got[4]
    assert os.path.exists(path + ".aux.xml")
    assert b"<NoDataValue>" in open(path + ".aux.xml", "rb").read()


def test_rio_overwrite_whose_aux_xml_cannot_be_removed_fails_after_the_file_is_in_place(
    tmp_path, monkeypatch
):
    """As for a stale `.ovr`: the write raises, and the new file is the one at the path."""
    monkeypatch.setenv("TERRIO_RIO_IN_MEMORY_LIMIT", "1")
    path = str(tmp_path / "o.tif")
    _aux_case(path, "w", "GTiff")
    open(path + ".aux.xml", "w").write(_OLD_PAM)
    remove = os.remove

    def refuse_aux(p, *args, **kwargs):
        if str(p).endswith(".aux.xml"):
            raise PermissionError(p)
        return remove(p, *args, **kwargs)

    monkeypatch.setattr(os, "remove", refuse_aux)
    with pytest.raises(rio.RasterioIOError, match=r"\.aux\.xml"):
        _aux_case(path, "w", "GTiff")
    monkeypatch.undo()
    assert not list(tmp_path.glob("*.tmp-*"))
    with rio.open(path) as r:
        assert r.tags()["NEW"] == "1"
