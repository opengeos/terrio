"""Writes the HDF5 filter fixtures under `crates/terrio/tests/data/netcdf_filters`.

Usage:
    python scripts/make_netcdf_filter_fixtures.py

Both files are netCDF-4 shaped HDF5 files written with h5py: an unlimited `time` dimension scale
and an Int32 `value` array attached to it, with netCDF-C bookkeeping attributes (`_NCProperties`,
`_Netcdf4Dimid`) and a `units` attribute. `lossless.nc` stores `value` with shuffle, Fletcher-32
and DEFLATE level 4. `zstd.nc` starts as an LZF copy whose filter pipeline message is patched to
the mandatory Zstandard filter (32015), which Terrio's update backend cannot encode, so the test
needs no HDF5 filter plugin. `string_variable.nc` is an unfiltered copy with an added
one-character string variable `label` on `time`, a payload incremental updates refuse.
`fill_type_mismatch.nc` has an Int16 `value` whose `_FillValue` attribute is stored as Int32.
Needs h5py and numpy.
"""

from __future__ import annotations

from pathlib import Path

import h5py
import numpy as np

OUT = (
    Path(__file__).resolve().parent.parent
    / "crates"
    / "terrio"
    / "tests"
    / "data"
    / "netcdf_filters"
)


def make(path: Path, **filters) -> None:
    """Writes a small netCDF-4 shaped file whose `value` array uses the given h5py filters.

    Args:
        path: Destination file.
        **filters: Dataset creation keywords passed to `h5py.Group.create_dataset`.
    """
    with h5py.File(path, "w", libver="earliest") as file:
        file.attrs["_NCProperties"] = np.bytes_("version=2,netcdf=4.9.2,hdf5=1.14.6")
        file.attrs["title"] = np.bytes_("filters")
        time = file.create_dataset(
            "time", data=np.arange(4, dtype="i4"), maxshape=(None,), chunks=(2,)
        )
        time.make_scale("time")
        time.attrs["_Netcdf4Dimid"] = np.int32(0)
        value = file.create_dataset(
            "value",
            data=np.arange(4, dtype="i4") * 10,
            maxshape=(None,),
            chunks=(2,),
            **filters,
        )
        value.dims[0].attach_scale(time)
        value.attrs["units"] = np.bytes_("m")


def patch_lzf_to_zstd(path: Path) -> None:
    """Rewrites the only LZF filter pipeline entry of `path` as a mandatory Zstandard filter.

    Args:
        path: An HDF5 file written by `make` with `compression="lzf"`.
    """
    data = bytearray(path.read_bytes())
    name = data.find(b"lzf")
    # Filter id 32000, name length 8, flags 1 (optional), three client values.
    assert data[name - 8 : name] == bytes.fromhex("007d080001000300")
    data[name - 8 : name] = bytes.fromhex("0f7d080000000300")
    data[name : name + 8] = b"zstd\0\0\0\0"
    assert b"lzf" not in data
    path.write_bytes(bytes(data))


def add_string_variable(path: Path) -> None:
    """Adds a fixed-length string variable `label` attached to the `time` scale of `path`.

    Args:
        path: An HDF5 file written by `make`.
    """
    with h5py.File(path, "a") as file:
        label = file.create_dataset(
            "label", data=np.array([b"a", b"b", b"c", b"d"], dtype="S1")
        )
        label.dims[0].attach_scale(file["time"])


def write_fill_type_mismatch(path: Path) -> None:
    """Writes an Int16 `value` whose `_FillValue` attribute is stored as Int32, as netCDF-C permits.

    Args:
        path: Destination file.
    """
    with h5py.File(path, "w", libver="earliest") as file:
        time = file.create_dataset("time", data=np.arange(2, dtype="i4"))
        time.make_scale("time")
        value = file.create_dataset(
            "value", data=np.array([1, -999], dtype="i2"), fillvalue=-999
        )
        value.dims[0].attach_scale(time)
        value.attrs["_FillValue"] = np.int32(-999)


def main() -> None:
    """Writes both fixtures."""
    OUT.mkdir(parents=True, exist_ok=True)
    make(
        OUT / "lossless.nc",
        shuffle=True,
        fletcher32=True,
        compression="gzip",
        compression_opts=4,
    )
    make(OUT / "zstd.nc", compression="lzf")
    patch_lzf_to_zstd(OUT / "zstd.nc")
    make(OUT / "string_variable.nc")
    write_fill_type_mismatch(OUT / "fill_type_mismatch.nc")
    add_string_variable(OUT / "string_variable.nc")


if __name__ == "__main__":
    main()
