# terrio (WebAssembly)

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/opengeos/terrio/main/docs/assets/terrio-wordmark-dark.svg">
    <img src="https://raw.githubusercontent.com/opengeos/terrio/main/docs/assets/terrio-wordmark.svg" alt="terrio" height="72">
  </picture>
</p>

[![npm](https://img.shields.io/npm/v/terrio-js.svg)](https://www.npmjs.com/package/terrio-js) [![CI](https://github.com/opengeos/terrio/actions/workflows/ci.yml/badge.svg)](https://github.com/opengeos/terrio/actions/workflows/ci.yml) [![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](https://github.com/opengeos/terrio/blob/main/LICENSE)

[terrio](https://github.com/opengeos/terrio), pure-Rust geospatial data I/O, compiled to
WebAssembly for browsers and Node.js. Datasets are opened from bytes, with a file name telling the
format, and written back to bytes.

```js
import init, { open, fromGeoJSON, fromArrowIPC, rasterFromArray, registerGrid, transformPoints, describeCrs, crsEquals, listCrs, openPoints, pointsFromArrays } from "terrio-js";

await init(); // in Node.js: await init({ module_or_path: fs.readFileSync(wasmPath) })

const bytes = new Uint8Array(await (await fetch("dem.tif")).arrayBuffer());
const dem = open(bytes, "dem.tif");
dem.info();                       // the summary `terrio info --json` prints
dem.width, dem.height, dem.count, dem.dtype, dem.crs, dem.transform, dem.nodata
const band = dem.readBand(1);     // Float32Array, Uint8Array... row after row
const tile = dem.readBand(1, [0, 0, 256, 256]);   // a window [col_off, row_off, width, height]
// An output of another size, as GDAL's RasterIO reads it (gdal_translate -outsize), from the
// overview it chooses: bands one after another. Also on remote datasets (openUrl), as promises.
const small = dem.readResampled({ size: [256, 256], resampling: "average" });
const masks = dem.readResampledMasks({ size: [256, 256], resampling: "average" }); // Uint8Array
const { data, masks: valid } = dem.readResampledWithMasks({ size: [256, 256] }); // both at once
const cog = dem.toBytes("dem_cog.tif", { format: "COG", compress: "DEFLATE" });

const roads = open(geojsonBytes, "roads.geojson");
roads.toGeoJSON();                // a FeatureCollection object
const fgb = roads.toBytes("roads.fgb", { tSrs: "EPSG:3857", where: "lanes > 2" });
const ipc = roads.toArrowIPC(0, { geometryEncoding: "geoarrow" }); // Arrow IPC stream, GeoArrow geometries
const back = fromArrowIPC(ipc, "roads");

const [xs, ys] = transformPoints([-122.4], [37.8], "EPSG:4326", "EPSG:32610");
registerGrid("us_nga_egm96_15.tif", gridBytes);  // datum shift and geoid grids, from bytes
const [lon, lat, h] = transformPoints([-100], [40], "EPSG:4979", "EPSG:4326+5773", [100]);
const albers = listCrs("albers", { authority: "EPSG", kind: "projected" }); // registry CRSs, for a CRS picker

// Point clouds: LAS, LAZ, COPC, PLY and E57.
const lidar = openPoints(lazBytes, "tile.laz");
lidar.format, lidar.pointCount, lidar.crs, lidar.info();
const ground = lidar.read({ classes: [2], bounds: [x0, y0, x1, y1] }); // COPC: also maxLevel, resolution
ground.get("z");                  // Float64Array; intensity is a Uint16Array...
ground.toBytes("ground.copc.laz"); // LAS, LAZ, COPC, PLY or E57
ground.grid(1, { stat: ["idw"] }); // a raster Dataset
ground.toVectorBytes("ground.fgb", ["z", "intensity"]);
pointsFromArrays({ x, y, z, classification }, "EPSG:32610");
```

In WebAssembly, these formats are read from and written to memory:

| | Read | Write |
|---|---|---|
| Raster | GeoTIFF/COG (LZW, Deflate, PackBits, ZSTD, LZMA, JPEG, WebP, LERC, JPEG XL), JPEG 2000 (JP2 and J2K), GRIB 1 and 2 (read band by band), netCDF, HDF5, HDF4 (MODIS), Zarr and GeoZarr (zipped, with `openZarr`, or remote by window with `openUrl`), Icechunk (with `openUrl`), Esri ASCII grid, GeoPackage, PMTiles and MBTiles (read by window, zoom levels as overviews) | GeoTIFF, COG (lossless compressions, ZSTD included), JPEG 2000, Esri ASCII grid, GeoPackage, PMTiles, MBTiles |
| Vector | GeoJSON, TopoJSON, ESRIJSON, ESRIPBF, FlatGeobuf\*, GeoPackage, GeoParquet, CSV, XLSX, CityJSON, CityGML, KML, KMZ, GML, GPX, DWG and DXF (full module), OSM (PBF and XML), PMTiles, MBTiles, MVT tiles, zip archives of these, Shapefile and MapInfo (MIF and TAB) in zip archives, HEC-RAS (full module) | GeoJSON, TopoJSON, FlatGeobuf, GeoPackage, GeoParquet, CSV, XLSX, CityJSON, CityGML, Shapefile (`.shp.zip`), KML, KMZ, GML, GPX, PMTiles, MBTiles, DWG and DXF (full module) |
| Point cloud | LAS, LAZ, COPC, PLY, E57 | LAS, LAZ, COPC, PLY, E57 |

\* FlatGeobuf files are read by terrio's own driver, with 64-bit offsets. `open` decodes a layer
whole, within WebAssembly's 4 GB of memory; with the file's bytes, that takes about four times the
file's size for lines and five for polygons (3.2 GB and 5.4 GB in native builds): an 867 MB file of
2 million OpenStreetMap lines opens in about 3 seconds in Node.js, and a 1 GB file of 2.3 million
polygons runs out of memory, but in the memory64 module (see below). `openUrl` reads files with a
spatial index by bounding box, decoding only the features found; a file without one is still read
whole. `openOapif(url, options)` reads OGC API Features services over `fetch`.

Remote Zarr requests fail on HTTP 403 by default, including metadata. For anonymous object
stores that return 403 for absent metadata keys, explicitly set `allowMissingMetadata403: true`.
This accepts version/existence-probe ambiguity; use it only for known public stores.
Denied v2 `.zattrs` documents, chunks and shards always fail, including with this option.
The opt-in still treats `zarr.json` 403 responses as absent version probes, so callers accept
that ambiguity for v3 metadata, including any attributes embedded in it. This strict default
is specific to the JavaScript fetch backend; native anonymous S3 reads retain their existing
missing-object 403 policy.

A remote Zarr store (v2 or v3, sharded or not) opens with `openUrl` too: the store or group at
the URL (`.zarr`, or `format: "Zarr"`) and the array `array` within it, read as a raster by
window. Opening fetches its metadata documents, and a window the shard indexes and chunks it
needs, nearby inner chunks coalesced with a 1 MiB target (a single larger chunk is fetched
whole), the indexes kept for later windows. A year of the TESSERA embeddings (128 bands of a
192 x 192 window, 5 MB) reads in about 4 seconds after opening in Chrome from Europe.
Opening plus reading takes about 5–6 seconds in that measurement. The TESSERA Zarr Explorer,
which reads it with zarrita, takes about 9 seconds for the window:

```js
const store = "https://s3.us-west-2.amazonaws.com/us-west-2.opendata.source.coop/tessera/tessera/zarr/v1.1-dclimate/utm30";
const emb = await openUrl(store, { format: "Zarr", array: "embeddings", allowMissingMetadata403: true }); // (time, band, y, x): 1152 bands
const year2025 = await emb.read({ window: [45184, 360000, 192, 192], bands: Array.from({ length: 128 }, (_, i) => 1025 + i) });
```

JPEG 2000 files decode with the codec of GDAL's JP2OpenJPEG driver (a Rust port of OpenJPEG), with
their GeoJP2 or GMLJP2 georeferencing: a Sentinel-2 band (`T10SEG_..._B04.jp2`, 10980 x 10980)
opens in about 6 seconds in Node.js. Written with a nodata value, a JPEG 2000 comes back as a zip
archive of the `.jp2` file and the `.aux.xml` sidecar that holds the value, as GDAL writes it;
`open` reads that archive back.

A page that only transforms coordinates or describes CRSs can load
[`terrio-crs`](https://www.npmjs.com/package/terrio-crs) instead: the CRS functions of this
package alone, in a module of about 5 MB (2 MB gzipped).

## A smaller download: `terrio-js/core`

The package holds two WebAssembly modules with the same API. `terrio-js` has every format above;
`terrio-js/core` leaves out the heaviest ones (GeoParquet and Arrow IPC, netCDF, HDF5 and HDF4, point
clouds, JPEG 2000, GRIB, Zarr, AVIF tiles, OpenStreetMap, CAD and HEC-RAS) and keeps GeoTIFF/COG with all its
compressions, GeoJSON and the other text formats, FlatGeobuf, GeoPackage, Shapefile, PMTiles and
MBTiles, the CRS transformations and the operations, with a smaller download. The full module also
includes DWG/DXF through the `cad` feature; the core module leaves CAD out. See the
[CAD supported subset](https://terrio.dev/formats/#cad-drawings-dwg-and-dxf).

Measured from the [npm package 0.15.0](https://www.npmjs.com/package/terrio-js/v/0.15.0)
(`wasm-release` profile, wasm-opt `-Oz`). MB are decimal (1,000,000 bytes); compression uses
gzip level 9 with no timestamp and Brotli quality 11. Other versions differ:

| Module | `.wasm` | gzip | Brotli |
|---|---|---|---|
| `terrio-js` | 38.96 MB | 13.55 MB | 9.83 MB |
| `terrio-js/core` | 21.76 MB | 7.94 MB | 5.87 MB |

The modules that carry the CRS engine (`terrio-js`, `terrio-js/core`, the `terrio-crs` package) hold the EPSG table in
chunks of 128 KiB that compress on their own, with an index of the CRSs, so that reading one CRS (opening a GeoTIFF, `describeCrs`)
decompresses a few of them, not the whole table: the first lookup of a process takes about 7 ms and 6 MB instead of 22 ms and 40 MB.
The chunks are 0.45 MB larger than the table compressed whole (a local `wasm-release` build: `terrio-js` 34.33 to 34.78 MB, gzip
12.13 to 12.51 MB).

```js
import init, { open, features } from "terrio-js/core";

await init();
features(); // { build: "terrio-js/core", features: ["crs-fallback", "flatgeobuf", "jxl", "lerc", "lzma", "sqlite", "tiles", "vector-ops", "webp"] }
```

A format the module leaves out fails with a message that says so (``built without the `jp2`
feature: terrio-js/core leaves it out, the full module (terrio-js) has it``). A page that needs those
formats only now and then can start with the core module and load the full one when it meets them,
with a dynamic `import("terrio-js")`: datasets belong to the module that opened them, so a dataset
is passed only to the functions of its own module.

Both modules are built for size: whole-program LTO, the codecs optimized for speed and the rest
for size, and wasm-opt -Oz.

## Zarr alone: `terrio-js/zarr`

`terrio-js/zarr` is a third module, of its own API, that reads Zarr arrays over HTTP and nothing
else: terrio's Zarr driver (v2 and v3, sharded or not, every codec terrio reads), the requests of
`openUrl` (12 in flight, chunks kept between reads), and no CRS engine. It suits pages that only
show Zarr data, such as embeddings or satellite image cubes.

The link may be that of an [Icechunk](https://icechunk.io) repository, in `openZarr` and `openUrl`: it is
read at the last commit of its `main` branch when it was opened. Chunks that are parts of files outside
the repository (virtual chunks) are not read here, and give an error.

```js
import init, { openZarr } from "terrio-js/zarr";

await init();
const a = await openZarr("https://example.com/cube.zarr", { array: "b04" });
a.width, a.height, a.count, a.dtype, a.nodata, a.transform, a.epsg;
a.attributes();                                   // the array's attributes
a.overviews;                                      // [[width, height], ...], largest first
const [red, nir] = await a.read({ window: [0, 0, 512, 512], bands: [3, 4] }); // typed arrays
const [preview] = await a.read({ overview: 2, bands: [1] }); // an overview, whole
a.stats();                                        // { requests, bytes }
```

Its options are those of `openUrl` for Zarr: `array`, `cacheSize`, `fetch`, `headers` and
`allowMissingMetadata403`. Without the CRS engine, `epsg` is the EPSG code the store names
(`proj:code`, `proj:epsg`, a PROJJSON identifier, GDAL's `_CRS`); CF grid-mapping CRS parameters
and GDAL's `pam.aux.xml` are not read. A grid mapping's `GeoTransform` can still supply the
geotransform, and `attributes()` has the rest. The overviews are the other levels of the
`multiscales` layout the array is in.

Positions after the name of the array, from 0, fix the first of its dimensions other than x and y,
in `openZarr` and `openUrl`: with `array: "temperature_2m:3990"`, a forecast by run and lead time
has a band per lead time of the run 3990, and with `"temperature_2m:3990:4"` one band. An array of
more than 65,536 bands opens only so.

In `openZarr`, `dimensions` has the name and size of each dimension, and `coordinates(name)` reads the
values of one, such as the dates of the bands, with their attributes (`undefined` when the store has
no array of that name and size for it). They are as stored: dates are numbers, to read with their `units`.

```js
a.dimensions;                                     // [{ name: "time", size: 365 }, { name: "y", ...
const { values, attributes } = await a.coordinates("time"); // a Float64Array, and
attributes.units;                                 // "seconds since 1970-01-01", say
new Date(values[0] * 1000);                       // the first band's date, when units are seconds since 1970-01-01
```

Measured from a local `wasm-release` build (wasm-opt `-Oz`; gzip 9, Brotli 11), not a recorded CI
snapshot:

| Module | `.wasm` | gzip | Brotli |
|---|---|---|---|
| `terrio-js/zarr` | 0.83 MB | 0.35 MB | 0.28 MB |

## GeoTIFF alone: `terrio-js/cog`

`terrio-js/cog` is a fourth module, of its own API, that reads GeoTIFFs and COGs over HTTP and
nothing else: terrio's GeoTIFF reader (tiles and strips, overviews, LZW, Deflate, PackBits, ZSTD,
JPEG and WebP; not JPEG XL, LZMA or LERC, which the full module reads), the range requests of
`openUrl` (64 KiB blocks, 12 in flight, blocks kept between reads), and no CRS engine. It suits
pages that only show COGs.

```js
import init, { openCog } from "terrio-js/cog";

await init();
const r = await openCog("https://example.com/dem.tif");
r.width, r.height, r.count, r.dtype, r.nodata, r.transform, r.epsg;
r.overviews;                                      // [[width, height], ...], largest first
const [red, nir] = await r.read({ window: [0, 0, 512, 512], bands: [3, 4] }); // typed arrays
const [preview] = await r.read({ overview: 2, bands: [1] }); // an overview, whole
r.stats();                                        // { requests, bytes }
```

Its options are those of `openUrl` for GeoTIFFs: `blockSize`, `cacheSize`, `fetch` and `headers`;
a read fetches the bytes `openUrl` fetches for it. Without the CRS engine, `epsg` is the code of
ProjectedCSTypeGeoKey, or of GeographicTypeGeoKey in a geographic model (GTModelTypeGeoKey 2):
a user-defined or vertical CRS is not read (`epsg` is then `undefined`, or the horizontal CRS's
code). Reads return the samples `openUrl` reads (CMYK as RGBA) without applying masks; `nodata` is
the first band's.

Measured from the [npm package 0.15.0](https://www.npmjs.com/package/terrio-js/v/0.15.0)
(gzip 9, Brotli 11):

| Module | `.wasm` | gzip | Brotli |
|---|---|---|---|
| `terrio-js/cog` | 1.13 MB | 0.43 MB | 0.34 MB |

## GeoParquet alone: `terrio-js/geoparquet`

`terrio-js/geoparquet` is a fifth module, of its own API, that reads GeoParquet files over HTTP
and nothing else: terrio's GeoParquet reader (row groups skipped by their statistics, only the
column chunks of the fields asked for; Snappy, gzip, Brotli, LZ4 and ZSTD), the range requests of
`openUrl` (opened from the file's end, 12 in flight, blocks kept between reads), features out as
GeoJSON, and no CRS engine. It suits pages that only read GeoParquet, such as parcels or
buildings within a map view.

```js
import init, { openGeoParquet } from "terrio-js/geoparquet";

await init();
const f = await openGeoParquet("https://example.com/parcels.parquet");
f.rowGroups;                                      // [{ rows, first_row, bbox, bytes }, ...]
f.epsg;                                           // 4326
const fc = await f.read({ bbox: [2.2, 48.8, 2.5, 48.9], columns: ["id"] }); // GeoJSON
const last = await f.read({ rowGroups: [f.rowGroups.length - 1] });
f.stats();                                        // { requests, bytes }
```

Its options are those of `openUrl` for GeoParquet: `blockSize`, `cacheSize`, `fetch` and
`headers` to open (not `format`: the file is always read as GeoParquet), `rowGroups`, `bbox` and
`columns` to read. A read returns the features `openUrl(url).read(options)` then `toGeoJSON()`
give; for a URL whose file name ends in `.parquet`, with the same requests (`openUrl` opens other
names from their start). The open reads the file's GeoParquet metadata, which `openUrl` reads at
its first read, so a file whose metadata terrio refuses fails to open.

A read decodes its features a record batch (8,192 rows) at a time and appends each to the GeoJSON,
so the layer's features are not all held beside the GeoJSON: on a 400,000-polygon file the peak
was 0.76-0.79 GB, against 1.1 GB when the layer was built whole. The GeoJSON objects (about
520 MB there), the decoded row groups and the blocks fetched for the read are still held (an
active read fetches all selected column chunks before trimming retained blocks down to `cacheSize`
at completion, so `cacheSize` bounds blocks kept between reads rather than peak cached blocks
during a read). A full read without a `bbox` filter skips the file's covering `bbox` column, which
is not an output; a `bbox` read still fetches it for row filtering even though the payload pass
excludes it.

Without the CRS engine, `epsg` is the EPSG code the file's `crs` names, read from its text: a
PROJJSON identifier (or a bound CRS's source; 4326 for OGC:CRS84 or an unidentified WGS 84
geographic CRS), or a reference such as `EPSG:32631`, its URN or URL forms or `OGC:CRS84`; 4326
when the file has no `crs`. It is `undefined` for `null` and for definitions it cannot tie to a
code (WKT, PROJ strings, compound references such as `EPSG:4326+5773`), and codes are not checked
against the EPSG registry. Coordinates are in the file's CRS, not reprojected, and `bbox` is in that CRS too.

Measured from the [npm package 0.15.0](https://www.npmjs.com/package/terrio-js/v/0.15.0)
(gzip 9, Brotli 11):

| Module | `.wasm` | gzip | Brotli |
|---|---|---|---|
| `terrio-js/geoparquet` | 3.78 MB | 1.31 MB | 0.99 MB |

## Threads: `terrio-js/load` and `terrio-js/threads`

A separate module, `terrio-js/threads` (the package `terrio-js-threads`, see below), has every
format and a thread pool of Web Workers (or Node.js worker threads) over shared memory: GeoTIFF
tiles and strips, JPEG 2000 tiles and Zarr chunks decode in parallel, and GeoTIFF/COG tiles,
overviews and Zarr chunks are compressed in parallel, as natively. `terrio-js/load` picks it where
WebAssembly threads run (Node.js 22 or later, and pages that are cross-origin isolated, served with
`Cross-Origin-Opener-Policy: same-origin` and `Cross-Origin-Embedder-Policy: require-corp`), starts
its pool, and loads the single-threaded module everywhere else:

```js
import { load } from "terrio-js/load";

const terrio = await load();      // or load({ threads: 4 }), load({ threads: false }), load({ core: true })
terrio.features();                // { build: "terrio-js/threads", threads: 8, ... } or { build: "terrio-js", threads: 1, ... }
const dem = terrio.open(bytes, "dem.tif");
```

The threaded module can also be imported and started by hand: `import init, { initThreadPool }
from "terrio-js/threads"`, then `await init()` and `await initThreadPool(navigator.hardwareConcurrency)`.
Its results are those of the single-threaded module, byte for byte. With 16 threads, against one
(a Xeon w7-3445, best of three):

| | Node.js 26 | Chromium | Firefox |
|---|---|---|---|
| 3612 x 3612 Float32 LZW GeoTIFF, decoded | 542 → 92 ms | 580 → 91 ms | 622 → 113 ms |
| The same, written as a DEFLATE COG with overviews | 2467 → 302 ms | 2460 → 306 ms | 2680 → 340 ms |
| 10980 x 10980 Sentinel-2 JPEG 2000 band, decoded | 6.8 → 0.9 s | 6.6 → 0.9 s | 6.7 → 0.9 s |

Work on vector features (parsing and writing GeoJSON, FlatGeobuf, GeoPackage...) stays on the
calling thread in WebAssembly: its many small allocations contend on WebAssembly's allocator, one
lock for all threads, and ran several times slower on more threads.

### Packages of their own: `terrio-js-threads` and `terrio-js-memory64`

The threaded and memory64 modules are published as packages of their own, `terrio-js-threads` and
`terrio-js-memory64`, at terrio-js's version: with them inside, terrio-js was larger than the 150 MB
per package that CDNs such as jsDelivr serve. terrio-js names both as optional dependencies, so `npm
install terrio-js` installs them with it, and `terrio-js/threads` and `terrio-js/memory64` re-export
them, so imports of those names keep working. Their files are in their own packages:
`terrio-js-threads/terrio_bg.wasm` (in Node.js,
`import.meta.resolve("terrio-js-threads/terrio_bg.wasm")`) where it was
`terrio-js/threads/terrio_bg.wasm`, and `terrio-js-memory64/terrio_bg.wasm` likewise.

`load` imports them by these names. Installed without optional dependencies (`npm install
--omit=optional`), or on a page without a bundler or an import map that maps the names, it falls
back to the single-threaded module, as where threads cannot run, and `onFallback` reports why.
Only `load` falls back: there, an import of `terrio-js/threads` or `terrio-js/memory64` itself fails
(`ERR_MODULE_NOT_FOUND` in Node.js). The fallback happens when the page or process runs, so a
bundler (webpack, Vite, Rollup), which resolves `load`'s imports when it builds, fails the build
instead: an app bundled with `terrio-js/load` needs both packages installed. A page loading
terrio-js from a CDN maps them itself:

```html
<script type="importmap">
  { "imports": {
      "terrio-js-threads": "https://cdn.jsdelivr.net/npm/terrio-js-threads@VERSION/terrio.js",
      "terrio-js-memory64": "https://cdn.jsdelivr.net/npm/terrio-js-memory64@VERSION/terrio.js" } }
</script>
```

## Datasets larger than 4 GB: `terrio-js/memory64`

WebAssembly modules have 32-bit memories, at most 4 GB. The `terrio-js/memory64` module (the package
`terrio-js-memory64`; every format, single-threaded) is built for WebAssembly's 64-bit memories
(memory64), up to 16 GB, the limit of V8. `load({ memory64: true })` loads it where the runtime has
memory64 (Node.js 24 and later, Chrome and Edge 133, Firefox 134), and the usual 32-bit module
elsewhere (Safari), which `onFallback` reports and `features().build` tells:

```js
import { load, memory64Supported } from "terrio-js/load";

const terrio = await load({ memory64: true });
const ds = terrio.open(bytes, "polygons.fgb");   // a 1.27 GB FlatGeobuf of 289,890 polygons
terrio.features().memory;                        // 8 GB of memory: beyond a 32-bit module's reach
```

That FlatGeobuf, 290 thousand US county polygons, opens in 4 seconds in Node.js with 7.5 GB of
module memory, where the 32-bit modules run out of memory. It is 7 to 17% slower than the 32-bit
module (64-bit addresses and bounds checks), and larger: 65.0 MB, 15.7 MB gzipped (10.3 MB Brotli).
Use it for the datasets that need it. It is single-threaded, and `readBand` windows are numbers of
pixels below 2^32, as in the other modules.

It is built with the parts of the toolchain still in progress: `wasm64-unknown-unknown` is a
tier 3 Rust target without a prebuilt standard library ([platform support](https://doc.rust-lang.org/rustc/platform-support/wasm64-unknown-unknown.html)),
built on nightly with `-Z build-std`; its SIMD intrinsics, which zlib-rs uses, are unstable
([rust-lang/rust#90599](https://github.com/rust-lang/rust/issues/90599)); wasm-pack builds for
wasm32 only, so `js/build.mjs` runs cargo and wasm-bindgen (which supports wasm64) itself; and the
wasm-opt wasm-pack downloads (binaryen 117) cannot read 64-bit tables, so the module is not
passed through it. Two crates treat WebAssembly as wasm32 only, and the build patches copies of
them (`target_arch = "wasm32"` read as `target_family = "wasm"`): acadrust and
`arrow-buffer`; getrandom, which seeds ahash's hash maps, has no wasm64 backend
and is given one (`crypto.getRandomValues`).

## Building

```sh
node js/build.mjs                         # the npm package in js/pkg: all modules, built for size
node --test js/tests/package.test.mjs     # (threads and memory64 need the nightly js/build.mjs names)
TERRIO_JS_LOAD=../pkg/load.js node --test js/tests/node.test.mjs   # the suite on the threaded module
TERRIO_JS_LOAD=../pkg/load.js TERRIO_MEMORY64=1 TERRIO_LARGE_TESTS=1 node --test js/tests/node.test.mjs  # memory64, > 4 GB
node js/tests/browser.mjs ../terrio-data  # in headless browsers (Playwright), timings included
wasm-pack build js --release --target nodejs --out-dir pkg-node --out-name terrio
node --test js/tests/node.test.mjs        # TERRIO_TEST_DATA=... adds real files checked against GDAL
# terrio-js/core, and the tests of the formats it has:
wasm-pack build js --release --target nodejs --out-dir pkg-node/core --out-name terrio --no-pack -- --no-default-features --features core
TERRIO_JS_PKG=../pkg-node/core/terrio.js node --test js/tests/node.test.mjs
node js/bench/bench.mjs ../terrio-data    # timings of decoding and writing real files
python scripts/perf_matrix.py run --format geotiff --js  # terrio-js/cog and terrio-js against geotiff.js and GDAL, in the matrix (docs/benchmarks.md)
```

### Warp source overviews

```js
const preview = warp(dataset, { ts: [256, 256], overview: "AUTO" });
const finer = warp(dataset, { ts: [256, 256], overview: "AUTO-1" });
const full = warp(dataset, { ts: [256, 256], overview: "NONE" });
const level = warp(dataset, { overview: 1 });
```

`AUTO` is the default. Datasets, file bytes and mixed or repeated datasets in
mosaics preserve their stored pyramids. The output grid is planned at full
resolution before source levels are selected. `toBytes` also accepts `overviews`
(decimation factors) and `overviewResampling` when writing GeoTIFF pyramids.

### Non-finite nodata values

Nodata options (`warp` and `mosaic` `srcNodata`/`dstNodata`, `translate` `aNodata`,
`rasterize`, `calc`, `proximity`, `createRaster`, `editRaster`, `openCatalog`,
`vectorGrid`, `xyz`, `PointCloud.grid`, `nodataToAlpha`, `contour` and the others) keep
`NaN`, `Infinity` and `-Infinity`, given as numbers or as the strings `"nan"`, `"inf"` and
`"-inf"`. Burn and initial values (`rasterize` `burn` and `init`, `createRaster` `burn`)
accept them too. Strings may hold any number (`"5"`, `"1e3"`, `"infinity"`).

```js
const nanFilled = warp(dataset, { dstNodata: NaN });   // the same as { dstNodata: "nan" }
```

A non-finite value of any other numeric option is refused rather than read as unset. A
string option given one receives its text (`layerName: NaN` names a layer `nan`).
`PointCloud.read` options (`resolution`, `maxPoints`, `maxLevel`) refuse them too.
`pansharpen` takes its nodata the same way, but refuses a non-finite value because its
engine needs a finite one.

### Fill nodata

```js
const filled = fillNodata(dem, { maxDistance: 100, smoothingIterations: 1 });
const nearest = fillNodata(image, { band: 2, mask: validity, interpolation: "nearest" });
```

`fillNodata` is a named export. Inputs and masks accept the same datasets or file bytes
as the other operations. A mask is zero at holes and nonzero at donor pixels. Without
one, the source's mask or nodata is used. The result contains one band, retaining its
type, nodata and georeferencing; valid samples remain unchanged. `maxDistance: 0`
searches the whole image. Smoothing leaves original valid pixels and first/last rows
unchanged. As in GDAL, interpolation uses Float32 samples.

### Serialized VRTs

```js
const virtual = openVrt(xml, { "dem.tif": imageBytes });
const crop = virtual.readBand(1, [32, 48, 128, 128]);
```

`openVrt` resolves source names to `Uint8Array` bytes and never opens a name the
map lacks; a mapped VRT document is resolved against the same map. It retains lazy GeoTIFF and
VRT window reads in the browser and Node.js. It supports scalar built-in derived
bands, full/separable kernel filters, mask sources and serialized warped VRTs
(affine/reprojection, GCP/TPS/homography/RPC). External pixel functions, complex
buffers and serialized cutline/alpha/geolocation warps are unsupported.

`transformPoints`, `Dataset.toBytes` and `warp` accept `allowBallpark: false` and
`onlyBest: true` to control horizontal datum-operation fallbacks; `transformPoints` and
`Dataset.toBytes` also accept `promoteTo3d: true`, which takes 2D CRSs' heights as ellipsoidal
heights (GDAL's `PromoteTo3D`). Vector conversions transform existing Z values
and preserve 2D geometries as 2D. `operationAt`, `bestOperationGridsAt` and
`bestOperationGrids3dAt` inspect the active coordinate operation and the datum shift or geoid
grids a point needs (`bestOperationGridsAt` and `bestOperationGrids3dAt` ignore `allowBallpark`
and `onlyBest` so missing grids can be discovered for `registerGrid`). Read diagnostics
with `takeWarnings()` after an operation. `warp` follows GDAL 3.13's
kernel arithmetic by default and accepts `kernelVersion: "3.12"` for GDAL 3.12's. Sampling uses
grid-invariant coordinates and local footprints by default, so aligned output tiles
retain whole-grid values. Set `gridInvariant: false` to reproduce GDAL's
chunk-dependent sampling instead. A geographic source covering one turn of longitude
is periodic: interpolation wraps across its stored edge. Set `periodicLongitude: false`
for a field that is not continuous there. The sources' metadata items, band descriptions and
units are copied; `copyMetadata: false` leaves them out. GeoTIFF/COG outputs preserve
PixelIsPoint metadata and corner georeferencing.

`blend(color, overlay, {operator: "multiply", opacity: 75})` composes same-sized
Byte datasets (gray, gray-alpha, RGB or RGBA). All ten GDAL raster blend operators
are available. Alpha controls transparency; nodata/masks are ignored. Inputs and
output are materialized; see the CLI blend reference for band-count rules.


### Footprint indexes and GTI catalogs

```js
const index = terrio.rasterIndex({"tile.tif": raster}, {
  outputCrs: "EPSG:4326", bandCount: 1, ot: "Float32", nodata: [-9999],
});
const bytes = index.toBytes("catalog.gpkg");
const polygons = index.layer();
const vectors = terrio.vectorIndex({"roads.geojson": roads}, {sourceLayerIndexes: [0]});
```

The source object maps stored locations to raster/vector Datasets, uploaded
`Uint8Array`/`{bytes,filename}` files, or GeoJSON (vectors only). Native filesystem
discovery is unavailable in WASM. `DatasetIndex` retains `count`, `metadata`,
`layer()` and `toBytes(filename?, {format}?)`; keep this object to preserve GTI
metadata when encoding GeoPackage/FlatGeobuf. `.shp.zip` encodes a Shapefile archive.
Options use camelCase versions of the [CLI subset](https://terrio.dev/cli/#rastervector-indexes-and-gti-creation),
including `locationName`, `sourceCrsFieldName`, `sourceCrsFormat`, `fetchMetadata`
(triples), `minPixelSize`, `maxPixelSize`, `resolution`, `bbox`, `bandCount`, `ot`,
`nodata`, `colorInterpretations`, `mask` and `metadata`. Vector selectors are
`sourceLayerNames`/`sourceLayerIndexes`; the latter remain original zero-based layer
numbers. Acceptance flags and `datasetNameOnly` match the CLI. Strings represent
non-finite nodata, e.g. `["nan"]`.

### Contours, footprints and geometry analysis

```js
const lines = terrio.contour(raster, {interval: 10, withZ: true, fieldName: "elevation"});
const area = terrio.footprint(raster, {bands: [1], singlepart: true, attributes: {source: "scene"}});
const report = terrio.checkGeometry(vector);
const repaired = terrio.makeValid(vector);
const buffered = terrio.buffer(repaired, 100, {quadrantSegments: 30});
const groups = terrio.dissolve(buffered, {fields: ["region"]});
```

Results are vector `Dataset` objects. Raster inputs accept uploaded bytes or
shared datasets; contour/footprint hold full input pixels in memory. Contour
also supports `band`, `levels`, `offset`, `nodata`, `ignoreNodata` and `layerName`.
Non-finite nodata overrides are `NaN`, `Infinity`, `-Infinity` or the strings `"nan"`,
`"inf"` or `"-inf"`; null is rejected.
Footprint supports `intersection`, a same-grid `mask` dataset/upload and explicit
text `attributes`; no source-path field is added automatically.

Omitted or empty footprint bands selects every band, combined by union unless
intersection is requested. Footprint attribute fields are sorted alphabetically.
Footprint validity uses finite samples and each selected band's nodata value. Alpha bands
and external mask files are not interpreted implicitly; supply an explicit mask
when those pixels should be excluded.

Vector functions process every input layer, accepting datasets, uploaded files
or GeoJSON. This deliberately differs from Python, whose analysis functions return
one selected `Layer`; JavaScript returns a `Dataset` retaining all layers.
When exporting with `toBytes`, single-layer formats require explicit selection
(e.g. `{layers: ["roads"]}`); they now reject multi-layer input instead of
silently writing the first layer. Layer-preserving formats retain every layer.
Buffers use planar CRS units and preserve attributes/IDs. Dissolve
can group by field names. `checkGeometry` retains geometry and appends validity
and reason fields. `makeValid` keeps attributes/IDs/CRS and already-valid Z/M;
repaired geometry is constructed in XY. These use the CLI's shared Rust engines
and retain their documented scope and limits.

### Zonal statistics and multipart splitting

```js
const stats = terrio.zonalStats(zones, [dem, imagery], {
  bands: [1], prefixes: ["dem", "scene"], stats: ["count", "mean", "median"],
  allTouched: true, tSrs: "EPSG:3857", decimalPlaces: 2,
});
const parts = terrio.singlepart(countries);
```

Results are vector `Dataset` objects containing every input layer. This follows the
other JavaScript analysis functions; Python returns one selected `Layer`. Zones accept
datasets, uploads or GeoJSON. Rasters accept datasets/uploads, one or an array; all
pixels are materialized, including lazy sources. Repeated raster entries are
materialized separately; inputs are not cached or deduplicated. Options and limits
match Python/CLI:
bands default to every band of each raster; count/min/max/mean/sum/population stddev default statistics,
optional median; center or `allTouched` membership; per-raster CRS transforms;
nodata/nonfinite exclusion; zero count/null statistics for empty zones; output
reprojection and 0–15 decimal rounding. Default prefixes are `raster1`, `raster2`, etc.,
producing `PREFIX_bN_STATISTIC`; the CLI instead defaults to each input path stem. Set
explicit prefixes for identical field names. Explicit prefixes must be nonblank, one per
raster. Field-name collisions, including repeated prefixes/bands or existing zone
fields, receive `_2`, `_3`, etc. suffixes from the shared engine. For fractional coverage, set `fractional: true`; for weighted statistics, pass a
weighting dataset/upload in `weights`, optional `weightBand` (default 1), and select
`weighted_mean`, `weighted_sum` or `weighted_stddev` in `stats`. The weighting raster
must match every value grid and CRS. Coverage count is Real; source geometry and
attributes are retained. See the [CLI scope and formulas](https://terrio.dev/cli/#fractional-coverage-and-weighting-rasters).

`singlepart` recursively splits collections/multipart geometry, preserving
attributes, Z/M and CRS, and assigns sequential IDs from one per layer. Null and
empty single geometries remain; empty multipart geometries yield no features.
Single-layer exports of multi-layer results require explicit layer selection.

### Pipelines

`pipeline(command, inputs?, options?)` uses the same Rust pipeline engine as the
CLI and Python. `command` accepts supported GDAL-style steps or saved GDALG JSON
text. Steps follow POSIX quoting, so a backslash outside quotes escapes the next
character: quote Windows paths in single quotes (`'C:\data\in.tif'`) or use
forward slashes. Browser inputs are aliases mapped to `Dataset`, `Uint8Array`,
`{ bytes, filename }`, or GeoJSON values; no filesystem path is opened implicitly.

```js
const result = terrio.pipeline(
  "read image ! select 1 ! materialize ! write selected.tif",
  { image: dataset },
);
const selected = result.dataset;
const files = result.outputBytes(); // { "selected.tif": Uint8Array }
```

`outputNames` lists explicitly requested outputs. `dataset` is undefined for a
saved-definition output; its JSON is available through `outputBytes()`. Imported
GDALG JSON can use `{ baseFile: "folder/definition.gdalg.json" }` for relative
reference resolution; supply corresponding input aliases. Outputs remain in
memory. Saved write and checkpoint destinations are discarded by default; use
`{ allowSavedOutputs: true }` only for trusted GDALG definitions to retain those
destinations for explicit byte export. Nested definitions used as inputs always
discard their saved outputs. If a trusted definition contains an `--append`
output, `outputBytes()` rejects the entire result, including its other outputs.
Remove `--append` from the definition when byte export is needed.
Raster band/crop views retain window and overview
reads. Vector `select` requires `_ogr_geometry_` to retain geometry and CRS. Supported steps and their
limits are listed in the CLI pipeline reference.

Use `{ inputKind: "raster" }` or `{ inputKind: "vector" }` to force the input
family, including ambiguous uploaded files; `"auto"` chooses detection. This
option overrides a `raster` or `vector` prefix in the command string.

## RPF table of contents

```js
const toc = terrio.rpftocCreate([
  {filename: "zone/000C9010.ON2", bytes: frameBytes},
], {producerId: "ACME", countryCode: "US", classification: "U"});
```

`rpftocCreate` returns A.TOC bytes referring to existing CADRG frame files. Keep
the named frames at those safe relative paths beside the TOC. The adapter copies
only bounded metadata ranges from each uploaded `Uint8Array`, without decoding
compressed pixels. Options are `scale` (otherwise inferred per series),
`producerId` (five ASCII bytes), `producerName` (27), `countryCode` (two uppercase
letters or empty) and `classification` (`U`, `R`, `C`, `S`, `T`). Corners must
match the selected scale/zone; legacy polar interval fields are normalized.
CIB/non-CADRG products are unsupported and fail the operation; unsupported or
malformed recognized NITF inputs are not skipped. Encoded TRE metadata must fit 99,999
bytes; oversized indexes fail. Frame images are referenced rather than embedded.

## Retile and publish raster folders

```js
const files = new Map();
const options = {tileSize: [512, 512], overlap: 16, levels: 3, csv: "tiles.csv"};
const plan = terrio.planRetile(dataset, options);
const report = terrio.retile(dataset, options,
  (name, bytes) => files.set(name, bytes),
  name => files.get(name) ?? null);
```

Inputs accept shared datasets, uploaded bytes or arrays of them. The synchronous
output callback receives each image and CSV/index companion. Optional read-back
returns a `Uint8Array` or null; it avoids regenerating parents evicted from the
64 MiB/256-tile cache. Callback exceptions propagate unchanged. Keeping every
file in a `Map` uses caller memory; persistent stores can retain the bytes
outside WASM. Native filesystem resume is not exposed in JavaScript. Inputs must remain
unchanged during generation; write-only regeneration assumes stable samples.

Retile uses matching-CRS north-up inputs, recursive factor-two pyramids and
one-based row/column filenames. Options accept camelCase or snake_case.
`rasterTiles(input, {publication: {viewers: ["all"], kml: true}}, onFile)`
adds applicable browser viewers, MapML, STACTA and KML files. The callback must
save companion files as well as images. See the [CLI reference](https://terrio.dev/cli/#retile)
for output layouts, supported options, limits and measured GDAL differences.

## Selective scientific package

For a single-threaded NetCDF/HDF5 package using the existing `netcdf-hdf5`
Cargo feature, see [Scientific WASM builds](https://terrio.dev/scientific-wasm-build/).
`node js/build.mjs --no-default-features --features netcdf-hdf5 --out-dir pkg-scientific`
builds only that module, with generated declarations and project license notices.
Use a fresh output directory. This is a custom feature selection, not another
published npm preset; `terrio-js/core` does not include NetCDF/HDF5.

Packaging regressions run without Rust or WASM tools:

```sh
node --test js/tests/build*.test.mjs
```
