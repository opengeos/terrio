#!/usr/bin/env python3
# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT
"""Compare exact 64-bit integer nodata round trips against GDAL 3.13.3 and raw metadata.

Covers signed and unsigned 64-bit values whose float64 projections collide with an
adjacent valid integer: ``-9223372036854775806`` (``NC_FILL_INT64``),
``18446744073709551614`` (``NC_FILL_UINT64``), and ``±(2^53 + 1)``.

For every compared case, raw persisted metadata (TIFF ``GDAL_NODATA`` tag 42113 ASCII;
Zarr v2 ``.zarray`` and v3 ``zarr.json`` integer ``fill_value``) and GDAL's independent
typed nodata/pixel/mask readings (``GetNoDataValueAsInt64``/``GetNoDataValueAsUInt64``,
``ReadAsArray``, and ``GetMaskBand().ReadAsArray()``) are verified separately.

Paths that GDAL 3.13.3 cannot represent or author (Zarr ``UInt64 > i64::MAX``, which
GDAL 3.13.3 saturates to ``i64::MAX``; netCDF when the GDAL ``netCDF`` driver is
absent) are reported as ``not compared`` rather than silently skipped.
"""

from __future__ import annotations

import argparse
import json
import struct
import subprocess
import sys
import tempfile
from pathlib import Path

import numpy as np
from osgeo import gdal

gdal.UseExceptions()

CASES = [
    ("nc_fill_i64", "int64", -9_223_372_036_854_775_806, -(1 << 63)),
    ("nc_fill_u64", "uint64", 18_446_744_073_709_551_614, (1 << 64) - 1),
    ("pos_2p53_plus_1_i64", "int64", (1 << 53) + 1, 1 << 53),
    ("neg_2p53_plus_1_i64", "int64", -((1 << 53) + 1), -(1 << 53)),
    ("pos_2p53_plus_1_u64", "uint64", (1 << 53) + 1, 1 << 53),
]
I64_MAX = (1 << 63) - 1
TIFF_TAG_GDAL_NODATA = 42113
TIFF_TYPE_ASCII = 2
EXPECTED_MASK = np.array([[0, 255, 0, 255]], dtype=np.uint8)


def read_tiff_gdal_nodata_tag(path: Path) -> str | None:
    """Parse TIFF tag 42113 (GDAL_NODATA) ASCII string directly from a TIFF/BigTIFF file."""
    data = path.read_bytes()
    if len(data) < 8:
        raise ValueError(f"{path}: truncated TIFF header")
    endian_mark = data[:2]
    if endian_mark == b"II":
        endian = "<"
    elif endian_mark == b"MM":
        endian = ">"
    else:
        raise ValueError(f"{path}: invalid TIFF byte order {endian_mark!r}")
    version = struct.unpack(f"{endian}H", data[2:4])[0]
    if version == 42:
        ifd_offset = struct.unpack(f"{endian}I", data[4:8])[0]
        count = struct.unpack(f"{endian}H", data[ifd_offset : ifd_offset + 2])[0]
        pos = ifd_offset + 2
        for _ in range(count):
            tag, ftype, nvals = struct.unpack(f"{endian}HHI", data[pos : pos + 8])
            val_bytes = data[pos + 8 : pos + 12]
            pos += 12
            if tag == TIFF_TAG_GDAL_NODATA:
                if ftype != TIFF_TYPE_ASCII:
                    raise ValueError(f"{path}: GDAL_NODATA tag type {ftype} != ASCII")
                if nvals <= 4:
                    raw = val_bytes[:nvals]
                else:
                    off = struct.unpack(f"{endian}I", val_bytes)[0]
                    raw = data[off : off + nvals]
                return raw.rstrip(b"\x00").decode("ascii")
        return None
    if version == 43:
        ifd_offset = struct.unpack(f"{endian}Q", data[8:16])[0]
        count = struct.unpack(f"{endian}Q", data[ifd_offset : ifd_offset + 8])[0]
        pos = ifd_offset + 8
        for _ in range(count):
            tag, ftype, nvals = struct.unpack(f"{endian}HHQ", data[pos : pos + 12])
            val_bytes = data[pos + 12 : pos + 20]
            pos += 20
            if tag == TIFF_TAG_GDAL_NODATA:
                if ftype != TIFF_TYPE_ASCII:
                    raise ValueError(f"{path}: GDAL_NODATA tag type {ftype} != ASCII")
                if nvals <= 8:
                    raw = val_bytes[:nvals]
                else:
                    off = struct.unpack(f"{endian}Q", val_bytes)[0]
                    raw = data[off : off + nvals]
                return raw.rstrip(b"\x00").decode("ascii")
        return None
    raise ValueError(f"{path}: unsupported TIFF version {version}")


def read_zarr_raw_fill_value(store: Path, v3: bool) -> object:
    """Read the raw JSON fill_value from a Zarr v2 (.zarray) or v3 (zarr.json) data array."""
    filename = "zarr.json" if v3 else ".zarray"
    preferred = store / store.stem / filename
    candidates = [preferred] if preferred.is_file() else []
    candidates.extend(p for p in sorted(store.rglob(filename)) if p != preferred)
    for meta_path in candidates:
        meta = json.loads(meta_path.read_text())
        if v3 and meta.get("node_type") != "array":
            continue
        if meta_path.parent.name in ("X", "Y", "spatial_ref"):
            continue
        return meta.get("fill_value")
    raise FileNotFoundError(f"{store}: no Zarr {'v3' if v3 else 'v2'} data array metadata found")


def gdal_dtype(dtype_name: str) -> int:
    return gdal.GDT_Int64 if dtype_name == "int64" else gdal.GDT_UInt64


def expected_pixels(dtype_name: str, nodata: int, adjacent: int) -> np.ndarray:
    return np.array([[nodata, adjacent, nodata, 10]], dtype=dtype_name)


def write_gdal_dataset(driver_name: str, path: Path, dtype_name: str, nodata: int, adjacent: int, options: list[str]) -> None:
    drv = gdal.GetDriverByName(driver_name)
    if drv is None:
        raise RuntimeError(f"GDAL driver {driver_name!r} is not available")
    ds = drv.Create(str(path), 4, 1, 1, gdal_dtype(dtype_name), options=options)
    band = ds.GetRasterBand(1)
    if dtype_name == "int64":
        band.SetNoDataValueAsInt64(nodata)
    else:
        band.SetNoDataValueAsUInt64(nodata)
    band.WriteArray(expected_pixels(dtype_name, nodata, adjacent))
    ds = None


def run_terrio_convert(terrio: str, src: Path, dst: Path, fmt: str | None = None, co: list[str] = ()) -> str | None:
    cmd = [terrio, "convert", str(src), str(dst)]
    if fmt:
        cmd += ["-f", fmt]
    for opt in co:
        cmd += ["--co", opt]
    proc = subprocess.run(cmd, capture_output=True, text=True, check=False)
    if proc.returncode != 0:
        lines = (proc.stderr or proc.stdout).strip().splitlines()
        return lines[-1] if lines else f"exit status {proc.returncode}"
    return None


def verify_gdal_dataset(path: Path, dtype_name: str, nodata: int, adjacent: int) -> list[str]:
    diffs: list[str] = []
    ds = gdal.Open(str(path))
    band = ds.GetRasterBand(1)
    if band.DataType != gdal_dtype(dtype_name):
        diffs.append(f"GDAL dtype {gdal.GetDataTypeName(band.DataType)} != {dtype_name}")
    got_nd = band.GetNoDataValueAsInt64() if dtype_name == "int64" else band.GetNoDataValueAsUInt64()
    if got_nd != nodata:
        diffs.append(f"GDAL nodata {got_nd} != {nodata}")
    got_arr = band.ReadAsArray()
    exp_arr = expected_pixels(dtype_name, nodata, adjacent)
    if not np.array_equal(got_arr, exp_arr):
        diffs.append(f"GDAL pixels {got_arr.tolist()} != {exp_arr.tolist()}")
    got_mask = band.GetMaskBand().ReadAsArray()
    if not np.array_equal(got_mask, EXPECTED_MASK):
        diffs.append(f"GDAL mask {got_mask.tolist()} != {EXPECTED_MASK.tolist()}")
    ds = None
    return diffs


def check_geotiff_and_cog(terrio: str, work: Path) -> list[dict]:
    results = []
    for label, dtype_name, nodata, adjacent in CASES:
        assert float(nodata) == float(adjacent), f"{label}: test case must collide in f64"
        src = work / f"src_{label}.tif"
        write_gdal_dataset("GTiff", src, dtype_name, nodata, adjacent, [])
        src_diffs = verify_gdal_dataset(src, dtype_name, nodata, adjacent)
        if src_diffs or read_tiff_gdal_nodata_tag(src) != str(nodata):
            results.append(
                {
                    "group": "GTiff",
                    "name": f"GTiff source {label}",
                    "status": "differs",
                    "detail": "; ".join(src_diffs or [f"source tag {read_tiff_gdal_nodata_tag(src)!r}"]),
                }
            )
            continue

        for group, fmt, ext in [("GTiff", "GTiff", "tif"), ("COG", "COG", "cog.tif")]:
            out = work / f"terrio_{label}.{ext}"
            err = run_terrio_convert(terrio, src, out, fmt=fmt)
            if err:
                results.append({"group": group, "name": f"GTiff -> {group} {label}", "status": "differs", "detail": err})
                continue
            diffs = []
            raw_tag = read_tiff_gdal_nodata_tag(out)
            if raw_tag != str(nodata):
                diffs.append(f"raw TIFF GDAL_NODATA tag {raw_tag!r} != {str(nodata)!r}")
            aux_sidecar = Path(f"{out}.aux.xml")
            if aux_sidecar.exists():
                diffs.append("unexpected .aux.xml sidecar written")
            diffs.extend(verify_gdal_dataset(out, dtype_name, nodata, adjacent))
            results.append(
                {
                    "group": group,
                    "name": f"GTiff -> {group} {label}",
                    "status": "differs" if diffs else "identical",
                    "detail": "; ".join(diffs) if diffs else "raw tag, GDAL typed nodata, pixels, and mask match",
                }
            )
    return results


def check_zarr(terrio: str, work: Path) -> list[dict]:
    results = []
    for ver, fmt_opt in [("v2", "ZARR_V2"), ("v3", "ZARR_V3")]:
        v3 = ver == "v3"
        group = f"Zarr {ver}"
        for label, dtype_name, nodata, adjacent in CASES:
            src_tif = work / f"zarr_src_{ver}_{label}.tif"
            if not src_tif.exists():
                write_gdal_dataset("GTiff", src_tif, dtype_name, nodata, adjacent, [])

            # 1. GDAL GTiff -> terrio convert -> Zarr v2/v3
            out_zarr = work / f"terrio_{ver}_{label}.zarr"
            err = run_terrio_convert(terrio, src_tif, out_zarr, fmt="Zarr", co=[f"FORMAT={fmt_opt}"])
            if err:
                results.append({"group": group, "name": f"GTiff -> {group} {label}", "status": "differs", "detail": err})
                continue
            raw_fv = read_zarr_raw_fill_value(out_zarr, v3=v3)
            if type(raw_fv) is not int or raw_fv != nodata:
                results.append(
                    {
                        "group": group,
                        "name": f"GTiff -> {group} {label}",
                        "status": "differs",
                        "detail": f"raw Zarr fill_value {raw_fv!r} ({type(raw_fv).__name__}) != {nodata}",
                    }
                )
                continue

            if dtype_name == "uint64" and nodata > I64_MAX:
                results.append(
                    {
                        "group": group,
                        "name": f"GTiff -> {group} {label}",
                        "status": "not compared",
                        "detail": (
                            f"raw Zarr fill_value={raw_fv} exact; GDAL {gdal.__version__} Zarr driver saturates "
                            f"UInt64 > i64::MAX to {I64_MAX} and reports all-valid masks (verified natively in exact_integer_nodata)"
                        ),
                    }
                )
                results.append(
                    {
                        "group": group,
                        "name": f"{group} -> GTiff {label}",
                        "status": "not compared",
                        "detail": f"GDAL {gdal.__version__} Zarr driver cannot author UInt64 > i64::MAX nodata (saturates to {I64_MAX})",
                    }
                )
                continue

            diffs = verify_gdal_dataset(out_zarr, dtype_name, nodata, adjacent)
            results.append(
                {
                    "group": group,
                    "name": f"GTiff -> {group} {label}",
                    "status": "differs" if diffs else "identical",
                    "detail": "; ".join(diffs) if diffs else "raw fill_value, GDAL typed nodata, pixels, and mask match",
                }
            )

            # 2. GDAL Zarr v2/v3 -> terrio convert -> GTiff & Zarr
            gdal_zarr = work / f"gdal_{ver}_{label}.zarr"
            write_gdal_dataset("Zarr", gdal_zarr, dtype_name, nodata, adjacent, [f"FORMAT={fmt_opt}"])
            rt_tif = work / f"from_gdal_{ver}_{label}.tif"
            err = run_terrio_convert(terrio, gdal_zarr, rt_tif, fmt="GTiff")
            if err:
                results.append({"group": group, "name": f"{group} -> GTiff {label}", "status": "differs", "detail": err})
                continue
            rt_diffs = []
            raw_tag = read_tiff_gdal_nodata_tag(rt_tif)
            if raw_tag != str(nodata):
                rt_diffs.append(f"raw TIFF GDAL_NODATA tag {raw_tag!r} != {str(nodata)!r}")
            rt_diffs.extend(verify_gdal_dataset(rt_tif, dtype_name, nodata, adjacent))
            results.append(
                {
                    "group": group,
                    "name": f"{group} -> GTiff {label}",
                    "status": "differs" if rt_diffs else "identical",
                    "detail": "; ".join(rt_diffs) if rt_diffs else "raw tag, GDAL typed nodata, pixels, and mask match",
                }
            )
    return results


def check_netcdf(terrio: str, work: Path) -> list[dict]:
    drv = gdal.GetDriverByName("netCDF")
    if drv is None:
        return [
            {
                "group": "netCDF",
                "name": "netCDF Int64/UInt64 round trips",
                "status": "not compared",
                "detail": (
                    f"GDAL {gdal.__version__} netCDF driver is unavailable in this environment; "
                    "verified natively via `cargo test -p terrio --test exact_integer_nodata` and `drivers::netcdf`"
                ),
            }
        ]

    results = []
    for label, dtype_name, nodata, adjacent in CASES:
        src_tif = work / f"src_nc_{label}.tif"
        write_gdal_dataset("GTiff", src_tif, dtype_name, nodata, adjacent, [])

        # 1. GDAL GTiff -> terrio convert -> netCDF (NC4) -> GDAL verify
        out_nc = work / f"terrio_{label}.nc"
        err = run_terrio_convert(terrio, src_tif, out_nc, fmt="netCDF", co=["FORMAT=NC4"])
        if err:
            results.append({"group": "netCDF", "name": f"GTiff -> netCDF {label}", "status": "differs", "detail": err})
            continue
        diffs = verify_gdal_dataset(out_nc, dtype_name, nodata, adjacent)
        results.append(
            {
                "group": "netCDF",
                "name": f"GTiff -> netCDF {label}",
                "status": "differs" if diffs else "identical",
                "detail": "; ".join(diffs) if diffs else "GDAL typed nodata, pixels, and mask match",
            }
        )

        # 2. GDAL netCDF (NC4) -> terrio convert -> GTiff -> raw tag + GDAL verify
        gdal_nc = work / f"gdal_{label}.nc"
        try:
            write_gdal_dataset("netCDF", gdal_nc, dtype_name, nodata, adjacent, ["FORMAT=NC4"])
        except Exception as exc:
            results.append(
                {
                    "group": "netCDF",
                    "name": f"netCDF -> GTiff {label}",
                    "status": "not compared",
                    "detail": f"GDAL {gdal.__version__} netCDF driver failed to author {dtype_name}: {exc}",
                }
            )
            continue
        rt_tif = work / f"from_gdal_nc_{label}.tif"
        err = run_terrio_convert(terrio, gdal_nc, rt_tif, fmt="GTiff")
        if err:
            results.append({"group": "netCDF", "name": f"netCDF -> GTiff {label}", "status": "differs", "detail": err})
            continue
        rt_diffs = []
        raw_tag = read_tiff_gdal_nodata_tag(rt_tif)
        if raw_tag != str(nodata):
            rt_diffs.append(f"raw TIFF GDAL_NODATA tag {raw_tag!r} != {str(nodata)!r}")
        rt_diffs.extend(verify_gdal_dataset(rt_tif, dtype_name, nodata, adjacent))
        results.append(
            {
                "group": "netCDF",
                "name": f"netCDF -> GTiff {label}",
                "status": "differs" if rt_diffs else "identical",
                "detail": "; ".join(rt_diffs) if rt_diffs else "raw tag, GDAL typed nodata, pixels, and mask match",
            }
        )
    return results


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("data", nargs="?", help="optional test data directory (unused; synthetic fixtures)")
    parser.add_argument("--terrio", required=True, help="path to the terrio CLI executable")
    parser.add_argument("--json", action="store_true", help="emit JSON results")
    args = parser.parse_args()

    with tempfile.TemporaryDirectory(prefix="terrio-exact-nodata-") as tmp:
        work = Path(tmp)
        results = []
        results.extend(check_geotiff_and_cog(args.terrio, work))
        results.extend(check_zarr(args.terrio, work))
        results.extend(check_netcdf(args.terrio, work))

    if args.json:
        print(json.dumps(results, indent=2))
    else:
        for r in results:
            print(f"{r['status']:<13} {r['group']:<10} {r['name']}: {r['detail']}")
    return 1 if any(r["status"] == "differs" for r in results) else 0


if __name__ == "__main__":
    sys.exit(main())
