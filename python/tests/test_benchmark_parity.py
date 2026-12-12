"""Binding regressions for the georeferencing loss found while investigating #253."""

import numpy as np
import pytest

import terrio


def test_gcp_only_cog_copies_keep_coordinates(data_dir, gdal, tmp_path):
    source = tmp_path / "gcps.tif"
    original = gdal.Open(str(data_dir / "srtm90.tif"))
    gt = original.GetGeoTransform()
    points = [
        gdal.GCP(
            gt[0] + (x + 0.5) * gt[1],
            gt[3] + (y + 0.5) * gt[5],
            0,
            x + 0.5,
            y + 0.5,
        )
        for y in range(39)
        for x in range(41)
    ]
    gdal.Translate(
        str(source),
        original,
        srcWin=[0, 0, 64, 64],
        GCPs=points,
        outputSRS=original.GetProjection(),
    )
    original = gdal.Open(str(source))
    expected = original.ReadAsArray()
    rasters = [terrio.open_raster(str(source)), terrio.open_bytes(source.read_bytes(), "gcps.tif")]
    for i, raster in enumerate(rasters):
        target = tmp_path / f"cog-{i}.tif"
        raster.write(str(target), driver="COG")
        actual = gdal.Open(str(target))
        assert actual.GetGCPCount() == 1599
        assert actual.GetGeoTransform(can_return_null=True) is None
        assert actual.GetGCPSpatialRef().IsSame(original.GetGCPSpatialRef())
        assert [(g.GCPPixel, g.GCPLine, g.GCPX, g.GCPY, g.GCPZ) for g in actual.GetGCPs()] == [
            (g.GCPPixel, g.GCPLine, g.GCPX, g.GCPY, g.GCPZ) for g in original.GetGCPs()
        ]
        np.testing.assert_array_equal(actual.ReadAsArray(), expected)
        ascii_grid = tmp_path / f"grid-{i}.asc"
        raster.write(str(ascii_grid))
        np.testing.assert_array_equal(terrio.open_raster(str(ascii_grid)).read()[0], expected)


def test_versioned_terrain_and_webp_options(tmp_path):
    data = np.array(
        [942.315, 946.702, 951.43, 945.132, 943.95, 959.37, 948.15, 954.318, 960.01],
        dtype=np.float32,
    ).reshape(3, 3)
    raster = terrio.Raster.from_array(data, [500000, 3.5, 0, 4100000, 0, -3.5], "EPSG:32610")
    slope = terrio.dem(raster, "slope", kernel_version="3.13").read()[0, 1, 1]
    assert abs(float(slope) - 64.0974) < 1e-5
    rgb = (np.arange(3 * 20 * 12).reshape(3, 12, 20) * 37 % 251).astype(np.uint8)
    image = terrio.Raster.from_array(rgb, [0, 1, 0, 12, 0, -1])
    with pytest.raises(ValueError, match="WEBP_LOSSLESS"):
        image.write(str(tmp_path / "bad.tif"), compress="WEBP", options={"WEBP_LOSSLESS": "maybe"})
    with pytest.raises(ValueError, match="invalid QUALITY"):
        image.write(str(tmp_path / "bad.tif"), compress="WEBP", options={"QUALITY": "abc"})
    path = tmp_path / "lossless.tif"
    image.write(str(path), compress="WEBP", options={"WEBP_LOSSLESS": "YES"})
    np.testing.assert_array_equal(terrio.open_bytes(path.read_bytes(), "webp.tif").read(), rgb)
    low, high = [tmp_path / f"quality-{quality}.tif" for quality in [10, 95]]
    for path, quality in [(low, 10), (high, 95)]:
        image.write(str(path), compress="WEBP", options={"WEBP_LEVEL": str(quality)})
    assert low.read_bytes() != high.read_bytes()
    assert not np.array_equal(
        terrio.open_raster(str(low)).read(), terrio.open_raster(str(high)).read()
    )


def test_zarr_convert_writes_no_geotransform_the_store_lacks(gdal, tmp_path):
    """A Zarr store without georeferencing gives a GeoTIFF without a geotransform, as GDAL
    3.13.3's `gdal_translate` writes, whether copied by strips or read whole (a window)."""
    values = (np.arange(70 * 40) % 65521).astype(np.uint16).reshape(70, 40)
    mem = gdal.GetDriverByName("MEM").Create("", 40, 70, 1, gdal.GDT_UInt16)
    mem.GetRasterBand(1).WriteArray(values)
    store = tmp_path / "plain.zarr"
    gdal.Translate(
        str(store), mem, format="Zarr", creationOptions=["FORMAT=ZARR_V3", "BLOCKSIZE=16,16"]
    )
    reference = tmp_path / "gdal.tif"
    gdal.Translate(str(reference), str(store))
    assert gdal.Open(str(reference)).GetGeoTransform(can_return_null=True) is None
    for i, (name, srcwin) in enumerate(
        [(str(store), None), (f'ZARR:"{store}"', None), (str(store), [0, 0, 40, 70])]
    ):
        out = tmp_path / f"copy-{i}.tif"
        terrio.convert(name, str(out), compress="DEFLATE", tile_size=16, srcwin=srcwin)
        copy = gdal.Open(str(out))
        assert copy.GetGeoTransform(can_return_null=True) is None, name
        np.testing.assert_array_equal(copy.ReadAsArray(), values)


@pytest.mark.parametrize("extension, driver", [("tif", "GTiff"), ("png", "PNG")])
def test_srcwin_of_an_unreferenced_image_writes_no_geotransform(gdal, tmp_path, extension, driver):
    """A window of an image without georeferencing gives a GeoTIFF without a geotransform, as
    GDAL 3.13.3's `gdal_translate -srcwin` writes, not one placing the window's corner."""
    values = (np.arange(70 * 40) % 251).astype(np.uint8).reshape(70, 40)
    mem = gdal.GetDriverByName("MEM").Create("", 40, 70, 1, gdal.GDT_Byte)
    mem.GetRasterBand(1).WriteArray(values)
    source = tmp_path / f"plain.{extension}"
    gdal.Translate(str(source), mem, format=driver)
    reference = tmp_path / "gdal.tif"
    gdal.Translate(str(reference), str(source), srcWin=[5, 10, 20, 30])
    assert gdal.Open(str(reference)).GetGeoTransform(can_return_null=True) is None
    out = tmp_path / "copy.tif"
    terrio.convert(str(source), str(out), srcwin=[5, 10, 20, 30])
    copy = gdal.Open(str(out))
    assert copy.GetGeoTransform(can_return_null=True) is None
    np.testing.assert_array_equal(copy.ReadAsArray(), values[10:40, 5:25])
