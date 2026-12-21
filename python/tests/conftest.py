"""Shared fixtures: the real-data directory and GDAL's Python bindings, when available."""

import os
import sys
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

import pytest


def _activate_proj_data():
    """Initialize offline, grid-free reference contexts before importing GDAL or Rasterio.

    Copy the database and configuration from an existing PROJ_DATA/PROJ_LIB path or
    the environment's share/proj directory. Activated environments also need this
    isolation, since their directories and user caches may contain datum grids.
    Grid-specific tests configure their own explicit search paths.
    """
    import atexit
    import shutil
    import tempfile

    share = Path(sys.prefix) / "share"
    configured = os.environ.get("PROJ_DATA", os.environ.get("PROJ_LIB", ""))
    candidates = [Path(part) for part in configured.split(os.pathsep) if part]
    candidates.append(share / "proj")
    source = next((path for path in candidates if (path / "proj.db").is_file()), None)
    proj_dir = Path(tempfile.mkdtemp(prefix="terrio-proj-"))
    atexit.register(shutil.rmtree, proj_dir, ignore_errors=True)
    if source is not None:
        for name in ("proj.db", "proj.ini"):
            if (source / name).exists():
                shutil.copy2(source / name, proj_dir)
        os.environ["PROJ_DATA"] = str(proj_dir)
    else:
        # Optional reference wheels can use their own bundled database.
        os.environ.pop("PROJ_DATA", None)
    os.environ.pop("PROJ_LIB", None)
    os.environ["PROJ_NETWORK"] = "OFF"
    os.environ["TERRIO_NETWORK"] = "OFF"
    os.environ["TERRIO_GRID_DIR"] = str(proj_dir)
    os.environ["TERRIO_GRID_CACHE"] = str(proj_dir / "grid-cache")
    os.environ["XDG_DATA_HOME"] = str(proj_dir / "user-data")
    if "GDAL_DATA" not in os.environ and (share / "gdal").is_dir():
        os.environ["GDAL_DATA"] = str(share / "gdal")


_activate_proj_data()

# GDAL's bindings register their drivers before any test starts rasterio's. rasterio's pip wheel
# bundles a second libgdal: once its environment has started in a process (`rasterio.Env`, or any
# `rasterio.open`), a later first import of `osgeo.gdal` registers only the GDAL plugins, and
# `gdal.GetDriverByName("GTiff")` is None. Under pytest-xdist the order of a worker's test files
# varies, so which tests then failed varied too.
try:
    from osgeo import gdal as _gdal  # noqa: F401
except ImportError:
    pass

import terrio  # noqa: E402


def _reference_gdal_version():
    """The `major.minor` version of the GDAL the parity tests compare with: rasterio's, else
    `osgeo.gdal`'s. None when neither is installed.

    Returns:
        str | None: The version, such as `"3.13"`.
    """
    try:
        import rasterio

        version = rasterio.__gdal_version__
    except ImportError:
        try:
            from osgeo import gdal

            version = gdal.__version__
        except ImportError:
            return None
    return ".".join(version.split(".")[:2])


# terrio reproduces GDAL 3.13 by default; compare with the GDAL installed here instead (see
# `terrio.gdal_compat`). Child processes inherit the setting. An explicit setting is kept.
_reference = _reference_gdal_version()
if (
    _reference is not None
    and tuple(map(int, _reference.split("."))) < (3, 13)
    and not os.environ.get("TERRIO_GDAL_COMPAT", "").strip()
):
    os.environ["TERRIO_GDAL_COMPAT"] = "3.12"

# Tests of the memory checks whose child processes set `RLIMIT_AS` and read `/proc`, or that were
# written for Linux's `usable_memory`.
NEEDS_LINUX_MEMORY_LIMITS = {
    "test_resource_limits.py::test_jpeg_allocation_refusal_is_a_memory_error",
    "test_grib_gdal.py::test_huge_grid_is_an_error_not_an_abort",
    "test_hardening.py::test_a_jpeg2000_too_large_to_allocate_raises",
    "test_hardening.py::test_a_jpeg_too_large_to_allocate_raises",
    "test_hardening.py::test_a_png_too_large_to_allocate_raises",
    "test_hardening.py::test_a_raster_too_large_to_allocate_raises",
    "test_hardening.py::test_a_tiff_chunk_too_large_to_allocate_raises",
    "test_hardening.py::test_a_tile_pyramid_too_wide_to_allocate_raises",
    "test_hardening.py::test_a_webp_chunk_too_large_to_allocate_raises",
    "test_hardening.py::test_a_zarr_chunk_of_1_gib_is_read_or_refused_never_aborted",
    "test_hardening.py::"
    "test_a_zarr_store_declaring_a_huge_shape_is_read_decimated_and_refused_whole",
    "test_hardening.py::test_a_zip_member_declaring_more_than_memory_is_streamed",
    "test_hardening.py::test_vsi_read_of_a_file_larger_than_memory_raises",
    "test_hardening.py::test_vsi_read_refuses_a_zip_member_declaring_more_than_memory",
    "test_hardening.py::test_whole_reads_the_process_cannot_hold_raise_before_allocating",
    "test_hardening.py::test_translate_refuses_what_it_would_hold_but_cannot",
    "test_vsi.py::test_a_remote_file_larger_than_the_memory_is_refused_after_its_first_response",
}
# Comparisons to the bit with GDAL, which hold where GDAL and terrio share a libm and contraction:
# Linux on x86-64. Elsewhere they differ by rounding, so they run without being required.
BIT_EXACT_ON_LINUX = {
    "test_alpha_reproject_parity.py::test_float32_bilinear_alpha_matches_rasterio",
    "test_cog_overview_scenarios.py::test_cog_overview_scenarios_are_gdals",
    "test_cog_overviews.py::test_masked_build_overviews_are_gdals",
    "test_cog_overviews.py::test_masked_overviews_are_gdals",
    "test_cog_overviews.py::test_overviews_are_gdals",
    "test_grib_gdal.py::test_encodings",
    "test_grib_gdal.py::test_grib_fixtures_read_as_gdal",
    "test_rasterio_call_parity.py::test_from_gcps_matches_gdal",
    "test_resampled_reads.py::test_resampled_reads_match_rasterio",
    "test_utm_parity.py::test_utm_transforms_are_gdal_s",
    "test_warp_parity.py::test_float32_kernels_match_rasterio_without_a_projection",
    "test_warp_parity.py::test_multiband_nodata_values_avoid_the_output_nodata",
    "test_warp_parity.py::test_multiband_without_init_dest_nodata_matches_rasterio",
    "test_warp_parity.py::test_working_type_matches_rasterio",
    "test_warpedvrt_parity.py::test_band_subset_reads_match_rasterio",
    "test_warpedvrt_parity.py::test_float32_reads_match_rasterio",
    "test_warpedvrt_parity.py::test_multiband_nodata_matches_rasterio",
    "test_warpedvrt_parity.py::test_nodata_widens_the_type_as_rasterio",
}


# The rasterio wheel for Windows cannot read CCSDS packing ("Out of memory" in GDAL).
NO_CCSDS_IN_WINDOWS_RASTERIO = "test_grib_gdal.py::test_ccsds_packing"


def pytest_collection_modifyitems(items):
    """Marks the tests that only hold on Linux, on other systems.

    Args:
        items: The collected tests.
    """
    if sys.platform == "linux":
        return
    for item in items:
        name = item.nodeid.split("[")[0].rsplit("/", 1)[-1]
        if sys.platform == "win32" and name == NO_CCSDS_IN_WINDOWS_RASTERIO:
            item.add_marker(pytest.mark.skip(reason="rasterio cannot read CCSDS packing here"))
        elif name in NEEDS_LINUX_MEMORY_LIMITS:
            item.add_marker(pytest.mark.skip(reason="needs RLIMIT_AS and /proc"))
        elif name in BIT_EXACT_ON_LINUX:
            item.add_marker(
                pytest.mark.xfail(strict=False, reason="GDAL's rounding differs off Linux")
            )


@pytest.fixture(scope="session")
def data_dir():
    """The directory of real-world test files, from `TERRIO_TEST_DATA`.

    Returns:
        Path: The directory. The test is skipped when the variable is not set.
    """
    value = os.environ.get("TERRIO_TEST_DATA")
    if not value:
        pytest.skip("TERRIO_TEST_DATA is not set")
    path = Path(value)
    if not path.is_dir():
        pytest.skip(f"TERRIO_TEST_DATA={value} is not a directory")
    return path


@pytest.fixture(scope="session")
def gdal():
    """GDAL's Python bindings, with exceptions enabled.

    Returns:
        module: `osgeo.gdal`. The test is skipped when GDAL is not installed.
    """
    gdal = pytest.importorskip("osgeo.gdal")
    gdal.UseExceptions()
    return gdal


@pytest.fixture(scope="session")
def ogr():
    """GDAL's vector bindings, with exceptions enabled.

    Returns:
        module: `osgeo.ogr`. The test is skipped when GDAL is not installed.
    """
    ogr = pytest.importorskip("osgeo.ogr")
    ogr.UseExceptions()
    return ogr


@pytest.fixture
def in_a_new_thread():
    """Calls a function in a thread of its own, away from earlier tests' PROJ objects (#1218).

    rasterio's GDAL and pyproj each keep the objects their PROJ builds from its database per
    thread. A thread that has looked datum EPSG:6326 up as a single datum builds the CRSs of
    WGS 84 codes (EPSG:4326, 3857, the UTM zones) on that datum from then on, instead of the
    datum ensemble. In rasterio's, opening a GeoTIFF on the WGS 84 ellipsoid without a datum
    code has that effect; in either, writing as WKT 1 a CRS on WGS 84 without an identifier has
    it, which `terrio.pyogrio` does through pyproj when it reads such a `.prj`.

    Returns:
        Callable: `call(build)`, which returns what `build()` returns, built in a new thread.
    """

    def call(build):
        with ThreadPoolExecutor(max_workers=1) as pool:
            return pool.submit(build).result()

    return call


@pytest.fixture(autouse=True)
def _fresh_http_cache():
    """Each test starts with an empty process-wide HTTP cache (GDAL's `VSICurlClearCache`).

    terrio keeps what remote files' requests returned, as GDAL's `/vsicurl/` cache does: a
    loopback server of a later test may get an earlier one's port, and its files must not be
    read from the earlier test's bytes.
    """
    terrio.clear_http_cache()
    yield


@pytest.fixture
def gdal_warp_grid(monkeypatch):
    """Use GDAL's chunk-dependent grid for tests of exact GDAL reproduction."""
    monkeypatch.setenv("TERRIO_WARP_GRID", "GDAL")
