# Acknowledgements

terrio stands on the work of many projects and their authors. Thank you to all of them.

terrio is released under the MIT License, except its point cloud eigensolver
(`pointcloud/filters/selfadjoint.rs`), a port of Eigen under MPL-2.0, and its
coverage-weighted median (`ops/zonal_weighted_median.rs`), adapted from exactextract
under Apache-2.0. Much of it is ported or adapted from these
projects, and the copyright in that code and data remains with their authors: Frank Warmerdam,
Even Rouault and the GDAL contributors; Gerald Evenden, Frank Warmerdam, Even Rouault and the PROJ
contributors; Hobu, Inc. and the PDAL contributors; and the authors of the other projects below.
[`NOTICE`](https://github.com/opengeos/terrio/blob/main/NOTICE) lists each of them with their
licenses.

!!! note "Disclaimer"

    terrio is primarily built with [Claude Opus 5.5](https://www.anthropic.com/claude), an AI
    model by Anthropic, working under human direction and review. Its results are tested against
    GDAL, PROJ and PDAL, but check them for your own use, and please
    [report](https://github.com/opengeos/terrio/issues) anything that looks wrong.

## Whitebox

terrio started from the pure-Rust format libraries of
[whitebox_next_gen](https://github.com/jblindsay/whitebox_next_gen) by John Lindsay, and still
builds on them:
[`wbraster`](https://crates.io/crates/wbraster), [`wbvector`](https://crates.io/crates/wbvector) and
[`wbprojection`](https://crates.io/crates/wbprojection). They made a C-free geospatial library in
Rust a realistic goal. terrio's in-memory raster model (`crates/terrio/src/raster/`), legacy
AIG/DTED/GRASS ASCII/PCRaster/Esri ASCII codecs and declaration preflight reader are adapted from
`wbraster 0.2.1`, and its in-memory vector model (`crates/terrio/src/vector/`) is adapted from
`wbvector 0.1.6`, both under the MIT license (see `NOTICE`). The optional `crs-fallback` feature,
enabled by default, uses `wbprojection` for WKT, netCDF grid mappings and EPSG identification.

## GDAL

[GDAL](https://gdal.org) has been a major influence on terrio. We thank Frank Warmerdam,
who started GDAL in 1998, Even Rouault, its long-time lead maintainer, the hundreds of
developers who have built it, and the organizations that fund their work.

terrio draws on more than twenty-five years of that work for its command names and options,
the meaning of those options, driver behavior and many of its algorithms. We also test
terrio against GDAL and offer it as an optional backend for formats terrio cannot read directly.

Several parts of terrio are ports of GDAL code, under GDAL's MIT licence except where the code GDAL
includes has other terms (the public-domain degrib and g2clib of the GRIB driver), each attributed
in [`NOTICE`](https://github.com/opengeos/terrio/blob/main/NOTICE) with its source files and
copyright holders:

- contour generation, from GDAL's marching squares implementation (Oslandia)
- nodata filling (`alg/rasterfill.cpp`), gridding (`alg/gdalgrid.cpp`) and pixel interpolation
  (`alg/gdal_interpolateatpoint.cpp` and the resampling kernels)
- overview generation (`gcore/overview.cpp`) and GeoTIFF update rules
- weighted Brovey pansharpening, VRT kernel filters and focal statistics, nearblack, enhance,
  blend, unscale, reclassify, nodata-to-alpha and as-features
- median-cut palette quantization and integer error diffusion (`alg/gdalmediancut.cpp`,
  `alg/gdaldither.cpp`), following Frank Warmerdam and Even Rouault
- the edge-mode height recurrence of the viewshed (Tamas Szekeres)
- segmentize, geometry type conversion, combine, Hilbert sort and linear referencing (OGR)
- the vector dataset commands concat, partition, set-field-type, make-point, create,
  export-schema, rename-layer, edit and update
- raster compare, pixel-info and gdal2xyz output
- GDAL Cloud Optimized GeoTIFF validation and compressed-block layout checks (Even Rouault)
- the SRTMHGT driver rules, and the GRIB driver with its degrib and g2clib rules and the GRIB
  tables GDAL distributes; small GRIB files of GDAL's test suite are among terrio's test files
- the EPSG table, with the coordinate operations GDAL uses for each CRS, generated with GDAL and
  PROJ by `scripts/gen_epsg_table.py`

Where terrio's results differ from GDAL's, [Conformance](conformance.md) lists the cases and
tolerances. If terrio is useful to you, please consider
[sponsoring GDAL](https://gdal.org/en/stable/sponsors/index.html), whose work it builds on.

## PROJ and PDAL

[PROJ](https://proj.org) and [PDAL](https://pdal.io) are, with GDAL, the reference terrio measures
itself against: its point cloud commands and filters follow PDAL's, and its tests compare its
coordinates and point clouds with theirs.

- The map projections in `crates/terrio-crs/src/` are ported from PROJ (MIT licence). The
  ellipsoidal gnomonic, as PROJ's, uses Charles Karney's geodesic algorithms, from
  [`geographiclib-rs`](https://crates.io/crates/geographiclib-rs) (MIT licence), a port of
  [GeographicLib](https://geographiclib.sourceforge.io).
- The Patterson cylindrical projection (`crates/terrio-crs/src/projections/spherical.rs`) is ported
  from PROJ 9.9.0's, which derives from Bojan Šavrič's in the
  [Java Map Projection Library](https://github.com/OSUCartography/JMapProjLib) (Apache-2.0).
- ISEA (`crates/terrio-crs/src/projections/polyhedral.rs`) is ported from PROJ 9.9.0's polyhedral
  Snyder equal-area projections by Felix Palmer, which derive from
  [A5](https://github.com/felixpalmer/a5) (Apache-2.0) and, for Snyder's triangle mapping, from
  [DGGAL](https://github.com/ecere/dggal) (BSD-3-Clause, Ecere Corporation), with vector
  helpers from [gl-matrix](https://github.com/toji/gl-matrix) (MIT).
- The ESRI table, from PROJ's ESRI authority, is generated by `scripts/gen_esri_table.py`, and the
  datum names by `scripts/gen_datum_names.py`.
- Many point cloud filters are ports of PDAL's (BSD-3-Clause): `filters.smrf`, `filters.pmf`,
  `filters.elm`, `filters.outlier`, `filters.sample`, the voxel filters, `filters.hag_nn`,
  `filters.normal`, `filters.covariancefeatures`, `filters.lof`, `filters.chipper`,
  `filters.hexbin` and others, with the k-d tree of the nanoflann copy PDAL vendors
  (BSD-2-Clause). Each file's header and `NOTICE` name the PDAL source files and their authors,
  most of them Bradley J. Chambers. The cloth simulation filter is a port of the
  [CSF](https://github.com/PDAL/PDAL/tree/2.10.2/filters/private/csf) code PDAL vendors
  (Apache-2.0, copyright the State Key Laboratory of Remote Sensing Science, Beijing Normal
  University), after Zhang et al. (2016), *An Easy-to-Use Airborne LiDAR Data Filtering Method
  Based on Cloth Simulation*.

## GEOS, JTS and GeoRust

[JTS Topology Suite](https://github.com/locationtech/jts) 1.20.0 (Martin Davis and
other contributors) supplies the source algorithms for topology-preserving and Douglas-Peucker
simplification, convex and concave hulls, their triangulations, integer tile validity, spatial packing and
robust clipping envelopes. These ports use JTS's Eclipse Distribution License 1.0;
the exact revisions, copyrights and adaptations are recorded in
[`NOTICE`](https://github.com/opengeos/terrio/blob/main/NOTICE) and
[the JTS provenance record](jts-provenance.md).

[GEOS](https://libgeos.org), the geometry engine GDAL uses, is an executable
behavioral reference for these operations. The tile writer's polygon repair
(`tiles/repair/`) was independently implemented from observed behavior in an
isolated process; [its record](make-valid-implementation.md) preserves the design,
information boundary, import hashes and validation limits. It is separate from
the JTS ports and from the public geometry-repair command.

The tile writer's pre-quantization clipping-failure predictor remains a heuristic:
its original probes agreed with GEOS 3.14 on about 97% of random self-crossing
polygons and rectangles (and 97% of overlapping parts). Quantized repair can also
enumerate equivalent rings differently. These limits are documented in the
provenance records rather than claimed as universal reference equivalence.

The buffer, overlay, dissolve and validity commands are built on
[GeoRust](https://georust.org)'s [`geo`](https://crates.io/crates/geo) crate (MIT/Apache-2.0),
with [`rstar`](https://crates.io/crates/rstar) R-trees. GDAL-style vector gridding
uses [`spade`](https://crates.io/crates/spade) triangulations.

Polygon coverage checking also ports JTS's `CoverageValidator`,
`CoveragePolygonValidator`, `CoverageRing`, `InvalidSegmentDetector` and their
point/segment helpers, pinned to commit `3460207216f3091cd7f72d48d6ddd1b561b2b8fd`,
under the Eclipse Distribution License 1.0 (BSD-3-Clause). The file headers and
`NOTICE` name the source files and retain their copyright notices.

Polygon coverage simplification ports JTS's shared-edge topology construction,
TPVW corner removal and ring rebuilding from commit
`3460207216f3091cd7f72d48d6ddd1b561b2b8fd`, using the Eclipse Distribution License
1.0 (BSD-3-Clause). Its source header, NOTICE entries and JTS provenance document
retain exact source paths and copyright notices.

## The EPSG dataset and Esri's projection data

terrio's EPSG table and datum names (`crates/terrio-crs/data/epsg.tsv.zst` and `datums.tsv.zst`) are
derived from the [EPSG Geodetic Parameter Dataset](https://epsg.org), copyright the International
Association of Oil & Gas Producers (IOGP), whose [terms of use](https://epsg.org/terms-of-use.html)
permit their redistribution with this attribution.

Its ESRI table (`crates/terrio-crs/data/esri.tsv.zst`) and the ESRI datum names are derived, through
PROJ's database, from Esri's
[projection engine data](https://github.com/Esri/projection-engine-db-doc), copyright Esri,
under the Apache License 2.0.

## Esri's FeatureCollection protocol buffer

terrio's `ESRIPBF` reader (`crates/terrio/src/drivers/vector/esripbf.rs`) is written from Esri's
published [`FeatureCollection.proto`](https://github.com/Esri/arcgis-pbf), copyright 2021 Esri, under
the Apache License 2.0. It follows the message and field numbers that file defines; no code is copied
from it.

## ras-commander and ras2cng

Both projects are by William M. Katzenmeyer (CLB Engineering). terrio reads HEC-RAS files with
the HDF engine of [ras-commander](https://github.com/gpt-cmdr/ras-commander),
[`ras-commander-fast-hdf`](https://crates.io/crates/ras-commander-fast-hdf), and its HEC-RAS
comparison script (`scripts/hecras_oracle.py`) is adapted from ras-commander. terrio's
area-matched overviews (`OVERVIEW_RESAMPLING=AREA_MATCHED`,
`crates/terrio/src/drivers/area_matched.rs`) are translated from
[ras2cng](https://github.com/gpt-cmdr/ras2cng)'s `build_area_matched_overviews`
(copyright 2024 William M. Katzenmeyer, P.E., C.F.M. / CLB Engineering, MIT).

## exactextract

Coverage-weighted medians adapt the interpolated weighted quantiles of
[exactextract](https://github.com/isciences/exactextract) (ISciences, Apache-2.0).
Polygon coverage fractions use Terrio's existing pure-Rust geo topology engine.

## fdlibm

terrio's vectorized aspect, and with the default (GDAL 3.12) kernel its slope in degrees and its
combined and Igor hillshades (`crates/terrio/src/ops/dem.rs`), compute arctangents with fdlibm's
algorithms and constants (`s_atan.c` and `e_atan2.c`, copyright 1993 Sun
Microsystems), as FreeBSD's msun and the Rust [`libm`](https://crates.io/crates/libm) crate have
them, falling back to the platform's functions wherever the two could round differently.

## Python APIs

terrio's Python package borrows its shape from [rasterio](https://rasterio.readthedocs.io),
[xarray](https://xarray.dev) and [rioxarray](https://corteva.github.io/rioxarray), so that code
written for them carries over. `terrio.rio` follows the API Sean Gillies and the rasterio
contributors designed, and several of its algorithms (BSD-3-Clause, copyright Mapbox);
`terrio.xarray` is adapted from rioxarray, by Alan Snow and the rioxarray contributors
(Apache-2.0).

The cubic method of `interpolate_na` (`crates/terrio/src/ops/interpolate_na.rs`) is translated
from [SciPy](https://scipy.org)'s Clough-Tocher interpolator (BSD-3-Clause).

## Codecs ported into terrio

- JPEG encoding and decoding port the colour conversion, chroma downsampling and upsampling,
  integer FDCT and IDCT, reciprocal quantization, Huffman coding, restart marker resynchronization
  and progressive block smoothing of [libjpeg-turbo 3.2.1](https://libjpeg-turbo.org) under the
  IJG License (this software is based in part on the work of the Independent JPEG Group).
- The GeoTIFF and COG writers compress Deflate chunks with a Rust port of
  [libdeflate](https://github.com/ebiggers/libdeflate)'s level 6 compressor
  (`crates/terrio/src/deflate_compress.rs`, copyright 2016 Eric Biggers, MIT). The level
  parameters, parsers, block splitting and coding follow that implementation. Levels 6–9 also
  probe a bounded number of periodic-run boundaries to improve repeating categorical rasters, and
  at every level the searches over a chunk's rows also examine the position one row back, so
  compressed bytes can differ from libdeflate's; decoded values are checked with GDAL 3.13.3.
- The lossy WebP (VP8) encoder adapts the MIT-licensed encoder of
  [webp-rust 0.3.2](https://github.com/mith-mmk/webp-rust) by MITH@mmk.
- The JPEG XL encoder adapts the lossless encoder of
  [zune-jpegxl 0.5.2](https://crates.io/crates/zune-jpegxl) by the zune-image developers, under
  the MIT option of its license.

Deflate chunks of GeoTIFF files and Zarr arrays are decompressed with a Rust port of libdeflate
1.27's decompressor (`crates/terrio/src/deflate_decompress.rs`, copyright 2016 Eric Biggers and 2026
Google LLC, MIT): its decode tables, with entries of two symbols, and its main loop. Reading a stream
in parts is Terrio's addition.

Lossy WebP decoding on x86-64 adapts the frame decoder of
[image-webp 0.2.5](https://github.com/image-rs/image-webp) (MIT) and the SSE2 prediction,
transform, loop filter and colour conversion of
[libwebp 1.6.0](https://chromium.googlesource.com/webm/libwebp) (BSD-3-Clause); see `NOTICE` for
the source files.

`NOTICE` lists the adapted source files. The lossy WebP regression fixture adapts the seeded image
reproduction supplied by [gmoralessanchez in issue #973](https://github.com/opengeos/terrio/issues/973)
under terrio's MIT license.

## Pure-Rust codecs and format crates

terrio reads and writes its formats with these crates, among others:

| Crate | For |
|---|---|
| [`tiff`](https://crates.io/crates/tiff), [`png`](https://crates.io/crates/png), [`image-webp`](https://crates.io/crates/image-webp), [`weezl`](https://crates.io/crates/weezl) ([image-rs](https://github.com/image-rs)) | TIFF, PNG and WebP, LZW |
| [`jpeg-decoder`](https://crates.io/crates/jpeg-decoder) | JPEG (fallback for lossless, arithmetic and 12-bit streams) |
| [`openjp2`](https://crates.io/crates/openjp2) | JPEG 2000, a port of [OpenJPEG](https://www.openjpeg.org) |
| [`rusty_av1d`](https://crates.io/crates/rusty_av1d) | AVIF, a port of [dav1d](https://code.videolan.org/videolan/dav1d) |
| [`jxl-oxide`](https://crates.io/crates/jxl-oxide), [`zune-jpegxl`](https://crates.io/crates/zune-jpegxl) | JPEG XL |
| [`lerc-reader`](https://crates.io/crates/lerc-reader), [`lerc-writer`](https://crates.io/crates/lerc-writer) | LERC |
| [`flate2`](https://crates.io/crates/flate2), [`zrip`](https://crates.io/crates/zrip), [`zstd`](https://crates.io/crates/zstd), [`lz4_flex`](https://crates.io/crates/lz4_flex), [`pco`](https://crates.io/crates/pco), [`lzma-rust2`](https://crates.io/crates/lzma-rust2), [`zip`](https://crates.io/crates/zip) | Compression and archives |
| [`flatgeobuf`](https://crates.io/crates/flatgeobuf) | FlatGeobuf |
| [Apache Arrow and Parquet](https://github.com/apache/arrow-rs) | GeoParquet and Arrow |
| [`netcdf-reader`](https://crates.io/crates/netcdf-reader), [`hdf5-reader`](https://crates.io/crates/hdf5-reader) | netCDF and HDF5 |
| [`quick-xml`](https://crates.io/crates/quick-xml) | KML, GPX and other XML formats |
| [`laz`](https://crates.io/crates/laz) | LAZ and COPC, a port of [LASzip](https://laszip.org) |
| [`e57`](https://crates.io/crates/e57) | E57 laser scans |
| [`acadrust`](https://github.com/hakanaktt/acadrust) (MPL-2.0) | DWG and DXF codecs, including DWG ports from Albert Domenech's [ACadSharp](https://github.com/DomCR/ACadSharp) |
| [`ras-commander-fast-hdf`](https://crates.io/crates/ras-commander-fast-hdf) | HEC-RAS geometry and plan files |
| [`delaunator`](https://crates.io/crates/delaunator) | Delaunay triangulation |

## Tooling

[clap](https://crates.io/crates/clap) parses the command line, [rayon](https://crates.io/crates/rayon)
runs it in parallel, [ureq](https://crates.io/crates/ureq) fetches remote data,
[serde](https://serde.rs) handles JSON, [PyO3](https://pyo3.rs) and
[rust-numpy](https://github.com/PyO3/rust-numpy) build the Python package, and
[wasm-bindgen](https://github.com/rustwasm/wasm-bindgen) builds the JavaScript one. The optional
`gdal` feature uses the [`gdal`](https://crates.io/crates/gdal) crate.

The additional-CA TLS transport adapts the MIT-licensed rustls connector and
transport adapter from [ureq 3.5.1](https://github.com/algesten/ureq) by
Martin Algesten. Its custom verifier retains Mozilla-applied trust-anchor
constraints while adding private roots; see `NOTICE` for the source files.

## ili2db

The GeoPackage that `interlis-import --ili2db` writes is made to match the output of
[ili2db](https://github.com/claeis/ili2db)'s `ili2gpkg` 5.3.1: its tables, their declarations
and its settings. It is written from that output, without translating ili2db's code.

## STAC

`terrio stac validate` checks documents against the JSON Schemas of the
[STAC specification](https://github.com/radiantearth/stac-spec) and its
[extensions](https://github.com/stac-extensions), [GeoJSON](https://github.com/geojson/schema) and PROJ,
with the [jsonschema](https://github.com/Stranger6667/jsonschema) crate by Dmitry Dygalo.

## Notices and licenses

[`NOTICE`](https://github.com/opengeos/terrio/blob/main/NOTICE) holds the copyright and license
notices of the code and data terrio adapts (GDAL, PROJ, PDAL, JTS, Eigen, CSF, the EPSG dataset, Esri's
projection data, rasterio, rioxarray, Apache Arrow, acadrust, ras-commander, the IJG and others), whose copyright remains with their authors,
and
[`LICENSE-THIRD-PARTY.md`](https://github.com/opengeos/terrio/blob/main/LICENSE-THIRD-PARTY.md)
the licenses of every Rust crate terrio's packages and binaries are built with, generated with
[cargo-about](https://github.com/EmbarkStudios/cargo-about). Both ship with the Python wheels,
the npm package and the command-line archives.

The full list of dependencies is in `Cargo.toml` and `Cargo.lock`. If your work is missing here,
please [open an issue](https://github.com/opengeos/terrio/issues).

## Colormaps

`terrio preview`, `terrio view` and the `render` functions color data with stops sampled from
[matplotlib](https://matplotlib.org)'s viridis, magma, inferno and plasma, designed by Nathaniel J.
Smith, Stéfan van der Walt and Eric Firing (CC0), and [ColorBrewer](https://colorbrewer2.org)'s
RdBu and RdYlGn by Cynthia Brewer, Mark Harrower and The Pennsylvania State University
(Apache-2.0).
