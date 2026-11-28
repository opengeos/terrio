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
from numpy.typing import NDArray

from terrio._terrio import (
    SpectralCube,
    build_emit_quality_mask,
    unpack_emit_band_mask,
)
from terrio._terrio import (
    detect_hyperspectral_sensor as detect_sensor,
)
from terrio._terrio import (
    open_hyperspectral as open,
)

__all__ = [
    "SpectralCube",
    "build_emit_quality_mask",
    "detect_sensor",
    "extract_spectrum",
    "open",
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


def _make_lazy_backend_array(cube: SpectralCube, *, dims: Literal["yxw", "wyx"]) -> Any:
    """Wrap a SpectralCube in a lazy xarray BackendArray."""
    from xarray.backends.common import BackendArray
    from xarray.core import indexing

    class _SpectralCubeBackendArray(BackendArray):
        def __init__(self, inner: SpectralCube, dim_order: Literal["yxw", "wyx"]) -> None:
            self._cube = inner
            self._dim_order = dim_order
            b, r, c = inner.shape
            self.shape = (r, c, b) if dim_order == "yxw" else (b, r, c)
            self.dtype = np.dtype("float32")

        def _raw_indexing_method(self, key: tuple[Any, ...]) -> NDArray[np.float32]:
            if self._dim_order == "yxw":
                y_key, x_key, w_key = key
            else:
                w_key, y_key, x_key = key

            b_total, r_total, c_total = self._cube.shape

            # Resolve band indices lazily so only requested wavelengths are read/orthorectified.
            w_scalar = isinstance(w_key, (int, np.integer))
            if w_scalar:
                w_idx = int(w_key)
                if w_idx < 0:
                    w_idx += b_total
                band_indices = [w_idx]
            elif isinstance(w_key, slice):
                band_indices = list(range(*w_key.indices(b_total)))
            else:
                band_indices = [
                    int(i) + (b_total if int(i) < 0 else 0) for i in np.asarray(w_key).ravel()
                ]

            if not band_indices:
                empty_shape: list[int] = []
                if self._dim_order == "yxw":
                    for dim_len, k in ((r_total, y_key), (c_total, x_key)):
                        if not isinstance(k, (int, np.integer)):
                            empty_shape.append(len(np.arange(dim_len)[k]))
                    if not w_scalar:
                        empty_shape.append(0)
                else:
                    if not w_scalar:
                        empty_shape.append(0)
                    for dim_len, k in ((r_total, y_key), (c_total, x_key)):
                        if not isinstance(k, (int, np.integer)):
                            empty_shape.append(len(np.arange(dim_len)[k]))
                return np.empty(tuple(empty_shape), dtype=np.float32)

            if band_indices == list(range(b_total)):
                sub_cube = self._cube
            else:
                sub_cube = self._cube.select_band_indices(band_indices)

            # Fast path when reading a single pixel.
            if isinstance(y_key, (int, np.integer)) and isinstance(x_key, (int, np.integer)):
                r_idx = int(y_key) + (r_total if int(y_key) < 0 else 0)
                c_idx = int(x_key) + (c_total if int(x_key) < 0 else 0)
                prof = sub_cube.extract_pixel(r_idx, c_idx)
                arr = np.asarray(prof["values"], dtype=np.float32)
                return arr[0] if w_scalar else arr

            # Read selected bands (shape: (b_sel, rows, cols)).
            data = sub_cube.read()
            if self._dim_order == "yxw":
                data = np.transpose(data, (1, 2, 0))
                w_post: Any = 0 if w_scalar else slice(None)
                return np.asarray(data[y_key, x_key, w_post], dtype=np.float32)
            w_post = 0 if w_scalar else slice(None)
            return np.asarray(data[w_post, y_key, x_key], dtype=np.float32)

        def __getitem__(self, key: Any) -> NDArray[np.float32]:
            return indexing.explicit_indexing_adapter(
                key,
                self.shape,
                indexing.IndexingSupport.BASIC,
                self._raw_indexing_method,
            )

    return _SpectralCubeBackendArray(cube, dims)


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
            or "WGS 84" in crs
            and "PROJCS" not in crs
            and "PROJCRS" not in crs
        )
    )
    use_latlon_dims = is_geographic and cube.geo_transform is not None and not cube.has_swath_coords
    y_dim = "latitude" if use_latlon_dims else "y"
    x_dim = "longitude" if use_latlon_dims else "x"

    var_dims = (y_dim, x_dim, "wavelength") if dims == "yxw" else ("wavelength", y_dim, x_dim)

    coords: dict[str, Any] = {
        "wavelength": ("wavelength", np.asarray(cube.wavelengths_nm, dtype=np.float64)),
    }
    if cube.fwhm_nm is not None:
        coords["fwhm"] = ("wavelength", np.asarray(cube.fwhm_nm, dtype=np.float64))
    if cube.good_wavelengths is not None:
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

    if lazy:
        backend = _make_lazy_backend_array(cube, dims=dims)
        data_var: Any = xr.Variable(var_dims, indexing.LazilyIndexedArray(backend))
    else:
        arr = cube.read()
        if dims == "yxw":
            arr = np.transpose(arr, (1, 2, 0))
        data_var = (var_dims, arr)

    attrs = dict(cube.attributes) if isinstance(cube.attributes, dict) else {}
    attrs.setdefault("sensor", cube.sensor)
    attrs.setdefault("orthorectified", cube.orthorectified)
    if cube.nodata is not None:
        attrs.setdefault("_FillValue", cube.nodata)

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
    method: str = "nearest",
    as_xarray: bool = True,
    dims: Literal["yxw", "wyx"] = "yxw",
    lazy: bool = True,
    **kwargs: Any,
) -> Any:
    """Open a specific hyperspectral sensor and optionally return an xarray.Dataset."""
    cube = open(filepath, sensor=sensor, **kwargs)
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
    fwhm: Sequence[float] | None = None,
    select_wavelengths: Sequence[float] | None = None,
    method: str = "nearest",
    as_xarray: bool = True,
    dims: Literal["yxw", "wyx"] = "yxw",
    lazy: bool = True,
    filename: str | None = None,
) -> Any:
    """Read a Planet Tanager HDF5 scene (radiance or surface reflectance)."""
    return (
        _read_sensor(
            filepath,
            "tanager",
            product=product,
            stac_item_json=stac_item_json,
            stac_url=stac_url,
            wavelengths=[float(w) for w in wavelengths] if wavelengths is not None else None,
            fwhm=[float(f) for f in fwhm] if fwhm is not None else None,
            as_xarray=as_xarray,
            dims=dims,
            lazy=lazy,
            filename=filename,
        )
        if select_wavelengths is None
        else _read_sensor_with_selection(
            filepath,
            "tanager",
            select_wavelengths=select_wavelengths,
            method=method,
            as_xarray=as_xarray,
            dims=dims,
            lazy=lazy,
            product=product,
            stac_item_json=stac_item_json,
            stac_url=stac_url,
            wavelengths=[float(w) for w in wavelengths] if wavelengths is not None else None,
            fwhm=[float(f) for f in fwhm] if fwhm is not None else None,
            filename=filename,
        )
    )


def _read_sensor_with_selection(
    filepath: str | os.PathLike[str] | bytes,
    sensor: str,
    *,
    select_wavelengths: Sequence[float],
    method: str = "nearest",
    as_xarray: bool = True,
    dims: Literal["yxw", "wyx"] = "yxw",
    lazy: bool = True,
    **kwargs: Any,
) -> Any:
    cube = open(filepath, sensor=sensor, **kwargs)
    cube = cube.select_wavelengths([float(w) for w in select_wavelengths], method=method)
    return to_xarray(cube, dims=dims, lazy=lazy) if as_xarray else cube


def read_aviris(
    filepath: str | os.PathLike[str] | bytes,
    *,
    variable: str | None = None,
    group: str | None = None,
    wavelengths: Sequence[float] | None = None,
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
        method=method,
        as_xarray=as_xarray,
        dims=dims,
        lazy=lazy,
        filename=filename,
    )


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
    target = (
        cube.select_wavelengths([float(w) for w in wavelengths], method=method)
        if wavelengths is not None
        else cube
    )
    return target.extract_point(lat, lon)


def to_image(
    cube: SpectralCube,
    output: str | os.PathLike[str],
    *,
    wavelengths: Sequence[float] | None = None,
    method: str = "nearest",
    driver: str | None = None,
    compress: str | None = None,
) -> None:
    """Write a :class:`SpectralCube` (or selected wavelengths) to a GeoTIFF/COG.

    Args:
        cube: An opened :class:`SpectralCube`.
        output: Destination raster file path (for example ``"rgb.tif"``).
        wavelengths: Optional subset of center wavelengths in nanometers.
        method: Wavelength matching method (``"nearest"`` or ``"exact"``).
        driver: Optional output raster driver (for example ``"GTiff"`` or ``"COG"``).
        compress: Optional GeoTIFF compression (for example ``"DEFLATE"`` or ``"LZW"``).
    """
    target = (
        cube.select_wavelengths([float(w) for w in wavelengths], method=method)
        if wavelengths is not None
        else cube
    )
    target.write_raster(output, driver=driver, compress=compress)


def to_netcdf(
    cube: SpectralCube,
    output: str | os.PathLike[str],
    *,
    wavelengths: Sequence[float] | None = None,
    method: str = "nearest",
) -> None:
    """Write a :class:`SpectralCube` (or selected wavelengths) to a NetCDF-4 file.

    Args:
        cube: An opened :class:`SpectralCube`.
        output: Destination ``.nc`` path (must not already exist).
        wavelengths: Optional subset of center wavelengths in nanometers.
        method: Wavelength matching method (``"nearest"`` or ``"exact"``).
    """
    target = (
        cube.select_wavelengths([float(w) for w in wavelengths], method=method)
        if wavelengths is not None
        else cube
    )
    target.write_netcdf(output)
