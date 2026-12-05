# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT
"""Compare terrio's lazy PNG and JPEG reads with GDAL's, sample for sample.

Every input is written in a temporary directory, by GDAL where it can write it:

- JPEG: baseline and progressive (``PROGRESSIVE=ON``) grayscale and 4:2:0 YCbCr files of an odd
  size (1031 x 773), of the sizes around the DCT-scaled overview threshold (255 x 255,
  256 x 255, 254 x 256) and narrow strips (1024 x 1 ... 5 x 1024).
- Progressive smoothing: GDAL's progressive files with scans removed (DC only, an unrefined DC,
  unrefined AC, omitted luma AC 6-63 and omitted chroma AC), so that libjpeg's interblock
  smoothing applies, including heights whose luma block-row count is odd. Removing whole scans
  leaves a valid progression, which libjpeg decodes without a warning (checked).
- PNG: 1, 2, 4, 8 and 16-bit grayscale (with and without a ``tRNS`` nodata value), 8 and 16-bit
  gray+alpha, RGB and RGBA, 4 and 8-bit palettes with ``tRNS`` alpha, and an 8-bit RGB Adam7
  interlaced file this script writes itself (GDAL does not write interlaced PNGs).
- Sidecars: a PNG with GDAL's external ``.ovr`` and ``.msk``, and a JPEG with an ``.ovr``, whose
  levels replace the DCT-scaled ones.
- Restart resynchronization: the baseline and progressive ``DRI`` fixtures with a restart
  interval cut short by the following ``SOS``, ``DHT`` or ``EOI``, or a restart marker renumbered
  ahead or behind (`corrupt_restart`), as written to the 64 x 48 fixtures in
  ``crates/terrio/tests/data/jpeg_restart_resync``, which are compared too. libjpeg warns about
  each of these files: a warning is required for them and an error elsewhere.

GDAL writes JPEG with 4:2:0 chroma subsampling only and without a restart interval, so 4:2:2,
4:4:0, 4:4:4 and ``DRI`` files come from ``crates/terrio/tests/data/jpeg_sampling`` (libjpeg-turbo
``cjpeg``), and two DC-only progressive files with a partial last iMCU row from
``crates/terrio/tests/data/progressive_smoothing`` (``jpegtran -scans``).

Each file is compared on its size, bands, data type, overview sizes, nodata, colour table, mask,
file list, the whole raster, a window read forward and one backward on the same open raster, a
single-band window, every overview (``GetOverview(i)``) and a window of the first overview.
The tolerance is 0: any differing sample is reported.
"""

import argparse
import json
import struct
import tempfile
import zlib
from pathlib import Path

import numpy as np
from osgeo import gdal

import terrio

gdal.UseExceptions()

ROOT = Path(__file__).resolve().parents[1]
FIXTURES = ROOT / "crates/terrio/tests/data"


def pattern(width, height, bands, dtype=np.uint8, seed=1500):
    """A deterministic image: gradients, rings and a little noise.

    Args:
        width: Columns.
        height: Rows.
        bands: Bands.
        dtype: ``uint8`` or ``uint16``.
        seed: The noise generator's seed.

    Returns:
        A ``(bands, height, width)`` array.
    """
    rng = np.random.default_rng(seed)
    yy, xx = np.mgrid[0:height, 0:width]
    top = 65535 if dtype == np.uint16 else 255
    planes = [
        xx * top // max(width - 1, 1),
        yy * top // max(height - 1, 1),
        ((np.hypot(xx - width / 2, yy - height / 2) // 12) % 2) * (top * 5 // 8) + top // 6,
        (xx + yy) * top // max(width + height - 2, 1),
    ]
    out = np.stack([planes[b % 4] for b in range(bands)]).astype(np.int64)
    out += rng.integers(-(top // 40), top // 40 + 1, out.shape)
    return np.clip(out, 0, top).astype(dtype)


def mem(array, gdal_type=gdal.GDT_Byte):
    """A GDAL MEM dataset holding `array` (bands, rows, cols)."""
    bands, height, width = array.shape
    ds = gdal.GetDriverByName("MEM").Create("", width, height, bands, gdal_type)
    for b in range(bands):
        ds.GetRasterBand(b + 1).WriteArray(array[b])
    return ds


def write_gdal(path, driver, array, gdal_type=gdal.GDT_Byte, options=(), nodata=None, color_table=None, alpha=False):
    """Writes `array` with one of GDAL's drivers.

    Args:
        path: The output file.
        driver: ``PNG`` or ``JPEG``.
        array: ``(bands, rows, cols)`` samples.
        gdal_type: The GDAL data type of the samples.
        options: Creation options.
        nodata: A nodata value set on every band, or ``None``.
        color_table: ``(r, g, b, a)`` entries for band 1, or ``None``.
        alpha: Whether the last band is an alpha band.

    Returns:
        The path, as a string.
    """
    src = mem(array, gdal_type)
    for b in range(src.RasterCount):
        band = src.GetRasterBand(b + 1)
        if nodata is not None:
            band.SetNoDataValue(nodata)
        if color_table is not None:
            table = gdal.ColorTable()
            for i, entry in enumerate(color_table):
                table.SetColorEntry(i, entry)
            band.SetColorTable(table)
    if alpha:
        src.GetRasterBand(src.RasterCount).SetColorInterpretation(gdal.GCI_AlphaBand)
    gdal.GetDriverByName(driver).CreateCopy(str(path), src, options=list(options))
    for suffix in (".aux.xml",):
        Path(str(path) + suffix).unlink(missing_ok=True)
    return str(path)


def jpeg_segments(data):
    """Splits a JPEG stream into its marker segments, each scan with its entropy-coded data.

    Args:
        data: The JPEG bytes.

    Returns:
        A list of ``(marker, bytes)`` pairs, the bytes including the marker.
    """
    assert data[:2] == b"\xff\xd8", "not a JPEG"
    out = [(0xD8, data[:2])]
    i = 2
    while i < len(data):
        assert data[i] == 0xFF, f"no marker at {i}"
        marker = data[i + 1]
        if marker == 0xD9:
            out.append((marker, data[i : i + 2]))
            break
        length = struct.unpack(">H", data[i + 2 : i + 4])[0]
        end = i + 2 + length
        if marker == 0xDA:
            # Entropy-coded data runs to the next marker that is neither a stuffed byte nor RSTn.
            while not (data[end] == 0xFF and data[end + 1] not in (0x00, *range(0xD0, 0xD8))):
                end += 1
        out.append((marker, data[i:end]))
        i = end
    return out


def scan_header(segment):
    """``(component ids, Ss, Se, Ah, Al)`` of an SOS segment."""
    n = segment[4]
    comps = tuple(segment[5 + 2 * k] for k in range(n))
    ss, se, a = segment[5 + 2 * n : 8 + 2 * n]
    return comps, ss, se, a >> 4, a & 15


# Which scans of libjpeg's `jpeg_simple_progression` script (GDAL's PROGRESSIVE=ON) to keep. Each
# keeps a valid progression: a refinement is kept only with the first scan it refines.
SCAN_PROFILES = {
    # DC first and refinement scans: every AC coefficient omitted.
    "dc_only": lambda comps, ss, se, ah, al: ss == 0,
    # The DC first scan only, with its low bit omitted too.
    "dc_unrefined": lambda comps, ss, se, ah, al: ss == 0 and ah == 0,
    # Every first scan, no refinement: the low bits of DC and AC omitted.
    "ac_unrefined": lambda comps, ss, se, ah, al: ah == 0,
    # Luma AC 6-63 omitted (and the luma AC refinements, which span 1-63).
    "luma_ac6_omitted": lambda comps, ss, se, ah, al: ss == 0 or comps != (1,) or (ss == 1 and se == 5 and ah == 0),
    # Chroma AC omitted.
    "chroma_ac_omitted": lambda comps, ss, se, ah, al: ss == 0 or comps == (1,),
}


def drop_scans(path, profile):
    """Rewrites a progressive JPEG keeping only the scans `profile` selects.

    Args:
        path: The JPEG, rewritten in place.
        profile: A key of `SCAN_PROFILES`.

    Returns:
        The number of scans kept.
    """
    keep = SCAN_PROFILES[profile]
    out, kept = [], 0
    for marker, segment in jpeg_segments(Path(path).read_bytes()):
        if marker == 0xDA:
            if not keep(*scan_header(segment)):
                continue
            kept += 1
        out.append(segment)
    Path(path).write_bytes(b"".join(out))
    return kept


def corrupt_restart(data, scan, marker, change):
    """Corrupts one restart marker, or the interval it ends, in a scan of a JPEG.

    Args:
        data: The JPEG bytes, with a restart interval.
        scan: The index of the scan (``SOS``) to corrupt.
        marker: The index of the ``RSTn`` marker in that scan's entropy-coded data.
        change: ``"truncate"`` cuts the scan's data halfway through the interval that `marker`
            ends and ``"truncate_at_marker"`` cuts it at `marker`, so that the next segment
            (``SOS``, ``DHT`` or ``EOI``) follows; an integer renumbers `marker` by that many
            counts, modulo 8.

    Returns:
        The corrupted JPEG bytes.
    """
    offsets, at = [], 0
    for code, segment in jpeg_segments(data):
        offsets.append((code, at, at + len(segment)))
        at += len(segment)
    start, end = [(s, e) for code, s, e in offsets if code == 0xDA][scan]
    body = start + 2 + struct.unpack(">H", data[start + 2 : start + 4])[0]
    restarts = [i for i in range(body, end - 1) if data[i] == 0xFF and 0xD0 <= data[i + 1] <= 0xD7]
    at = restarts[marker]
    if change == "truncate_at_marker":
        return data[:at] + data[end:]
    if change == "truncate":
        cut = ((restarts[marker - 1] + 2 if marker else body) + at) // 2
        # Never split a stuffed 0xFF 0x00 pair.
        if data[cut - 1] == 0xFF:
            cut -= 1
        return data[:cut] + data[end:]
    out = bytearray(data)
    out[at + 1] = 0xD0 + ((data[at + 1] - 0xD0 + change) & 7)
    return bytes(out)


# Corruptions of the cjpeg restart-interval files: (name, progressive, scan, marker, change). The
# progressive scans follow cjpeg's 4:2:0 script: 0 is the DC first scan (DHT follows), 1 the
# luma AC 1-5 first scan, 5 the luma AC 1-63 refinement (another SOS follows), 9 the last scan.
RESYNC_CASES = (
    ("baseline_truncated_eoi", False, 0, 5, "truncate"),
    ("baseline_truncated_at_marker_eoi", False, 0, 4, "truncate_at_marker"),
    ("baseline_rst_two_ahead", False, 0, 2, 2),
    ("baseline_rst_one_behind", False, 0, 2, -1),
    ("baseline_rst_four_ahead", False, 0, 2, 4),
    ("progressive_dc_truncated_dht", True, 0, 4, "truncate"),
    ("progressive_ac_refine_truncated_sos", True, 5, 19, "truncate"),
    ("progressive_ac_refine_truncated_eoi", True, 9, 29, "truncate"),
    ("progressive_ac_first_rst_two_ahead", True, 1, 9, 2),
    ("progressive_ac_first_rst_one_behind", True, 1, 9, -1),
)
RESYNC_GROUP = "JPEG restart resynchronization"


def write_adam7(path, array):
    """Writes an 8-bit RGB Adam7-interlaced PNG, which GDAL cannot write.

    Args:
        path: The output file.
        array: ``(3, rows, cols)`` uint8 samples.

    Returns:
        The path, as a string.
    """
    _, height, width = array.shape
    pixels = np.ascontiguousarray(array.transpose(1, 2, 0))
    raw = bytearray()
    # Adam7 passes: (x0, y0, dx, dy).
    for x0, y0, dx, dy in ((0, 0, 8, 8), (4, 0, 8, 8), (0, 4, 4, 8), (2, 0, 4, 4), (0, 2, 2, 4), (1, 0, 2, 2), (0, 1, 1, 2)):
        sub = pixels[y0::dy, x0::dx]
        if sub.shape[0] == 0 or sub.shape[1] == 0:
            continue
        for row in sub:
            # Filter type 1 (Sub), so that the reader's unfiltering is exercised too.
            line = row.reshape(-1).astype(np.int16)
            filtered = line.copy()
            filtered[3:] = (line[3:] - line[:-3]) % 256
            raw += b"\x01" + filtered.astype(np.uint8).tobytes()

    def chunk(kind, body):
        return struct.pack(">I", len(body)) + kind + body + struct.pack(">I", zlib.crc32(kind + body))

    header = struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 1)
    png = b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", header) + chunk(b"IDAT", zlib.compress(bytes(raw), 9)) + chunk(b"IEND", b"")
    Path(path).write_bytes(png)
    return str(path)


def build_inputs(tmp):
    """Writes every compared file.

    Args:
        tmp: The directory to write them in.

    Returns:
        A list of ``(group, name, path, expect_lazy)`` tuples.
    """
    cases = []

    def jpeg(name, width, height, bands, progressive, group="JPEG"):
        options = ["PROGRESSIVE=ON"] if progressive else []
        path = write_gdal(tmp / f"{name}.jpg", "JPEG", pattern(width, height, bands), options=options)
        cases.append((group, name, path, True))
        return path

    for progressive in (False, True):
        kind = "progressive" if progressive else "baseline"
        for bands, label in ((1, "gray"), (3, "rgb420")):
            for width, height in ((1031, 773), (255, 255), (256, 255), (254, 256)):
                jpeg(f"{kind}_{label}_{width}x{height}", width, height, bands, progressive)
        for width, height in ((1024, 1), (1024, 2), (1024, 3), (1, 1024), (2, 1024), (3, 1024), (5, 1024)):
            jpeg(f"{kind}_rgb420_{width}x{height}", width, height, 3, progressive)
    for name in sorted((FIXTURES / "jpeg_sampling").glob("*.jpg")):
        cases.append(("JPEG (cjpeg fixtures)", name.stem, str(name), True))

    # Restart resynchronization: corrupted restart intervals, which libjpeg warns about.
    for name, progressive, scan, marker, change in RESYNC_CASES:
        source = FIXTURES / "jpeg_sampling" / f"{'progressive' if progressive else 'baseline'}_420_dri7_1031x133.jpg"
        path = tmp / f"{name}_1031x133.jpg"
        path.write_bytes(corrupt_restart(source.read_bytes(), scan, marker, change))
        cases.append((RESYNC_GROUP, path.stem, str(path), True))
    for name in sorted((FIXTURES / "jpeg_restart_resync").glob("*.jpg")):
        cases.append((RESYNC_GROUP, f"fixture_{name.stem}", str(name), True))

    # Progressive smoothing: scans removed from GDAL's progressive files.
    for bands, label, sizes, profiles in (
        (3, "rgb420", ((40, 17), (37, 40), (299, 105), (1031, 773)), SCAN_PROFILES),
        (1, "gray", ((37, 41), (1031, 773)), ("dc_only", "dc_unrefined", "ac_unrefined")),
    ):
        for width, height in sizes:
            for profile in profiles:
                name = f"smoothing_{label}_{profile}_{width}x{height}"
                path = write_gdal(tmp / f"{name}.jpg", "JPEG", pattern(width, height, bands, seed=width * height), options=["PROGRESSIVE=ON"])
                drop_scans(path, profile)
                cases.append(("JPEG progressive smoothing", name, path, True))
    for name in sorted((FIXTURES / "progressive_smoothing").glob("*.jpg")):
        cases.append(("JPEG progressive smoothing", f"jpegtran_{name.stem}", str(name), True))

    # A JPEG whose .ovr sidecar replaces its DCT-scaled overviews.
    path = jpeg("baseline_rgb420_with_ovr", 1031, 773, 3, False, group="Sidecars")
    with gdal.Open(path) as ds:
        ds.BuildOverviews("AVERAGE", [3, 9])

    def png(name, array, gdal_type=gdal.GDT_Byte, group="PNG", **kwargs):
        path = write_gdal(tmp / f"{name}.png", "PNG", array, gdal_type, **kwargs)
        cases.append((group, name, path, True))
        return path

    w, h = 517, 389
    for bits in (1, 2, 4):
        png(f"gray{bits}", pattern(w, h, 1) >> (8 - bits), options=[f"NBITS={bits}"])
    png("gray8", pattern(w, h, 1))
    png("gray8_trns", pattern(w, h, 1), nodata=0)
    png("gray16", pattern(w, h, 1, np.uint16), gdal.GDT_UInt16)
    png("gray16_trns", pattern(w, h, 1, np.uint16), gdal.GDT_UInt16, nodata=65535)
    png("gray_alpha8", pattern(w, h, 2), alpha=True)
    png("gray_alpha16", pattern(w, h, 2, np.uint16), gdal.GDT_UInt16, alpha=True)
    png("rgb8", pattern(w, h, 3))
    png("rgb16", pattern(w, h, 3, np.uint16), gdal.GDT_UInt16)
    png("rgba8", pattern(w, h, 4), alpha=True)
    png("rgba16", pattern(w, h, 4, np.uint16), gdal.GDT_UInt16, alpha=True)
    palette = [(i, 255 - i, (i * 7) % 256, 0 if i == 3 else (255 if i % 5 else 128)) for i in range(256)]
    png("palette8_trns", pattern(w, h, 1), color_table=palette)
    png("palette4_trns", pattern(w, h, 1) >> 4, color_table=palette[:16], options=["NBITS=4"])
    cases.append(("PNG", "rgb8_adam7", write_adam7(tmp / "rgb8_adam7.png", pattern(w, h, 3)), False))

    # A PNG with GDAL's external overviews and per-dataset mask.
    path = png("rgb8_ovr_msk", pattern(w, h, 3), group="Sidecars")
    with gdal.Open(path) as ds:
        ds.CreateMaskBand(gdal.GMF_PER_DATASET)
        mask = np.full((h, w), 255, np.uint8)
        mask[100:200, 50:300] = 0
        ds.GetRasterBand(1).GetMaskBand().WriteArray(mask)
    with gdal.Open(path) as ds:
        ds.BuildOverviews("NEAREST", [2, 4])
    return cases


def max_diff(actual, expected):
    """The largest absolute difference, or a string saying why the arrays cannot be compared."""
    # GDAL reads one band as (rows, cols), terrio a whole one-band raster as (1, rows, cols).
    actual, expected = (np.asarray(a).reshape((-1, *np.shape(a)[-2:])) for a in (actual, expected))
    if actual.shape != expected.shape:
        return f"shape {actual.shape} != {expected.shape}"
    if actual.size == 0:
        return 0
    return int(np.abs(actual.astype(np.int64) - expected.astype(np.int64)).max())


def windows(width, height):
    """A forward window, then a backward one, both within the raster."""
    later = (width // 3, height // 2, max(width // 2, 1), max(height - height // 2, 1))
    earlier = (0, 0, max(width * 2 // 3, 1), max(height // 3, 1))
    return later, earlier


def gdal_overviews(ds):
    """The overviews of every band, ``[level][band]``."""
    band = ds.GetRasterBand(1)
    return [[ds.GetRasterBand(b + 1).GetOverview(i) for b in range(ds.RasterCount)] for i in range(band.GetOverviewCount())]


def compare(path, expect_lazy, expect_warning=False):
    """Compares terrio's reads of one file with GDAL's.

    Args:
        path: The file.
        expect_lazy: Whether terrio should read it lazily by rows.
        expect_warning: Whether the file is corrupt, so that GDAL (libjpeg) must warn about it.

    Returns:
        ``(status, detail)``: ``identical`` when every check agrees exactly.
    """
    gdal.ErrorReset()
    messages = []
    gdal.PushErrorHandler(lambda cls, _no, msg: messages.append(msg) if cls >= gdal.CE_Warning else None)
    try:
        ref = gdal.Open(path)
        ref_whole = ref.ReadAsArray()
        ref_overviews = gdal_overviews(ref)
        ref_overview_pixels = [np.stack([b.ReadAsArray() for b in level]) for level in ref_overviews]
    finally:
        gdal.PopErrorHandler()
    if expect_warning and not messages:
        return "error", "GDAL read the corrupted file without a warning"
    if messages and not expect_warning:
        return "error", "GDAL warned: " + "; ".join(messages)
    raster = terrio.open_raster(path, lazy=True)
    band = ref.GetRasterBand(1)
    w, h, n = ref.RasterXSize, ref.RasterYSize, ref.RasterCount
    dtype = gdal.GetDataTypeName(band.DataType)
    problems = []

    def check(label, actual, expected):
        if actual != expected:
            problems.append(f"{label} {actual} != {expected}")

    check("lazy", raster.is_lazy, expect_lazy)
    check("size", (raster.width, raster.height, raster.count), (w, h, n))
    check("dtype", raster.dtype, {"Byte": "uint8", "UInt16": "uint16"}[dtype])
    check("overviews", [tuple(o) for o in raster.overviews], [(lvl[0].XSize, lvl[0].YSize) for lvl in ref_overviews])
    check("nodata", raster.nodata, band.GetNoDataValue())
    table = band.GetColorTable()
    expected_table = [tuple(table.GetColorEntry(i)) for i in range(table.GetCount())] if table else None
    actual_table = raster.band_color_table(1)
    check("colour table", [tuple(c) for c in actual_table] if actual_table else None, expected_table)
    files = terrio.dataset_files(path)["files"]
    check("files", sorted(Path(f).name for f in files), sorted(Path(f).name for f in ref.GetFileList()))
    if problems:
        return "differs", "; ".join(problems)

    reads = {}
    whole = raster.read()
    reads["whole"] = (whole, ref_whole)
    later, earlier = windows(w, h)
    reads[f"forward window {later}"] = (raster.read(window=later), ref.ReadAsArray(*later))
    reads[f"backward window {earlier}"] = (raster.read(window=earlier), ref.ReadAsArray(*earlier))
    last = n
    reads[f"band {last} window {later}"] = (raster.read(band=last, window=later), ref.GetRasterBand(last).ReadAsArray(*later))
    masks = raster.read_resampled_masks((w, h), overview="NONE")
    ref_masks = np.stack([ref.GetRasterBand(b + 1).GetMaskBand().ReadAsArray() for b in range(n)])
    reads["masks"] = (masks, ref_masks)
    for i, (level, pixels) in enumerate(zip(ref_overviews, ref_overview_pixels)):
        ow, oh = level[0].XSize, level[0].YSize
        reads[f"overview {i} ({ow} x {oh})"] = (raster.read(overview=i), pixels)
        if i == 0:
            win = windows(ow, oh)[0]
            ref_win = np.stack([b.ReadAsArray(*win) for b in level])
            reads[f"overview 0 window {win}"] = (raster.read(window=win, overview=0), ref_win)
    details, worst = [], 0
    for label, (actual, expected) in reads.items():
        diff = max_diff(actual, expected)
        if isinstance(diff, str):
            return "differs", f"{label}: {diff}"
        worst = max(worst, diff)
        if diff:
            details.append(f"{label} max |diff| {diff}")
    status = "identical" if worst == 0 else "differs"
    summary = f"{w} x {h} x {n} {dtype}, overviews {[(lvl[0].XSize, lvl[0].YSize) for lvl in ref_overviews]}, {len(reads)} reads"
    if expect_warning:
        summary += f" (GDAL warned: {messages[0].strip()})"
    return status, summary + ("; " + "; ".join(details) if details else ", max |diff| 0")


def main():
    """Report every file's comparison, failing on differences or infrastructure errors."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--json", action="store_true")
    args = parser.parse_args()
    results = []
    with tempfile.TemporaryDirectory() as tmp:
        for group, name, path, expect_lazy in build_inputs(Path(tmp)):
            try:
                status, detail = compare(path, expect_lazy, expect_warning=group == RESYNC_GROUP)
            except Exception as e:  # noqa: BLE001 - every file is reported
                status, detail = "error", f"{type(e).__name__}: {e}"
            results.append({"group": group, "name": name, "status": status, "detail": detail})
    print(json.dumps(results, indent=2) if args.json else "\n".join(f"{r['group']}: {r['name']}: {r['status']}: {r['detail']}" for r in results))
    raise SystemExit(any(r["status"] != "identical" for r in results))


if __name__ == "__main__":
    main()
