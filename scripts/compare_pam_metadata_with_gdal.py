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
``LAYER_TYPE``; a JPEG 2000 file's GDAL metadata box, written with ``WRITE_METADATA=YES``) are
compared with GDAL's sidecars off (``GDAL_PAM_ENABLED=NO``), as is a GeoTIFF copy terrio writes of
the file against ``gdal_translate``'s; so are the box's named domains (through the Python bindings,
when installed) and the box of a JPEG 2000 copy terrio writes with ``WRITE_METADATA=YES``.
The dataset items ``terrio translate`` copies from VRT, ERDAS Imagine and JPEG 2000 files holding
them, to a GeoTIFF and to an ERMapper file's sidecar, are compared with ``gdal_translate``'s for
each option that changes which items GDAL copies (``-ot``, ``-scale``, ``-a_nodata``, ``-srcwin``,
``-projwin``, ``-outsize``, ``-tr``, ``-a_ullr``, ``-a_srs``, ``-ovr NONE``, ``-b``), both outputs
read by GDAL. So are the items, band descriptions and units that ``terrio warp`` and ``terrio
raster-clip`` keep of ``usgs_dem.tif`` with items added, against ``gdalwarp`` and ``gdal raster clip``.

Usage: ``compare_pam_metadata_with_gdal.py DATA_DIR [--terrio PATH] [--json]``.
"""

import argparse
import importlib.util
import json
import re
import subprocess
import tempfile
import xml.etree.ElementTree as ET
from pathlib import Path

try:
    from osgeo import gdal

    gdal.UseExceptions()
except ImportError:  # pragma: no cover - optional reference binding for unit tests of XML parsing
    gdal = None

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


def in_file_raster(root, driver, ext, options=(), data_type=None):
    """The dataset of issue #1461, written without a sidecar: what it holds is in the file.

    Args:
        root: The directory to write in.
        driver: GDAL's driver name.
        ext: The file extension.
        options: Creation options.
        data_type: The bands' GDAL data type (defaults to ``gdal.GDT_Float32``).

    Returns:
        The raster's path.
    """
    if data_type is None:
        data_type = gdal.GDT_Float32
    path = root / f"in_file_{driver}.{ext}"
    mem = gdal.GetDriverByName("MEM").Create("", 32, 32, 2, data_type)
    mem.SetGeoTransform([100, 1, 0, 200, 0, -1])
    mem.SetMetadataItem("DS_KEY", "ds_value")
    # A named domain, which the JPEG 2000 box holds. HFA does not store it, and the HFA comparison
    # only covers the default domain.
    mem.SetMetadataItem("DOM_KEY", "dom_value", "MY_DOMAIN")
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


_EMBEDDED_XML_DECL = re.compile(r"<\?xml[^?]*\?>")


def _parse_pam_xml(aux):
    """Parses a GDAL PAM ``.aux.xml`` sidecar, tolerating embedded XML declarations.

    GDAL writes embedded ``<Metadata domain="xml:..." format="xml">`` payloads (such as GMLJP2
    boxes in ``.jp2.aux.xml`` sidecars) verbatim, including nested ``<?xml ...?>`` declarations
    that Python's strict :mod:`xml.etree.ElementTree` parser rejects unless stripped.
    """
    text = Path(aux).read_text(encoding="utf-8", errors="replace").lstrip("\ufeff")
    stripped = text.lstrip()
    if stripped.startswith("<?xml"):
        end = stripped.find("?>")
        if end != -1:
            head, tail = stripped[: end + 2], stripped[end + 2 :]
            text = head + _EMBEDDED_XML_DECL.sub("", tail)
    else:
        text = _EMBEDDED_XML_DECL.sub("", stripped)
    return ET.fromstring(text)


def declared(summary, aux):
    """The items of a summary that a sidecar declares, for real files whose other items may differ.

    Args:
        summary: A summary of :func:`summary_gdal` or :func:`summary_terrio`.
        aux: The sidecar's path.

    Returns:
        The summary restricted to the sidecar's default-domain items, and to the band elements and
        items it gives.
    """
    root = _parse_pam_xml(aux)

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


# Dataset items exercising each rule of gdal_translate's copy (GDAL 3.13.3, GDALTranslate).
TRANSLATE_ITEMS = {
    "DS_KEY": "ds_value",
    "TIFFTAG_MINSAMPLEVALUE": "1",
    "TIFFTAG_MAXSAMPLEVALUE": "2",
    "NITF_BLOCKA_X": "b",
    "CACHE_PATH": "/c",
    "NODATA_VALUES": "0 0",
    # A dataset-level statistic, which gdal_translate copies whatever the options, unlike a band's.
    "STATISTICS_MINIMUM": "1",
}

# gdal_translate's options and terrio translate's equivalents: each changes which items GDAL copies.
TRANSLATE_CASES = (
    ("copy", [], []),
    ("-ot Int32", ["-ot", "Int32"], ["--ot", "Int32"]),
    ("-ot Float32", ["-ot", "Float32"], ["--ot", "Float32"]),
    ("-scale", ["-scale"], ["--scale"]),
    ("-scale -exponent 2", ["-scale", "-exponent", "2"], ["--scale", "--exponent", "2"]),
    ("-a_nodata", ["-a_nodata", "5"], ["--a-nodata", "5"]),
    ("-srcwin", ["-srcwin", "1", "1", "10", "10"], ["--srcwin", "1", "1", "10", "10"]),
    ("-projwin", ["-projwin", "101", "199", "111", "189"], ["--projwin", "101", "199", "111", "189"]),
    # A window covering the whole raster is the whole raster: GDAL compares the window itself.
    ("-srcwin (whole)", ["-srcwin", "0", "0", "32", "32"], ["--srcwin", "0", "0", "32", "32"]),
    ("-projwin (whole)", ["-projwin", "100", "200", "132", "168"], ["--projwin", "100", "200", "132", "168"]),
    ("-outsize", ["-outsize", "16", "16"], ["--outsize", "16", "16"]),
    ("-a_ullr", ["-a_ullr", "0", "10", "10", "0"], ["--a-ullr", "0", "10", "10", "0"]),
    ("-tr", ["-tr", "2", "2"], ["--tr", "2", "2"]),
    ("-a_srs", ["-a_srs", "EPSG:4326"], ["--a-srs", "EPSG:4326"]),
    ("-ovr NONE", ["-ovr", "NONE"], ["--overview", "NONE"]),
    ("-b 1", ["-b", "1"], ["-b", "1"]),
    ("-b 2 -b 1", ["-b", "2", "-b", "1"], ["-b", "2", "-b", "1"]),
)


def translate_sources(root):
    """VRT, ERDAS Imagine and JPEG 2000 files holding :data:`TRANSLATE_ITEMS`, without sidecars.

    Args:
        root: The directory to write in.

    Returns:
        The files' paths.
    """
    mem = gdal.GetDriverByName("MEM").Create("", 32, 32, 2, gdal.GDT_Float32)
    mem.SetGeoTransform([100, 1, 0, 200, 0, -1])
    mem.SetMetadata(TRANSLATE_ITEMS)
    for b in (1, 2):
        mem.GetRasterBand(b).Fill(b)
    paths = [root / "items.vrt", root / "items.img", root / "items.jp2"]
    gdal.SetConfigOption("GDAL_PAM_ENABLED", "NO")
    try:
        gdal.GetDriverByName("GTiff").CreateCopy(str(root / "items.tif"), mem)
        gdal.Translate(str(paths[0]), str(root / "items.tif"), format="VRT")
        gdal.GetDriverByName("HFA").CreateCopy(str(paths[1]), mem)
        uint16 = gdal.Translate("", mem, format="MEM", outputType=gdal.GDT_UInt16)
        gdal.GetDriverByName("JP2OpenJPEG").CreateCopy(str(paths[2]), uint16, options=["WRITE_METADATA=YES"])
    finally:
        gdal.SetConfigOption("GDAL_PAM_ENABLED", None)
    return paths


def translated_items_differences(terrio, root, source, driver, ext):
    """The dataset items of ``gdal_translate`` and ``terrio translate`` outputs that differ.

    Both outputs are read by GDAL, their sidecars included, for every case of
    :data:`TRANSLATE_CASES`.

    Args:
        terrio: The terrio CLI.
        root: The directory to write in.
        source: The source raster.
        driver: GDAL's output driver.
        ext: The output's extension.

    Returns:
        A list of differences, empty when every case agrees.
    """
    out = []
    for i, (name, gdal_args, terrio_args) in enumerate(TRANSLATE_CASES):
        stem = f"tr_{source.suffix[1:]}_{driver}_{i}"
        theirs, ours = root / f"{stem}_gdal.{ext}", root / f"{stem}_terrio.{ext}"
        gdal.Translate(str(theirs), str(source), options=["-of", driver, *gdal_args])
        command = [terrio, "translate", str(source), str(ours), "--of", driver, *terrio_args]
        subprocess.run(command, capture_output=True, text=True, check=True)
        expected, actual = (gdal.Info(str(p), format="json").get("metadata", {}).get("", {}) for p in (theirs, ours))
        # gdal_translate's copy of a JPEG 2000 file declares AREA_OR_POINT=Area, which the JPEG
        # 2000 file does not list and terrio's copy does not declare: the known difference the
        # "AREA_OR_POINT (known difference)" case reports. Only that difference is left out.
        if source.suffix == ".jp2" and expected.get("AREA_OR_POINT") == "Area" and "AREA_OR_POINT" not in actual:
            expected.pop("AREA_OR_POINT")
        if expected != actual:
            out.append({name: dict(gdal=expected, other=actual)})
    return out


def warp_sources(root, dem):
    """Two halves of a real DEM with items that agree, conflict, or are in one of them alone.

    Args:
        root: The directory to write in.
        dem: The DEM.

    Returns:
        The halves' paths, a polygon inside the first one (WKT) and its envelope.
    """
    statistics = {"STATISTICS_MINIMUM": "1", "STATISTICS_MAXIMUM": "2"}
    halves = (
        ("a", {"SENSOR": "ETM", "ACQ": "2024", "ONLY_A": "1", "NODATA_VALUES": "0"}, {"GAIN": "2", "A": "1", "KIND": "dem"}, "elevation", "m"),
        ("b", {"SENSOR": "etm", "ACQ": "2025", "ONLY_B": "1"}, {"GAIN": "3", "B": "1", "KIND": "DEM"}, "ELEVATION", "ft"),
    )
    paths = []
    for i, (name, items, band_items, description, unit) in enumerate(halves):
        path = root / f"warp_{name}.tif"
        ds = gdal.Translate(str(path), str(dem), srcWin=[200 * i, 0, 200, 200])
        ds.SetMetadata(items)
        band = ds.GetRasterBand(1)
        band.SetMetadata({**band_items, **statistics})
        band.SetDescription(description)
        band.SetUnitType(unit)
        ds = band = None
        paths.append(str(path))
    gt = gdal.Open(paths[0]).GetGeoTransform()
    x0, x1, y0, y1 = gt[0] + 50.5 * gt[1], gt[0] + 150.5 * gt[1], gt[3] + 150.5 * gt[5], gt[3] + 50.5 * gt[5]
    return paths, f"POLYGON (({x0} {y0},{x1} {y0},{x0} {y1},{x0} {y0}))", f"{x0},{y0},{x1},{y1}"


def warp_clip_cases(root, dem):
    """The cases of :func:`warp_sources`: a name, GDAL's command and terrio's, without outputs."""
    (a, b), polygon, bbox = warp_sources(root, dem)
    crs = "EPSG:3857"
    return (
        ("warp one source", ["gdalwarp", "-t_srs", crs, a], ["warp", "--t-srs", crs, a]),
        ("warp one source -nomd", ["gdalwarp", "-nomd", "-t_srs", crs, a], ["warp", "--nomd", "--t-srs", crs, a]),
        ("warp one source -dstalpha", ["gdalwarp", "-dstalpha", a], ["warp", "--dstalpha", a]),
        ("warp two sources", ["gdalwarp", a, b], ["warp", a, b]),
        ("warp two sources, reversed", ["gdalwarp", b, a], ["warp", b, a]),
        ("clip bbox (band unit aside)", ["gdal", "raster", "clip", f"--bbox={bbox}", a], ["raster-clip", f"--bbox={bbox}", a]),
        ("clip polygon", ["gdal", "raster", "clip", "--geometry", polygon, a], ["raster-clip", "--geometry", polygon, a]),
    )


def warp_clip_differences(terrio, root, name, gdal_command, terrio_command):
    """The items, descriptions and units of GDAL's and terrio's outputs that differ, read by GDAL."""
    stem = re.sub(r"\W+", "_", name)
    theirs, ours = str(root / f"{stem}_gdal.tif"), str(root / f"{stem}_terrio.tif")
    for command in ([*gdal_command, theirs], [terrio, *terrio_command, ours]):
        subprocess.run(command, capture_output=True, text=True, check=True)
    expected, actual = summary_gdal(theirs), summary_gdal(ours)
    # GDAL 3.13.3 reads a window as `gdal_translate -srcwin`, which loses the band's unit; terrio keeps it.
    bbox = any(argument.startswith("--bbox") for argument in terrio_command)
    if bbox and expected["bands"][0]["unit"] is None and actual["bands"][0]["unit"] == "m":
        expected["bands"][0]["unit"] = "m"
    return differences(expected, actual)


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

        # Items a file holds itself (issue #1461), read with sidecars off on both sides: an
        # Imagine file's, and the dataset's of a JPEG 2000 file's GDAL metadata box.
        in_file = (("HFA", "img", (), gdal.GDT_Float32), ("JP2OpenJPEG", "jp2", ("WRITE_METADATA=YES",), gdal.GDT_UInt16))
        for driver, ext, options, data_type in in_file:
            path = in_file_raster(root, driver, ext, options, data_type)
            records.append(
                record(f"In-file {driver} metadata", lambda p=path: differences(without_pam(summary_gdal, p), summary_terrio(args.terrio, p)))
            )

            # A GeoTIFF copy keeps them, as gdal_translate's does.
            def copies(source=path, driver=driver):
                ours, theirs = root / f"in_file_{driver}_terrio.tif", root / f"in_file_{driver}_gdal.tif"
                subprocess.run([args.terrio, "convert", str(source), str(ours)], capture_output=True, text=True, check=True)
                gdal.SetConfigOption("GDAL_PAM_ENABLED", "NO")
                try:
                    gdal.Translate(str(theirs), str(source))
                finally:
                    gdal.SetConfigOption("GDAL_PAM_ENABLED", None)
                return without_pam(summary_gdal, theirs), without_pam(summary_gdal, ours)

            def copied_in_file(driver=driver):
                expected, actual = copies()
                # gdal_translate's GeoTIFF copy of a JPEG 2000 file declares AREA_OR_POINT=Area
                # (GDAL 3.12.1), which the JPEG 2000 file does not list among its items and
                # terrio's copy does not declare: a known difference of the copy's raster type,
                # with or without the box. It is reported by a case of its own below, so that this
                # one differs only for an unexpected reason.
                if driver == "JP2OpenJPEG":
                    for summary in (expected, actual):
                        summary["metadata"].pop("AREA_OR_POINT", None)
                return differences(expected, actual)

            records.append(record(f"In-file {driver} metadata copied to GTiff by terrio", copied_in_file))

            if driver == "JP2OpenJPEG":
                # The known difference itself, compared alone and reported as it is.
                def copied_area_or_point():
                    expected, actual = copies()
                    gdal_value, ours = expected["metadata"].get("AREA_OR_POINT"), actual["metadata"].get("AREA_OR_POINT")
                    return [] if gdal_value == ours else [dict(AREA_OR_POINT=dict(gdal=gdal_value, other=ours))]

                records.append(record("JP2OpenJPEG copy to GTiff: AREA_OR_POINT (known difference)", copied_area_or_point))

        # The named domains of the JPEG 2000 box, through the Python bindings when installed.
        def jp2_domains():
            import terrio

            path = root / "in_file_JP2OpenJPEG.jp2"
            gdal.SetConfigOption("GDAL_PAM_ENABLED", "NO")
            try:
                ds = gdal.Open(str(path))
                expected = {d: ds.GetMetadata(d) for d in ds.GetMetadataDomainList() or [] if d not in ("", "IMAGE_STRUCTURE", "DERIVED_SUBDATASETS")}
            finally:
                ds = None
                gdal.SetConfigOption("GDAL_PAM_ENABLED", None)
            domains = terrio.open_raster(str(path), lazy=True).metadata_domains
            actual = {d: dict(items) for band, d, items in domains if band == 0 and d != "IMAGE_STRUCTURE"}
            return [] if actual == expected else [dict(domains=dict(gdal=expected, other=actual))]

        if importlib.util.find_spec("terrio") is None:
            records.append(dict(name="In-file JP2OpenJPEG metadata domains", not_compared="the terrio Python package is not installed"))
        else:
            records.append(record("In-file JP2OpenJPEG metadata domains", jp2_domains))

        # A JPEG 2000 file terrio writes with WRITE_METADATA=YES holds the items GDAL reads.
        def written_box():
            source, copy = root / "in_file_JP2OpenJPEG.jp2", root / "box_copy.jp2"
            subprocess.run([args.terrio, "convert", str(source), str(copy), "--co", "WRITE_METADATA=YES"], capture_output=True, text=True, check=True)
            # Sidecar items are compared elsewhere: only the box is read here.
            copy.with_name(copy.name + ".aux.xml").unlink(missing_ok=True)
            expected, actual = without_pam(summary_gdal, source), without_pam(summary_gdal, copy)
            return [] if expected["metadata"] == actual["metadata"] else [dict(dataset=dict(gdal=expected["metadata"], other=actual["metadata"]))]

        records.append(record("JP2 GDAL metadata box written by terrio", written_box))

        # Which WRITE_METADATA values write the box: GDAL's JP2OpenJPEG CreateCopy against terrio.
        def write_metadata_values():
            source = root / "in_file_JP2OpenJPEG.jp2"
            gdal.SetConfigOption("GDAL_PAM_ENABLED", "NO")
            try:
                src = gdal.Open(str(source))
                differs = []
                for i, value in enumerate(("YES", "NO", "anything", "", "off", "0")):
                    theirs, ours = root / f"wm_gdal_{i}.jp2", root / f"wm_terrio_{i}.jp2"
                    gdal.GetDriverByName("JP2OpenJPEG").CreateCopy(str(theirs), src, options=[f"WRITE_METADATA={value}"])
                    subprocess.run([args.terrio, "convert", str(source), str(ours), "--co", f"WRITE_METADATA={value}"], capture_output=True, text=True, check=True)
                    boxed = {name: b"<GDALMultiDomainMetadata>" in path.read_bytes() for name, path in (("gdal", theirs), ("other", ours))}
                    if boxed["gdal"] != boxed["other"]:
                        differs.append({f"WRITE_METADATA={value!r} writes the box": boxed})
            finally:
                src = None
                gdal.SetConfigOption("GDAL_PAM_ENABLED", None)
            return differs

        records.append(record("JP2 WRITE_METADATA values that write the box", write_metadata_values))

        # The dataset items translate copies (issue #1521), from VRT, Imagine and JPEG 2000 files
        # holding them, to a GeoTIFF and to an ERMapper file's sidecar, for each option that changes
        # what gdal_translate copies.
        for source in translate_sources(root):
            for driver, ext in (("GTiff", "tif"), ("ERS", "ers")):
                records.append(
                    record(
                        f"translate {source.suffix[1:].upper()} items to {driver}",
                        lambda s=source, d=driver, e=ext: translated_items_differences(args.terrio, root, s, d, e),
                    )
                )
        # What warp and clip keep of a real raster with items added.
        dem = Path(args.data) / "usgs_dem.tif"
        if dem.is_file():
            for case in warp_clip_cases(root, dem):
                records.append(record(f"{case[0]} metadata", lambda c=case: warp_clip_differences(args.terrio, root, *c)))
        else:
            records.append(dict(name="warp and clip metadata", not_compared=f"needs {dem}"))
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
            # A skipped comparison did not run: say so, with its reason, rather than "identical".
            if "not_compared" in r:
                print(f"{r['name']}: skipped ({r['not_compared']})")
            else:
                print(f"{r['name']}: {'identical' if passed(r) else json.dumps(r)}")
    return int(not all(passed(r) for r in records))


if __name__ == "__main__":
    raise SystemExit(main())
