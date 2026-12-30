# terrio

[![crates.io](https://img.shields.io/crates/v/terrio.svg)](https://crates.io/crates/terrio) [![PyPI](https://img.shields.io/pypi/v/terrio.svg)](https://pypi.org/project/terrio/) [![conda-forge](https://img.shields.io/conda/vn/conda-forge/terrio.svg)](https://anaconda.org/conda-forge/terrio) [![npm](https://img.shields.io/npm/v/terrio-js.svg)](https://www.npmjs.com/package/terrio-js) [![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](https://github.com/opengeos/terrio/blob/main/LICENSE) [![DOI](https://zenodo.org/badge/DOI/10.5281/zenodo.23642204.svg)](https://doi.org/10.5281/zenodo.23642204)

**Pure-Rust geospatial raster, vector and point cloud data I/O.**

![terrio: geospatial data I/O in pure Rust. Rasters, vectors and point clouds, from the command line, Python, JavaScript and Rust, with an MCP server for AI agents](assets/terrio-banner.webp)

terrio reads, writes, converts and reprojects the geospatial formats most workflows use, from
one Rust codebase with no C dependencies: a single binary, a Python wheel, an npm package and a
WebAssembly build that runs in your browser. Its commands take the options
[GDAL](https://gdal.org) users know, and its results are tested against GDAL's on real data.

```sh
terrio info s3://sentinel-cogs/sentinel-s2-l2a-cogs/10/S/EG/2026/10/S2C_10SEG_20261010_0_L2A/B04.tif
terrio convert countries.shp countries.gpkg --where "CONTINENT = 'Europe'"
terrio warp dem.tif dem_utm.tif --t-srs EPSG:32613 -r bilinear
terrio rasterize counties.gpkg counties.tif -a FIPS --tr 0.01 0.01
```

## Features

- **Rasters**: GeoTIFF, Cloud Optimized GeoTIFF, JPEG 2000, Zarr v2/v3, netCDF (classic and
  netCDF-4, with groups), HDF5, ERDAS Imagine,
  ENVI, Esri grids, GeoPackage tiles, VRT and more. See [Formats](formats.md).
- **Vectors**: GeoPackage, GeoParquet, FlatGeobuf, Shapefile, GeoJSON (and GeoJSONSeq), CSV, XLSX,
  KML/KMZ, GML, GPX, DWG, DXF, CityJSON, CityGML, TopoJSON, MapInfo and OpenStreetMap PBF, with
  layers larger than memory read and converted as streams of features in the formats that allow it;
  and WFS, OGC API Features (`OAPIF`), and ArcGIS feature-service JSON and protocol buffers, which
  are paged or read into memory as whole layers.
- **HEC-RAS**: the 2D meshes, cross sections, structures and other features of HEC-RAS geometry
  and plan HDF files, with their stored attributes and results, as vector layers. See
  [HEC-RAS](hecras.md).
- **Point clouds**: LAS 1.0 to 1.4 (with waveforms), LAZ, COPC, EPT, PLY and E57, read and written;
  remote COPC and EPT read by bounds and octree level, and EPT datasets updated in place; files
  larger than memory in chunks; PDAL's filters (SMRF, PMF and CSF ground classification, height
  above ground, outliers, ranges, normals, clustering, covariance features, sampling, voxels,
  colorization, overlay, hexbin and more); gridding to DEMs as PDAL and `gdal_grid` do. See
  [Point Clouds](point-clouds.md).
- **Cloud data in place**: HTTP(S) range requests, `s3://`, `gs://` and `az://` objects, zip
  archives, and GDAL's `/vsicurl/`, `/vsis3/`, `/vsizip/` prefixes. Remote COGs are read window by
  window. See [Remote Data](remote-data.md).
- **GDAL-style operations**: `translate`, `warp` (14 resampling methods), `mosaic` and VRTs,
  `rasterize`, `polygonize`, `dem`, `calc`, `contour`, `viewshed`, `preview`, overviews, and `convert` with OGR SQL filters. See [Command Line](cli.md).
- **Vector operations**: buffers, overlays, dissolves, hulls, simplification, validity repair,
  polygon coverages, zonal statistics and [OGR SQL](sql.md). See [Command Line](cli.md).
- **Coordinate reference systems**: EPSG codes, WKT, PROJ strings, PROJJSON and `.prj` files,
  identified as GDAL identifies them and transformed with PROJ's projection formulas, ported to
  Rust. terrio uses PROJ's [datum shift grids](crs.md#datum-shift-grids) when available.
  See [Coordinate Systems](crs.md).
- **Every interface**: the [command line](cli.md), a [Rust library](rust.md), a
  [Python package](python.md) with NumPy arrays, an [npm package](javascript.md) compiled to
  WebAssembly, an [MCP server](mcp.md) for AI agents, and a [browser UI](#browser-ui) and
  [interactive map](cli.md#view) for the commands and datasets. Try it in the
  [playground](playground.md) or the [notebooks](notebooks.md), with nothing to install.

## Browser UI

`terrio ui` serves every command as a form in your browser, from your own computer:

```sh
terrio ui
```

![The terrio ui page: a searchable list of commands beside the form for terrio info, with the equivalent command line and the output of a run on a remote GeoTIFF](assets/terrio-ui.webp)

Pick files with the built-in file browser or enter a URL, run or cancel the command, read its
output, and copy the equivalent command line into a script. On `preview`, **Open map** opens the
dataset in a pan-and-zoom map in a new tab (or run [`terrio view`](cli.md#view) directly). See
[`ui`](cli.md#ui) for the options, the security model and the limits.

## Where to go next

| You want to | Read |
|---|---|
| Decide whether terrio fits | [Why terrio?](why-terrio.md) |
| Install it and run your first commands | [Installation](installation.md), [Getting Started](getting-started.md) |
| Replace GDAL or rasterio in existing code | [Coming from GDAL](gdal.md), [Coming from rasterio](rasterio.md) |
| Look up a format's support | [Formats](formats.md) |
| Feed a model with patches, time series or embeddings | [Training Models](training.md) |
| Look up a command or an API | [Command Line](cli.md), [Rust](rust.md), [Python](python.md), [JavaScript](javascript.md) |
| See how results compare with GDAL | [Conformance](conformance.md), [Benchmarks](benchmarks.md) |
| Fix or add something | [Contributing](contributing.md) |

## How terrio relates to GDAL

terrio is an independent project, not affiliated with GDAL. It uses GDAL as its compatibility
target. Many [commands](gdal.md) share GDAL's option names and driver names, making scripts
easier to adapt. The [test suite](testing.md) compares results on real files. Several of its
algorithms are ports of GDAL, PROJ, PDAL and JTS code, and its data models started from John
Lindsay's [whitebox_next_gen](https://github.com/jblindsay/whitebox_next_gen).
[Acknowledgements](acknowledgements.md) credits each project, and
[NOTICE](https://github.com/opengeos/terrio/blob/main/NOTICE) carries their licenses.

For a format terrio doesn't read, its optional [GDAL backend](gdal.md#the-optional-gdal-backend)
opens it through an installed GDAL. [Why terrio?](why-terrio.md) compares terrio with GDAL and the
Rust alternatives.

## Status

terrio is in early development. The API may change before 1.0. See the
[roadmap](https://github.com/opengeos/terrio/blob/main/ROADMAP.md).

## License

MIT, except the point cloud eigensolver (MPL-2.0) and Apache-2.0 components (CSF, exactextract
weighted medians, ColorBrewer). See [NOTICE](https://github.com/opengeos/terrio/blob/main/NOTICE).
