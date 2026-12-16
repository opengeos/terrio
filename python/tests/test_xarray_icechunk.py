"""Georeferenced arrays of an Icechunk repository, written and opened by xarray (docs/xarray.md)."""

import numpy as np
import pytest

xr = pytest.importorskip("xarray")
pytest.importorskip("zarr")
pytest.importorskip("dask")
icechunk = pytest.importorskip("icechunk")

import terrio  # noqa: E402
import terrio.xarray as txr  # noqa: E402

TRANSFORM = (500000.0, 30.0, 0.0, 4100000.0, 0.0, -30.0)


def test_versions_of_a_raster_in_an_icechunk_repository(tmp_path):
    tif = str(tmp_path / "dem.tif")
    values = (np.arange(90 * 70) % 1013).reshape(90, 70).astype("float32")
    values[:4, :4] = -9999
    raster = terrio.Raster.from_array(values, TRANSFORM, crs="EPSG:32631", nodata=-9999.0)
    raster.write(tif)

    repo = icechunk.Repository.create(icechunk.local_filesystem_storage(str(tmp_path / "repo")))
    session = repo.writable_session("main")
    source = txr.open_rasterio(tif)
    source.to_dataset(name="dem").to_zarr(session.store, consolidated=False)
    first = session.commit("First version")
    repo.create_tag("v1", first)
    session = repo.writable_session("main")
    changed = source.copy(data=values[None] + 1).to_dataset(name="dem")
    changed.to_zarr(session.store, consolidated=False, mode="w")
    session.commit("Second version")

    def opened(**version):
        store = repo.readonly_session(**version).store
        return xr.open_zarr(store, consolidated=False, decode_coords="all")["dem"]

    # xarray opens the nodata value as NaN, and `to_raster` writes it back.
    masked = txr.open_rasterio(tif, masked=True)
    for version in ({"tag": "v1"}, {"snapshot_id": first}):
        dem = opened(**version)
        assert dem.terrio.crs.to_epsg() == 32631
        assert dem.terrio.encoded_nodata == -9999
        assert dem.terrio.bounds() == source.terrio.bounds()
        np.testing.assert_array_equal(dem.values, masked.values)
    current = opened(branch="main")
    assert current.terrio.crs.to_epsg() == 32631
    assert current.terrio.encoded_nodata == -9999
    assert current.terrio.bounds() == source.terrio.bounds()
    second = current.values
    np.testing.assert_array_equal(second[0, 4:], values[4:] + 1)

    expected = masked.terrio.reproject("EPSG:4326")
    warped = dem.terrio.reproject("EPSG:4326")
    np.testing.assert_array_equal(warped.values, expected.values)
    out = str(tmp_path / "out.tif")
    dem.terrio.to_raster(out)
    np.testing.assert_array_equal(txr.open_rasterio(out).values, source.values)
    # The reprojection, written to a GeoTIFF, has the pixels of reprojecting the original file.
    out_4326 = str(tmp_path / "out_4326.tif")
    warped.terrio.to_raster(out_4326)
    np.testing.assert_array_equal(txr.open_rasterio(out_4326, masked=True).values, expected.values)
