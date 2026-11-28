# SPDX-FileCopyrightText: Copyright (c) 2024-2026 Qiusheng Wu and HyperCoast contributors
# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT

"""Pure-Rust hyperspectral data I/O for HyperCoast and scientific workflows.

Supports EMIT, PACE, NEON AOP, PRISMA, Planet Tanager, AVIRIS (ENVI and NetCDF-4),
EnMAP, DESIS, and Wyvern without requiring ``h5py``, ``h5netcdf``, ``netCDF4``,
``rasterio``, or ``rioxarray``.
"""

from __future__ import annotations

import os
from collections.abc import Sequence
from typing import Any, Literal

import numpy as np

from terrio._terrio import (
    SpectralCube,
    build_emit_quality_mask,
    open_hyperspectral,
    unpack_emit_band_mask,
)
from terrio._terrio import (
    detect_hyperspectral_sensor as detect_sensor,
)

__all__ = [
    "SpectralCube",
    "build_emit_quality_mask",
    "detect_sensor",
    "extract_spectrum",
    "open",
    "open_hyperspectral",
    "read_aviris",
    "read_desis",
    "read_emit",
    "read_enmap",
    "read_neon",
    "read_pace",
    "read_prisma",
    "read_tanager",
    "read_wyvern",
    "to_image",
    "to_netcdf",
    "to_xarray",
    "unpack_emit_band_mask",
]


def _make_lazy_backend_array(cube: SpectralCube, *, dims: Literal["yxw", "wyx", "yx"]) -> Any:
    """Wrap a SpectralCube in a lazy xarray BackendArray."""
    from terrio.hyperspectral._xarray import SpectralCubeBackendArray

    return SpectralCubeBackendArray(cube, dims)


def to_xarray(
    cube: SpectralCube,
    *,
    dims: Literal["yxw", "wyx"] = "yxw",
    lazy: bool = True,
    include_elevation: bool = True,
) -> Any:
    """Convert a :class:`SpectralCube` to an ``xarray.Dataset``.

    By default, pixel payloads stay lazy until indexed or computed, and spatial
    dimensions follow HyperCoast conventions:

    * Geographic EPSG:4326 regular grids (such as orthorectified EMIT) use
      ``("latitude", "longitude", "wavelength")`` for ``dims="yxw"``.
    * Projected regular grids (NEON, PRISMA, AVIRIS, EnMAP, DESIS, Wyvern) use
      ``("y", "x", "wavelength")``.
    * Swath cubes (PACE, Tanager basic, unorthorectified EMIT) expose 2-D
      ``latitude`` and ``longitude`` coordinates over ``("y", "x")``.

    Args:
        cube: An opened :class:`SpectralCube`.
        dims: Axis order for the primary data variable, ``"yxw"`` (HyperCoast
            default) or ``"wyx"`` (band-first).
        lazy: Keep pixel arrays lazy via an xarray ``BackendArray`` when ``True``.
        include_elevation: Include EMIT ``elev`` as a coordinate when available.

    Returns:
        xarray.Dataset: Dataset containing the cube's primary variable,
        wavelength coordinates, spectral metadata, and CRS.
    """
    import xarray as xr
    from xarray.core import indexing

    # Ensure the `.terrio` accessor is registered when attaching CRS metadata.
    import terrio.xarray  # noqa: F401

    if dims not in ("yxw", "wyx"):
        raise ValueError(f"dims must be 'yxw' or 'wyx', got {dims!r}")

    crs = cube.crs
    is_geographic = bool(
        crs
        and (
            crs.upper() in ("EPSG:4326", "OGC:CRS84")
            or ("WGS 84" in crs and "PROJCS" not in crs and "PROJCRS" not in crs)
        )
    )
    use_latlon_dims = is_geographic and cube.geo_transform is not None and not cube.has_swath_coords
    y_dim = "latitude" if use_latlon_dims else "y"
    x_dim = "longitude" if use_latlon_dims else "x"

    has_wavelength = bool(cube.wavelengths_nm) or cube.bands > 1
    if has_wavelength:
        var_dims: tuple[str, ...] = (
            (y_dim, x_dim, "wavelength") if dims == "yxw" else ("wavelength", y_dim, x_dim)
        )
    else:
        var_dims = (y_dim, x_dim)

    coords: dict[str, Any] = {}
    if cube.wavelengths_nm:
        coords["wavelength"] = ("wavelength", np.asarray(cube.wavelengths_nm, dtype=np.float64))
    if cube.fwhm_nm is not None and has_wavelength:
        coords["fwhm"] = ("wavelength", np.asarray(cube.fwhm_nm, dtype=np.float64))
    if cube.good_wavelengths is not None and has_wavelength:
        coords["good_wavelengths"] = (
            "wavelength",
            np.asarray(cube.good_wavelengths, dtype=bool),
        )

    xs = cube.x_coords()
    ys = cube.y_coords()
    if xs is not None and ys is not None:
        coords[x_dim] = (x_dim, np.asarray(xs, dtype=np.float64))
        coords[y_dim] = (y_dim, np.asarray(ys, dtype=np.float64))
    else:
        swath = cube.swath_coords()
        if swath is not None:
            lat2d, lon2d = swath
            coords["latitude"] = ((y_dim, x_dim), np.asarray(lat2d, dtype=np.float64))
            coords["longitude"] = ((y_dim, x_dim), np.asarray(lon2d, dtype=np.float64))

    if include_elevation:
        elev = cube.elevation()
        if elev is not None:
            coords["elev"] = ((y_dim, x_dim), np.asarray(elev, dtype=np.float32))

    if not has_wavelength:
        if lazy:
            backend = _make_lazy_backend_array(cube, dims="yx")
            data_var: Any = xr.Variable(var_dims, indexing.LazilyIndexedArray(backend))
        else:
            data_var = (var_dims, cube.read_band(0))
    elif lazy:
        backend = _make_lazy_backend_array(cube, dims=dims)
        data_var = xr.Variable(var_dims, indexing.LazilyIndexedArray(backend))
    else:
        arr = cube.read()
        if dims == "yxw":
            arr = np.transpose(arr, (1, 2, 0))
        data_var = (var_dims, arr)

    attrs = dict(cube.attributes) if isinstance(cube.attributes, dict) else {}
    attrs.setdefault("sensor", cube.sensor)
    attrs.setdefault("orthorectified", cube.orthorectified)
    if cube.nodata is not None:
        attrs.setdefault("_FillValue", float("nan"))

    ds = xr.Dataset({cube.variable: data_var}, coords=coords, attrs=attrs)
    if crs:
        try:
            ds = ds.terrio.write_crs(crs)
            if cube.geo_transform is not None:
                from affine import Affine

                gt = cube.geo_transform
                ds = ds.terrio.write_transform(Affine(gt[1], gt[2], gt[0], gt[4], gt[5], gt[3]))
        except Exception:
            ds.attrs["crs"] = crs
    return ds


def _read_sensor(
    filepath: str | os.PathLike[str] | bytes,
    sensor: str,
    *,
    wavelengths: Sequence[float] | None = None,
    band_wavelengths: Sequence[float] | None = None,
    fwhm: Sequence[float] | None = None,
    method: str = "nearest",
    as_xarray: bool = True,
    dims: Literal["yxw", "wyx"] = "yxw",
    lazy: bool = True,
    **kwargs: Any,
) -> Any:
    """Open a specific hyperspectral sensor and optionally return an xarray.Dataset."""
    cube = open_hyperspectral(
        filepath,
        sensor=sensor,
        wavelengths=[float(w) for w in band_wavelengths] if band_wavelengths is not None else None,
        fwhm=[float(f) for f in fwhm] if fwhm is not None else None,
        **kwargs,
    )
    if wavelengths is not None:
        cube = cube.select_wavelengths([float(w) for w in wavelengths], method=method)
    if as_xarray:
        return to_xarray(cube, dims=dims, lazy=lazy)
    return cube


def read_emit(
    filepath: str | os.PathLike[str] | bytes,
    *,
    ortho: bool = True,
    wavelengths: Sequence[float] | None = None,
    band_wavelengths: Sequence[float] | None = None,
    fwhm: Sequence[float] | None = None,
    method: str = "nearest",
    as_xarray: bool = True,
    dims: Literal["yxw", "wyx"] = "yxw",
    lazy: bool = True,
    filename: str | None = None,
) -> Any:
    """Read a NASA EMIT NetCDF-4 scene (with pure-Rust GLT orthorectification)."""
    return _read_sensor(
        filepath,
        "emit",
        ortho=ortho,
        wavelengths=wavelengths,
        band_wavelengths=band_wavelengths,
        fwhm=fwhm,
        method=method,
        as_xarray=as_xarray,
        dims=dims,
        lazy=lazy,
        filename=filename,
    )


def read_pace(
    filepath: str | os.PathLike[str] | bytes,
    *,
    variable: str | None = None,
    wavelengths: Sequence[float] | None = None,
    band_wavelengths: Sequence[float] | None = None,
    fwhm: Sequence[float] | None = None,
    method: str = "nearest",
    as_xarray: bool = True,
    dims: Literal["yxw", "wyx"] = "yxw",
    lazy: bool = True,
    filename: str | None = None,
) -> Any:
    """Read a NASA PACE OCI L2 NetCDF-4 scene (AOP or BGC)."""
    return _read_sensor(
        filepath,
        "pace",
        variable=variable,
        wavelengths=wavelengths,
        band_wavelengths=band_wavelengths,
        fwhm=fwhm,
        method=method,
        as_xarray=as_xarray,
        dims=dims,
        lazy=lazy,
        filename=filename,
    )


def read_neon(
    filepath: str | os.PathLike[str] | bytes,
    *,
    wavelengths: Sequence[float] | None = None,
    band_wavelengths: Sequence[float] | None = None,
    fwhm: Sequence[float] | None = None,
    method: str = "nearest",
    as_xarray: bool = True,
    dims: Literal["yxw", "wyx"] = "yxw",
    lazy: bool = True,
    filename: str | None = None,
) -> Any:
    """Read a NEON AOP hyperspectral HDF5 scene."""
    return _read_sensor(
        filepath,
        "neon",
        wavelengths=wavelengths,
        band_wavelengths=band_wavelengths,
        fwhm=fwhm,
        method=method,
        as_xarray=as_xarray,
        dims=dims,
        lazy=lazy,
        filename=filename,
    )


def read_prisma(
    filepath: str | os.PathLike[str] | bytes,
    *,
    wavelengths: Sequence[float] | None = None,
    band_wavelengths: Sequence[float] | None = None,
    fwhm: Sequence[float] | None = None,
    method: str = "nearest",
    as_xarray: bool = True,
    dims: Literal["yxw", "wyx"] = "yxw",
    lazy: bool = True,
    filename: str | None = None,
) -> Any:
    """Read an ASI PRISMA L2D HDF-EOS5 (``.he5``) scene."""
    return _read_sensor(
        filepath,
        "prisma",
        wavelengths=wavelengths,
        band_wavelengths=band_wavelengths,
        fwhm=fwhm,
        method=method,
        as_xarray=as_xarray,
        dims=dims,
        lazy=lazy,
        filename=filename,
    )


def read_tanager(
    filepath: str | os.PathLike[str] | bytes,
    *,
    product: str | None = None,
    stac_item_json: str | None = None,
    stac_url: str | None = None,
    wavelengths: Sequence[float] | None = None,
    band_wavelengths: Sequence[float] | None = None,
    fwhm: Sequence[float] | None = None,
    method: str = "nearest",
    as_xarray: bool = True,
    dims: Literal["yxw", "wyx"] = "yxw",
    lazy: bool = True,
    filename: str | None = None,
) -> Any:
    """Read a Planet Tanager HDF5 scene (radiance or surface reflectance).

    Args:
        filepath: Local path, remote URL, or raw bytes of the Tanager HDF5 file.
        product: Optional product variant (``"basic_radiance"``, ``"ortho_radiance"``,
            ``"basic_sr"``, or ``"ortho_sr"``).
        stac_item_json: Optional inline STAC item JSON providing ``eo:bands``.
        stac_url: Optional remote STAC item URL providing ``eo:bands``.
        wavelengths: Optional target wavelengths (in nm) to select after opening.
        band_wavelengths: Optional explicit band center wavelengths (in nm) to assign
            to the cube's bands when not present in the file or STAC metadata.
        fwhm: Optional explicit per-band FWHM values (in nm).
        method: Wavelength selection strategy (``"nearest"`` or ``"exact"``).
        as_xarray: Return an ``xarray.Dataset`` when ``True``, or a :class:`SpectralCube`.
        dims: Dimension order for xarray output (``"yxw"`` or ``"wyx"``).
        lazy: Keep pixel reads lazy when returning an ``xarray.Dataset``.
        filename: Optional filename hint when ``filepath`` is ``bytes``.
    """
    return _read_sensor(
        filepath,
        "tanager",
        product=product,
        stac_item_json=stac_item_json,
        stac_url=stac_url,
        wavelengths=wavelengths,
        band_wavelengths=band_wavelengths,
        fwhm=fwhm,
        method=method,
        as_xarray=as_xarray,
        dims=dims,
        lazy=lazy,
        filename=filename,
    )


def read_aviris(
    filepath: str | os.PathLike[str] | bytes,
    *,
    variable: str | None = None,
    group: str | None = None,
    wavelengths: Sequence[float] | None = None,
    band_wavelengths: Sequence[float] | None = None,
    fwhm: Sequence[float] | None = None,
    method: str = "nearest",
    as_xarray: bool = True,
    dims: Literal["yxw", "wyx"] = "yxw",
    lazy: bool = True,
    filename: str | None = None,
) -> Any:
    """Read an AVIRIS Classic/NG ENVI dataset or AVIRIS-3/5 NetCDF-4 scene."""
    return _read_sensor(
        filepath,
        "aviris",
        variable=variable,
        group=group,
        wavelengths=wavelengths,
        band_wavelengths=band_wavelengths,
        fwhm=fwhm,
        method=method,
        as_xarray=as_xarray,
        dims=dims,
        lazy=lazy,
        filename=filename,
    )


def read_enmap(
    filepath: str | os.PathLike[str] | bytes,
    *,
    metadata_xml: str | None = None,
    wavelengths: Sequence[float] | None = None,
    band_wavelengths: Sequence[float] | None = None,
    fwhm: Sequence[float] | None = None,
    method: str = "nearest",
    as_xarray: bool = True,
    dims: Literal["yxw", "wyx"] = "yxw",
    lazy: bool = True,
    filename: str | None = None,
) -> Any:
    """Read a DLR EnMAP GeoTIFF scene with its companion ``*METADATA.xml``."""
    return _read_sensor(
        filepath,
        "enmap",
        metadata_xml=metadata_xml,
        wavelengths=wavelengths,
        band_wavelengths=band_wavelengths,
        fwhm=fwhm,
        method=method,
        as_xarray=as_xarray,
        dims=dims,
        lazy=lazy,
        filename=filename,
    )


def read_desis(
    filepath: str | os.PathLike[str] | bytes,
    *,
    wavelengths: Sequence[float] | None = None,
    band_wavelengths: Sequence[float] | None = None,
    fwhm: Sequence[float] | None = None,
    method: str = "nearest",
    as_xarray: bool = True,
    dims: Literal["yxw", "wyx"] = "yxw",
    lazy: bool = True,
    filename: str | None = None,
) -> Any:
    """Read a DLR DESIS GeoTIFF scene."""
    return _read_sensor(
        filepath,
        "desis",
        wavelengths=wavelengths,
        band_wavelengths=band_wavelengths,
        fwhm=fwhm,
        method=method,
        as_xarray=as_xarray,
        dims=dims,
        lazy=lazy,
        filename=filename,
    )


def read_wyvern(
    filepath: str | os.PathLike[str] | bytes,
    *,
    wavelengths: Sequence[float] | None = None,
    band_wavelengths: Sequence[float] | None = None,
    fwhm: Sequence[float] | None = None,
    method: str = "nearest",
    as_xarray: bool = True,
    dims: Literal["yxw", "wyx"] = "yxw",
    lazy: bool = True,
    filename: str | None = None,
) -> Any:
    """Read a Wyvern Dragonette GeoTIFF scene."""
    return _read_sensor(
        filepath,
        "wyvern",
        wavelengths=wavelengths,
        band_wavelengths=band_wavelengths,
        fwhm=fwhm,
        method=method,
        as_xarray=as_xarray,
        dims=dims,
        lazy=lazy,
        filename=filename,
    )


def _subset_cube(
    cube: SpectralCube,
    *,
    wavelengths: Sequence[float] | None = None,
    wavelength_range: tuple[float, float] | None = None,
    bbox: tuple[float, float, float, float] | None = None,
    method: str = "nearest",
) -> SpectralCube:
    """Apply optional spatial bbox crop and spectral selection to a SpectralCube."""
    if wavelengths is not None and wavelength_range is not None:
        raise ValueError("Specify at most one of 'wavelengths' and 'wavelength_range'")
    target = cube
    if bbox is not None:
        xmin, ymin, xmax, ymax = bbox
        target = target.crop_bbox(float(xmin), float(ymin), float(xmax), float(ymax))
    if wavelengths is not None:
        target = target.select_wavelengths([float(w) for w in wavelengths], method=method)
    elif wavelength_range is not None:
        target = target.select_wavelength_range(
            float(wavelength_range[0]), float(wavelength_range[1])
        )
    return target


def extract_spectrum(
    cube: SpectralCube,
    lat: float,
    lon: float,
    *,
    wavelengths: Sequence[float] | None = None,
    method: str = "nearest",
) -> dict[str, Any]:
    """Extract the spectral signature at WGS 84 ``(lat, lon)`` from a :class:`SpectralCube`.

    Args:
        cube: An opened :class:`SpectralCube`.
        lat: Latitude in WGS 84 degrees.
        lon: Longitude in WGS 84 degrees.
        wavelengths: Optional subset of center wavelengths in nanometers.
        method: Wavelength matching method (``"nearest"`` or ``"exact"``).

    Returns:
        dict: Dictionary with ``wavelengths_nm``, ``values``, ``row``, ``col``,
        ``latitude``, and ``longitude``.
    """
    target = _subset_cube(cube, wavelengths=wavelengths, method=method)
    return target.extract_point(lat, lon)


def to_image(
    cube: SpectralCube,
    output: str | os.PathLike[str],
    *,
    wavelengths: Sequence[float] | None = None,
    wavelength_range: tuple[float, float] | None = None,
    bbox: tuple[float, float, float, float] | None = None,
    method: str = "nearest",
    driver: str | None = None,
    compress: str | None = None,
) -> None:
    """Write a :class:`SpectralCube` (or selected subset) to a GeoTIFF/COG.

    Args:
        cube: An opened :class:`SpectralCube`.
        output: Destination raster file path (for example ``"rgb.tif"``).
        wavelengths: Optional subset of center wavelengths in nanometers.
        wavelength_range: Optional inclusive ``(min_nm, max_nm)`` wavelength window.
        bbox: Optional ``(xmin, ymin, xmax, ymax)`` spatial crop in the cube's CRS.
        method: Wavelength matching method (``"nearest"`` or ``"exact"``).
        driver: Optional output raster driver (for example ``"GTiff"`` or ``"COG"``).
        compress: Optional GeoTIFF compression (for example ``"DEFLATE"`` or ``"LZW"``).
    """
    target = _subset_cube(
        cube,
        wavelengths=wavelengths,
        wavelength_range=wavelength_range,
        bbox=bbox,
        method=method,
    )
    target.write_raster(output, driver=driver, compress=compress)


def to_netcdf(
    cube: SpectralCube,
    output: str | os.PathLike[str],
    *,
    wavelengths: Sequence[float] | None = None,
    wavelength_range: tuple[float, float] | None = None,
    bbox: tuple[float, float, float, float] | None = None,
    method: str = "nearest",
) -> None:
    """Write a :class:`SpectralCube` (or selected subset) to a NetCDF-4 file.

    Args:
        cube: An opened :class:`SpectralCube`.
        output: Destination ``.nc`` path (must not already exist).
        wavelengths: Optional subset of center wavelengths in nanometers.
        wavelength_range: Optional inclusive ``(min_nm, max_nm)`` wavelength window.
        bbox: Optional ``(xmin, ymin, xmax, ymax)`` spatial crop in the cube's CRS.
        method: Wavelength matching method (``"nearest"`` or ``"exact"``).
    """
    target = _subset_cube(
        cube,
        wavelengths=wavelengths,
        wavelength_range=wavelength_range,
        bbox=bbox,
        method=method,
    )
    target.write_netcdf(output)


open = open_hyperspectral
