#!/usr/bin/env python3
"""Select fast conformance suites relevant to a list of changed repository paths.

Usage:
    python scripts/select_conformance_suites.py [PATH ...]
    git diff --name-only origin/main...HEAD | python scripts/select_conformance_suites.py

Prints a comma-separated list of ``scripts/conformance.py`` suite names (or an empty
line when no path matches a conformance-relevant area).
"""

from __future__ import annotations

import sys
from collections.abc import Iterable

# Ordered path prefixes/patterns -> conformance suites to run on pull requests.
# Keep each bucket fast (no multi-million-point cloud or exhaustive EPSG table runs).
RULES: list[tuple[tuple[str, ...], tuple[str, ...]]] = [
    (
        (
            "crates/terrio-crs/",
            "crates/terrio/src/crs.rs",
            "python/python/terrio/rio/crs.py",
        ),
        (
            "crs-list",
            "crs-parameters",
            "compound-crs",
            "wkt-keywords",
            "wkt1-strict-export",
            "projjson-export",
            "transform-bounds",
            "transform-batches",
            "geojson-crs",
        ),
    ),
    (
        (
            "crates/terrio/src/ops/warp",
            "crates/terrio/src/ops/raster_clip",
            "crates/terrio/src/resampled_read.rs",
            "crates/terrio/src/ops/translate.rs",
            "crates/terrio/src/ops/vrt",
            "crates/terrio/src/ops/mosaic.rs",
            "python/python/terrio/rio/warp.py",
            "python/python/terrio/rio/vrt.py",
            "python/python/terrio/rio/_resample.py",
        ),
        (
            "ops",
            "windows",
            "warp-grid",
            "warp-matrix",
            "longitude-period",
            "overviews",
            "translate-overviews",
            "vrt",
            "raster-masks",
            "pam-metadata",
        ),
    ),
    (
        (
            "crates/terrio/src/drivers/",
            "crates/terrio/src/geotiff.rs",
            "crates/terrio/src/cog.rs",
            "crates/terrio/src/dataset.rs",
            "crates/terrio/src/raster/",
            "crates/terrio/src/stream/",
        ),
        (
            "raster-roundtrip",
            "vector-roundtrip",
            "raster-masks",
            "pam-metadata",
            "cog-copy-overviews",
            "supplied-overviews",
            "tiff-block-tags",
            "ring-vertices",
            "flatgeobuf-output",
            "gpkg",
        ),
    ),
    (
        (
            "crates/terrio/src/ops/",
        ),
        (
            "dem-calc",
            "vector-ops",
            "analysis-output",
            "footprint",
            "raster-pixel",
        ),
    ),
    (
        (
            "python/python/terrio/rio/",
            "python/python/terrio/pyogrio/",
            "python/src/",
        ),
        (
            "pyogrio-buffers",
            "tiff-block-tags",
            "transform-bounds",
            "transform-batches",
            "longitude-period",
        ),
    ),
    (
        (
            "scripts/conformance.py",
            "scripts/conformance-baseline.json",
            "scripts/select_conformance_suites.py",
            "scripts/gdal_oracle.py",
            "scripts/raster_roundtrip.py",
            "scripts/compare_analysis_output_with_gdal.py",
            "scripts/compare_raster_analysis_with_gdal.py",
        ),
        (
            "raster-roundtrip",
            "analysis-output",
            "cog-copy-overviews",
            "supplied-overviews",
            "tiff-block-tags",
            "transform-bounds",
            "transform-batches",
            "crs-parameters",
        ),
    ),
    (
        ("scripts/compare_ops_with_gdal.py",),
        ("ops",),
    ),
    (
        ("scripts/compare_warp_matrix_with_gdal.py",),
        ("warp-matrix",),
    ),
    (
        ("scripts/compare_with_gdal.py",),
        ("summaries", "subdatasets", "vector-roundtrip"),
    ),
    (
        ("scripts/compare_compound_crs_with_gdal.py",),
        ("compound-crs",),
    ),
    (
        ("crates/terrio/src/arrow.rs", "scripts/compare_arrow_with_gdal.py"),
        ("arrow",),
    ),
]


def select_suites(paths: Iterable[str]) -> list[str]:
    """Return deduplicated conformance suite keys relevant to ``paths``.

    Args:
        paths: Repository-relative file paths changed in a pull request.

    Returns:
        Ordered, deduplicated list of conformance suite keys.
    """
    selected: list[str] = []
    seen: set[str] = set()
    normalized = [p.strip().removeprefix("./") for p in paths if p and p.strip()]
    for path in normalized:
        for prefixes, suites in RULES:
            if any(path == pref or path.startswith(pref) for pref in prefixes):
                for suite in suites:
                    if suite not in seen:
                        seen.add(suite)
                        selected.append(suite)
    return selected


def main(argv: list[str] | None = None) -> int:
    args = sys.argv[1:] if argv is None else argv
    paths = args if args else sys.stdin.read().splitlines()
    print(",".join(select_suites(paths)))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
