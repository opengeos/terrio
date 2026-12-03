#!/usr/bin/env python3
# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT
"""Compare band descriptions, metadata, scales, offsets and units from PAM sidecars with GDAL.

GDAL keeps in a ``.aux.xml`` sidecar what a format cannot store, or what is set on a read-only
file: dataset and band ``<Metadata>``, band ``<Description>``, ``<Scale>``, ``<Offset>`` and
``<UnitType>``. For rasters whose sidecars GDAL writes (GeoTIFF, PNG, EHdr, JPEG), a GeoTIFF whose
``GDAL_METADATA`` tag a sidecar overrides, a PNG terrio copies, and the real files of
``scripts/fetch_test_data.sh`` that have sidecars, this compares ``terrio info --json`` with
``gdalinfo -json``: the dataset's default-domain items (``TIFFTAG_*`` aside, which terrio's
``info`` does not list) and each band's ``description``, ``offset``, ``scale``, ``unit`` and
default-domain ``metadata``, exactly. Of a real file, only what its sidecar declares is compared.
Items a file holds itself (an ERDAS Imagine file's ``GDAL_MetaData`` tables, layer names and
``LAYER_TYPE``) are compared with GDAL's sidecars off (``GDAL_PAM_ENABLED=NO``), as is a GeoTIFF
copy terrio writes of the file against ``gdal_translate``'s.

Usage: ``compare_pam_metadata_with_gdal.py DATA_DIR [--terrio PATH] [--json]``.
"""

import argparse
import json
import subprocess
import tempfile
import xml.etree.ElementTree as ET
from pathlib import Path

from osgeo import gdal

gdal.UseExceptions()

OVERRIDE_AUX = """<PAMDataset>
  <Metadata><MDI key="AUXONLY">a</MDI><MDI key="k">aux</MDI></Metadata>
  <PAMRasterBand band="1">
    <Description></Description>
    <Metadata><MDI key="bk">aux</MDI><MDI key="ZZ">z</MDI></Metadata>
  </PAMRasterBand>
  <PAMRasterBand band="2">
    <Description>aux_desc2</Description>
    <UnitType>m</UnitType>
    <Scale>0.25</Scale>
    <Metadata><MDI key="B2">x</MDI></Metadata>
  </PAMRasterBand>
</PAMDataset>
"""


def create_without_pam(driver, path, bands):
    """Writes a georeferenced Byte raster without a sidecar.

    Args:
        driver: GDAL's driver name.
        path: The raster's path.
        bands: The number of bands.
    """
    mem = gdal.GetDriverByName("MEM").Create("", 16, 16, bands, gdal.GDT_Byte)
    mem.SetGeoTransform([100, 1, 0, 200, 0, -1])
    gdal.SetConfigOption("GDAL_PAM_ENABLED", "NO")
    try:
        gdal.GetDriverByName(driver).CreateCopy(str(path), mem)
    finally:
        gdal.SetConfigOption("GDAL_PAM_ENABLED", None)


def sidecar_raster(root, driver, ext):
    """A raster whose items, set on the read-only file, GDAL writes to its sidecar (issue #1460).

    Args:
        root: The directory to write in.
        driver: GDAL's driver name.
        ext: The file extension.

    Returns:
        The raster's path.
    """
    path = root / f"pam_{driver}.{ext}"
    # JPEG writes 1 or 3 bands: the items go on the first two of three.
    create_without_pam(driver, path, 3 if driver == "JPEG" else 2)
    ds = gdal.Open(str(path))
    ds.SetMetadataItem("DS_KEY", "ds_value")
    for b in (1, 2):
        band = ds.GetRasterBand(b)
        band.SetDescription(f"band{b}_desc")
        band.SetMetadataItem("NETCDF_DIM_time", str(100 + b))
        band.SetScale(0.5)
        band.SetOffset(10.0)
        band.SetUnitType("m")
    ds = None
    return path


def in_file_raster(root, driver, ext, options=()):
    """The dataset of issue #1461, written without a sidecar: what it holds is in the file.

    Args:
        root: The directory to write in.
        driver: GDAL's driver name.
        ext: The file extension.
        options: Creation options.

    Returns:
        The raster's path.
    """
    path = root / f"in_file_{driver}.{ext}"
    mem = gdal.GetDriverByName("MEM").Create("", 32, 32, 2, gdal.GDT_Float32)
    mem.SetGeoTransform([100, 1, 0, 200, 0, -1])
    mem.SetMetadataItem("DS_KEY", "ds_value")
    for b in (1, 2):
        band = mem.GetRasterBand(b)
        band.Fill(b)
        band.SetDescription(f"band{b}_desc")
        band.SetMetadataItem("NETCDF_DIM_time", str(100 + b))
        band.SetScale(0.5)
        band.SetOffset(10.0)
        band.SetUnitType("m")
    gdal.SetConfigOption("GDAL_PAM_ENABLED", "NO")
    try:
        gdal.GetDriverByName(driver).CreateCopy(str(path), mem, options=list(options))
    finally:
        gdal.SetConfigOption("GDAL_PAM_ENABLED", None)
    return path


def without_pam(summary, path):
    """A summary made with GDAL's sidecars off, so of what the file alone holds.

    Args:
        summary: :func:`summary_gdal`.
        path: The raster.

    Returns:
        The summary.
    """
    gdal.SetConfigOption("GDAL_PAM_ENABLED", "NO")
    try:
        return summary(path)
    finally:
        gdal.SetConfigOption("GDAL_PAM_ENABLED", None)


def override_raster(root):
    """A GeoTIFF whose ``GDAL_METADATA`` tag a hand-written sidecar partly overrides.

    Args:
        root: The directory to write in.

    Returns:
        The raster's path.
    """
    path = root / "override.tif"
    gdal.SetConfigOption("GDAL_PAM_ENABLED", "NO")
    try:
        ds = gdal.GetDriverByName("GTiff").Create(str(path), 8, 8, 2, gdal.GDT_Float32)
        ds.SetGeoTransform([100, 1, 0, 200, 0, -1])
        ds.SetMetadata({"K": "file", "FILEONLY": "f"})
        for b in (1, 2):
            band = ds.GetRasterBand(b)
            band.SetDescription(f"file_desc{b}")
            band.SetScale(2.0)
            band.SetOffset(1.0)
            band.SetUnitType("ft")
            band.SetMetadata({"BK": "file", "BFILEONLY": "f"})
        ds = None
    finally:
        gdal.SetConfigOption("GDAL_PAM_ENABLED", None)
    Path(f"{path}.aux.xml").write_text(OVERRIDE_AUX)
    return path


def band_summary(description, offset, scale, unit, metadata):
    """One band's compared items, absent ones as ``None``."""
    return dict(description=description or None, offset=offset, scale=scale, unit=unit or None, metadata=metadata)


def summary_gdal(path):
    """What ``gdalinfo -json`` reports of the items compared.

    Args:
        path: The raster.

    Returns:
        The dataset items and, per band, its description, offset, scale, unit and items.
    """
    info = gdal.Info(str(path), format="json")
    bands = [
        band_summary(b.get("description"), b.get("offset"), b.get("scale"), b.get("unit"), b.get("metadata", {}).get("", {}))
        for b in info["bands"]
    ]
    items = {k: v for k, v in info.get("metadata", {}).get("", {}).items() if not k.startswith("TIFFTAG_")}
    return dict(metadata=items, bands=bands)


def summary_terrio(terrio, path):
    """What ``terrio info --json`` reports of the items compared.

    Args:
        terrio: The terrio CLI.
        path: The raster.

    Returns:
        The same structure as :func:`summary_gdal`.
    """
    out = subprocess.run([terrio, "info", "--json", str(path)], capture_output=True, text=True, check=True).stdout
    info = json.loads(out)
    bands = [
        band_summary(b.get("description"), b.get("offset"), b.get("scale"), b.get("unit"), dict(b.get("metadata", [])))
        for b in info["bands"]
    ]
    items = {k: v for k, v in info.get("metadata", []) if not k.startswith("TIFFTAG_")}
    return dict(metadata=items, bands=bands)


def differences(expected, actual):
    """The items of two summaries that differ.

    Args:
        expected: GDAL's summary.
        actual: The other summary.

    Returns:
        A list of differences, empty when the summaries agree.
    """
    out = []
    if len(expected["bands"]) != len(actual["bands"]):
        out.append(dict(bands=dict(gdal=len(expected["bands"]), other=len(actual["bands"]))))
    if expected["metadata"] != actual["metadata"]:
        out.append(dict(dataset=dict(gdal=expected["metadata"], other=actual["metadata"])))
    for i, (e, a) in enumerate(zip(expected["bands"], actual["bands"])):
        if e != a:
            out.append({f"band {i + 1}": dict(gdal=e, other=a)})
    return out


def declared(summary, aux):
    """The items of a summary that a sidecar declares, for real files whose other items may differ.

    Args:
        summary: A summary of :func:`summary_gdal` or :func:`summary_terrio`.
        aux: The sidecar's path.

    Returns:
        The summary restricted to the sidecar's default-domain items, and to the band elements and
        items it gives.
    """
    root = ET.parse(aux).getroot()

    def keys(element):
        return {
            mdi.get("key", "").upper()
            for md in element.findall("Metadata")
            if md.get("domain") in (None, "") and md.get("format") is None
            for mdi in md.findall("MDI")
        }

    def pick(items, wanted):
        return {k: v for k, v in items.items() if k.upper() in wanted}

    out = dict(metadata=pick(summary["metadata"], keys(root)), bands=[])
    for element in root.findall("PAMRasterBand"):
        index = int(element.get("band", "0")) - 1
        if not 0 <= index < len(summary["bands"]):
            continue
        band = summary["bands"][index]
        given = {"description": "Description", "unit": "UnitType"}
        entry = {k: band[k] for k, tag in given.items() if element.find(tag) is not None}
        if element.find("Scale") is not None or element.find("Offset") is not None:
            entry.update(offset=band["offset"], scale=band["scale"])
        entry["metadata"] = pick(band["metadata"], keys(element))
        out["bands"].append(entry)
    return out


def record(name, compare):
    """Runs one comparison.

    Args:
        name: The case's name.
        compare: A function returning the differences.

    Returns:
        The case's record.
    """
    out = dict(name=name, reference_gdal=gdal.VersionInfo("RELEASE_NAME"))
    try:
        diffs = compare()
        out["same_metadata"] = not diffs
        if diffs:
            out["differences"] = diffs
    except Exception as error:
        out["error"] = f"{type(error).__name__}: {error}"
    return out


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("data", help="The directory of scripts/fetch_test_data.sh")
    parser.add_argument("--terrio", default="terrio", help="The terrio CLI")
    parser.add_argument("--json", action="store_true", help="Print the records as JSON")
    args = parser.parse_args()
    records = []
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        for driver, ext in (("GTiff", "tif"), ("PNG", "png"), ("EHdr", "bil"), ("JPEG", "jpg")):
            path = sidecar_raster(root, driver, ext)
            records.append(record(f"PAM {driver} sidecar", lambda p=path: differences(summary_gdal(p), summary_terrio(args.terrio, p))))
        path = override_raster(root)
        records.append(
            record("PAM GTiff sidecar over GDAL_METADATA", lambda: differences(summary_gdal(path), summary_terrio(args.terrio, path)))
        )

        # A PNG copy terrio writes keeps the items in its own sidecar, as GDAL reads them back.
        def copied():
            source, copy = root / "pam_GTiff.tif", root / "copy.png"
            subprocess.run([args.terrio, "convert", str(source), str(copy)], capture_output=True, text=True, check=True)
            return differences(summary_gdal(source), summary_gdal(copy))

        records.append(record("PAM PNG copy written by terrio", copied))

        # Items a file holds itself (issue #1461), read with sidecars off on both sides.
        for driver, ext in (("HFA", "img"),):
            path = in_file_raster(root, driver, ext)
            records.append(
                record(f"In-file {driver} metadata", lambda p=path: differences(without_pam(summary_gdal, p), summary_terrio(args.terrio, p)))
            )

            # A GeoTIFF copy keeps them, as gdal_translate's does.
            def copied_in_file(source=path, driver=driver):
                ours, theirs = root / f"in_file_{driver}_terrio.tif", root / f"in_file_{driver}_gdal.tif"
                subprocess.run([args.terrio, "convert", str(source), str(ours)], capture_output=True, text=True, check=True)
                gdal.SetConfigOption("GDAL_PAM_ENABLED", "NO")
                try:
                    gdal.Translate(str(theirs), str(source))
                finally:
                    gdal.SetConfigOption("GDAL_PAM_ENABLED", None)
                return differences(without_pam(summary_gdal, theirs), without_pam(summary_gdal, ours))

            records.append(record(f"In-file {driver} metadata copied to GTiff by terrio", copied_in_file))
    data = Path(args.data)
    real = 0
    for aux in sorted(data.rglob("*.aux.xml")) if data.is_dir() else []:
        raster = aux.with_name(aux.name[: -len(".aux.xml")])
        if raster.is_file():
            real += 1
            name = f"PAM real {raster.relative_to(data)}"
            records.append(
                record(
                    name,
                    lambda p=raster, a=aux: differences(declared(summary_gdal(p), a), declared(summary_terrio(args.terrio, p), a)),
                )
            )

    if not real:
        # Reported apart, so the synthetic cases passing does not read as the real files agreeing.
        records.append(dict(name="PAM real files", not_compared=f"no raster with an .aux.xml sidecar under {data}"))

    def passed(r):
        return "not_compared" in r or ("error" not in r and r.get("same_metadata"))

    if args.json:
        print(json.dumps(records, indent=2))
    else:
        for r in records:
            print(f"{r['name']}: {'identical' if passed(r) else json.dumps(r)}")
    return int(not all(passed(r) for r in records))


if __name__ == "__main__":
    raise SystemExit(main())
