"""The color interpretation `terrio.rio` writes (rasterio not needed).

A dataset's color interpretation, set with `colorinterp`, copied by `shutil.copy` or kept by an
update, reads back as it was set, but in YCbCr, as GDAL writes it: a GeoTIFF given
`PHOTOMETRIC=YCBCR` reads back red, green and blue on its first three bands, and a COG of three JPEG
Byte bands on those of them set `undefined`. Given no `PHOTOMETRIC`, which a COG never takes and an
update passes only for an RGB file, the GeoTIFF writer gives three Byte bands, or four compressed
with WebP, the red, green and blue interpretation unless told otherwise, as it does with
`PHOTOMETRIC=YCBCR`; `terrio.rio` sends it each band whose interpretation differs from that.

Such bands came back with red, green or blue on every band whose interpretation was not sent:
`undefined` x 3 as `undefined, green, blue`, `gray, undefined, undefined` as RGB.

The other writers take neither `PHOTOMETRIC` nor `ALPHA` and give the bands roles by their
count (JPEG 2000, PNG, WebP, Zarr and GRIB each their own): a new dataset reports those, as its
file reads back when none is set.
"""

import struct

import numpy as np
import pytest

import terrio.rio as rio
from terrio.rio import shutil as rio_shutil
from terrio.rio.enums import ColorInterp
from terrio.rio.transform import from_origin

U, GRAY, ALPHA = ColorInterp.undefined, ColorInterp.gray, ColorInterp.alpha
R, G, B = ColorInterp.red, ColorInterp.green, ColorInterp.blue
T = from_origin(500000, 4100000, 30, 30)
MASK = np.full((48, 64), 255, np.uint8)
MASK[:8] = 0
# Interpretations of three bands that are not red, green and blue, and two that are colors.
NOT_RGB = [(U, U, U), (GRAY, U, U), (U, G, B), (GRAY, GRAY, GRAY)]
COLORS = [(R, G, B), (B, G, R)]


def _gdal_gray_first(colorinterp):
    """What GDAL 3.13.3 writes for `colorinterp` on a gray (MINISBLACK) GeoTIFF or COG: band 1 given
    as `undefined` reads back `gray` while no other band has an interpretation of its own, so
    `undefined` x 3 reads back `gray, undefined, undefined` (`create` + `colorinterp`, `CreateCopy`
    and an update alike) and `undefined, green, blue` keeps its `undefined`."""
    return (GRAY, *colorinterp[1:]) if colorinterp == (U, U, U) else colorinterp


def _write(
    path, driver, colorinterp=None, count=3, dtype="uint8", mask=False, exact=True, **options
):
    """Writes a 64 x 48 raster, with `colorinterp` set unless it is None, and a mask if asked.
    Its pixels are checked when read back unless the compression loses them (`exact=False`).

    Returns:
        tuple: `dst.colorinterp` before the file is written.
    """
    pixels = (np.arange(count * 48 * 64) % 251).astype(dtype).reshape(count, 48, 64)
    with rio.open(
        path,
        "w",
        driver=driver,
        width=64,
        height=48,
        count=count,
        dtype=dtype,
        crs="EPSG:32611",
        transform=T,
        **options,
    ) as dst:
        if colorinterp is not None:
            dst.colorinterp = colorinterp
        dst.write(pixels)
        if mask:
            dst.write_mask(MASK)
        before = dst.colorinterp
    if exact:
        with rio.open(path) as src:
            assert np.array_equal(src.read(), pixels)
    return before


def _read_back(path):
    """The file's color interpretation, as read."""
    with rio.open(path) as src:
        return src.colorinterp


# Each way the writer writes a file: whole (`Raster.write`: a GeoTIFF that fits in memory, a COG
# with a mask) or in rows (a GeoTIFF above `TERRIO_RIO_IN_MEMORY_LIMIT`, a COG without a mask).
WAYS = pytest.mark.parametrize(
    "driver, mask, limit",
    [("GTiff", False, None), ("GTiff", False, "1000"), ("COG", True, None), ("COG", False, None)],
    ids=["gtiff-whole", "gtiff-rows", "cog-whole", "cog-rows"],
)


@WAYS
@pytest.mark.parametrize("colorinterp", NOT_RGB + COLORS, ids=lambda c: "-".join(i.name for i in c))
def test_three_byte_bands_read_back_the_color_interpretation_they_were_given(
    tmp_path, monkeypatch, driver, mask, limit, colorinterp
):
    """Three Byte bands keep the interpretation set on the dataset, in a GeoTIFF and in a COG."""
    if limit:
        monkeypatch.setenv("TERRIO_RIO_IN_MEMORY_LIMIT", limit)
    path = tmp_path / "a.tif"
    _write(path, driver, colorinterp, mask=mask)
    assert _read_back(path) == colorinterp


@WAYS
def test_three_byte_bands_are_red_green_and_blue_by_default(
    tmp_path, monkeypatch, driver, mask, limit
):
    """Without an interpretation set, three Byte bands are written red, green and blue, and the
    dataset says so before it is written: a COG writer said `gray, undefined, undefined`."""
    if limit:
        monkeypatch.setenv("TERRIO_RIO_IN_MEMORY_LIMIT", limit)
    path = tmp_path / "a.tif"
    assert _write(path, driver, mask=mask) == (R, G, B)
    assert _read_back(path) == (R, G, B)


@pytest.mark.parametrize(
    "colorinterp",
    [None, (GRAY, U, U, U), (U, U, U, U), (R, G, B, ALPHA), (R, G, B, U)],
    ids=lambda c: "default" if c is None else "-".join(i.name for i in c),
)
def test_a_cog_of_four_byte_bands_compressed_with_webp_reads_back_its_color_interpretation(
    tmp_path, colorinterp
):
    """Four Byte bands compressed with WebP are written red, green, blue and undefined by default,
    and keep any other interpretation set: `gray, undefined, undefined, undefined` came back as
    the default."""
    path = tmp_path / "a.tif"
    before = _write(path, "COG", colorinterp, count=4, compress="webp", webp_lossless=True)
    expected = (R, G, B, U) if colorinterp is None else colorinterp
    assert before == expected
    assert _read_back(path) == expected


@pytest.mark.parametrize("colorinterp", NOT_RGB + COLORS, ids=lambda c: "-".join(i.name for i in c))
def test_shutil_copy_to_a_cog_keeps_the_source_color_interpretation(tmp_path, colorinterp):
    """`shutil.copy` to a COG keeps its GeoTIFF source's interpretation of three Byte bands."""
    src = tmp_path / "src.tif"
    expected = _gdal_gray_first(colorinterp)
    _write(src, "GTiff", colorinterp, photometric="minisblack")
    assert _read_back(src) == expected
    rio_shutil.copy(str(src), str(tmp_path / "copy.tif"), driver="COG")
    assert _read_back(tmp_path / "copy.tif") == expected


@pytest.mark.parametrize(
    "count, dtype, colorinterp, expected",
    [
        (4, "uint8", None, (GRAY, U, U, U)),
        (4, "uint8", (GRAY, U, U, U), (GRAY, U, U, U)),
        (4, "uint8", (R, G, B, ALPHA), (R, G, B, ALPHA)),
        (3, "uint16", None, (GRAY, U, U)),
        (3, "uint16", (U, U, U), (GRAY, U, U)),  # GDAL 3.13.3: Gray first, as Create gives
        (3, "uint16", (R, G, B), (R, G, B)),
        (5, "uint8", (R, G, B, U, U), (R, G, B, U, U)),
    ],
    ids=[
        "4-byte",
        "4-byte-gray",
        "4-byte-rgba",
        "3-uint16",
        "3-uint16-undefined",
        "3-uint16-rgb",
        "5-byte-rgb",
    ],
)
def test_other_cogs_keep_their_default_and_their_color_interpretation(
    tmp_path, count, dtype, colorinterp, expected
):
    """Other band counts and types (four Byte bands without WebP, three UInt16 bands, five Byte
    bands) are written gray, then undefined, by default, and keep the interpretation set."""
    path = tmp_path / "a.tif"
    before = _write(path, "COG", colorinterp, count=count, dtype=dtype)
    assert before == (
        expected if colorinterp is None else colorinterp
    )  # the dataset says what was set
    assert _read_back(path) == expected


# Files of three Byte bands in each layout an update reads: a GeoTIFF RGB by default, a
# MINISBLACK one, one above `TERRIO_RIO_IN_MEMORY_LIMIT` (updated in rows) and a COG.
@pytest.mark.parametrize(
    "driver, options, limit",
    [
        ("GTiff", {}, None),
        ("GTiff", {"photometric": "minisblack"}, None),
        ("GTiff", {}, "1000"),
        ("COG", {}, None),
    ],
    ids=["gtiff", "gtiff-minisblack", "gtiff-rows", "cog"],
)
@pytest.mark.parametrize("colorinterp", NOT_RGB + COLORS, ids=lambda c: "-".join(i.name for i in c))
def test_an_update_keeps_the_color_interpretation_of_three_byte_bands(
    tmp_path, monkeypatch, driver, options, limit, colorinterp
):
    """An update (`r+`) writes three Byte bands back with the interpretation they had. It
    passes the writer `PHOTOMETRIC` only for an RGB file, and without it the writer makes
    them red, green and blue: `undefined` x 3 came back as `undefined, green, blue`, and
    `gray, undefined, undefined` as RGB."""
    path = tmp_path / "a.tif"
    expected = _gdal_gray_first(colorinterp) if options else colorinterp  # MINISBLACK only
    _write(path, driver, colorinterp, **options)
    assert _read_back(path) == expected
    if limit:
        monkeypatch.setenv("TERRIO_RIO_IN_MEMORY_LIMIT", limit)
    with rio.open(path, "r+") as dst:
        dst.update_tags(note="updated")
    with rio.open(path) as src:
        assert src.tags()["note"] == "updated"
        assert src.colorinterp == expected


@pytest.mark.parametrize(
    "colorinterp",
    [None, (U, U, U), (GRAY, U, U), (B, G, R)],
    ids=lambda c: "default" if c is None else "-".join(i.name for i in c),
)
def test_jpeg_ycbcr_bands_read_back_red_green_and_blue(tmp_path, colorinterp):
    """A GeoTIFF of three Byte bands compressed with JPEG in YCbCr (`photometric="ycbcr"`) reads
    back red, green and blue whatever interpretation was set, as GDAL 3.13.3 writes it (its
    GDAL_METADATA holds none); the dataset says what was set before it is written."""
    path = tmp_path / "a.tif"
    before = _write(path, "GTiff", colorinterp, exact=False, compress="jpeg", photometric="ycbcr")
    assert before == ((R, G, B) if colorinterp is None else colorinterp)
    assert _read_back(path) == (R, G, B)


def test_non_jpeg_ycbcr_bands_use_supported_color_interpretations(tmp_path):
    """Non-JPEG YCbCr TIFF metadata maps GDAL component names to rio enum members."""
    import terrio
    from terrio.rio._tiff import default_structure

    path = tmp_path / "ycbcr.tif"
    # A real uncompressed 2x2 YCbCr TIFF with 1x1 chroma subsampling. Terrio's writer
    # only emits YCbCr with JPEG, so construct this supported input format directly.
    tags = [
        (256, 4, 1, 2),
        (257, 4, 1, 2),
        (258, 3, 3, 146),
        (259, 3, 1, 1),
        (262, 3, 1, 6),
        (273, 4, 1, 152),
        (277, 3, 1, 3),
        (278, 4, 1, 2),
        (279, 4, 1, 12),
        (284, 3, 1, 1),
        (530, 3, 2, 0x00010001),
    ]
    path.write_bytes(
        b"II"
        + struct.pack("<HIH", 42, 8, len(tags))
        + b"".join(struct.pack("<HHII", *tag) for tag in tags)
        + struct.pack("<IHHH", 0, 8, 8, 8)
        + bytes([100, 128, 128] * 4)
    )
    native = terrio.open_raster(str(path))
    assert default_structure(native).colorinterp == [ColorInterp.Y, ColorInterp.Cb, ColorInterp.Cr]
    # The rio TIFF layer advertises the decoded RGB output after reading the native metadata.
    assert _read_back(path) == (R, G, B)


def _case(driver, extension, count, dtype="uint8", **options):
    name = "-".join([driver, str(count), dtype, *(f"{k}-{v}" for k, v in options.items())])
    return pytest.param(driver, extension, count, dtype, options, id=name)


@pytest.mark.parametrize(
    "driver, extension, count, dtype, options",
    [
        _case("JP2", "jp2", 1),
        _case("JP2", "jp2", 2),
        _case("JP2", "jp2", 3),
        _case("JP2", "jp2", 3, "uint16"),
        _case("JP2", "jp2", 4),
        _case("JP2", "jp2", 5),
        _case("JP2", "jp2", 4, alpha="yes"),
        _case("JPEG", "jpg", 1),
        _case("JPEG", "jpg", 3, photometric="minisblack"),
        _case("PNG", "png", 2),
        _case("PNG", "png", 3, photometric="minisblack"),
        _case("PNG", "png", 4),
        _case("WEBP", "webp", 3),
        _case("WEBP", "webp", 4),
        _case("Zarr", "zarr", 1),
        _case("Zarr", "zarr", 3),
        _case("GRIB", "grib2", 1),
        _case("GRIB", "grib2", 3),
        _case("ENVI", "envi", 3, photometric="rgb"),
        _case("ENVI", "envi", 2, alpha="yes"),
    ],
)
def test_a_new_dataset_reports_the_color_interpretation_its_file_reads_back(
    tmp_path, driver, extension, count, dtype, options
):
    """Written with no interpretation set, the bands read back as the dataset reported them
    before the file was written. A new dataset of another format than GeoTIFF reported gray,
    then undefined, whatever its writer gives: JPEG 2000 files of three and four bands are sRGB,
    PNGs and WebPs RGB or RGBA, and Zarr and GRIB bands undefined. It also took `photometric`
    and `alpha`, which only the GeoTIFF writer takes."""
    path = tmp_path / f"a.{extension}"
    before = _write(path, driver, count=count, dtype=dtype, exact=False, **options)
    assert before == _read_back(path)


@pytest.mark.parametrize("colorinterp", NOT_RGB + COLORS, ids=lambda c: "-".join(i.name for i in c))
def test_zarr_bands_read_back_the_color_interpretation_they_were_given(tmp_path, colorinterp):
    """Bands of a Zarr array keep the interpretation set. Its writer makes several bands
    undefined unless told otherwise, and the dataset took a gray first band for its default and
    did not send it: `gray, undefined, undefined` came back undefined x 3."""
    path = tmp_path / "a.zarr"
    _write(path, "Zarr", colorinterp)
    assert _read_back(path) == colorinterp


def test_jpeg_color_interpretation_and_copies(tmp_path):
    """Three-band JPEGs read back red, green and blue across lazy, eager and rio readers and keep
    those roles when copied to GeoTIFF or COG (including JPEG-compressed COG); one-band JPEGs stay
    gray."""
    import terrio

    rgb_path = tmp_path / "rgb.jpg"
    assert _write(rgb_path, "JPEG", count=3, exact=False) == (R, G, B)
    assert _read_back(rgb_path) == (R, G, B)
    assert [m["color_interp"] for m in terrio.open(str(rgb_path)).band_metadata] == [
        "Red",
        "Green",
        "Blue",
    ]
    assert [m["color_interp"] for m in terrio.open_raster(str(rgb_path)).band_metadata] == [
        "Red",
        "Green",
        "Blue",
    ]

    for name, options in (
        ("copy.tif", {"driver": "GTiff"}),
        ("copy-cog.tif", {"driver": "COG"}),
        ("copy-cog-jpeg.tif", {"driver": "COG", "compress": "JPEG"}),
    ):
        out = tmp_path / name
        rio_shutil.copy(rgb_path, out, **options)
        assert _read_back(out) == (R, G, B), name

    for name, kwargs in (
        ("convert.tif", {"format": "GTiff"}),
        ("convert-cog.tif", {"format": "COG"}),
        ("convert-cog-jpeg.tif", {"format": "COG", "compress": "JPEG"}),
    ):
        out = tmp_path / name
        terrio.convert(str(rgb_path), str(out), **kwargs)
        assert _read_back(out) == (R, G, B), name

    gray_path = tmp_path / "gray.jpg"
    assert _write(gray_path, "JPEG", count=1, exact=False) == (GRAY,)
    assert _read_back(gray_path) == (GRAY,)
    assert [m["color_interp"] for m in terrio.open(str(gray_path)).band_metadata] == ["Gray"]
    assert [m["color_interp"] for m in terrio.open_raster(str(gray_path)).band_metadata] == ["Gray"]
    for name, options in (
        ("gray-copy.tif", {"driver": "GTiff"}),
        ("gray-cog.tif", {"driver": "COG"}),
    ):
        out = tmp_path / name
        rio_shutil.copy(gray_path, out, **options)
        assert _read_back(out) == (GRAY,), name
