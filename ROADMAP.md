# Roadmap

terrio reads, writes, converts and reprojects the geospatial formats most workflows use (rasters,
vector data and point clouds), in pure Rust, so that it builds anywhere Rust does, WebAssembly included. It does not try to replace all
of GDAL: the long tail of formats stays reachable through an optional GDAL backend.

## Principles

- Pure Rust by default. Every default feature builds for `wasm32-unknown-unknown`; anything that
  needs C sits behind an opt-in feature.
- Reuse the ecosystem. Vector fallback codecs come from whitebox_next_gen's `wbvector`, with
  `wbprojection` as a projection fallback (and the raster data model adapted from `wbraster`), plus
  `tiff` for GeoTIFF decoding. Where a
  codec is wrong or missing, terrio supplies its own driver and reports the problem upstream.
- One data model across formats, so a driver is a small amount of code and conversions are free.
- Read cloud data in place: range requests, lazy tiles and chunks, no full download.
- Correctness is measured against GDAL. Every driver is tested on real-world files and its output
  compared with GDAL's.

## Non-goals

- Matching GDAL's C API or its option names one to one.
- Proprietary formats that need vendor SDKs (MrSID, ECW, FileGDB raster).
- Database drivers (PostGIS, Oracle, SQL Server) in the core crate.

## R bindings

Thin, pure-Rust R bindings under `r/` built with `savvy` (base R only `Imports:` and
no external `libgdal`/`libproj`/`libgeos`/`libhdf5`/`libsqlite3` dependencies), delegating
all geospatial algorithms to `crates/terrio` and targeting both native R and WebR/WASM.
The package focuses on what calling the CLI cannot do: reading lazy windows and overviews
in-process into R objects, converting between R (`matrix`, `array`, `sf`, `terra`) and
`terrio`, running in WebR, and in-process operations on local, remote, or larger-than-memory
data (crop, warp, zonal statistics, terrain) that read only what they need and write to `dst`
when the result is large; batch jobs over many files belong to the CLI.

- [x] Workspace & build hygiene: depend on local `crates/terrio` without mutating tracked
      `Cargo.lock` files during `R CMD INSTALL`, support standalone offline tarball staging
      (`r/tools/vendor.R`), lockfile parity (`r/tools/check-sync.R`) and 3-OS `R CMD check`,
      and accurately document bundled crate licenses in `DESCRIPTION` and `inst/COPYRIGHTS`.
- [x] Minimal initial R API (`terrio_*` S3 classes with copy-on-modify semantics and consistent
      extent/bbox coordinate ordering): raster/vector I/O (`tr_raster`, `tr_vector`, `tr_write`,
      `tr_write_raster`, `tr_write_vector`, `tr_open_bytes`, `tr_to_bytes`, `tr_validate_cog`,
      `tr_info`, `tr_list_layers`, `tr_drivers`, `tr_version`, `tr_set_max_threads`,
      `tr_max_threads`), metadata & lazy window/overview reads (`tr_bounds`, `tr_res`, `tr_crs`,
      `tr_assign_crs`, `tr_overviews`, `tr_read_window`, `tr_read`, `dim`, `names`, `as.array`, `as.matrix`,
      `as.data.frame`), lossless `bit64::integer64` attributes, and safe dead-pointer handling across `readRDS()`.
- [x] Core spatial operations as thin wrappers over `crates/terrio`: `tr_transform_points`,
      `tr_to_crs`, `tr_warp` (including GCPs and RPCs), `tr_clip` (including `snap = c("out", "in", "near")`),
      `tr_clip_vector`, `tr_mosaic`, `tr_sample`, `tr_contour`, `tr_rasterize`, `tr_polygonize`,
      `tr_fill_nodata`, `tr_interpolate_na`, `tr_dem`, and `tr_zonal_stats`.
- [x] Multidimensional scientific datasets (`tr_multidim`, `tr_groups`, `tr_arrays`, `tr_isel`,
      `tr_slice`, `tr_mosaic_multidim`) over Zarr v2/v3, GeoZarr, NetCDF and HDF5 datasets, with
      `tr_to_zarr_store` writing a numeric Zarr v2 snapshot, remote HTTP(S) and cloud (`s3://`,
      `gs://`, `az://`) byte-range reads (`tr_network_stats`, `tr_set_path_specific_option`), and
      PMTiles/MBTiles archives (`open_options`).
- [x] Optional ecosystem bridges (`Suggests:`): S3 generics `as_terrio()`, `as_terra()`,
      and `as_sf()`, `wk` geometry handlers (`wk::as_wkb()`, `wk::wk_crs()`, `wk::wk_handle()`),
      and GeoArrow C Data Stream / IPC exchange (`tr_to_arrow()`, `tr_from_arrow()`,
      `nanoarrow::as_nanoarrow_array_stream()`), with numerical conformance tests against
      `terra`/`sf`/GDAL.

The R interface reflects capabilities available in `terrio` core; additional core operations
are exposed as thin wrappers over `crates/terrio` rather than re-implemented on the R side.

## Hyperspectral data I/O (#1414)

Pure-Rust hyperspectral data I/O behind the `hyperspectral` feature (enabled in default
builds, CLI, Python wheels and full `terrio-js`; omitted from minimal Rust builds and
`terrio-js/core`), providing a drop-in backend for [HyperCoast](https://github.com/opengeos/HyperCoast).

- [x] General `terrio` prerequisites: string/character dataset reads in `multidim`,
      remote HTTP/S3/GCS/Azure range-backed NetCDF-4/HDF5 reads in `multidim`, ENVI `.hdr`
      spectral header parsing (`wavelength`, `fwhm`, `bbl`, `band names`,
      `reflectance scale factor`), and lazy multi-group `terrio.xarray.open_multidim`.
- [x] Lazy `SpectralCube` data model, pure-Rust EMIT GLT orthorectification and band/quality
      mask helpers, wavelength selection, spatial cropping, point/pixel spectral extraction,
      and GeoTIFF/COG/NetCDF-4/Zarr export.
- [x] Sensor readers and auto-detection for EMIT, PACE OCI, NEON AOP, PRISMA L2D,
      Planet Tanager, AVIRIS (ENVI and NetCDF-4), EnMAP, DESIS and Wyvern across Rust,
      CLI/MCP (`hsinfo`, `hsextract`, `hsexport`), Python (`terrio.hyperspectral`) and
      JavaScript/WebAssembly (`openHyperspectral`).

## City models (#462)

Use the existing flat vector model and the published schemas as the conformance
reference. Preserve XYZ faces and object fields; lossless solid topology and
appearance require a separate future design.

- [x] CityJSON 1.1/2.0 reader, merged in [#464](https://github.com/opengeos/terrio/pull/464).
- [x] CityGML 2.0/3.0 reader ([#470](https://github.com/opengeos/terrio/pull/470)).
- [x] CityJSON 1.1/2.0 writer ([#473](https://github.com/opengeos/terrio/pull/473)).
- [x] CityGML 2.0/3.0 writer ([#480](https://github.com/opengeos/terrio/pull/480)).

## Local browser interface

- [x] `terrio ui`: forms generated from the command catalog, served on the loopback
      interface with a session token, with a file browser, the equivalent command line
      and cancellation; output arrives when a command ends.
- [x] Data visualization ([#513](https://github.com/opengeos/terrio/issues/513)): a shared
      render operation (overview-aware, nodata transparent, stretches, colormaps, palettes,
      vector layers), `terrio preview` (PNG, PNG bytes, Kitty/iTerm2/sixel/half-block terminal
      output), PNG image content in MCP results, `terrio.render`/`render`/`renderPng` bindings,
      notebook `_repr_png_`, and `terrio view` plus an Open map button in `terrio ui`: a
      pan-and-zoom map in the data's own grid, without a basemap.
- [x] [terrio.dev/web](https://terrio.dev/web/): the `terrio ui` forms in the browser, running
      the command line compiled to `wasm32-wasip1` over an in-memory workspace, with uploads,
      downloads and remote files (`https://`, public `s3://` and `gs://`) read with range requests.

## Machine-readable CLI metadata (#386)

- [x] Unstable v0.1 `--json-usage` catalog from the shared clap/MCP command tree:
      nested command paths, aliases, typed argument metadata, defaults, choices and
      arity, a checked-in JSON Schema, and the Python CLI entrypoint.
- [x] Parser repeatability, symmetric argument/group conflicts, and catalog version/digest
      checks against the protected PR base (#633).
- [ ] Mutation/idempotency metadata and conditional command effects, shared with
      MCP hints, as a separate follow-up.

## Completed: Practical GDAL feature parity

The items in [#238](https://github.com/opengeos/terrio/issues/238) are complete
as of 2026-10-24. The [gap analysis](https://terrio.dev/gdal-parity-recommendations/) records the
supported scope and validation criteria. These additions build on the operations
and drivers below.

- [x] Fill nodata: inverse-distance and nearest interpolation, validity masks, maximum
      pixel distance and smoothing, preserving valid source pixels. Done in
      [#239](https://github.com/opengeos/terrio/pull/239), through Rust, CLI/MCP, Python and JavaScript.
- [x] Interpolate missing pixels from all the valid ones, like rioxarray's `interpolate_na`: nearest,
      linear and cubic methods, without SciPy (`interpolate-na`, `.terrio.interpolate_na`, and
      `tr_interpolate_na()` in R).
- [x] Overview creation progress and cancellation in Rust/Python, and external overview
      add/refresh/delete beside read-only GeoTIFFs (#612, #618). Cancellation preserves
      the source and any existing sidecar.
- [x] Rust warp progress callbacks and cancellation between chunks or input sources
      ([#1397](https://github.com/opengeos/terrio/pull/1397)).
- [x] Python and JavaScript warp progress/cancellation callbacks with callback exception
      propagation. Python cancels before writing its destination, and the native streamed
      writer removes partial outputs on cancellation
      ([#1404](https://github.com/opengeos/terrio/issues/1404)).
- [ ] CLI progress displays and MCP progress notifications require command/protocol integration.
- [x] Overview-aware warping: explicit source overview selection, automatic selection for
      downsampling and a full-resolution override, reducing remote COG reads. Implemented in
      [#242](https://github.com/opengeos/terrio/pull/242), through Rust, CLI/MCP, Python and JavaScript.
      Terrio’s area-scaled overview `sum` estimates (#637, #638) support AUTO/AUTO-n and
      explicit levels; NONE keeps full-resolution sums. Estimates intentionally differ from
      GDAL’s unscaled overview sums; partial cells and nodata can change values and validity.
- [x] Overview-aware resampled window reads with GDAL `RasterIO` semantics
      ([#429](https://github.com/opengeos/terrio/issues/429)): the Rust read
      (`LazyRaster::read_resampled` and its masks) and `terrio translate --outsize/--tr/--overview`
      (CLI/MCP) in [#523](https://github.com/opengeos/terrio/pull/523); Python
      (`Raster.read_resampled` and its masks, as methods of their own rather than a `size` on
      `Raster.read`) and JavaScript (`readResampled`, rather than options on `readBand`) in
      [#615](https://github.com/opengeos/terrio/pull/615). `terrio.rio` reads through the core
      read but for what it does not cover: Gaussian resampling (not a core kernel), complex
      bands, datasets opened with `overview_level` and written datasets. Paletted Average/RMS
      reads now use the core color-selection kernel (#1409), retaining the selected overview's
      palette; other paletted `terrio.rio` resampling keeps its existing path. Boundless reads
      are out of #429's scope.
- [ ] Expose the integer-window nearest-neighbour sampling selector from
      [#1224](https://github.com/opengeos/terrio/pull/1224) in CLI/MCP, Python and JavaScript.
      The initial opt-in is Rust-only; existing surfaces retain fractional sampling.
- [x] Geolocation-array warping: reproject swaths using the longitude/latitude arrays already
      exposed by the scientific-format drivers, including subsampled arrays and pixel-center
      conventions. Done in [#241](https://github.com/opengeos/terrio/pull/241);
      subsampled/invalid-node swaths retain documented GDAL boundary-mask differences.
- [x] Richer VRT interoperability: serialized warped VRTs, then selected built-in derived bands
      and kernel-filtered sources, with lazy window reads and GDAL-compatible output.
      Rust, CLI/MCP, Python and WebAssembly; supported subsets are documented in the CLI guide.
      Ordinary VRTs expose implicit source-overview levels for reduced reads (#796); warped,
      pansharpened and kernel-filtered VRTs remain outside that overview path.
- [x] Richer vector SQL: computed SELECT columns, DISTINCT, summary aggregates and limited
      attribute joins, with the supported OGR SQL subset documented explicitly. Done in
      [#245](https://github.com/opengeos/terrio/pull/245), with real-data OGR SQL comparisons.
- [x] Viewshed: single-observer visibility and minimum visible height, observer/target heights,
      maximum distance and curvature/refraction controls, with explicit input nodata behavior.
      Done in [#240](https://github.com/opengeos/terrio/pull/240), through Rust, CLI/MCP, Python
      and JavaScript; projected DEM comparisons are registered in conformance.
- [x] Create new raster/vector footprint indexes and replace single-file outputs across
      Rust, CLI/MCP, Python and JavaScript, with GTI metadata in GeoPackage/FlatGeobuf,
      discovery/filtering and source-CRS fields. Done in [#347](https://github.com/opengeos/terrio/pull/347).
      Append/update, STAC profiles and XML companions remain separate future extensions.
- [x] Indexed raster catalogs: GTI-compatible GeoPackage/FlatGeobuf tile indexes, spatial source
      selection, compositing order, mixed-CRS sources and a bounded source cache. Done in
      [#249](https://github.com/opengeos/terrio/pull/249), with nested VRT export protection
      and conformance reporting completed in [#255](https://github.com/opengeos/terrio/pull/255).
- [x] Pansharpening: weighted Brovey processing, spectral weights, resampling, nodata, bit depth
      and extent handling. Materialized output shipped in
      [#247](https://github.com/opengeos/terrio/pull/247), with lazy GDAL-compatible VRT output
      and window reads in [#250](https://github.com/opengeos/terrio/pull/250).
- [x] Native multidimensional API: groups, named dimensions, coordinate arrays, lazy time/depth
      slicing and transposition across netCDF/HDF5/Zarr, retaining the existing raster views.
      Done in [#252](https://github.com/opengeos/terrio/pull/252); the supported numeric/raw-CF
      subset is documented in the [multidimensional guide](https://terrio.dev/multidim/).

The completed scope preserves pure-Rust/default WebAssembly builds, registers real-data
comparisons in the GDAL conformance workflow, and exposes applicable functionality through
Rust, CLI, Python, JavaScript and MCP. Supported subsets and numerical tolerances remain
documented; additional feature scope belongs in separate tracking issues.

## GDAL parity round 2

[#288](https://github.com/opengeos/terrio/issues/288) tracked agreement and additional
scope in existing commands separately from new command coverage. All three items are
complete.

- [x] Resolve the eight original public-fixture output mismatches in #253. The
      [current measurements](docs/benchmark-253-current.md), merged in
      [#493](https://github.com/opengeos/terrio/pull/493), record complete raster,
      vector and 1/2/4/12-CPU comparisons against GDAL 3.13.3. The separate
      vendor-reported files remain unavailable and are not independently certified.
- [x] Grouped aggregates and the [documented spatial SQL subset](docs/sql.md)
      (area, length, intersects, buffer, transform and centroid), through Rust,
      CLI/MCP, Python and JavaScript/WASM. Implemented in
      [#507](https://github.com/opengeos/terrio/pull/507), with 56 GDAL 3.13.3
      comparisons and explicit numerical/schema policies.
- [x] Cumulative viewshed, weighted/fractional zonal statistics and OGC API Features reading,
      through Rust, CLI/MCP, Python and JavaScript/WASM. Cumulative viewshed merged in
      [#514](https://github.com/opengeos/terrio/pull/514) (15 real-USGS comparisons against
      GDAL 3.13.3, Node/WASM when built: exact but for a 1e-8-pixel geotransform allowance);
      fractional coverage and weighting rasters in
      [#516](https://github.com/opengeos/terrio/pull/516) (18 real-data comparisons within
      documented tolerances against GDAL 3.13.3 and exactextract 0.3.0); OGC API Features
      reading in [#522](https://github.com/opengeos/terrio/pull/522) (15 live pygeoapi/PDOK
      comparisons: nine exact, six with documented schema normalization). Supported scope
      and validation are in the CLI and testing documentation.

## Additional GDAL command coverage

[#289](https://github.com/opengeos/terrio/issues/289) tracks unified GDAL command
equivalents and their documented subsets. It remains open at the maintainer's request;
the second round of option and output depth, [#288](https://github.com/opengeos/terrio/issues/288),
is complete.
Command-group progress:

- [x] Palette conversion: RGB median cut, supplied palettes, RGB/RGBA expansion and
      attachment across Rust, CLI/MCP, Python and JavaScript; real Landsat/OPERA
      GDAL 3.13.3 comparisons registered as `palette`. Landed in
      [#372](https://github.com/opengeos/terrio/pull/372).

- [x] COG validation: GDAL 3.13 structural rules and full compressed-block checks,
      uploaded TIFF bytes through Rust/Python/JavaScript, and CLI/MCP options.
      Landed in [#374](https://github.com/opengeos/terrio/pull/374), with real-data
      conformance and measured remote header/full-check I/O.

- [x] Seek-optimized ZIP archives: create, append, list, optimize and validate through
      Rust, CLI/MCP, Python and JavaScript, with lazy native/HTTP GeoTIFF member reads.
      Landed in [#404](https://github.com/opengeos/terrio/pull/404); 34 GDAL 3.13.3
      VSI comparisons include nine SOZip archive/window checks and measured HTTP I/O.

- [x] Multidimensional mosaics: lazy coordinate-aligned numeric arrays across
      Rust, CLI/MCP, Python and JavaScript, with netCDF/Zarr output and real
      NOAA wind comparisons registered as `mdmosaic`. Landed in
      [#373](https://github.com/opengeos/terrio/pull/373).

- [x] Separate-file raster tiles: XYZ/TMS PNG and typed GeoTIFF output through
      Rust, CLI/MCP, Python and JavaScript, with bounded source windows and
      non-overwriting resume. Real Landsat/USGS comparisons are registered as
      `raster-tiles`. Since #574, lower zooms are built from the tiles below them
      and match GDAL's generated pyramid with nearest resampling;
      `--overview-source source` renders them from the source, and lossless WebP
      directory tiles are supported. Retile layouts, recursive pyramids, CSV/vector indexes and
      Leaflet/OpenLayers, MapML, STACTA and KML publication helpers are implemented
      in [#440](https://github.com/opengeos/terrio/pull/440), with registered
      `retile` and `tile-publication` comparisons against GDAL 3.13.3.

- [x] Vector clipping: points, lines, polygons and collections, with bbox,
      geometry, filtered vector/raster templates and region CRS transforms through
      Rust, CLI/MCP, Python and JavaScript. Landed in
      [#419](https://github.com/opengeos/terrio/pull/419), with 27 GDAL 3.13.3
      comparisons and measured remote template I/O.
- [x] Raster clipping as `gdal raster clip`: bbox, geometry and vector/raster
      templates, `--only-bbox`, `--allow-bbox-outside-source` and `--add-alpha`,
      with lazy window reads and dataset masks kept, through Rust, CLI/MCP,
      Python and JavaScript (R crops through the same core window).
      39 GDAL 3.13.3 comparisons, with counted known differences.

- [x] Polygon coverage validation: indexed overlap, shared-node and narrow-gap
      checks through Rust, CLI/MCP, Python and JavaScript. Landed in
      [#420](https://github.com/opengeos/terrio/pull/420), with 24 exact
      GDAL 3.13.3 comparisons, including real counties and dimensional inputs.

- [x] Raster/vector pipelines: linear processing chains with read, write and
      materialize steps, saved GDALG definitions and deferred named outputs through
      Rust, CLI/MCP, Python and JavaScript. Landed in
      [#428](https://github.com/opengeos/terrio/pull/428), with 45 registered
      GDAL 3.13.3 comparisons covering pipelines and direct metadata regressions.

- [x] Coverage simplification: shared-edge topology preservation, boundary options
      and active-layer copying across Rust, CLI/MCP, Python and JavaScript. Landed in
      [#424](https://github.com/opengeos/terrio/pull/424), with 48 exact GDAL 3.13.3
      simplification comparisons and documented dimensional metadata behavior.

- [x] Layer algebra: intersection, union, symmetric difference, identity, update,
      clip and erase for polygon, line, point and collection inputs across
      Rust, CLI/MCP, Python and JavaScript. Landed in
      [#427](https://github.com/opengeos/terrio/pull/427).

- [x] Coverage cleaning: snapping, progressive overlap assignment and enclosed-gap
      filling across Rust, CLI/MCP, Python and JavaScript. Landed in
      [#426](https://github.com/opengeos/terrio/pull/426), with 236 GDAL 3.13.3
      comparisons and documented, independently checked ordering-dependent results.

- [x] Vector geometry operations: simplify, segmentize, convex and concave hulls, swap XY,
      geometry-type conversion, grouped combine and spatial sort. Landed in
      [#306](https://github.com/opengeos/terrio/pull/306), through Rust, CLI/MCP, Python and
      JavaScript, with GDAL/GEOS comparisons and documented tolerances. Douglas-Peucker
      simplification (JTS's `DouglasPeuckerSimplifier` without its repair step), also directly on
      WKB arrays, compared with OGR's `Simplify`.
- [x] Vector gridding and linear referencing: every `gdal_grid` algorithm (search ellipses,
      quadtree order, per-quadrant limits) as `terrio vector-grid`, and `ogrlineref` as
      `terrio lineref`. Landed in [#305](https://github.com/opengeos/terrio/pull/305), through Rust,
      CLI/MCP, Python and JavaScript, with real-data comparisons registered in conformance.

- [x] GeoPackage repacking: encoded-record B-tree rebuilds, preserved rowids and SQL objects,
      auto-vacuum maps and journaled native replacement through Rust, CLI/MCP, Python and
      JavaScript. Landed in [#384](https://github.com/opengeos/terrio/pull/384); real-data
      comparisons are registered as `gpkg-repack`.

- [x] GeoPackage validation: SQLite integrity, core and extension metadata, geometries,
      raster tiles and supported registered views through Rust, CLI/MCP, Python and JavaScript.
      Landed in [#403](https://github.com/opengeos/terrio/pull/403), with explicit incomplete
      reports for unsupported SQL; 50 GDAL 3.13.3 validation attempts (34 compared,
      16 not compared because GDAL refuses the malformed inputs), registered as `gpkg-validate`.

- [x] GeoPackage stored tables: every table of a GeoPackage or SQLite schema listed (catalog,
      extension and unregistered tables), and the rows of rowid tables with their SQLite storage
      classes, read a page at a time under explicit limits, through Rust, CLI/MCP, Python and
      JavaScript. WITHOUT ROWID, virtual and generated-column tables are listed, not read. Landed in
      [#2000](https://github.com/opengeos/terrio/pull/2000); comparisons with SQLite and SQL run
      through GDAL 3.13.3 are registered as `gpkg-tables`.

- [x] Dataset identification: bounded 16 KiB headers, ordered input batches, recursive local
      discovery and explicit companion-file reader fallback through Rust, CLI/MCP, Python and
      JavaScript. Landed in [#375](https://github.com/opengeos/terrio/pull/375);
      real-data GDAL comparisons are registered as `identify`.

- [x] Dataset file management: encoded copies, renames and deletion of owned companions,
      with staged replacement and source alias protection through Rust, CLI/MCP, Python and
      WebAssembly. Landed in [#382](https://github.com/opengeos/terrio/pull/382);
      real Landsat and Natural Earth comparisons are registered as `dataset-files`.

- [x] Parquet metadata aggregation: explicit compatible partitions, relative column paths,
      merged GeoParquet metadata and overwrite guards through Rust, CLI/MCP, Python and
      JavaScript. Landed in [#382](https://github.com/opengeos/terrio/pull/382), including
      [#383](https://github.com/opengeos/terrio/pull/383); real-data
      and measured S3 range-read comparisons are registered as `parquet-metadata`.

- [x] Dataset content checks: all exposed raster bands, vector layers, numeric scientific
      arrays and point records, with optional raster overviews and masks. Rust, CLI/MCP,
      Python and JavaScript share the checks. Landed in
      [#378](https://github.com/opengeos/terrio/pull/378); conformance is registered as `dataset-check`.

## 0.1: Foundations

- [x] Data model: `Dataset`, raster `Band` with block access, vector `Layer` with `Feature`, field
      schemas and geometry (on `geo-types`), and a driver registry with format detection.
- [x] Virtual file system: local files, HTTP(S) with range requests, S3 (with SigV4 signing), Google
      Cloud Storage and Azure; zip archives.
      Native HTTP reads can keep redirects on their original origin with
      `TERRIO_HTTP_FOLLOW_CROSS_ORIGIN=NO` (#793); opaque GDAL reads are refused under that policy.
- [x] Coordinate reference systems: EPSG codes, WKT and PROJ strings in and out; transformations that
      match GDAL's (units, axis orders, prime meridians and datum transformations) for every EPSG
      geographic and projected CRS. Done, and since: ESRI codes under the ESRI authority, WKT 1 and
      WKT 2 read by terrio's own reader and identified by their datum, rotated-pole and
      geostationary grids, PROJ's world projections, datum transformations between CRSs chosen as
      PROJ lists them, and every PROJ projection checked against PROJ as a PROJ string and as WKT.
- [x] GeoJSON and GeoTIFF read and write, so the model is proven on one vector and one raster format.
- [x] `terrio info` for any supported dataset.
- [x] Approximate per-band min/max on lazy rasters: `LazyRaster::approx_min_max`, in GDAL's
      `ComputeRasterMinMax(bApproxOK=TRUE)` order (stored statistics, the sampled overview, then
      sampled blocks), reading only those blocks
      ([#1307](https://github.com/opengeos/terrio/pull/1307)). Library-only by design:
      `terrio info --stats` keeps exact statistics on the CLI/MCP surface.

## 0.2: Core formats

- [x] Raster: Cloud Optimized GeoTIFF (overviews, internal tiling, all common compressions), ASCII
      grids.
      Default TIFF readers capture a configurable decoded-chunk budget through
      `TERRIO_TIFF_MAX_CHUNK_BYTES` for trusted large stacks (#799), including Python spare
      readers; explicit Rust limits retain precedence.
      GTiff and COG writers support packed unsigned samples, with compatible copies retaining
      stored bit widths, including selected overviews (#711, #860).
- [x] Vector: Shapefile (with `.prj`, `.cpg` and zipped), FlatGeobuf (with its spatial index),
      GeoParquet 1.1 and 2.0 (with bounding-box filtering), CSV with point or WKT columns, XLSX as GDAL's
      driver reads and writes it.
- [ ] XLSX layer layout options across Rust, CLI/MCP, Python and JavaScript/WASM,
      and a Rust workbook model beyond GDAL; `Workbook::add_layer` still needs
      to apply layout options
      ([#405](https://github.com/opengeos/terrio/issues/405)).
- [x] Attribute and spatial filters pushed down to the drivers that support them.
- [x] `terrio convert` between any two supported formats.

## 0.3: Processing

- [x] Raster query commands: compare, pixel-info and XYZ export through Rust, CLI/MCP,
      Python and JavaScript, with windowed reads, native streaming, GDAL 3.13.3
      comparisons and documented differences. [#303](https://github.com/opengeos/terrio/pull/303),
      part of the [#289 command tracker](https://github.com/opengeos/terrio/issues/289).

- [x] Warp: reprojection and resampling (nearest, bilinear, cubic, average, mode), with output
      extent and resolution control.
- [x] Translate: subset by window or bounds, change data type, scale, add overviews, write COGs.
- [x] Rasterize vectors and polygonize rasters.
- [x] Mosaics: a virtual dataset (an equivalent of GDAL's VRT) over many rasters.
- [x] `terrio warp`, `terrio translate`, `terrio rasterize`, `terrio polygonize`.
- [x] Terrain analysis and raster algebra, matching GDAL pixel for pixel: `terrio dem` (`gdaldem`:
      hillshade, slope, aspect, color relief, TRI, TPI, roughness), `terrio calc` (`gdal_calc.py`,
      with NumPy's typing rules), `terrio proximity` (`gdal_proximity.py`) and `terrio sieve`
      (`gdal_sieve.py`).
- [x] Raster blending (`blend`): ten GDAL composition operators, opacity and palette/alpha inputs
- [x] Raster pixel operations (`unscale`, `nodata-to-alpha`, `reclassify`, `as-features`)
      across Rust, CLI/MCP, Python and WebAssembly. Landed in [#299](https://github.com/opengeos/terrio/pull/299).
- [x] Focal statistics and kernels (`neighbors`), collar cleaning (`clean-collar` / `nearblack`)
      and LUT contrast enhancement (`enhance`) across Rust, CLI/MCP, Python and WebAssembly
      ([#300](https://github.com/opengeos/terrio/pull/300)).
- [x] Geometry type conversion, simplify/segmentize, concave and convex hulls, grouped combine,
      spatial sorting and coordinate swapping across the public APIs
      ([#306](https://github.com/opengeos/terrio/pull/306)).
- [x] Centroids, multipart splitting, vertex extraction, exact valid-data raster footprints and
      point sampling across multiple rasters, through the Rust API, CLI and MCP.
- [x] Polygonization preserves exterior rings and holes on south-up and rotated grids, and
      classifies rings correctly for small pixels at large coordinate origins.
- [x] Metadata-only CADRG RPF table-of-contents creation through Rust, CLI/MCP,
      Python and WebAssembly, with bounded frame reads, polar grids and atomic native output
      ([#446](https://github.com/opengeos/terrio/pull/446)).
      Part of [#289](https://github.com/opengeos/terrio/issues/289).
- [x] Python and WebAssembly contour, footprint, buffer, grouped dissolve, geometry validity
      and repair functions, using the shared Rust engines.
- [x] Python and WebAssembly zonal statistics and recursive multipart splitting, using the
      shared Rust engines ([#447](https://github.com/opengeos/terrio/pull/447)); zonal rasters
      are read lazily in strips since [#561](https://github.com/opengeos/terrio/pull/561).
- [x] Contour lines with interval/fixed levels, nodata handling and optional elevations in Z;
      multi-raster zonal statistics with GDAL's centre/all-touched pixel rules and per-raster CRS
      transformations; a standalone read-only SQL command using the existing query engine.
- [x] Contour polygons and lazy contouring
      ([#1464](https://github.com/opengeos/terrio/issues/1464)): polygons between consecutive
      levels and exponential levels (`gdal_contour -p`, `-amin`/`-amax`, `-e`, `-fl MIN/MAX`)
      through Rust, CLI/MCP, Python and JavaScript, with GDAL 3.13.2's rings and attributes;
      lines and polygons from a `LazyRaster` read in row strips, lines in GDAL's order, with
      bounded raster memory measured on a 14448 x 14448 DEM in `docs/testing.md` (189 MiB
      against 882 MiB for a whole read). The output layer and polygon rings are still held until
      they are written, so memory also grows with the output.
- [x] Planar buffers, polygon overlay/dissolve, geometry validity/repair and explicit cleanup
      tolerances through the Rust API, CLI and MCP, completing the commands from
      [#211](https://github.com/opengeos/terrio/issues/211);
      tracked in [#227](https://github.com/opengeos/terrio/issues/227).

## 0.4: More formats

- [x] GeoPackage, vector and raster tiles. Done: terrio reads and writes the SQLite files itself
      (feature and attribute tables, R-tree spatial indexes, tile pyramids with PNG or JPEG tiles,
      gridded coverages for Int16, UInt16 and Float32 rasters, files holding both), from files or
      bytes; spatial filters through the R-tree; existing files updated (features appended, layers
      replaced or added, other tables kept), checked against `ogr2ogr` and `validate_gpkg.py`;
      files updated in place as SQLite updates them (b-tree page inserts and splits, R*-tree inserts
      and node splits, freed pages on the freelist and reused, only the changed pages written, in a
      transaction protected by a rollback journal SQLite plays back after a crash, under SQLite's
      locks), checked with `PRAGMA integrity_check`, `rtreecheck()`, `validate_gpkg.py` and terrio
      killed mid-commit; appending 100,000 points to a 2-million-point file takes 2.7 s
      (`ogr2ogr -append`: 6.7 s).
- [x] Zarr 2 and 3, and GeoZarr conventions. Done: GeoZarr's `spatial:`, `proj:` and `multiscales`
      conventions read (multiscales levels as overviews, read by window) and written
      (`GEOREFERENCING_CONVENTION=SPATIAL_PROJ`, overviews laid out as GDAL lays them out, or every
      level in a group of its own with `MULTISCALES_LAYOUT=LEVEL_GROUPS`, and v3 shards with
      `SHARD_SIZE`), and CF grid mappings written as rioxarray writes them; remote stores (HTTP(S),
      S3, Google Cloud Storage, Azure, and GDAL's `/vsicurl/`-style names) read in place, Zarr 2 and
      3 with consolidated metadata, the v3 sharding codec (shard indexes, then only the inner chunks
      needed), float16 and the `scale_offset`/`cast_value` codecs, windows fetching only the chunks
      they touch in parallel, GeoZarr multiscales as overviews; identical to GDAL's Zarr driver and
      xarray on EOPF Sentinel-2 (v2 and sharded GeoZarr v3), NOAA HRRR on S3, CMIP6 on GCS and
      Daymet on Azure
      (`scripts/compare_remote_zarr.py`); remote groups without consolidated metadata listed
      through the object store's listing (S3 and S3-compatible, Google Cloud Storage, Azure); rasters
      written to S3 and Azure; and a group's arrays listed as GDAL's
      subdatasets, identical to `gdalinfo` on an OME-Zarr image of EBI's S3 and on CMIP6 on GCS;
      arrays of more than three dimensions read with their
      other dimensions as bands, as GDAL reads them, identical to GDAL on CMIP6's 4D air
      temperature on GCS (37,620 bands, `DIM_*` metadata included). GeoZarr pyramids written in
      bounded memory: a file converted with `OVERVIEW_LEVELS` and a dask array written by blocks
      take the base level by strips and each overview from the level above, a strip at a time,
      to the bytes of the store written whole (#1906).
- [x] KML/KMZ, GPX, GML, TopoJSON.
- [x] GML repeated and `maxOccurs` properties retain typed list values and OGR list
      metadata through file, memory, streaming and schema reads
      ([#1388](https://github.com/opengeos/terrio/pull/1388)); part of
      [#614](https://github.com/opengeos/terrio/issues/614).
- [x] Typed list attributes
      ([#614](https://github.com/opengeos/terrio/issues/614)): GeoJSON, GeoJSON text
      sequences, TopoJSON, GML, GeoParquet/Parquet list columns, OGC API Features and the GDAL
      fallback record the OGR list type of each list field (`IntegerList`, `Integer64List`,
      `RealList`, `StringList`, `IntegerList(Boolean)`) as GDAL types it, with values as typed
      JSON arrays; Python (`list_types`) and JavaScript (`listTypes`) datasets expose them.
      Parquet lists of binaries stay JSON text (GDAL: a `StringList` of the raw bytes), and
      lists of dates and dictionaries, which GDAL leaves out, too.
- [x] PMTiles and MBTiles archives. Done: raster tiles (PNG, JPEG, WebP) read as rasters with their
      zoom levels as overviews, and vector tiles (MVT) as layers, as GDAL's MBTiles, PMTiles and MVT
      drivers read them; PMTiles read in place over HTTP; rasters written as tile pyramids and vector
      layers as MVT tiles (archives or directories), as GDAL writes them; invalid polygons repaired
      by an independent tile-grid implementation, checked against GDAL/GEOS with documented
      [compatibility limits](https://terrio.dev/make-valid-implementation/); AVIF tiles; existing archives updated (rasters
      and vector layers appended). Checked against GDAL (`scripts/compare_tiles_with_gdal.py`).
- [x] STAC items and collections as datasets. Done: items, item collections, collections and STAC
      API searches (local or remote, following `next` links) as footprint layers read as GDAL reads
      STAC GeoJSON; assets opened as `STAC:"item":asset` (COGs in place); mosaics of an asset over
      items as GDAL's STACIT driver builds them (`STACIT:"search":asset=red`), read by window;
      `POST` searches and pages (`method=POST`, `next` links with `body`, `merge` and `headers`),
      and Planetary Computer's assets signed with its SAS tokens, mosaics identical to GDAL's
      STACIT on the items pystac-client and `planetary_computer` return.
    - [x] Items of rasters, as rio-stac creates them, and of point clouds. Done: `terrio stac raster`
      and `terrio stac pointcloud` (Python's `create_stac_raster` and `create_stac_pointcloud`,
      JavaScript's `stacItem`) write STAC 1.1 items with statistics, or from the header alone, local or
      remote, and on request the projection, raster, EO, pointcloud and classification extensions. Those
      of many datasets, read several at a time, are written to one GeoJSON, NDJSON or STAC GeoParquet
      file, or to a folder.
    - [x] Validation of STAC documents. Done: `terrio stac validate` (Python's `validate_stac`)
      checks items, collections, catalogs and lists of them against the schemas of their STAC
      version and extensions, and that their links exist. It needs the optional `stac-validate` feature.
    - [x] STACTA (tiled assets). Done: STAC items of the tiled-assets extension read as one raster
      as GDAL's STACTA driver reads them (`item.json`, `STACTA:"item.json":asset:tms`, local or
      remote): the most detailed tile matrix over its limits, the others as overviews (cut to its
      extent as GDAL cuts them), windows reading only the tiles they touch, bands from
      `raster:bands` or a first tile, properties as metadata, GDAL's subdatasets, missing tiles
      as nodata with `GDAL_STACTA_SKIP_MISSING_METATILE`; summaries, whole rasters, windows and
      overviews identical to GDAL's on its STACTA test data and on `gdal raster tile` pyramids,
      local and over HTTP (`scripts/compare_stac_geozarr.py stacta`).
- [x] GRIB 1 and 2 read, GRIB2 written. Done: a pure-Rust driver read as GDAL's GRIB driver reads files (a
      Float64 band per message or field, GDAL's `GRIB_*` band metadata and descriptions from its
      tables and degrib's naming rules, its grids, earth shapes and 0-360 rewrapping, units
      normalized, nodata where bitmaps mask points), GRIB2 packings decoded as g2clib decodes them
      (simple, complex, spatial differencing, IEEE, JPEG 2000 with the OpenJPEG port, PNG, and CCSDS
      with the pure-Rust `rust-aec` decoder), GRIB1 simple packing; local files, bytes, and remote
      files read message by message (one 16 KiB block per message for its headers, no sidecar;
      servers that ignore range requests refused), every allocation a header sizes fallible; in
      WebAssembly too. Identical to GDAL, metadata and pixels, on files GDAL writes in each of its
      encodings and on NOAA's GFS, GEFS, HRRR and MRMS products (`scripts/compare_grib_with_gdal.py`).

## 0.5: Bindings and the GDAL backend

- [x] Python bindings (PyO3), with NumPy arrays for rasters and Arrow for vector layers. Done:
      `open`, lazy window and overview reads (remote COGs included), `Raster.from_array`, vector
      layers as GeoJSON, WKB and GeoDataFrames, Arrow through the PyCapsule interface (pyarrow,
      GeoPandas, Polars, GDAL), and every operation, with arrays checked against GDAL's Python
      bindings; type stubs checked with `mypy --strict` and `stubtest`.
- [x] A rasterio-compatible Python API, `terrio.rio` (`import terrio.rio as rasterio`). Done:
      datasets read lazily by window (remote COGs included) and written by window, with rasterio's
      profiles, tags, band metadata, masks, overviews and resampled reads; `crs`, `transform`,
      `windows`, `features`, `warp`, `merge`, `mask`, `vrt.WarpedVRT`, `io.MemoryFile`, `env`,
      `plot`; every function compared with rasterio on synthetic and real files, and rasterio's
      documentation examples run unchanged but for the import.
      Supported COG and large GeoTIFF copies use bounded source slabs with atomic publication of
      the main TIFF file and source-alias protection (#797); sidecar updates are separate, and
      non-streamable cases retain the documented held-copy path.
- [x] An npm package built from the WebAssembly target. Done: datasets opened from bytes (GeoTIFF,
      ASCII grid and the text and FlatGeobuf vector formats), bands as typed arrays, GeoJSON out,
      conversion to bytes, CRS transforms, zipped Shapefile and MapInfo and GeoPackage from memory,
      Arrow IPC streams.
- [x] Datasets opened from and written to bytes (`terrio::memory`).
- [x] An optional `gdal` feature that opens anything GDAL can when it is installed, through the same
      data model. Done: fallback in `open`, `open_raster`, `open_vector` and `list_layers`, a `GDAL:`
      prefix and `--driver gdal`, GDAL dataset names and subdatasets, rasters and vector layers
      written with any GDAL driver (ERDAS Imagine, OpenFileGDB, DXF...), and bytes terrio can't read
      opened through GDAL's `/vsimem/`.
- [x] Arrow and GeoArrow import and export for vector layers.
- [x] The command line without a Rust toolchain: `pip install terrio` installs the `terrio`
      command, standalone binaries for Linux, macOS and Windows are attached to each release
      (`cargo binstall terrio-cli`), and one-line installers download them
      (`curl -LsSf https://terrio.dev/install.sh | sh`, `install.ps1` on Windows).
- [x] An MCP server (`terrio mcp`): AI agents run the commands as tools, each described by its
      `--help`.

## 1.0: Stable

- [x] A stable public API, documented with examples. Done: every public item documented
      (`#![warn(missing_docs)]`, rustdoc warnings denied in CI), a tour in the crate documentation,
      examples on the entry points, the API decisions written down (the `wbraster`/`wbvector` data
      model, `#[non_exhaustive]` enums, options built with `Default`), docs.rs metadata, and the crate
      packaging verified (`cargo publish --dry-run`); released: terrio 0.1.0 and 0.1.1 on
      crates.io and npm (`terrio-js`), 0.1.1 on PyPI.
- [x] A conformance suite of real-world files per format, with results compared against GDAL. Done:
      `scripts/conformance.py` runs every comparison (summaries and pixels, vector and raster round
      trips, windows, operations, terrain and algebra, vector operations, point clouds, CRS accuracy)
      and writes the report published as `docs/conformance.md`; CI runs it.
- [x] Benchmarks against GDAL for reading, writing, warping and converting.
- [x] A minimum supported Rust version policy. Done: Rust 1.90, raised only when needed and never to
      a release less than six months old, checked in CI.

## Point clouds

- [x] LAS 1.0 to 1.4 (point formats 0 to 10, extra bytes, VLRs and EVLRs, WKT and GeoKey CRSs),
      LAZ (LASzip, including its first unchunked compressor) and COPC, read and written; COPC files,
      local or remote, read in place by bounds, octree level, point spacing or point budget, with HTTP
      range requests; filters by bounds, classes and returns; reprojection; gridding to rasters as PDAL's
      `writers.gdal` does (min, max, mean, IDW, count, standard deviation, window filling); conversion to
      and from vector point layers; `terrio info`, `terrio convert` and `terrio grid`; Python (NumPy) and
      JavaScript (typed arrays) bindings. Every value is compared with laspy, and headers, COPC queries,
      grids and reprojections with PDAL (`scripts/compare_pointclouds.py`).
- [x] EPT read (LASzip, binary and Zstandard tiles; local, HTTP and S3, in place, by bounds,
      resolution and depth, as PDAL's `readers.ept`, checked on a USGS 3DEP EPT of 11.5 billion
      points); PLY (ASCII and binary) and E57 read and written, with PDAL's dimension names and values;
      reads and writes of LAS, LAZ, COPC and PLY in chunks for files larger than memory (`terrio
      convert`, `info --stats`, `grid`, `filter range`; COPC octrees built out of core), verified on a
      3 GB file of 101.7 million points in at most 251 MB; waveform data packets (point formats 4, 5, 9
      and 10, in the file or a `.wdp` file) read and kept on write; PDAL's `filters.smrf`,
      `filters.outlier`, `filters.range`, `filters.sample`, `filters.voxeldownsize` and
      `filters.voxelcenternearestneighbor`, identical to PDAL's on USGS 3DEP lidar (`terrio filter`);
      gridding by TIN (linear) and nearest-neighbour interpolation as `gdal_grid` does
      (`terrio grid --method`).
- [x] EPT writing (LASzip, binary and Zstandard tiles, the COPC octree built out of core, read by
      PDAL's `readers.ept` as it reads the source, checked on 4.07 million points of USGS 3DEP lidar);
      E57 written in chunks (packet by packet, 59 MB for 4.07 million points); PDAL's `filters.pmf`,
      `filters.csf`, `filters.elm`, `filters.hag_nn`, `filters.hag_delaunay`, `filters.crop` (boxes,
      polygons, circles and spheres), `filters.decimation`, `filters.expression` and `filters.assign`
      (PDAL's expression language), `filters.merge`, `filters.splitter`, `filters.chipper`,
      `filters.normal` and `filters.cluster`, identical to PDAL's on autzen and USGS 3DEP lidar
      (`terrio filter`, Python and JavaScript); `filters.reprojection` is `terrio convert --t-srs`.
- [x] PDAL's `filters.dbscan`, `filters.covariancefeatures`, `filters.eigenvalues`,
      `filters.approximatecoplanar`, `filters.estimaterank`, `filters.lof`, `filters.nndistance`,
      `filters.radialdensity`, `filters.reciprocity`, `filters.miniball`, `filters.zsmooth`,
      `filters.skewnessbalancing`, `filters.head`, `filters.tail`, `filters.sort`, `filters.locate`,
      `filters.iqr`, `filters.mad`, `filters.dem`, `filters.colorization`, `filters.overlay` and
      `filters.hexbin` (boundaries on hexer's hexagons; not its H3 grids), identical to PDAL's on
      autzen (nanoflann's neighbours, sorted radius results and Eigen's
      eigensolver as PDAL runs them; in radius results of more than 16 points, points at exactly
      the same distance may be ordered differently, see Point clouds; `terrio filter`, Python and
      JavaScript).
- [ ] PDAL's long tail of filters (`filters.optimalneighborhood`, `filters.neighborclassifier`,
      `filters.radiusassign`, `filters.hag_dem`, `filters.voxelcentroidnearestneighbor`,
      `filters.farthestpointsampling`, `filters.transformation`, `filters.ferry`, `filters.returns`,
      `filters.groupby`, `filters.planefit`, `filters.litree`, `filters.delaunay`, `filters.h3` and
      others).
- [x] EPT datasets updated in place: points appended (`terrio convert --append`, `append_points`,
      Python's `append_points`), placed in the dataset's octree within its cube, leaves split as
      the writer splits them, the hierarchy (its pages kept), `ept.json` and the source list
      updated, staged beside the dataset and moved in with `ept.json` last, in bounded memory;
      terrio's datasets (LASzip, binary and Zstandard tiles) and Entwine's; datasets built with the
      same `--ept-bounds` merged by appending one to the other. Checked on autzen (10.65 million
      points in three parts): every point once, reads by bounds identical to a build from all the
      points at once, read by PDAL's `readers.ept` (and its `origin` option).

## Bindings: Python and WebAssembly

Python:

- [x] Format-specific creation options on raster operations with standard output keywords
      (`options=`, as with `Raster.write` and CLI `--co`), including streamed outputs,
      mask-writing paths, palette operations and `create_raster` (#648, #660).
- [x] A rasterio-compatible API, `terrio.rio` (`import terrio.rio as rasterio`): datasets opened for
      reading, writing and update with profiles, windowed and incremental writes, masks, `windows`,
      `transform`, `features`, `warp`, `merge`, `mask`, `WarpedVRT` and `MemoryFile`, checked against
      rasterio on the same scripts. Done, and its known gaps closed: rotated and south-up rasters read,
      written (`ModelTransformationTag`) and warped as GDAL does, in the core raster model too
      (`RasterDataset::affine`); GDAL's internal TIFF masks read and written (`write_mask` saved to
      the file); GCPs read and written (GeoTIFF tie points), with GDAL's GCP transformers in the
      warper and in `transform.xy`/`rowcol` (a homography from 4 or 5 GCPs, polynomials of order 1 to
      3, thin plate splines; `gdalwarp -order`/`-tps` pixels in `terrio warp` too); RPCs read (the
      GeoTIFF tag, `_RPC.TXT` and `.RPB` sidecars) and written; per-band nodata from `.aux.xml`
      sidecars; `rasterio.shutil` and `rasterio.stack`; writers larger than memory kept in a mapped
      temporary file and written to GeoTIFF in rows of blocks (`terrio.GeoTiffWriter`, Rust's
      `GeoTiffWriter`); GDAL's `.msk` sidecars read (any local format, overviews included) and
      written (`GDAL_TIFF_INTERNAL_MASK=NO`, formats without internal masks, kept on `r+`), the
      same files as rasterio's on Copernicus DEM tiles.
    - [x] RPC transformers. Done: GDAL's RPC transformer (`terrio::ops::rpc`): the polynomials,
          the iterative inverse, `RPC_HEIGHT`, `RPC_HEIGHT_SCALE`, `RPC_DEM` with its
          interpolations, missing value and DEM CRS, `RPC_PIXEL_ERROR_THRESHOLD`,
          `RPC_MAX_ITERATIONS`, and its rows sampled whole from a WGS 84 DEM; in the warper, as
          `gdalwarp -rpc -to ...` (`terrio warp --rpc --to`, with gdalwarp's `SOURCE_EXTRA`,
          `SAMPLE_STEPS=ALL` and output window for RPCs) and Python's `warp(rpc=, to=)`;
          rasterio's `RPCTransformer`, `xy`/`rowcol` and `TransformMethod.rpcs` with
          `rpc_options`, `reproject(rpcs=)`, `calculate_default_transform(rpcs=)` and
          `WarpedVRT` by GCPs or RPCs; rioxarray's `reproject` through RPCs. Coordinates
          identical to rasterio's and pixels to rasterio's and gdalwarp's on ICEYE images with a
          Copernicus DEM and on synthetic RPCs with DEMs (WGS 84 and UTM, nodata holes).
    - [x] A `rio` command line. Done: `terrio-rio` (and `python -m terrio.rio`), rasterio's
          `rio` commands (`info`, `bounds`, `blocks`, `shapes`, `clip`, `convert`, `merge`,
          `overview`, `warp`, `sample`, `transform`, `mask`, `rasterize`, `stack`, `edit-info`,
          `env`, `gcps`, `calc` with its snuggs expressions, `create`, `rm`, `insp`) with their
          options, defaults and outputs, run with `terrio.rio` and compared with rasterio's `rio`
          on synthetic rasters and on Copernicus DEM and Sentinel-2 COGs.
- [x] xarray integration like rioxarray: a `terrio` backend engine with lazy windowed reads (remote
      COGs read tile by tile, dask chunks), and an accessor with rioxarray's methods (`reproject`,
      `reproject_match`, `clip`, `clip_box`, `pad_box`, `to_raster`, `merge_arrays`). Done:
      `terrio.xarray`, an xarray backend (`engine="terrio"`) and `open_rasterio` reading lazily by
      window (remote COGs fetch only the tiles needed; dask chunks read in parallel, thread-safe and
      picklable), with rioxarray's coordinates, `spatial_ref` grid mapping, attributes and encoding
      (masked, mask_and_scale, overviews, band_as_variable); the `.terrio` accessor with rioxarray's
      `.rio` methods (CRS, transform, bounds, nodata, `isel_window`, `clip_box`, `clip`, `pad_box`,
      `reproject`, `reproject_match`, `interpolate_na`, `to_raster` to GeoTIFF, COG and GeoZarr),
      `merge_arrays` and `merge_datasets`, and an opt-in `.rio` alias; compared with rioxarray on
      synthetic and real files (257 checks, none differing); subdatasets (`group=`,
      `variable=`), GCPs and RPCs as rioxarray opens, stores, writes and (GCPs) reprojects them,
      identical to rioxarray on an ESA CCI soil moisture netCDF and ICEYE GCP and RPC images.
    - [x] STAC items as a lazy time cube. Done: `terrio.xarray.open_stac` opens pystac or dict
      items on one grid (one CRS and pixel lattice) as a `(time, y, x)` Dataset, one variable per
      asset, footprints filtered by `geometry` before any file is opened, chunks aligned with the
      COG tiles, `masked` and `mask_and_scale` from each item's `raster:bands`, items in other
      CRSs reprojected onto the grid of those in `dst_crs`, the items of a day as one time
      step (`merge_days`), bands of several pixel sizes in one cube, and a finer or coarser
      `resolution` (a coarser one is read from the files' overviews).
    - [ ] STAC items: a `dst_crs` no item is in (but with `like`), search URLs and signing
      (#1844).
- [x] terrio's raster operations on the `.terrio` accessor: `dem`, `sieve`, `proximity`,
      `fill_nodata`, `reclassify`, `viewshed` (DataArrays and Datasets, band by band),
      `polygonize`, `contour`, `footprint` and `zonal_stats` (a `terrio.Layer`), and
      `terrio.xarray.rasterize` on an array's grid; the same pixels as the terrio functions on
      the array written to a file.
- [ ] Move xarray zonal cube strip planning, batching, read-ahead and chunk accounting
      onto the shared Rust zonal cube engine from [#1071](https://github.com/opengeos/terrio/pull/1071),
      preserving the xarray dimensions, coordinates, lazy reads and byte-budget behavior
      introduced in [#1068](https://github.com/opengeos/terrio/pull/1068).
- [x] Wheels with the GDAL backend as an optional extra, for the formats terrio doesn't read itself.
      Done: the Python package's `gdal` feature, built from source against an installed GDAL
      (`maturin build --features gdal`).
- [x] Streaming vector reads and writes, so layers larger than memory can be converted and filtered.
- [x] GeoPackage updates in place (appends without rewriting the file). Done: `write_vector(...,
      append=True)` and `convert(..., overwrite=True)` change the file in place, as GDAL does
      through SQLite, with a rollback journal.
- [x] Windowed decoding of JPEG 2000 and JPEG XL, so Sentinel-2 bands are read by window as COGs are.
      Done: JPEG 2000 read by window and resolution level (OpenJPEG's decode area and reduce factor,
      tiles decoded in parallel) through `LazyRaster`, `terrio convert --srcwin/--overview`, Python's
      lazy reads and `terrio.rio`, with GDAL's overviews and block sizes; a 1024 x 1024 window of a
      10980 x 10980 Sentinel-2 band takes 0.05 s and 81 MB where the whole band takes 0.5 s and 1.7 GB,
      and fetches 3.4 MB of the 26 MB file over HTTP; JPEG XL GeoTIFFs decoded tile by tile. Every
      window and overview is identical to GDAL's.
- [x] Wheels for more platforms (musl aarch64, Windows ARM64) and for Pyodide, to run in the browser.
      Done: musllinux aarch64 and Windows ARM64 wheels; a Pyodide 0.29 wheel (Python 3.13) attached
      to each GitHub release, tested in Pyodide under Node.js in the release workflow. The documentation
      site runs notebooks on it with JupyterLite, tested in a browser in the docs workflow.

WebAssembly (the `terrio-js` npm package):

- [x] The operations: `warp` with all its options, `translate`, `rasterize`, `polygonize`, `dem`,
      `calc`, `mosaic`, `proximity` and `sieve`, as the command line and Python offer them.
- [x] Remote data read lazily with HTTP range requests (`fetch`), as native builds do: COGs by window
      and overview, PMTiles, COPC and FlatGeobuf by bounding box, GeoParquet by row group.
      Zarr v2/v3 stores (including sharded arrays) read by window with `openUrl` in
      [#683](https://github.com/opengeos/terrio/pull/683), with explicit array selection when a
      group cannot be discovered through consolidated metadata.
      Node.js, Deno and Bun split long merged tile runs across up to twelve requests without
      adding fetched bytes (#865); browser reads keep their merged runs.
- [x] More formats in memory: Zarr and GeoZarr, netCDF and HDF5, point clouds (LAS, LAZ, COPC), and
      writing LERC, JPEG XL and JPEG GeoTIFFs.
- [x] terrio's own FlatGeobuf reader in place of the format library's, which overflowed on large
      files in 32-bit WebAssembly. Done: terrio's driver parses the files, with 64-bit offsets (the
      format library supplies only the schema types and the writer's spatial index); an 867 MB file
      of 2 million lines opens in Node.js in 3.3 s. A layer opened whole takes, with the file's
      bytes, about four times the file's size for lines and five for polygons, so a 1 GB file of
      polygons needs the memory64 item below, or `openUrl` to read it by bounding box (with a
      spatial index; a file without one is still read whole).
- [x] Multithreaded decoding and writing with WebAssembly threads, where the page allows them.
      Done: a threaded module, `terrio-js/threads` (WebAssembly atomics, a rayon pool of Web
      Workers or Node.js worker threads, `initThreadPool(n)`), which `terrio-js/load` picks in
      Node.js and on cross-origin isolated pages, the single-threaded module elsewhere. GeoTIFF
      tiles, JPEG 2000 tiles and Zarr chunks decode in parallel, and GeoTIFF/COG and Zarr writes
      compress in parallel, to the same bytes; with 16 threads, a 3612 x 3612 DEM decodes in 92 ms
      instead of 542 and writes as a DEFLATE COG in 302 ms instead of 2.5 s, and a Sentinel-2
      JPEG 2000 band decodes in 0.9 s instead of 6.8, in Node.js, Chromium and Firefox alike
      (tested in CI in all three). Vector work stays on one thread, as WebAssembly's allocator
      makes small parallel allocations slower.
- [x] A smaller download: optional formats split out or loaded on demand, and size-optimized builds.
      Done: the package holds a second module, `terrio-js/core`, without GeoParquet and Arrow,
      netCDF/HDF5, point clouds, JPEG 2000, GRIB, Zarr, AVIF, OSM, CAD and HEC-RAS: 21.76 MB in 0.15.0 (7.94 MB gzipped, 5.87 MB
      with Brotli), against 38.96 MB (13.55 MB, 9.83 MB) for the full one, which a page can import when
      it needs those formats; formats left out say which module has them. Both are built with
      whole-program LTO, the codecs optimized for speed and the rest for size, and wasm-opt -Oz:
      both decode GeoTIFFs and write COGs as fast in Node.js, and the full module decodes JPEG 2000.
      The separate `terrio-js/zarr` module reads Zarr arrays over HTTP by window and band,
      retaining declared EPSG codes without including the CRS engine (#900). The separate
      `terrio-js/cog` module reads GeoTIFFs and COGs over HTTP by window, band and overview the
      same way, with the EPSG code of their GeoKeys, and the separate `terrio-js/geoparquet`
      module reads GeoParquet files by row group, bounding box and column, out as GeoJSON, with
      the EPSG code of their `crs`.
- [x] Datasets larger than 4 GB, with the 64-bit memory proposal (memory64) where runtimes support
      it. Done: a memory64 module, `terrio-js/memory64` (every format, up to 16 GB), which
      `load({ memory64: true })` picks where the runtime has 64-bit memories (Node.js 24+, Chrome
      133+, Firefox 134+; Safari falls back): a 1.27 GB FlatGeobuf of 289,890 polygons, which
      runs the 32-bit modules out of memory, opens in 4 s in Node.js with 7.5 GB of memory, and a
      2 GB raster is written and read back. Built on nightly Rust (`wasm64-unknown-unknown`,
      tier 3, `-Z build-std`) with cargo and wasm-bindgen, wasm-pack and its wasm-opt not
      supporting it yet, and with build-time patches of three crates that treat WebAssembly as
      wasm32 only (`tar`, `acadrust`, `arrow-buffer`); single-threaded.

## Later

- [ ] Evaluate Parquet attribute predicates by row group window so unselective limited
      conversions can stop the predicate scan early and fetch predicate chunks in parallel (#1031).

- [ ] Derive Parquet filtered FIDs from group offsets and row selectors while decoding,
      replacing the per-match FID vectors shared by spatial and attribute reads (#1031).

- [ ] Pipeline writer options as GDAL has them, such as retaining source feature IDs in a
      write step rather than assigning sequential ones (see the pipeline section of
      [docs/cli.md](docs/cli.md#pipelines)). Not part of GDAL parity round 2 (#288).
- [x] ArcGIS feature-service JSON (the `ESRIJSON` driver): files by content and query URLs page by
      page, as GDAL's driver reads them.
- [x] ArcGIS feature-service protocol buffers (the `ESRIPBF` driver, `f=pbf`): files by content and
      query URLs page by page.
- [x] HEC-RAS geometry and plan HDF files as vector layers (the `HECRAS` driver, `hecras` feature).
      Done: the 2D mesh cells, cell centres, faces and perimeters, the 1D cross
      sections, rivers, structures and storage areas, boundary-condition lines, reference lines and
      points, through the `ras-commander-fast-hdf` engine, with the stored results joined by open
      options (summaries, static mesh arrays, time-step values, series extremes, cross-section,
      structure, boundary and reference series); the stored projection text as the CRS, never a
      guessed EPSG code; refusals as errors. Recognized by content, so HDF5 rasters are unchanged.
      CLI (`info --oo`, `convert --oo`), MCP, Python (`options=`) and JavaScript (`openVector`,
      in memory). Tested on HEC-RAS 7.0.1 files against h5py, bit for bit
      (`scripts/compare_hecras_with_h5py.py`, the `hecras` conformance suite); older versions best
      effort.
- [ ] HEC-RAS files read in place over HTTP and S3 by range requests: needs an engine byte-source
      interface (plan the ranges from the HDF5 metadata, fetch them, then decode, as
      `sparse::SparseFile` reads).
- [x] Pure-Rust HDF5 reading through crates.io `hdf5-reader`. Terrio and NetCDF share compatible
      reader types; the HEC-RAS engine owns its reader and may pin a different release, so reader
      updates do not have to wait for an engine release.
- [x] Overviews that keep the valid area of a raster with nodata (`OVERVIEW_RESAMPLING`
      `AREA_MATCHED`, `AREA_MATCHED_MODE`; GDAL has no equivalent), for COG overviews and GeoTIFF
      overviews at factors, with the area each level keeps in the band metadata. Read, validated
      and copied by GDAL 3.13.3 on real rasters (the `cog-area-matched` conformance suite) and
      by GDAL 3.12.2 through rasterio (`python/tests/test_cog_area_matched.py`).
- [ ] Streamed and bounded-memory writing of area-matched overviews.
- [x] Dataset metadata items on raster writes in the CLI and MCP, as `gdal_translate -mo` sets
      them. Rust (`RasterWriteOptions::metadata`), Python (`Raster.write(metadata=)`) and
      JavaScript (`toBytes`'s `metadata`) take them since
      [#1268](https://github.com/opengeos/terrio/pull/1268).
- [x] CRS: datum shift grids (NTv2, GeoTIFF grids), vertical datums, time-dependent transformations
      between dynamic datums (coordinate epochs). Done: PROJ's GeoTIFF grids (PROJ-data), NTv2 and GTX
      read in pure Rust and interpolated as PROJ does (`hgridshift`, `vgridshift`, NADCON5's
      biquadratic `gridshift`, `xyzgridshift`, `deformation`), looked up in `TERRIO_GRID_DIR`,
      `PROJ_DATA` and PROJ's user directory, or downloaded from the PROJ CDN when network access is on
      (or registered from bytes in WebAssembly); the transformations GDAL picks when the grids are
      available, else those without grids; geoid models for compound and geographic 3D CRSs
      (`EPSG:4326+5773`); time-dependent Helmert transformations with coordinate epochs as GDAL sets
      them (`--s_coord_epoch`, `--t_coord_epoch`, `TransformOptions`, Python and JavaScript). Checked
      against GDAL with the same grids: every grid of `scripts/proj_grids.txt` to the micrometre, and
      every EPSG CRS's reference points (`scripts/compare_crs_grids_with_gdal.py`,
      `epsg_accuracy_grids`); CDN grids read in place by range requests, as PROJ reads them (four
      EGM2008 heights fetch 0.85 MB of 80 MB), identical to PROJ's values and to `gdalwarp` with
      `PROJ_NETWORK=ON` (or downloaded whole with `TERRIO_GRID_DOWNLOAD=YES`); transformations
      between vertical CRSs as PROJ lists them (offsets, offsets and slopes, VERTCON and other
      grids, chained through an intermediate vertical CRS, depths included), PROJ's heights on
      727 of 732 points over 604 pairs (`scripts/compare_vertical_with_proj.py`); point motion
      operations between two epochs of a datum (the Canada velocity grids of NAD83(CSRS),
      NKG_RF17vel), PROJ's coordinates to 4 nm.
- [x] The grids a point's transformation needs, with where to get them, in the bindings. Done:
      `terrio::crs` re-exports `GridUse`, `Transformer::best_operation_grids_at`,
      `Transformer::best_operation_grids_3d_at` and `default_grid_search_paths` (#1075, #2451);
      Python exposes `Transformer.operation_at`, `Transformer.best_operation_grids_at`,
      `Transformer.best_operation_grids_3d_at`, `default_grid_search_paths` and
      `reset_grid_cache`; JavaScript (`terrio-js` and `terrio-crs`, with `registerGrid`) exposes
      `operationAt`, `bestOperationGridsAt` and `bestOperationGrids3dAt`.
    - [x] PROJ's chains through several intermediate datums. Done: between CRSs whose datums
          no transformation links directly, the transformations PROJ's database registers
          (concatenations of several among them included, NKG's too) chained through
          intermediate CRSs and datums as `proj_create_operations` finds them: through an
          intermediate CRS between the geographic and geocentric CRSs of the two datums in PROJ's
          order, then through an intermediate datum whatever its CRSs (when none is found, or
          only through PROJ's WGS 84 null transformations, over too small an area or time-dependent
          ones), without those another found replaces or whose grids are missing; sorted, pruned
          and picked per point as PROJ does (0 m ballparks between prime meridians, unknown
          areas, merged translations, heights through the chain, reversed for projected
          targets). The EPSG table carries the registered transformations and geodetic CRSs
          (`E` and `R` rows, 320 to 352 KB). Over 31,127 pairs of EPSG geographic CRSs and 1,204
          projected ones (`scripts/compare_chains_with_proj.py`), GDAL's coordinates within 1 cm
          for 31,037 and 1,179 of them before, for all but the 2 projected pairs PROJ links by
          transformations between projected CRSs after; with grids, 30,993 and 1,173 before,
          31,126 and 1,200 after.
- [x] NetCDF and HDF5 in pure Rust. Done: classic and netCDF-4 reading, with variables in groups
      below the root (`NETCDF:"file.nc":/group/var`) listed as `gdalinfo` lists them; classic
      (CDF-1/2/5) and netCDF-4 writing (`FORMAT=NC4`/`NC4C`, chunked, deflate and shuffle, CF
      georeferencing, as GDAL writes them); HDF5 rasters as GDAL's HDF5
      driver reads them (`HDF5:"file.h5"://group/dataset`, metadata, user blocks), checked on JPSS
      and Sentinel-5P products; HDF-EOS5 grids and swaths, COSMO-SkyMed and ODIM georeferencing,
      netCDF geolocation arrays and complex (compound) datasets, as GDAL 3.12 reads them;
      rasters written into netCDF-4 groups (Rust, Python, JavaScript, and `terrio convert` with
      `GROUP` and `APPEND_SUBDATASET=YES`), read back identically by GDAL's classic and
      multidimensional APIs, netCDF4 and xarray on Copernicus DEM tiles and their terrain.
- [x] JPEG 2000 and other compressed raster formats. Done: JPEG 2000 (JP2 and J2K, GeoJP2 and
      GMLJP2 georeferencing) is read and written in WebAssembly too, with the same OpenJPEG port as
      native builds, and the npm package reads and writes it; GeoTIFFs compressed with LERC (alone,
      with Deflate or with Zstandard), JPEG XL and LZMA are read, natively and in WebAssembly; JPEG
      (GeoTIFF, GeoPackage and tile archive tiles, `.jpg` files) is decoded exactly as libjpeg decodes
      it for GDAL; ZSTD GeoTIFFs are written in WebAssembly. Every case is compared with GDAL on
      Sentinel-2 bands, GDAL's JPEG 2000 test files and GDAL-written GeoTIFFs. JPEG 2000 files are
      read by window and resolution level as GDAL reads them (their resolution levels as overviews,
      only the tiles, precincts and code blocks of a window decoded, tiles in parallel, locally or
      with HTTP range requests), and JPEG XL GeoTIFFs tile by tile; every window and overview is
      identical to GDAL's.
- [x] Band histograms as `gdalinfo -hist` computes them (`terrio info --hist`, identical to GDAL's on
      GeoTIFFs and scanline formats); color relief written as a VRT (`terrio dem color-relief -f
      VRT`, lookup tables identical to `gdaldem`'s). Done.

## CAD vector interchange (#262)

- [x] Native DWG and ASCII/binary DXF reading and DWG/ASCII DXF writing through acadrust,
      exposed by the existing Rust, CLI/MCP, Python and full JavaScript/WASM vector APIs.
      Common linework, curves, text, faces, polygon hatches and inserted blocks are supported;
      output includes horizontal polygon holes. Drawing coordinates have no inferred CRS.
      See [supported entities and limits](https://terrio.dev/formats/#cad-drawings-dwg-and-dxf).
- [x] Polyface and MESH (base cage, no subdivision) entities as 3D multipolygons; entities outside the native subset are
      skipped with a warning rather than failing the drawing (#501), or read by GDAL when a
      build has that backend and it can open the drawing.
- [ ] Additional CAD entities (splines, dimensions, polygon meshes, ACIS solids) and acadrust's optional
      STL, COLLADA, OBJ, glTF/GLB and FBX importers.

## Standalone CRS crate (#268)

- [x] Searchable EPSG/ESRI/IAU registry catalog for CRS pickers through Rust, CLI/MCP,
      Python and JavaScript, with name/code, kind and authority filters (#613, #619).

- [x] Extract `terrio-crs` in this workspace with its tables, standalone tests and
      attribution, keeping `terrio::crs` compatible. Share grid configuration and
      decoded caches; keep network transport optional and lazy. Landed in #274.
- [x] Measure and reduce the standalone dependency footprint, retaining Terrio's
      existing projection coverage, and publish the crate with release wiring.
      Landed in #276; [`terrio-crs` 0.1.0](https://crates.io/crates/terrio-crs/0.1.0)
      is published with the release workflow's trusted publisher configured.
- [x] Publish the engine to npm as `terrio-crs`, for pages that need CRSs without the full
      `terrio-js` module. The package (`js/crs`, 5.11 MB, 1.96 MB gzipped, with the catalog as
      plain JSON for use without WebAssembly), its tests and the release workflow's `npm-crs`
      job have landed (docs/crs.md). Done: [`terrio-crs` 0.3.2](https://www.npmjs.com/package/terrio-crs/v/0.3.2)
      was published by hand to configure its trusted publisher, and the release workflow's
      `npm-crs` job published [0.3.3](https://www.npmjs.com/package/terrio-crs/v/0.3.3) with
      provenance for v0.13.1.
- The portable table decoder also affects native Terrio, including CLI and Python:
  measured first CRS use increases from about 10.6 ms to 17.9–18.1 ms. Repeated
  calls remain about 3.4–3.7 µs. This initialization tradeoff removes the duplicate
  table-decoder dependency; TIFF codecs remain supported. See
  [the measurement report](https://terrio.dev/crs-footprint/#native-first-use-cost).
- [x] Geocentric Cartesian XYZ endpoints, EPSG/PROJ/WKT definitions, datum and
      projected composition, and Rust/CLI/MCP/Python/JavaScript/WASM validation
      against pinned and live GDAL/PROJ references (#269, #286).
- [x] PROJJSON v0.7 parsing for static 2D geographic, projected and bound CRSs,
      including units, GIS axis normalization and explicit Helmert operations.
      Rust/CLI/MCP/Python/JavaScript/WASM validation is tracked in #270.
- [x] PROJJSON v0.7 writing (`SpatialRef::to_projjson`) of geographic, geocentric, projected,
      vertical, compound, bound and IAU planetary CRSs, refusing what it would describe wrongly:
      Rust, CLI and MCP (`terrio crs --projjson`), Python (`CRS.to_projjson()`) and JavaScript
      (`crsToProjjson`), compared with live PROJ/GDAL by `scripts/conformance.py`.
- IAU_2015 CRSs are done (#271). Additional projection coverage (#272) includes near-sided and
  tilted perspective, projected `ob_tran`, interrupted Goode homolosine, quadrilateralized
  spherical cube, HEALPix/rHEALPix, ISEA and two-point oblique Mercator. See the CRS documentation
  for the supported parameters, numerical allowances and the PROJ-version-specific ISEA scope.

## ndarray interoperability (#298)

The optional `ndarray` feature (off by default): raster pixels as `ndarray` arrays, without
copying, converting or reordering them.

- [x] Borrowed and mutable views of a raster's pixels (`RasterArrayExt`): `(bands, rows, cols)`
      arrays and single bands, and mutable band views that do not overlap, for parallel updates.
- [x] Owned transfers between datasets and `Array3`/`Array2` (`RasterDataset::into_array3`,
      `from_array3` and their two-dimensional forms), the metadata kept in a header.
- [x] Lazy reads: windows moved into arrays, masks read as `Array2<u8>`
      (`LazyRaster::read_mask_array2`).
- Out of scope: complex bands as `Complex<T>` (they are viewed as their component bands),
  `multidim::Buffer`, and decoding into caller-provided buffers.

## Analysis-ready floating-point reads (#422)

Windows read as `f32` or `f64` values, NaN where GDAL's mask band marks pixels invalid.

- [x] `LazyRaster::read_window_f32` and `read_window_f64` (`FloatReadOptions`: bands, overview and
      optional unscaling with each band's scale and offset or a netCDF variable's packing), and
      their `RasterDataset` counterparts: per-dataset masks (internal, `.msk`, overviews') in place
      of nodata values, which are compared in each band's own type as GDAL's nodata mask band
      compares them. Identical to GDAL 3.13.2 on 38 cases (`tests/data/float_reads`), and to
      rasterio on the 35 its GDAL opens.
- [x] With the `ndarray` feature, owned `Array3` and `Array2` arrays, bands first or last
      (`BandLayout`), written in that layout as the pixels are converted.
- Out of scope: alpha bands as masks (GDAL's `GMF_ALPHA`), the Python and JavaScript bindings
  (Python's `terrio.rio` reads masked arrays already), and writing NaN back as nodata values.

## Decisions

- The core API is synchronous and reads datasets into memory; remote files are downloaded first.
  GeoTIFFs, local or remote, can instead be opened lazily (`LazyRaster`) and read by window and
  overview level, decoding only the tiles needed and fetching them with HTTP range requests.
  Terrain analysis, warping and mosaics read their inputs that way and write GeoTIFF outputs a
  strip of rows at a time (`ops::dem::dem_to_path`, `ops::warp::warp_to_path`,
  `ops::mosaic::mosaic_to_path`, which the command line uses), with the values of the in-memory
  operations.
- HTTP goes through `ureq` (with rustls) and S3 requests are signed by terrio itself, rather than
  through `object_store`, to keep the API synchronous and the dependencies small.
- GeoPackage is read and written by terrio's own SQLite file reader and writer (pure Rust): no
  C dependency; existing files are updated in place.
- terrio carries its own EPSG table (`crates/terrio-crs/data/epsg.tsv.zst`, about 350 KB, generated
  from GDAL and PROJ by `scripts/gen_epsg_table.py`): the PROJ strings of the CRSs, their WKT and
  the datum transformations GDAL lists for them, so that terrio picks the same transformation as
  GDAL for each point. The projection formulas are PROJ's, ported to Rust; `wbprojection` remains
  the fallback for projections EPSG CRSs do not use. WKT 1 and the geographic and projected
  CRSs of WKT 2 are read by terrio's own reader.
- NetCDF-4 and HDF5 are read with the pure-Rust `netcdf-reader` and `hdf5-reader` crates, and
  native incremental netCDF-4 writes use `rust-hdf5` for HDF5 encoding and chunk indexes, with
  pure-Rust DEFLATE. Terrio owns NetCDF dimensions/scales and typed attributes. Explicit byte
  exports, WASM and compound-attribute snapshot copies retain terrio's existing HDF5 encoder.
- Point clouds use the `laz` crate for LASzip, and terrio's own LAS and COPC code rather than the
  `las` crate (whose header reader keeps only the first EVLR) or `wblidar` (which reads COPC points
  in hierarchy order and cannot read LASzip's unchunked compressor). Point clouds are not
  `Dataset`s: they have their own reader (`pointcloud::open_points`) and columnar `PointCloud`.

- CSF directory batching is deliberately a CLI/MCP filesystem convenience: it scans local
  LAS/LAZ tiles, checks destination names and publishes each result without clobbering.
  The CSF algorithm and point-cloud input validation stay in `crates/terrio`; Python and
  Rust callers compose those single-cloud operations themselves. JavaScript/WASM uses
  byte inputs rather than local filesystem paths. No new cross-surface batch API is planned.
