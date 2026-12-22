"""Non-GeoTIFF geotransform presence in `terrio.rio`.

A raster whose real geotransform is `Affine(1, 0, 0, 0, -1, height)` (pixels one unit wide with
lower-left corner at `(0, 0)`) must keep its transform across every format, not only GeoTIFF.
Rasters that genuinely lack a geotransform must still open with `Affine.identity()` and
`has_transform == False`.
"""

import struct
import warnings
from pathlib import Path

import numpy as np
import pytest
from affine import Affine

import terrio
import terrio.rio as rio
import terrio.rio.shutil

WGS84 = (
    'GEOGCS["WGS 84",DATUM["WGS_1984",SPHEROID["WGS 84",6378137,298.257223563]],'
    'PRIMEM["Greenwich",0],UNIT["degree",0.0174532925199433]]'
)


def _write_grib2(path: Path, west: float, south: float, step: float, n: int, scan: int) -> None:
    def u(size: int, value: int) -> bytes:
        return value.to_bytes(size, "big")

    def micro(deg: float) -> bytes:
        v = round(deg * 1e6)
        return u(4, abs(v) | (0x80000000 if v < 0 else 0))

    north_first = 1000 * np.arange(n)[:, None] + np.arange(n)[None, :]
    rows = north_first[::-1] if scan & 0x40 else north_first
    lat_south, lat_north = south + step / 2, south + n * step - step / 2
    la1, la2 = (lat_south, lat_north) if scan & 0x40 else (lat_north, lat_south)
    lo1, lo2 = west + step / 2, west + n * step - step / 2
    sec1 = (
        u(4, 21)
        + bytes([1])
        + u(2, 7)
        + u(2, 0)
        + bytes([2, 1, 1])
        + u(2, 2026)
        + bytes([12, 1, 0, 0, 0, 0, 1])
    )
    grid = (
        bytes([6, 0])
        + u(4, 0)
        + bytes([0])
        + u(4, 0)
        + bytes([0])
        + u(4, 0)
        + u(4, n)
        + u(4, n)
        + u(4, 0)
        + u(4, 0xFFFFFFFF)
        + micro(la1)
        + micro(lo1)
        + bytes([0x30])
        + micro(la2)
        + micro(lo2)
        + u(4, round(step * 1e6))
        + u(4, round(step * 1e6))
        + bytes([scan])
    )
    sec3 = u(4, 14 + len(grid)) + bytes([3, 0]) + u(4, n * n) + bytes([0, 0]) + u(2, 0) + grid
    product = (
        bytes([1, 1, 2, 0, 0])
        + u(2, 0)
        + bytes([0, 1])
        + u(4, 0)
        + bytes([103, 0])
        + u(4, 2)
        + bytes([255, 0])
        + u(4, 0)
    )
    sec4 = u(4, 9 + len(product)) + bytes([4]) + u(2, 0) + u(2, 0) + product
    sec5 = (
        u(4, 21)
        + bytes([5])
        + u(4, n * n)
        + u(2, 0)
        + struct.pack(">f", 0.0)
        + u(2, 0)
        + u(2, 0)
        + bytes([24, 0])
    )
    sec6 = u(4, 6) + bytes([6, 255])
    packed = b"".join(int(v).to_bytes(3, "big") for v in rows.ravel())
    sec7 = u(4, 5 + len(packed)) + bytes([7]) + packed
    body = sec1 + sec3 + sec4 + sec5 + sec6 + sec7 + b"7777"
    path.write_bytes(b"GRIB" + u(2, 0) + bytes([0, 2]) + u(8, 16 + len(body)) + body)


def _write_ascii_grid(path: Path, west: float, south: float, step: float, n: int) -> None:
    rows = "\n".join(" ".join(str(1000 * r + c) for c in range(n)) for r in range(n))
    path.write_text(
        f"ncols {n}\nnrows {n}\nxllcorner {west}\nyllcorner {south}\ncellsize {step}\n{rows}\n"
    )
    path.with_suffix(".prj").write_text(WGS84)


def _write_plain_netcdf3(path: Path, width: int = 4, height: int = 4) -> None:
    """Minimal classic NetCDF-3 file with a single 2D variable and no georeferencing."""
    nc = bytearray()
    nc += b"CDF\x01"
    nc += (0).to_bytes(4, "big")
    nc += (10).to_bytes(4, "big") + (2).to_bytes(4, "big")
    for name, length in [(b"y\x00\x00\x00", height), (b"x\x00\x00\x00", width)]:
        nc += (1).to_bytes(4, "big") + name + length.to_bytes(4, "big")
    nc += (0).to_bytes(8, "big")
    nc += (11).to_bytes(4, "big") + (1).to_bytes(4, "big")
    nc += (5).to_bytes(4, "big") + b"band1\x00\x00\x00"
    nc += (2).to_bytes(4, "big") + (0).to_bytes(4, "big") + (1).to_bytes(4, "big")
    nc += (0).to_bytes(8, "big")
    nc += (5).to_bytes(4, "big")
    nc += (width * height * 4).to_bytes(4, "big")
    nc += (len(nc) + 4).to_bytes(4, "big")
    for i in range(width * height):
        nc += struct.pack(">f", float(i))
    path.write_bytes(bytes(nc))


def _write_header_and_container_fixtures(tmp_path: Path) -> tuple[list[Path], list[Path]]:
    """Builds unreferenced and `(1, 0, 0, 0, -1, 4)` georeferenced fixtures across formats."""
    pixels = bytes([7] * 16)

    # EHdr
    ehdr_plain = tmp_path / "plain.bil"
    ehdr_plain.write_bytes(pixels)
    (tmp_path / "plain.hdr").write_text("NROWS 4\nNCOLS 4\nNBANDS 1\nNBITS 8\n")
    ehdr_ref = tmp_path / "ref.bil"
    ehdr_ref.write_bytes(pixels)
    (tmp_path / "ref.hdr").write_text(
        "NROWS 4\nNCOLS 4\nNBANDS 1\nNBITS 8\nXLLCORNER 0\nYLLCORNER 0\nCELLSIZE 1\n"
    )

    # ENVI
    envi_plain = tmp_path / "plain.bsq"
    envi_plain.write_bytes(pixels)
    (tmp_path / "plain.bsq.hdr").write_text(
        "ENVI\nsamples = 4\nlines = 4\nbands = 1\ndata type = 1\ninterleave = bsq\n"
    )
    envi_ref = tmp_path / "ref.bsq"
    envi_ref.write_bytes(pixels)
    (tmp_path / "ref.bsq.hdr").write_text(
        "ENVI\nsamples = 4\nlines = 4\nbands = 1\ndata type = 1\ninterleave = bsq\n"
        "map info = {Geographic Lat/Lon, 1, 1, 0, 4, 1, 1, WGS-84}\n"
    )

    # ERS
    (tmp_path / "plain_ers").write_bytes(pixels)
    ers_plain = tmp_path / "plain_ers.ers"
    ers_plain.write_text(
        'DatasetHeader Begin\n  Version = "6.0"\n  DataSetType = ERStorage\n'
        "  DataType = Raster\n  ByteOrder = LSBFirst\n  RasterInfo Begin\n"
        "    CellType = Unsigned8BitInteger\n    NrOfLines = 4\n"
        "    NrOfCellsPerLine = 4\n    NrOfBands = 1\n  RasterInfo End\nDatasetHeader End\n"
    )
    (tmp_path / "ref_ers").write_bytes(pixels)
    ers_ref = tmp_path / "ref_ers.ers"
    ers_ref.write_text(
        'DatasetHeader Begin\n  Version = "6.0"\n  DataSetType = ERStorage\n'
        "  DataType = Raster\n  ByteOrder = LSBFirst\n  RasterInfo Begin\n"
        "    CellType = Unsigned8BitInteger\n    NrOfLines = 4\n"
        "    NrOfCellsPerLine = 4\n    NrOfBands = 1\n"
        "    CellInfo Begin\n      Xdimension = 1\n      Ydimension = 1\n    CellInfo End\n"
        "    RegistrationCoord Begin\n      Eastings = 0\n      Northings = 4\n"
        "    RegistrationCoord End\n  RasterInfo End\nDatasetHeader End\n"
    )

    # Idrisi RST
    rst_base = (
        "file format : IDRISI Raster A.1\nfile title  :\ndata type   : byte\n"
        "file type   : binary\ncolumns     : 4\nrows        : 4\n"
        "ref. system : plane\nref. units  : m\nunit dist.  : 1.0000000\n"
    )
    rst_plain = tmp_path / "plain.rst"
    rst_plain.write_bytes(pixels)
    (tmp_path / "plain.rdc").write_text(rst_base)
    rst_partial = tmp_path / "partial.rst"
    rst_partial.write_bytes(pixels)
    (tmp_path / "partial.rdc").write_text(rst_base + "min. x      : 0.0\nmax. x      : 4.0\n")
    rst_ref = tmp_path / "ref.rst"
    rst_ref.write_bytes(pixels)
    (tmp_path / "ref.rdc").write_text(
        rst_base + "min. x      : 0.0\nmax. x      : 4.0\nmin. y      : 0.0\nmax. y      : 4.0\n"
    )

    # VRT
    vrt_plain = tmp_path / "plain.vrt"
    vrt_plain.write_text(
        '<VRTDataset rasterXSize="4" rasterYSize="4">'
        '<VRTRasterBand dataType="Byte" band="1"/></VRTDataset>'
    )
    vrt_ref = tmp_path / "ref.vrt"
    vrt_ref.write_text(
        '<VRTDataset rasterXSize="4" rasterYSize="4">'
        "<GeoTransform>0, 1, 0, 4, 0, -1</GeoTransform>"
        '<VRTRasterBand dataType="Byte" band="1"/></VRTDataset>'
    )

    # Plain NetCDF-3 and plain Zarr v2
    nc_plain = tmp_path / "plain.nc"
    _write_plain_netcdf3(nc_plain, 4, 4)
    zarr_plain = tmp_path / "plain.zarr"
    zarr_plain.mkdir()
    (zarr_plain / ".zarray").write_text(
        '{"zarr_format":2,"shape":[4,4],"chunks":[4,4],"dtype":"<u1",'
        '"compressor":null,"fill_value":0,"order":"C","filters":null}'
    )
    (zarr_plain / "0.0").write_bytes(pixels)

    # Plain JP2 with PAM sidecar adding (0, 1, 0, 4, 0, -1)
    jp2_pam = tmp_path / "pam.jp2"
    with rio.open(jp2_pam, "w", driver="JP2", width=4, height=4, count=1, dtype="uint8") as dst:
        dst.write(np.full((1, 4, 4), 7, dtype=np.uint8))
    Path(f"{jp2_pam}.aux.xml").write_text(
        "<PAMDataset><GeoTransform>0, 1, 0, 4, 0, -1</GeoTransform></PAMDataset>"
    )

    unreferenced = [
        ehdr_plain,
        envi_plain,
        ers_plain,
        rst_plain,
        rst_partial,
        vrt_plain,
        nc_plain,
        zarr_plain,
    ]
    referenced = [ehdr_ref, envi_ref, ers_ref, rst_ref, vrt_ref, jp2_pam]
    return unreferenced, referenced


FLIPPED_IDENTITY_GRID_CASES = [
    ("GRIB2", 0, 0, 1, 10, 0x40),
    ("GRIB2", 0, 0, 1, 20, 0x40),
    ("GRIB2", 0, 0, 1, 90, 0x40),
    ("GRIB2", 0, 0, 1, 10, 0x00),
    ("GRIB2", 0, 0, 0.5, 10, 0x40),
    ("GRIB2", 10, 10, 1, 10, 0x40),
    ("GRIB2", 0, -10, 1, 10, 0x40),
    ("ASCII", 0, 0, 1, 10, None),
    ("ASCII", 0, 0, 1, 4, None),
    ("ASCII", 1, 0, 1, 10, None),
]

GRID_CASE_IDS = [
    f"{k}-{n}x{n}-{step}deg-({w},{s})-scan{sc}"
    for k, w, s, step, n, sc in FLIPPED_IDENTITY_GRID_CASES
]


@pytest.mark.parametrize(
    "kind,west,south,step,n,scan", FLIPPED_IDENTITY_GRID_CASES, ids=GRID_CASE_IDS
)
def test_grib2_and_ascii_flipped_identity_transform_preserved(
    tmp_path: Path, kind: str, west: float, south: float, step: float, n: int, scan: int | None
) -> None:
    """GRIB2 and Esri ASCII grids with `(1, 0, 0, 0, -1, height)` keep their transform."""
    if kind == "GRIB2":
        path = tmp_path / "grid.grib2"
        assert scan is not None
        _write_grib2(path, west, south, step, n, scan)
    else:
        path = tmp_path / "grid.asc"
        _write_ascii_grid(path, west, south, step, n)

    expected_gt = (float(west), float(step), 0.0, float(south + n * step), 0.0, float(-step))
    expected_affine = Affine.from_gdal(*expected_gt)
    expected_bounds = (
        float(west),
        float(south),
        float(west + n * step),
        float(south + n * step),
    )

    native = terrio.open(str(path))
    assert native.has_transform is True
    assert native.transform == expected_gt

    with rio.open(path) as ds:
        assert ds._georeferenced is True
        assert ds.transform == expected_affine
        assert tuple(ds.bounds) == expected_bounds
        assert ds.crs is not None
        row, col = ds.index(west + step / 2, south + n * step - step / 2)
        assert (row, col) == (0, 0)
        assert ds.read(1)[row, col] == 0


@pytest.mark.parametrize(
    "kind,west,south,step,n,scan", FLIPPED_IDENTITY_GRID_CASES, ids=GRID_CASE_IDS
)
def test_grib2_and_ascii_flipped_identity_matches_rasterio(
    tmp_path: Path, kind: str, west: float, south: float, step: float, n: int, scan: int | None
) -> None:
    """GDAL/rasterio parity for GRIB2 and Esri ASCII grids with `(1, 0, 0, 0, -1, height)`."""
    rasterio = pytest.importorskip("rasterio")
    if kind == "GRIB2":
        path = tmp_path / "grid.grib2"
        assert scan is not None
        _write_grib2(path, west, south, step, n, scan)
    else:
        path = tmp_path / "grid.asc"
        _write_ascii_grid(path, west, south, step, n)

    try:
        ref = rasterio.open(path)
    except rasterio.errors.RasterioIOError as exc:
        if "plugin" in str(exc):
            pytest.skip(f"GDAL driver plugin unavailable in rasterio: {exc}")
        raise

    with ref, rio.open(path) as ds:
        assert ds.transform == ref.transform
        assert tuple(ds.bounds) == tuple(ref.bounds)
        x, y = west + step / 2, south + n * step - step / 2
        assert ds.index(x, y) == ref.index(x, y) == (0, 0)


def test_shutil_copy_ascii_flipped_identity_to_geotiff(tmp_path: Path) -> None:
    """`rio.shutil.copy` of a 10x10 Esri ASCII grid from (0, 0) preserves its geotransform."""
    src = tmp_path / "grid.asc"
    dst = tmp_path / "copy.tif"
    _write_ascii_grid(src, 0, 0, 1, 10)
    rio.shutil.copy(src, dst)

    expected = Affine(1.0, 0.0, 0.0, 0.0, -1.0, 10.0)
    with rio.open(dst) as ds:
        assert ds._georeferenced is True
        assert ds.transform == expected
        assert ds.crs is not None and ds.crs.to_epsg() == 4326
        assert tuple(ds.bounds) == (0.0, 0.0, 10.0, 10.0)
        assert ds.index(0.5, 9.5) == (0, 0)
        assert ds.read(1)[0, 0] == 0


def test_shutil_copy_ascii_flipped_identity_matches_rasterio(tmp_path: Path) -> None:
    """GDAL/rasterio parity for a GeoTIFF copied from a 10x10 Esri ASCII grid at (0, 0)."""
    rasterio = pytest.importorskip("rasterio")
    src = tmp_path / "grid.asc"
    dst = tmp_path / "copy.tif"
    _write_ascii_grid(src, 0, 0, 1, 10)
    rio.shutil.copy(src, dst)

    with rasterio.open(dst) as ref, rio.open(dst) as ds:
        assert ds.transform == ref.transform == Affine(1.0, 0.0, 0.0, 0.0, -1.0, 10.0)
        assert tuple(ds.bounds) == tuple(ref.bounds) == (0.0, 0.0, 10.0, 10.0)


@pytest.mark.parametrize(
    "driver,ext",
    [
        ("PNG", ".png"),
        ("JPEG", ".jpg"),
        ("WEBP", ".webp"),
        ("JP2", ".jp2"),
        ("GTiff", ".tif"),
        ("netCDF", ".nc"),
        ("Zarr", ".zarr"),
    ],
)
def test_georeferenced_flipped_identity_kept_across_formats(
    tmp_path: Path, driver: str, ext: str
) -> None:
    """Worldfile-backed images, GeoJP2, GeoTIFF, NetCDF, and Zarr keep `(1, 0, 0, 0, -1, H)`."""
    width, height = 8, 6
    transform = Affine(1.0, 0.0, 0.0, 0.0, -1.0, float(height))
    path = tmp_path / f"ref{ext}"
    pixels = (np.arange(3 * width * height) % 251).astype(np.uint8).reshape(3, height, width)
    with rio.open(
        path,
        "w",
        driver=driver,
        width=width,
        height=height,
        count=3,
        dtype="uint8",
        transform=transform,
        crs="EPSG:4326",
    ) as dst:
        dst.write(pixels)

    assert terrio.open_raster(str(path)).has_transform is True
    with rio.open(path) as ds:
        assert ds._georeferenced is True
        assert ds.transform == transform
        assert tuple(ds.bounds) == (0.0, 0.0, float(width), float(height))


@pytest.mark.parametrize(
    "driver,ext",
    [
        ("PNG", ".png"),
        ("JPEG", ".jpg"),
        ("WEBP", ".webp"),
        ("JP2", ".jp2"),
        ("GTiff", ".tif"),
    ],
)
def test_unreferenced_images_and_tiff_keep_identity_transform(
    tmp_path: Path, driver: str, ext: str
) -> None:
    """Control: unreferenced PNG, JPEG, WebP, JP2, and GeoTIFF open with `Affine.identity()`."""
    path = tmp_path / f"plain{ext}"
    pixels = np.full((3, 6, 8), 7, dtype=np.uint8)
    with rio.open(path, "w", driver=driver, width=8, height=6, count=3, dtype="uint8") as dst:
        dst.write(pixels)

    assert terrio.open_raster(str(path)).has_transform is False
    with rio.open(path) as ds:
        assert ds._georeferenced is False
        assert ds.transform == Affine.identity()


def test_unreferenced_and_referenced_header_and_container_formats(tmp_path: Path) -> None:
    """EHdr, ENVI, ERS, VRT, NetCDF, and Zarr tell absent transforms from `(1, 0, 0, 0, -1, H)`."""
    expected = Affine(1.0, 0.0, 0.0, 0.0, -1.0, 4.0)
    unreferenced, referenced = _write_header_and_container_fixtures(tmp_path)

    for index, path in enumerate(unreferenced):
        assert terrio.open_raster(str(path)).has_transform is False, str(path)
        with rio.open(path) as ds:
            assert ds._georeferenced is False, str(path)
            assert ds.transform == Affine.identity(), str(path)
        # Copying an unreferenced source to GeoTIFF keeps it unreferenced.
        copy = tmp_path / f"unreferenced-copy-{index}.tif"
        rio.shutil.copy(path, copy)
        assert terrio.open_raster(str(copy)).has_transform is False, str(path)
        with rio.open(copy) as copied:
            assert copied._georeferenced is False, str(path)
            assert copied.transform == Affine.identity(), str(path)

    for path in referenced:
        assert terrio.open_raster(str(path)).has_transform is True, str(path)
        with rio.open(path) as ds:
            assert ds._georeferenced is True, str(path)
            assert ds.transform == expected, str(path)
            assert tuple(ds.bounds) == (0.0, 0.0, 4.0, 4.0), str(path)


def test_header_and_container_formats_match_rasterio(tmp_path: Path) -> None:
    """GDAL/rasterio parity for unreferenced vs `(1, 0, 0, 0, -1, 4)` across formats."""
    rasterio = pytest.importorskip("rasterio")
    expected = Affine(1.0, 0.0, 0.0, 0.0, -1.0, 4.0)
    unreferenced, referenced = _write_header_and_container_fixtures(tmp_path)

    with warnings.catch_warnings():
        warnings.simplefilter("ignore")
        for path in unreferenced:
            with rasterio.open(path) as ref, rio.open(path) as ds:
                assert ds.transform == ref.transform == Affine.identity(), str(path)
        for path in referenced:
            with rasterio.open(path) as ref, rio.open(path) as ds:
                assert ds.transform == ref.transform == expected, str(path)


@pytest.mark.parametrize("referenced", [False, True])
def test_operations_write_a_transform_only_when_the_source_has_one(tmp_path, referenced):
    """A raster is written with a transform, the unit grid included, only if its source has one."""
    source = str(tmp_path / "source.tif")
    options = None if referenced else {"GEOREFERENCED": "NO"}
    grid = np.arange(48, dtype="float32").reshape(6, 8)
    raster = terrio.Raster.from_array(grid, (0.0, 1.0, 0.0, 6.0, 0.0, -1.0), nodata=5.0)
    raster.write(source, options=options)
    assert terrio.open_raster(source).has_transform is referenced

    outputs = {
        "read": terrio.open_raster(source),
        "lazy": terrio.open_raster(source, lazy=True),
        "fill": terrio.fill_nodata(source),
        "slope": terrio.dem(source, "slope"),
        "calc": terrio.calc("A*2", A=source),
        "translate": terrio.translate(source, srcwin=(1, 1, 4, 4)),
    }
    for name, out in outputs.items():
        for driver in ("GTiff", "COG"):
            path = str(tmp_path / f"{name}-{driver}.tif")
            out.write(path, driver=driver)
            assert terrio.open_raster(path).has_transform is referenced, (name, driver)
