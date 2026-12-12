# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT

"""Tests for hyperspectral I/O, multidim string/remote reads, and HyperCoast parity."""

from __future__ import annotations

import functools
import http.server
import json
import os
import threading
from pathlib import Path

import numpy as np
import pytest
import xarray as xr

import terrio
from terrio import hyperspectral as hs
from terrio.xarray import open_multidim


def _make_emit_nc(path: Path) -> None:
    """Create a synthetic EMIT L2A reflectance NetCDF-4/HDF5 scene."""
    h5py = pytest.importorskip("h5py")
    with h5py.File(path, "w") as f:
        f.attrs["geotransform"] = np.array([-118.2, 0.1, 0.0, 34.2, 0.0, -0.1], dtype=np.float64)
        f.attrs["spatial_ref"] = (
            'GEOGCS["WGS 84",DATUM["WGS_1984",SPHEROID["WGS 84",6378137,298.257223563]],'
            'PRIMEM["Greenwich",0],UNIT["degree",0.0174532925199433]]'
        )
        # (downtrack=2, crosstrack=2, bands=3)
        refl = np.array(
            [
                [[0.10, 0.20, 0.30], [0.40, -9999.0, 0.60]],
                [[0.70, 0.80, 0.90], [0.15, 0.25, 0.35]],
            ],
            dtype=np.float32,
        )
        ds = f.create_dataset("reflectance", data=refl, chunks=(1, 2, 3))
        ds.attrs["_FillValue"] = np.float32(-9999.0)

        sbp = f.create_group("sensor_band_parameters")
        sbp.create_dataset("wavelengths", data=np.array([450.0, 550.0, 650.0], dtype=np.float64))
        sbp.create_dataset("fwhm", data=np.array([7.4, 7.5, 7.6], dtype=np.float64))
        sbp.create_dataset("good_wavelengths", data=np.array([1, 0, 1], dtype=np.int32))

        loc = f.create_group("location")
        loc.create_dataset("glt_x", data=np.array([[0, 1, 2], [1, 2, 0]], dtype=np.int32))
        loc.create_dataset("glt_y", data=np.array([[0, 1, 1], [2, 2, 0]], dtype=np.int32))
        loc.create_dataset("lat", data=np.array([[34.15, 34.15], [34.05, 34.05]], dtype=np.float64))
        loc.create_dataset(
            "lon", data=np.array([[-118.15, -118.05], [-118.15, -118.05]], dtype=np.float64)
        )
        loc.create_dataset("elev", data=np.array([[10.0, 20.0], [30.0, -9999.0]], dtype=np.float32))


def _make_pace_nc(path: Path) -> None:
    """Create a synthetic PACE OCI L2 AOP/BGC NetCDF-4/HDF5 scene."""
    h5py = pytest.importorskip("h5py")
    with h5py.File(path, "w") as f:
        geo = f.create_group("geophysical_data")
        rrs = np.array(
            [
                [[0.01, 0.02], [0.03, 0.04]],
                [[0.05, 0.06], [-32767.0, 0.08]],
            ],
            dtype=np.float32,
        )
        ds = geo.create_dataset("Rrs", data=rrs)
        ds.attrs["_FillValue"] = np.float32(-32767.0)
        geo.create_dataset("chlor_a", data=np.array([[1.5, 2.5], [3.5, 4.5]], dtype=np.float32))

        nav = f.create_group("navigation_data")
        nav.create_dataset(
            "latitude", data=np.array([[29.0, 29.0], [28.0, 28.0]], dtype=np.float64)
        )
        nav.create_dataset(
            "longitude", data=np.array([[-90.0, -89.0], [-90.0, -89.0]], dtype=np.float64)
        )

        sbp = f.create_group("sensor_band_parameters")
        sbp.create_dataset("wavelength_3d", data=np.array([443.0, 555.0], dtype=np.float64))


def _make_neon_h5(path: Path) -> None:
    """Create a synthetic NEON AOP HDF5 scene with scalar string CRS and Map_Info."""
    h5py = pytest.importorskip("h5py")
    with h5py.File(path, "w") as f:
        site = f.create_group("SITE")
        refl = site.create_group("Reflectance")
        data = np.array(
            [
                [[1000, 2000], [3000, -9999]],
                [[5000, 6000], [7000, 8000]],
            ],
            dtype=np.int16,
        )
        ds = refl.create_dataset("Reflectance_Data", data=data)
        ds.attrs["Data_Ignore_Value"] = np.int32(-9999)
        ds.attrs["Scale_Factor"] = np.float64(10000.0)

        meta = refl.create_group("Metadata")
        spec = meta.create_group("Spectral_Data")
        spec.create_dataset("Wavelength", data=np.array([400.123, 500.456], dtype=np.float64))
        spec.create_dataset("FWHM", data=np.array([5.1, 5.2], dtype=np.float64))

        cs = meta.create_group("Coordinate_System")
        cs.create_dataset("EPSG Code", data=np.bytes_(b"32610"))
        cs.create_dataset(
            "Map_Info", data=np.bytes_(b"UTM, 1.0, 1.0, 500000.0, 4100000.0, 1.0, 1.0, 10, North")
        )


def _make_prisma_he5(path: Path) -> None:
    """Create a synthetic PRISMA L2D HDF-EOS5 scene."""
    h5py = pytest.importorskip("h5py")
    with h5py.File(path, "w") as f:
        f.attrs["Product_ULcorner_easting"] = np.float64(500000.0)
        f.attrs["Product_ULcorner_northing"] = np.float64(4100060.0)
        f.attrs["Product_LRcorner_easting"] = np.float64(500060.0)
        f.attrs["Product_LRcorner_northing"] = np.float64(4100000.0)
        f.attrs["Epsg_Code"] = np.int32(32610)
        f.attrs["List_Cw_Vnir"] = np.array([600.0, 500.0], dtype=np.float64)
        f.attrs["List_Cw_Swir"] = np.array([1500.0, 1000.0], dtype=np.float64)
        f.attrs["L2ScaleVnirMin"] = np.float64(0.0)
        f.attrs["L2ScaleVnirMax"] = np.float64(1.0)
        f.attrs["L2ScaleSwirMin"] = np.float64(0.0)
        f.attrs["L2ScaleSwirMax"] = np.float64(2.0)

        # (rows=2, bands=2, cols=2)
        vnir = np.array(
            [[[65535, 32768], [16384, 0]], [[65535, 32768], [16384, 65535]]],
            dtype=np.uint16,
        )
        swir = np.array(
            [[[65535, 32768], [32768, 65535]], [[0, 32768], [65535, 32768]]],
            dtype=np.uint16,
        )
        grp = f.create_group("HDFEOS/SWATHS/PRS_L2D_HCO/Data Fields")
        grp.create_dataset("VNIR_Cube", data=vnir)
        grp.create_dataset("SWIR_Cube", data=swir)


def _make_tanager_h5(path: Path) -> None:
    """Create a synthetic Planet Tanager HDF5 + sibling STAC item."""
    h5py = pytest.importorskip("h5py")
    with h5py.File(path, "w") as f:
        sw = f.create_group("HDFEOS/SWATHS/HYP")
        df = sw.create_group("Data Fields")
        rad = np.array(
            [
                [[1.0, 2.0], [3.0, -9999.0]],
                [[5.0, 6.0], [7.0, 8.0]],
            ],
            dtype=np.float32,
        )
        df.create_dataset("toa_radiance", data=rad)
        gf = sw.create_group("Geolocation Fields")
        gf.create_dataset("Latitude", data=np.array([[34.2, 34.2], [34.1, 34.1]], dtype=np.float64))
        gf.create_dataset(
            "Longitude", data=np.array([[-118.2, -118.1], [-118.2, -118.1]], dtype=np.float64)
        )

    stac = {
        "assets": {
            "basic_radiance_hdf5": {
                "eo:bands": [
                    {"center_wavelength": 0.45, "full_width_half_max": 0.005},
                    {"center_wavelength": 0.55, "full_width_half_max": 0.006},
                ]
            }
        }
    }
    path.with_suffix(".json").write_text(json.dumps(stac))


def test_emit_parity_with_h5py_glt_and_lazy_xarray(tmp_path: Path) -> None:
    h5py = pytest.importorskip("h5py")
    nc = tmp_path / "EMIT_L2A_RFL_001_test.nc"
    _make_emit_nc(nc)

    # Reference pure-numpy EMIT GLT orthorectification (exact HyperCoast / emit_tools math)
    with h5py.File(nc, "r") as f:
        raw_refl = f["reflectance"][:]
        glt_x = f["location/glt_x"][:]
        glt_y = f["location/glt_y"][:]
        expected = np.full(
            (glt_x.shape[0], glt_x.shape[1], raw_refl.shape[2]), np.nan, dtype=np.float32
        )
        valid = (glt_x > 0) & (glt_y > 0)
        expected[valid] = raw_refl[glt_y[valid] - 1, glt_x[valid] - 1]
        expected[expected == -9999.0] = np.nan

    assert hs.detect_sensor(nc) == "emit"
    cube = hs.open(nc)
    assert cube.sensor == "emit"
    assert cube.orthorectified is True
    assert cube.shape == (3, 2, 3)
    assert cube.wavelengths_nm == [450.0, 550.0, 650.0]
    assert cube.good_wavelengths == [True, False, True]

    got = np.transpose(cube.read(), (1, 2, 0))
    np.testing.assert_allclose(got, expected, equal_nan=True)

    # Lazy xarray.Dataset with HyperCoast conventions
    ds = hs.read_emit(nc)
    assert isinstance(ds, xr.Dataset)
    assert ds["reflectance"].dims == ("latitude", "longitude", "wavelength")
    assert "elev" in ds.coords
    assert ds.terrio.crs is not None
    assert ds.terrio.crs.to_epsg() == 4326
    np.testing.assert_allclose(ds["reflectance"].values, expected, equal_nan=True)

    # Point extraction matches orthorectified pixel
    prof = hs.extract_spectrum(cube, 34.15, -118.05)
    assert (prof["row"], prof["col"]) == (0, 1)
    np.testing.assert_allclose(prof["values"], [0.10, 0.20, 0.30], rtol=1e-6)

    # EMIT band/quality mask parity (matches numpy.unpackbits big-endian order)
    packed = np.array([[[0b0000_0101, 0b1000_0000]]], dtype=np.uint8)
    unpacked = hs.unpack_emit_band_mask(packed, out_bands=10)
    assert unpacked.shape == (1, 1, 10)
    np.testing.assert_array_equal(unpacked, np.unpackbits(packed, axis=-1)[..., :10])

    mask_cube = np.array([[[0.0, 1.0], [0.0, 0.0]]], dtype=np.float32)
    qmask = hs.build_emit_quality_mask(mask_cube, [0, 1])
    np.testing.assert_array_equal(qmask, [[True, False]])

    # Export to COG and NetCDF-4
    tif_out = tmp_path / "emit_rgb.tif"
    nc_out = tmp_path / "emit_sub.nc"
    hs.to_image(cube, tif_out, wavelengths=[650.0, 550.0, 450.0], driver="COG")
    hs.to_netcdf(cube, nc_out, wavelengths=[650.0, 450.0])
    assert terrio.open_raster(str(tif_out)).shape == (3, 2, 3)
    assert terrio.open_multidim(str(nc_out)).array("/wavelength").shape == (2,)


def test_pace_neon_prisma_tanager_parity(tmp_path: Path) -> None:
    # PACE (3-D Rrs + 2-D chlor_a)
    pace = tmp_path / "PACE_OCI.20240501.L2.OC_AOP.V2_0.nc"
    _make_pace_nc(pace)
    ds_pace = hs.read_pace(pace)
    assert ds_pace["Rrs"].dims == ("y", "x", "wavelength")
    assert "latitude" in ds_pace.coords and ds_pace.coords["latitude"].ndim == 2
    assert np.isnan(ds_pace["Rrs"].values[1, 1, 0])
    assert np.isclose(ds_pace["Rrs"].values[0, 0, 1], 0.02)

    ds_chl = hs.read_pace(pace, variable="chlor_a")
    assert ds_chl["chlor_a"].shape == (2, 2)
    assert "wavelength" not in ds_chl.coords
    assert np.isclose(ds_chl["chlor_a"].values[1, 1], 4.5)
    # Curvilinear swath cubes refuse direct GeoTIFF export rather than writing a bogus (0,0) grid.
    with pytest.raises(terrio.UnsupportedError):
        hs.read_pace(pace, as_xarray=False).to_raster()

    # NEON (HDF5 string datasets + scale/offset + valid raw range)
    neon = tmp_path / "NEON_D17_SOAP_DP3_reflectance.h5"
    _make_neon_h5(neon)
    md = terrio.open_multidim(neon)
    assert md.read_string("/SITE/Reflectance/Metadata/Coordinate_System/EPSG Code") == "32610"
    ds_neon = hs.read_neon(neon)
    assert ds_neon.terrio.crs.to_epsg() == 32610
    assert np.isclose(ds_neon["reflectance"].values[0, 0, 0], 0.1)
    assert np.isnan(ds_neon["reflectance"].values[0, 1, 1])

    # PRISMA (VNIR + SWIR merged and sorted ascending by wavelength)
    prisma = tmp_path / "PRS_L2D_STD_20240101.he5"
    _make_prisma_he5(prisma)
    cube_p = hs.read_prisma(prisma, as_xarray=False)
    assert cube_p.wavelengths_nm == [500.0, 600.0, 1000.0, 1500.0]
    arr_p = cube_p.read()
    assert np.isclose(arr_p[0, 0, 0], 16384.0 / 65535.0, atol=1e-5)
    assert np.isclose(arr_p[0, 0, 1], 0.0, atol=1e-5)
    assert np.isclose(arr_p[2, 0, 0], 32768.0 / 65535.0 * 2.0, atol=1e-5)

    # Planet Tanager (HDF5 + sibling STAC eo:bands converted um -> nm)
    tanager = tmp_path / "20240101_tanager_basic_radiance.h5"
    _make_tanager_h5(tanager)
    ds_t = hs.read_tanager(tanager)
    assert ds_t.coords["wavelength"].values.tolist() == [450.0, 550.0]
    assert np.isnan(ds_t["toa_radiance"].values[1, 1, 0])
    assert np.isclose(ds_t["toa_radiance"].values[0, 1, 1], 6.0)
    ds_t_sel = hs.read_tanager(tanager, wavelengths=[550.0])
    assert ds_t_sel.coords["wavelength"].values.tolist() == [550.0]


def test_aviris_enmap_desis_wyvern_and_remote_multidim_xarray(tmp_path: Path) -> None:
    # AVIRIS ENVI (.hdr + binary)
    raw_path = tmp_path / "ang20240101_rfl"
    hdr_path = tmp_path / "ang20240101_rfl.hdr"
    bsq = np.arange(2 * 2 * 2, dtype="<f4").reshape(2, 2, 2) + 1.0
    raw_path.write_bytes(bsq.tobytes())
    hdr_path.write_text(
        "ENVI\n"
        "samples = 2\nlines = 2\nbands = 2\nheader offset = 0\n"
        "file type = ENVI Standard\ndata type = 4\ninterleave = bsq\nbyte order = 0\n"
        "map info = {UTM, 1.0, 1.0, 500000.0, 4100000.0, 10.0, 10.0, 10, North, WGS-84}\n"
        "wavelength units = Micrometers\n"
        "wavelength = {0.45, 0.55}\n"
        "fwhm = {0.005, 0.006}\n"
        "bbl = {1, 1}\n"
        "data ignore value = -9999\n"
    )
    ds_av = hs.read_aviris(raw_path)
    assert ds_av.coords["wavelength"].values.tolist() == [450.0, 550.0]
    assert np.isclose(ds_av["reflectance"].values[0, 0, 0], 1.0)

    # EnMAP GeoTIFF + METADATA.XML
    enmap_tif = tmp_path / "ENMAP01-____L2A-DT0001_SPECTRAL_IMAGE.TIF"
    enmap_xml = tmp_path / "ENMAP01-____L2A-DT0001_METADATA.XML"
    arr = np.arange(3 * 2 * 2, dtype=np.float32).reshape(3, 2, 2) + 1.0
    terrio.Raster.from_array(
        arr, (500000.0, 30.0, 0.0, 4100000.0, 0.0, -30.0), crs="EPSG:32610"
    ).write(str(enmap_tif))
    enmap_xml.write_text(
        "<level><bandCharacterisation>"
        "<bandID><wavelengthCenterOfBand>460.0</wavelengthCenterOfBand><fwhmOfBand>6.0</fwhmOfBand></bandID>"
        "<bandID><wavelengthCenterOfBand>560.0</wavelengthCenterOfBand><fwhmOfBand>6.5</fwhmOfBand></bandID>"
        "<bandID><wavelengthCenterOfBand>660.0</wavelengthCenterOfBand><fwhmOfBand>7.0</fwhmOfBand></bandID>"
        "</bandCharacterisation></level>"
    )
    ds_en = hs.read_enmap(enmap_tif)
    assert ds_en.coords["wavelength"].values.tolist() == [460.0, 560.0, 660.0]

    # DESIS & Wyvern GeoTIFFs
    desis_tif = tmp_path / "DESIS-HSI-L2A-SPECTRAL_IMAGE.tif"
    terrio.Raster.from_array(
        np.ones((235, 2, 2), dtype=np.float32),
        (500000.0, 30.0, 0.0, 4100000.0, 0.0, -30.0),
        crs="EPSG:32610",
    ).write(str(desis_tif))
    assert hs.read_desis(desis_tif, as_xarray=False).bands == 235

    wyvern_tif = tmp_path / "wyvern_dragonette-001_scene.tif"
    terrio.Raster.from_array(
        np.ones((23, 2, 2), dtype=np.float32),
        (500000.0, 5.0, 0.0, 4100000.0, 0.0, -5.0),
        crs="EPSG:32610",
    ).write(str(wyvern_tif))
    assert hs.read_wyvern(wyvern_tif, as_xarray=False).bands == 23

    # terrio.xarray.open_multidim + xarray engine="terrio" + remote HTTP range NetCDF-4
    # Built purely with terrio (no h5py needed) so this runs in minimal CI environments too.
    nc_file = tmp_path / "enmap_export.nc"
    enmap_cube = hs.read_enmap(enmap_tif, as_xarray=False)
    enmap_cube.write_netcdf(nc_file)
    ds_grp = open_multidim(nc_file)
    assert "reflectance" in ds_grp.data_vars
    assert "wavelength" in ds_grp.coords or "wavelength" in ds_grp.data_vars
    ds_xr = xr.open_dataset(str(nc_file), engine="terrio")
    assert "reflectance" in ds_xr.data_vars

    # EMIT bit-packed mask helpers (no h5py needed)
    packed = np.array([[[0b0000_0101, 0b1000_0000]]], dtype=np.uint8)
    unpacked = hs.unpack_emit_band_mask(packed, out_bands=10)
    np.testing.assert_array_equal(unpacked, np.unpackbits(packed, axis=-1)[..., :10])
    qmask = hs.build_emit_quality_mask(
        np.array([[[0.0, 1.0], [0.0, 0.0]]], dtype=np.float32), [0, 1]
    )
    np.testing.assert_array_equal(qmask, [[True, False]])

    # Remote HTTP range-backed NetCDF-4/HDF5 read via local range-capable server
    # First verify extract_pixel / extract_point preserve NaN floats (not None),
    # to_image / to_netcdf support bbox + wavelength_range, and mismatched fwhm is rejected.
    nodata_tif = tmp_path / "wyvern_nodata.tif"
    nd_data = np.full((3, 2, 2), 0.25, dtype=np.float32)
    nd_data[1, 0, 0] = -9999.0
    terrio.Raster.from_array(
        nd_data,
        (10.0, 1.0, 0.0, 20.0, 0.0, -1.0),
        crs="EPSG:4326",
        nodata=-9999.0,
    ).write(str(nodata_tif))
    nd_cube = hs.open_hyperspectral(
        nodata_tif,
        sensor="wyvern",
        wavelengths=[500.0, 600.0, 700.0],
        fwhm=[5.0, 5.0, 5.0],
    )
    pix = nd_cube.extract_pixel(0, 0)
    assert isinstance(pix["values"][1], float) and np.isnan(pix["values"][1])
    pt = nd_cube.extract_point(19.5, 10.5)
    assert isinstance(pt["values"][1], float) and np.isnan(pt["values"][1])
    with pytest.raises(terrio.errors.InvalidArgumentError):
        hs.open_hyperspectral(
            nodata_tif,
            sensor="wyvern",
            wavelengths=[500.0, 600.0, 700.0],
            fwhm=[5.0],
        )

    sub_tif = tmp_path / "wyvern_sub.tif"
    sub_nc = tmp_path / "wyvern_sub.nc"
    hs.to_image(nd_cube, sub_tif, wavelength_range=(550.0, 750.0), bbox=(10.0, 19.0, 11.0, 20.0))
    sub_r = terrio.open_raster(str(sub_tif))
    assert sub_r.shape == (2, 1, 1)
    hs.to_netcdf(nd_cube, sub_nc, wavelength_range=(450.0, 650.0), bbox=(10.0, 19.0, 11.0, 20.0))
    sub_md = terrio.open_multidim(str(sub_nc))
    assert sub_md.array("/reflectance").shape == (2, 1, 1)
    with pytest.raises(ValueError, match="at most one"):
        hs.to_image(
            nd_cube, tmp_path / "bad.tif", wavelengths=[500.0], wavelength_range=(500.0, 600.0)
        )

    class RangeHandler(http.server.SimpleHTTPRequestHandler):
        def do_GET(self) -> None:
            file_path = tmp_path / self.path.lstrip("/")
            data = file_path.read_bytes()
            rng = self.headers.get("Range")
            if rng and rng.startswith("bytes="):
                start_s, end_s = rng[6:].split("-", 1)
                start = int(start_s)
                end = int(end_s) if end_s else len(data) - 1
                end = min(end, len(data) - 1)
                chunk = data[start : end + 1]
                self.send_response(206)
                self.send_header("Content-Range", f"bytes {start}-{end}/{len(data)}")
                self.send_header("Content-Length", str(len(chunk)))
                self.send_header("Accept-Ranges", "bytes")
                self.end_headers()
                self.wfile.write(chunk)
            else:
                self.send_response(200)
                self.send_header("Content-Length", str(len(data)))
                self.send_header("Accept-Ranges", "bytes")
                self.end_headers()
                self.wfile.write(data)

        def do_HEAD(self) -> None:
            file_path = tmp_path / self.path.lstrip("/")
            size = file_path.stat().st_size
            self.send_response(200)
            self.send_header("Content-Length", str(size))
            self.send_header("Accept-Ranges", "bytes")
            self.end_headers()

        def log_message(self, format: str, *args: object) -> None:
            return

    server = http.server.ThreadingHTTPServer(
        ("127.0.0.1", 0), functools.partial(RangeHandler, directory=str(tmp_path))
    )
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        port = server.server_address[1]
        url = f"http://127.0.0.1:{port}/{nc_file.name}"
        remote_md = terrio.open_multidim(url)
        assert remote_md.array("/reflectance").shape == (3, 2, 2)
        vals = remote_md.array("/reflectance").isel_axis(0, 0).read()
        assert vals.shape == (2, 2)
        assert np.isclose(vals[0, 0], 1.0)
    finally:
        server.shutdown()
        server.server_close()


def test_emit_quality_mask_preserves_set_flags_with_fill_values() -> None:
    """Set flags remain flagged when other selected bands contain -9999 or NaN fill."""
    flags = [0, 1, 2]
    mask = np.zeros((1, 7, 8), dtype=np.float32)
    # 0: single flag set
    mask[0, 0, 0] = 1.0
    # 1: cloud=1, cirrus=-9999 (raw _FillValue)
    mask[0, 1, 0] = 1.0
    mask[0, 1, 1] = -9999.0
    # 2: cloud=1, water=NaN (decoded fill)
    mask[0, 2, 0] = 1.0
    mask[0, 2, 2] = np.nan
    # 3: two selected flags set
    mask[0, 3, 0] = 1.0
    mask[0, 3, 2] = 1.0
    # 4: all selected bands 0 (unselected band 7 set)
    mask[0, 4, 7] = 1.0
    # 5: all selected bands raw fill -9999 (documented: False)
    mask[0, 5, flags] = -9999.0
    # 6: all selected bands NaN fill (documented: False)
    mask[0, 6, flags] = np.nan

    want = (mask[..., flags] == 1.0).any(axis=-1)
    assert np.array_equal(want, [[True, True, True, True, False, False, False]])

    got_top = terrio.build_emit_quality_mask(mask, flags)
    got_sub = hs.build_emit_quality_mask(mask, flags)
    assert got_top.dtype == np.bool_
    np.testing.assert_array_equal(got_top, want)
    np.testing.assert_array_equal(got_sub, want)


HYPERCOAST_SAMPLE_URLS: list[tuple[str, str, dict[str, object], tuple[int, int, int]]] = [
    (
        "emit",
        "https://github.com/opengeos/datasets/releases/download/netcdf/EMIT_L2A_RFL_001_20240404T161230_2409511_009.nc",
        {},
        (285, 1894, 2227),
    ),
    (
        "pace",
        "https://github.com/opengeos/datasets/releases/download/hypercoast/PACE_OCI.20240730T181157.L2.OC_AOP.V2_0.NRT.nc",
        {},
        (184, 1710, 1272),
    ),
    (
        "pace",
        "https://github.com/opengeos/datasets/releases/download/hypercoast/PACE_OCI.20240615T182549.L2.OC_BGC.V1_0_0.NRT.nc",
        {"variable": "chlor_a"},
        (1, 1710, 1272),
    ),
    (
        "neon",
        "https://github.com/opengeos/datasets/releases/download/hypercoast/NEON_D02_SERC_DP3_368000_4306000_reflectance.h5",
        {},
        (426, 1000, 1000),
    ),
    (
        "tanager",
        "https://storage.googleapis.com/open-cogs/planet-stac/release1-basic-radiance/20250514_193937_64_4001_basic_radiance.h5",
        {},
        (426, 680, 607),
    ),
    (
        "desis",
        "https://github.com/opengeos/datasets/releases/download/hypercoast/desis.tif",
        {},
        (235, 229, 332),
    ),
    (
        "wyvern",
        "https://github.com/opengeos/datasets/releases/download/hypercoast/wyvern_dragonette-001_20240608T144036_fa4c4f71.tif",
        {},
        (23, 1946, 2396),
    ),
]


@pytest.mark.skipif(
    os.environ.get("TERRIO_REAL_HYPERSPECTRAL_TESTS") != "1",
    reason="Set TERRIO_REAL_HYPERSPECTRAL_TESTS=1 to run remote HyperCoast sample URL tests",
)
@pytest.mark.parametrize(
    ("expected_sensor", "url", "kwargs", "expected_shape"), HYPERCOAST_SAMPLE_URLS
)
def test_hypercoast_notebook_sample_urls(
    expected_sensor: str,
    url: str,
    kwargs: dict[str, object],
    expected_shape: tuple[int, int, int],
) -> None:
    """Open real public HyperCoast notebook sample URLs lazily over HTTP range requests."""
    terrio.reset_network_stats()
    terrio.clear_http_cache()
    cube = hs.open(url, **kwargs)
    assert cube.sensor == expected_sensor
    assert cube.shape == expected_shape

    # Verify lazy single-pixel extraction and xarray conversion without full downloads.
    prof = cube.extract_pixel(cube.rows // 2, cube.cols // 2)
    assert len(prof["values"]) == expected_shape[0]
    ds = hs.to_xarray(cube, include_elevation=False)
    assert cube.variable in ds.data_vars
    if expected_shape[0] == 1 and not cube.wavelengths_nm:
        assert ds[cube.variable].ndim == 2
    else:
        assert ds[cube.variable].ndim == 3
        assert ds.sizes["wavelength"] == expected_shape[0]
        if cube.wavelengths_nm:
            assert len(ds.coords["wavelength"]) == expected_shape[0]
