"""Tests for `terrio.rio.shutil.copy` to VRT and open-time refusal of VRT writers (issue #1616)."""

from __future__ import annotations

import math
from pathlib import Path

import numpy as np
import pytest
from affine import Affine

import terrio
import terrio.rio as rio
import terrio.rio.shutil as rio_shutil
from terrio.rio.enums import ColorInterp, MaskFlags
from terrio.rio.errors import (
    DriverCapabilityError,
    DriverRegistrationError,
    RasterioIOError,
)
from terrio.rio.io import DatasetWriter, MemoryFile
from terrio.rio.transform import from_origin
from terrio.rio.vrt import WarpedVRT


def _write_rich_source(path: Path, *, with_mask: bool = True) -> tuple[np.ndarray, np.ndarray]:
    """Creates a 2-band uint8 GeoTIFF with rich metadata and an optional dataset mask."""
    pixels = (np.arange(2 * 32 * 48).reshape(2, 32, 48) % 250).astype("uint8")
    mask = np.full((32, 48), 255, dtype="uint8")
    mask[:10, :12] = 0
    with rio.open(
        path,
        "w",
        driver="GTiff",
        width=48,
        height=32,
        count=2,
        dtype="uint8",
        crs="EPSG:32633",
        transform=from_origin(500000, 4600000, 10, 10),
        nodata=255,
    ) as dst:
        dst.write(pixels)
        dst.set_band_description(1, "elevation <class> & 'zone'")
        dst.set_band_unit(1, "m")
        dst.scales = (0.5, 1.0)
        dst.offsets = (10.0, 0.0)
        dst.update_tags(title='dem <1> & "test"', AREA_OR_POINT="Point")
        dst.update_tags(ns="SURVEY", flight="7 & 8")
        dst.update_tags(1, band_key="val <1>")
        if with_mask:
            dst.write_mask(mask)
    return pixels, mask


@pytest.mark.parametrize("pass_open", [False, True])
@pytest.mark.parametrize("driver", [None, "VRT", "vrt", " VRT "])
def test_shutil_copy_writes_vrt_preserving_metadata_and_mask(tmp_path, pass_open, driver):
    """`shutil.copy` to VRT writes a relative VRT preserving pixels, metadata, and dataset mask."""
    src_path = tmp_path / "src.tif"
    pixels, mask = _write_rich_source(src_path, with_mask=True)
    dst_path = tmp_path / "copy.vrt"

    if pass_open:
        with rio.open(src_path) as src:
            rio_shutil.copy(src, dst_path, driver=driver)
    else:
        rio_shutil.copy(src_path if driver is None else str(src_path), dst_path, driver=driver)

    xml = dst_path.read_text(encoding="utf-8")
    assert '<SourceFilename relativeToVRT="1">src.tif</SourceFilename>' in xml
    assert "<SourceBand>mask,1</SourceBand>" in xml

    with rio.open(src_path) as orig, rio.open(dst_path) as vrt:
        assert vrt.driver == "VRT"
        np.testing.assert_array_equal(vrt.read(), pixels)
        assert vrt.crs == orig.crs
        assert vrt.transform == orig.transform
        assert vrt.nodata == 255.0
        assert vrt.nodatavals == (255.0, 255.0)
        assert vrt.descriptions == ("elevation <class> & 'zone'", None)
        assert vrt.units == ("m", None)
        assert vrt.scales == (0.5, 1.0)
        assert vrt.offsets == (10.0, 0.0)
        assert vrt.colorinterp == orig.colorinterp
        assert vrt.tags()["title"] == 'dem <1> & "test"'
        assert vrt.tags()["AREA_OR_POINT"] == "Point"
        assert vrt.tags(ns="SURVEY") == {"flight": "7 & 8"}
        assert vrt.tags(1) == {"band_key": "val <1>"}
        assert vrt.mask_flag_enums == ([MaskFlags.per_dataset], [MaskFlags.per_dataset])
        np.testing.assert_array_equal(vrt.dataset_mask(), mask)


def test_shutil_copy_vrt_with_non_vrt_extension(tmp_path):
    """Explicit `driver='VRT'` writes VRT XML even when the output filename does not end in .vrt."""
    src_path = tmp_path / "src.tif"
    pixels, _ = _write_rich_source(src_path, with_mask=False)
    dst_path = tmp_path / "virtual.xml"
    rio_shutil.copy(src_path, dst_path, driver="VRT")
    with rio.open(dst_path) as vrt:
        assert vrt.driver == "VRT"
        np.testing.assert_array_equal(vrt.read(), pixels)


def test_shutil_copy_vrt_relative_and_absolute_paths(tmp_path):
    """Sources inside the VRT's directory use relative paths; sources outside use absolute paths."""
    nested_dir = tmp_path / "nested"
    nested_dir.mkdir()
    src_path = nested_dir / "tile.tif"
    pixels, _ = _write_rich_source(src_path, with_mask=False)

    # VRT in parent dir -> relative path `nested/tile.tif`
    parent_vrt = tmp_path / "parent.vrt"
    rio_shutil.copy(src_path, parent_vrt)
    assert '<SourceFilename relativeToVRT="1">nested/tile.tif</SourceFilename>' in (
        parent_vrt.read_text(encoding="utf-8")
    )

    # VRT in sibling dir -> absolute path
    sibling_dir = tmp_path / "other"
    sibling_dir.mkdir()
    sibling_vrt = sibling_dir / "sibling.vrt"
    rio_shutil.copy(src_path, sibling_vrt)
    xml = sibling_vrt.read_text(encoding="utf-8")
    assert 'relativeToVRT="0"' in xml
    assert str(src_path.resolve()) in xml

    for vrt_path in (parent_vrt, sibling_vrt):
        with rio.open(vrt_path) as ds:
            np.testing.assert_array_equal(ds.read(), pixels)


def test_shutil_copy_vrt_special_filename_chars(tmp_path):
    """Filenames with leading spaces and XML special characters round-trip through VRT."""
    src_path = tmp_path / " lead & 'tile'.tif"
    pixels, _ = _write_rich_source(src_path, with_mask=False)
    dst_path = tmp_path / "copy.vrt"
    rio_shutil.copy(src_path, dst_path)
    with rio.open(dst_path) as ds:
        np.testing.assert_array_equal(ds.read(), pixels)


def test_shutil_copy_vrt_preserves_unreferenced_raster(tmp_path):
    """An unreferenced source produces a VRT without a fake `<GeoTransform>`."""
    src_path = tmp_path / "plain.tif"
    data = np.arange(16, dtype="uint8").reshape(1, 4, 4)
    with rio.open(src_path, "w", driver="GTiff", width=4, height=4, count=1, dtype="uint8") as dst:
        dst.write(data)
    dst_path = tmp_path / "plain.vrt"
    rio_shutil.copy(src_path, dst_path)
    xml = dst_path.read_text(encoding="utf-8")
    assert "<GeoTransform>" not in xml
    assert "<SRS>" not in xml
    with rio.open(dst_path) as vrt:
        assert vrt.crs is None
        assert vrt.transform == Affine.identity()
        assert not vrt._georeferenced
        np.testing.assert_array_equal(vrt.read(), data)


def test_shutil_copy_vrt_preserves_colortable_and_nan_nodata(tmp_path):
    """Palette color tables and floating-point NaN nodata values survive VRT copies."""
    pal_path = tmp_path / "pal.tif"
    pal_data = np.array([[[0, 1], [1, 2]]], dtype="uint8")
    cmap = {0: (255, 0, 0, 255), 1: (0, 255, 0, 255), 2: (0, 0, 255, 255)}
    with rio.open(pal_path, "w", driver="GTiff", width=2, height=2, count=1, dtype="uint8") as dst:
        dst.write(pal_data)
        dst.write_colormap(1, cmap)
    pal_vrt = tmp_path / "pal.vrt"
    rio_shutil.copy(pal_path, pal_vrt)
    with rio.open(pal_vrt) as vrt:
        assert vrt.colorinterp == (ColorInterp.palette,)
        got = vrt.colormap(1)
        for k, v in cmap.items():
            assert got[k] == v
        np.testing.assert_array_equal(vrt.read(), pal_data)

    nan_path = tmp_path / "nan.tif"
    nan_data = np.array([[[1.5, np.nan], [2.5, 3.5]]], dtype="float32")
    with rio.open(
        nan_path,
        "w",
        driver="GTiff",
        width=2,
        height=2,
        count=1,
        dtype="float32",
        crs="EPSG:4326",
        transform=from_origin(0, 2, 1, 1),
        nodata=float("nan"),
    ) as dst:
        dst.write(nan_data)
    nan_vrt = tmp_path / "nan.vrt"
    rio_shutil.copy(nan_path, nan_vrt)
    with rio.open(nan_vrt) as vrt:
        assert math.isnan(vrt.nodata)
        np.testing.assert_array_equal(vrt.read(), nan_data)


def test_shutil_copy_vrt_nested_and_rgba(tmp_path):
    """RGBA alpha bands stay bands (no spurious MaskBand) and nested VRT copies work."""
    rgba_path = tmp_path / "rgba.tif"
    rgba = np.arange(4 * 8 * 8, dtype="uint8").reshape(4, 8, 8)
    with rio.open(
        rgba_path,
        "w",
        driver="GTiff",
        width=8,
        height=8,
        count=4,
        dtype="uint8",
        crs="EPSG:4326",
        transform=from_origin(0, 8, 1, 1),
    ) as dst:
        dst.write(rgba)
    vrt1 = tmp_path / "first.vrt"
    vrt2 = tmp_path / "second.vrt"
    rio_shutil.copy(rgba_path, vrt1)
    assert "<MaskBand>" not in vrt1.read_text(encoding="utf-8")
    rio_shutil.copy(vrt1, vrt2)
    with rio.open(vrt2) as ds:
        assert ds.colorinterp == (
            ColorInterp.red,
            ColorInterp.green,
            ColorInterp.blue,
            ColorInterp.alpha,
        )
        np.testing.assert_array_equal(ds.read(), rgba)


def test_shutil_copy_vrt_matches_live_rasterio_gdal(tmp_path):
    """VRTs written by `terrio.rio.shutil.copy` open cleanly in live rasterio/GDAL with parity."""
    rasterio = pytest.importorskip("rasterio")

    src_path = tmp_path / "rich.tif"
    pixels, mask = _write_rich_source(src_path, with_mask=True)
    vrt_path = tmp_path / "rich.vrt"
    rio_shutil.copy(src_path, vrt_path)

    with rio.open(vrt_path) as trio_ds, rasterio.open(vrt_path) as gdal_ds:
        np.testing.assert_array_equal(gdal_ds.read(), pixels)
        np.testing.assert_array_equal(trio_ds.read(), gdal_ds.read())
        assert gdal_ds.driver == "VRT"
        assert gdal_ds.crs.to_epsg() == 32633
        assert gdal_ds.transform == trio_ds.transform
        assert gdal_ds.nodatavals == trio_ds.nodatavals
        assert gdal_ds.descriptions == trio_ds.descriptions
        assert gdal_ds.units == trio_ds.units
        assert gdal_ds.scales == trio_ds.scales
        assert gdal_ds.offsets == trio_ds.offsets
        assert [c.name for c in gdal_ds.colorinterp] == [c.name for c in trio_ds.colorinterp]
        assert gdal_ds.tags()["title"] == trio_ds.tags()["title"]
        assert gdal_ds.tags(ns="SURVEY") == trio_ds.tags(ns="SURVEY")
        assert gdal_ds.tags(1) == trio_ds.tags(1)
        np.testing.assert_array_equal(gdal_ds.dataset_mask(), mask)
        np.testing.assert_array_equal(trio_ds.dataset_mask(), gdal_ds.dataset_mask())

    pal_path = tmp_path / "pal.tif"
    pal_data = np.array([[[0, 1], [1, 0]]], dtype="uint8")
    with rio.open(pal_path, "w", driver="GTiff", width=2, height=2, count=1, dtype="uint8") as dst:
        dst.write(pal_data)
        dst.write_colormap(1, {0: (255, 0, 0, 255), 1: (0, 255, 0, 255)})
    pal_vrt = tmp_path / "pal.vrt"
    rio_shutil.copy(pal_path, pal_vrt)
    with rio.open(pal_vrt) as trio_ds, rasterio.open(pal_vrt) as gdal_ds:
        assert gdal_ds.colormap(1)[0] == trio_ds.colormap(1)[0] == (255, 0, 0, 255)
        assert gdal_ds.colormap(1)[1] == trio_ds.colormap(1)[1] == (0, 255, 0, 255)


@pytest.mark.parametrize("mode", ["w", "w+"])
@pytest.mark.parametrize("driver", [None, "VRT", "vrt", " VRT "])
def test_open_for_writing_refuses_vrt_at_open_time(tmp_path, mode, driver):
    """`open(..., 'w'/'w+', driver='VRT')` refuses at open before writes and leaves no file."""
    out = tmp_path / "new.vrt"
    kwargs = {} if driver is None else {"driver": driver}
    step = "open"
    with pytest.raises(DriverCapabilityError, match=r"shutil\.copy.*mosaic"):
        with rio.open(out, mode, width=4, height=4, count=1, dtype="uint8", **kwargs) as dst:
            step = "write"
            dst.write(np.zeros((1, 4, 4), dtype="uint8"))
            step = "close"
    assert step == "open"
    assert not out.exists()


def test_dataset_writer_and_memoryfile_and_update_refuse_vrt_at_open(tmp_path):
    """Direct `DatasetWriter`, `MemoryFile.open`, and `r+` on an existing VRT refuse at open."""
    out = tmp_path / "direct.vrt"
    with pytest.raises(DriverCapabilityError, match=r"shutil\.copy.*mosaic"):
        DatasetWriter(out, "w", driver="VRT", width=4, height=4, count=1, dtype="uint8")
    assert not out.exists()

    with MemoryFile(ext=".vrt") as mf:
        with pytest.raises(DriverCapabilityError, match=r"shutil\.copy.*mosaic"):
            mf.open(width=4, height=4, count=1, dtype="uint8")

    src_path = tmp_path / "src.tif"
    _write_rich_source(src_path, with_mask=False)
    existing_vrt = tmp_path / "existing.vrt"
    rio_shutil.copy(src_path, existing_vrt)
    before = existing_vrt.read_bytes()
    with pytest.raises(DriverCapabilityError, match=r"shutil\.copy.*mosaic"):
        rio.open(existing_vrt, "r+")
    assert existing_vrt.read_bytes() == before


def test_shutil_copy_to_vrt_refuses_non_file_backed_sources(tmp_path):
    """In-memory and virtual datasets without a persistent file cannot be referenced by a VRT."""
    out = tmp_path / "should_not_exist.vrt"
    existing = tmp_path / "existing.vrt"
    existing.write_text("keep me", encoding="utf-8")

    with MemoryFile() as mf:
        with mf.open(driver="GTiff", width=4, height=4, count=1, dtype="uint8") as dst:
            dst.write(np.zeros((1, 4, 4), dtype="uint8"))
        with mf.open() as mem_src:
            with pytest.raises(RasterioIOError, match="MemoryFile"):
                rio_shutil.copy(mem_src, out)
            with pytest.raises(RasterioIOError, match="MemoryFile"):
                rio_shutil.copy(mem_src, existing)

    src_path = tmp_path / "src.tif"
    _write_rich_source(src_path, with_mask=False)
    with rio.open(src_path) as src:
        with WarpedVRT(src, crs="EPSG:4326") as wvrt:
            with pytest.raises(RasterioIOError, match="WarpedVRT"):
                rio_shutil.copy(wvrt, out)

    with rio.open(
        tmp_path / "unclosed.tif", "w+", driver="GTiff", width=4, height=4, count=1, dtype="uint8"
    ) as writer:
        writer.write(np.zeros((1, 4, 4), dtype="uint8"))
        with pytest.raises(RasterioIOError, match="DatasetWriter"):
            rio_shutil.copy(writer, out)

    assert not out.exists()
    assert existing.read_text(encoding="utf-8") == "keep me"


@pytest.mark.parametrize("driver", ["HDF5", "GTI", "NOT_A_DRIVER"])
def test_shutil_copy_unsupported_driver_raises_driver_registration_error(tmp_path, driver):
    """Unsupported or read-only drivers raise `DriverRegistrationError` without creating files."""
    src_path = tmp_path / "src.tif"
    _write_rich_source(src_path, with_mask=False)
    out = tmp_path / "out.dat"
    with pytest.raises(DriverRegistrationError, match=f"Unrecognized driver: {driver}"):
        rio_shutil.copy(src_path, out, driver=driver)
    assert not out.exists()


def test_terrio_mosaic_vrt_preserves_band_descriptions(tmp_path):
    """`terrio.mosaic` writing a VRT keeps source band descriptions."""
    src_path = tmp_path / "src.tif"
    _write_rich_source(src_path, with_mask=False)
    mosaic_vrt = tmp_path / "mosaic.vrt"
    terrio.mosaic([str(src_path)], str(mosaic_vrt))
    with rio.open(src_path) as a, rio.open(mosaic_vrt) as b:
        assert b.driver == "VRT"
        np.testing.assert_array_equal(a.read(), b.read())
        assert a.crs == b.crs
        assert a.transform == b.transform
        assert b.nodata == a.nodata
        assert b.descriptions == a.descriptions == ("elevation <class> & 'zone'", None)


def test_shutil_copy_vrt_rejects_xml_control_chars(tmp_path):
    """Illegal XML 1.0 control characters in metadata fail cleanly without writing a file."""
    src_path = tmp_path / "src.tif"
    _write_rich_source(src_path, with_mask=False)
    out = tmp_path / "bad.vrt"
    with rio.open(src_path) as src:
        src.structure.tags["bad"] = "val\x01ctrl"
        with pytest.raises(RasterioIOError, match="XML 1.0"):
            rio_shutil.copy(src, out)
    assert not out.exists()


def test_shutil_copy_vrt_resolves_open_relative_source_after_chdir(tmp_path, monkeypatch):
    """An open reader created from a relative path still resolves after `os.chdir`."""
    src_dir = tmp_path / "src_dir"
    src_dir.mkdir()
    other_dir = tmp_path / "other_dir"
    other_dir.mkdir()
    src_path = src_dir / "rel.tif"
    pixels, _ = _write_rich_source(src_path, with_mask=False)

    monkeypatch.chdir(src_dir)
    with rio.open("rel.tif") as src:
        monkeypatch.chdir(other_dir)
        out_vrt = other_dir / "copy.vrt"
        rio_shutil.copy(src, out_vrt)

    with rio.open(other_dir / "copy.vrt") as vrt:
        np.testing.assert_array_equal(vrt.read(), pixels)


def test_shutil_copy_vrt_resolves_relative_subdataset_paths(tmp_path, monkeypatch):
    """Relative subdataset paths become relative to the VRT directory, independent of CWD."""
    data_dir = tmp_path / "data"
    data_dir.mkdir()
    nc_path = data_dir / "temp.nc"
    pixels = np.arange(16, dtype="float32").reshape(1, 4, 4)
    terrio.Raster.from_array(pixels, (0.0, 1.0, 0.0, 4.0, 0.0, -1.0), crs="EPSG:4326").write(
        str(nc_path), driver="netCDF"
    )
    monkeypatch.chdir(tmp_path)
    rel_subdataset = 'NETCDF:"data/temp.nc":Band1'
    out_vrt = tmp_path / "sub.vrt"
    rio_shutil.copy(rel_subdataset, out_vrt)
    xml = out_vrt.read_text(encoding="utf-8")
    assert 'relativeToVRT="1"' in xml
    assert "data/temp.nc" in xml

    # Reading from another working directory must still resolve the subdataset via the VRT dir.
    other = tmp_path / "elsewhere"
    other.mkdir()
    monkeypatch.chdir(other)
    with rio.open(out_vrt) as vrt:
        np.testing.assert_array_equal(vrt.read(), pixels)


def test_open_update_refuses_other_read_only_drivers_at_open(tmp_path, monkeypatch):
    """`open(..., 'r+')` refuses any read-only driver before reading pixels into memory."""
    src_path = tmp_path / "src.tif"
    _write_rich_source(src_path, with_mask=False)
    original_load = rio.io.DatasetReader._load

    def mark_readonly(self, raster):
        original_load(self, raster)
        self.driver = "HDF5"

    monkeypatch.setattr(rio.io.DatasetReader, "_load", mark_readonly)
    with pytest.raises(DriverCapabilityError, match="Writer does not exist for driver: HDF5"):
        rio.open(src_path, "r+")


def test_non_tiff_pam_scale_offset_unit_exposed_via_default_structure(tmp_path):
    """Non-TIFF datasets carrying PAM scale/offset/unit report them through `terrio.rio`."""
    png_path = tmp_path / "img.png"
    with rio.open(png_path, "w", driver="PNG", width=4, height=4, count=1, dtype="uint8") as dst:
        dst.write(np.arange(16, dtype="uint8").reshape(1, 4, 4))
    (tmp_path / "img.png.aux.xml").write_text(
        "<PAMDataset>\n"
        '  <PAMRasterBand band="1">\n'
        "    <Description>refl</Description>\n"
        "    <UnitType>reflectance</UnitType>\n"
        "    <Offset>-0.1</Offset>\n"
        "    <Scale>0.001</Scale>\n"
        "  </PAMRasterBand>\n"
        "</PAMDataset>\n",
        encoding="utf-8",
    )
    with rio.open(png_path) as ds:
        assert ds.descriptions == ("refl",)
        assert ds.units == ("reflectance",)
        assert ds.scales == (0.001,)
        assert ds.offsets == (-0.1,)


def test_shutil_copy_vrt_preserves_leading_whitespace_description_from_pam(tmp_path):
    """Leading spaces and whitespace-only descriptions round-trip through copy VRTs."""
    png_path = tmp_path / "ws.png"
    with rio.open(png_path, "w", driver="PNG", width=4, height=4, count=2, dtype="uint8") as dst:
        dst.write(np.zeros((2, 4, 4), dtype="uint8"))
    (tmp_path / "ws.png.aux.xml").write_text(
        "<PAMDataset>\n"
        '  <PAMRasterBand band="1"><Description>  indented</Description></PAMRasterBand>\n'
        '  <PAMRasterBand band="2"><Description>   </Description></PAMRasterBand>\n'
        "</PAMDataset>\n",
        encoding="utf-8",
    )
    dst_vrt = tmp_path / "ws.vrt"
    rio_shutil.copy(png_path, dst_vrt)
    with rio.open(dst_vrt) as vrt:
        assert vrt.descriptions == ("  indented", "   ")


def test_shutil_copy_vrt_roundtrips_gcps_without_inventing_transform(tmp_path):
    """A GCP-only GeoTIFF copied to VRT restores GCPs and GCP CRS and survives a second copy."""
    from terrio.rio.control import GroundControlPoint

    gcp_tif = tmp_path / "gcp.tif"
    gcps = [
        GroundControlPoint(row=0.0, col=0.0, x=10.0, y=50.0, z=0.0),
        GroundControlPoint(row=0.0, col=8.0, x=11.0, y=50.0, z=0.0),
        GroundControlPoint(row=8.0, col=0.0, x=10.0, y=49.0, z=0.0),
    ]
    with rio.open(
        gcp_tif,
        "w",
        driver="GTiff",
        width=8,
        height=8,
        count=1,
        dtype="uint8",
        crs="EPSG:4326",
        gcps=gcps,
    ) as dst:
        dst.write(np.arange(64, dtype="uint8").reshape(1, 8, 8))

    vrt1 = tmp_path / "gcp1.vrt"
    vrt2 = tmp_path / "gcp2.vrt"
    rio_shutil.copy(gcp_tif, vrt1)
    rio_shutil.copy(vrt1, vrt2)
    for path in (vrt1, vrt2):
        with rio.open(path) as ds:
            assert not ds._georeferenced
            assert ds.crs is None
            assert ds.transform == Affine.identity()
            got_gcps, got_crs = ds.gcps
            assert len(got_gcps) == 3
            assert got_crs == rio.CRS.from_epsg(4326)
            assert [(g.col, g.row, g.x, g.y) for g in got_gcps] == [
                (0.0, 0.0, 10.0, 50.0),
                (8.0, 0.0, 11.0, 50.0),
                (0.0, 8.0, 10.0, 49.0),
            ]


def test_shutil_copy_vrt_resolves_local_vsizip_after_chdir(tmp_path, monkeypatch):
    """A local `/vsizip/relative.zip/tile.tif` source stays readable after `os.chdir`."""
    import zipfile

    zip_dir = tmp_path / "zips"
    zip_dir.mkdir()
    other_dir = tmp_path / "elsewhere"
    other_dir.mkdir()
    tile_path = tmp_path / "tile.tif"
    pixels, _ = _write_rich_source(tile_path, with_mask=False)
    archive = zip_dir / "bundle.zip"
    with zipfile.ZipFile(archive, "w") as zf:
        zf.write(tile_path, arcname="tile.tif")

    monkeypatch.chdir(zip_dir)
    out_vrt = other_dir / "from_zip.vrt"
    rio_shutil.copy("/vsizip/bundle.zip/tile.tif", out_vrt)

    monkeypatch.chdir(other_dir)
    with rio.open(out_vrt) as vrt:
        np.testing.assert_array_equal(vrt.read(), pixels)


def test_shutil_copy_vrt_refuses_complex_bands(tmp_path):
    """Complex sources fail cleanly instead of writing a VRT terrio cannot reopen."""
    cplx_tif = tmp_path / "cplx.tif"
    data = (np.arange(16, dtype="float32") + 1j * np.arange(16, dtype="float32")).reshape(1, 4, 4)
    with rio.open(
        cplx_tif, "w", driver="GTiff", width=4, height=4, count=1, dtype="complex64"
    ) as dst:
        dst.write(data)
    out_vrt = tmp_path / "cplx.vrt"
    with pytest.raises(RasterioIOError, match="complex"):
        rio_shutil.copy(cplx_tif, out_vrt)
    assert not out_vrt.exists()


def test_shutil_copy_vrt_retires_stale_destination_pam_sidecar(tmp_path):
    """Overwriting a VRT retires stale `.aux.xml` metadata; failed copies leave it intact."""
    src_path = tmp_path / "src.tif"
    _write_rich_source(src_path, with_mask=False)
    dst_vrt = tmp_path / "copy.vrt"
    sidecar = tmp_path / "copy.vrt.aux.xml"
    dst_vrt.write_text("old vrt", encoding="utf-8")
    sidecar.write_text(
        "<PAMDataset>\n"
        '  <PAMRasterBand band="1"><Description>stale description</Description></PAMRasterBand>\n'
        "</PAMDataset>\n",
        encoding="utf-8",
    )

    # A failed copy must keep both the old VRT and its sidecar untouched.
    with MemoryFile() as mf:
        with mf.open(driver="GTiff", width=4, height=4, count=1, dtype="uint8") as dst:
            dst.write(np.zeros((1, 4, 4), dtype="uint8"))
        with mf.open() as mem_src:
            with pytest.raises(RasterioIOError):
                rio_shutil.copy(mem_src, dst_vrt)
    assert dst_vrt.read_text(encoding="utf-8") == "old vrt"
    assert sidecar.exists()

    # A successful overwrite retires the stale `.aux.xml` so copied metadata is read back.
    rio_shutil.copy(src_path, dst_vrt)
    assert not sidecar.exists()
    with rio.open(dst_vrt) as vrt:
        assert vrt.descriptions == ("elevation <class> & 'zone'", None)
