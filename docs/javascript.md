# JavaScript

[terrio](https://github.com/opengeos/terrio), pure-Rust geospatial data I/O, compiled to
WebAssembly for browsers and Node.js. Datasets are opened from bytes, with a file name telling the
format, and written back to bytes. Try it without installing anything on the [Playground](playground.md).

```js
import init, { open, fromGeoJSON, fromArrowIPC, rasterFromArray, registerGrid, transformPoints, describeCrs, crsEquals, listCrs } from "terrio-js";
import { tableFromIPC, tableToIPC } from "apache-arrow";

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
const ipc = roads.toArrowIPC(0, { geometryEncoding: "geoarrow" }); // an Arrow IPC stream
const table = tableFromIPC(ipc);  // Apache Arrow JS; the geometry column is GeoArrow
const back = fromArrowIPC(tableToIPC(table), "roads");

const [xs, ys] = transformPoints([-122.4], [37.8], "EPSG:4326", "EPSG:32610");
// Datum shift and geoid grids from their bytes (https://cdn.proj.org), heights and epochs.
registerGrid("us_nga_egm96_15.tif", new Uint8Array(await (await fetch(gridUrl)).arrayBuffer()));
const [lon, lat, h] = transformPoints([-100], [40], "EPSG:4979", "EPSG:4326+5773", [100]);
transformPoints([135], [-25], "EPSG:7912", "EPSG:7843", [0], { sCoordEpoch: 2010.0 });
// The registry CRSs, for a CRS picker: [{ authority, code, name, kind, deprecated, replaced_by, area_name, bounds, ... }].
const albers = listCrs("albers", { authority: "EPSG", kind: "projected" });
```

In WebAssembly, these formats are read from and written to memory:

| | Read | Write |
|---|---|---|
| Raster | GeoTIFF/COG (LZW, Deflate, PackBits, ZSTD, LZMA, JPEG, WebP, LERC, JPEG XL), JPEG 2000 (JP2 and J2K), GRIB 1 and 2 (read band by band), netCDF, HDF5, Zarr and GeoZarr (zipped, with `openZarr`, or remote by window with `openUrl`), Icechunk (with `openUrl`), Esri ASCII grid, GeoPackage, PMTiles and MBTiles (read by window, zoom levels as overviews) | GeoTIFF, COG (lossless compressions, ZSTD included), JPEG 2000, Esri ASCII grid, GeoPackage, PMTiles, MBTiles |
| Vector | GeoJSON, TopoJSON, ESRIJSON, ESRIPBF, FlatGeobuf\*, GeoPackage, CSV, XLSX, GeoParquet, CityJSON, CityGML, KML, KMZ, GML, GPX, OSM (PBF and XML), PMTiles, MBTiles, MVT tiles, zip archives of these, and Shapefile and MapInfo (MIF and TAB) in zip archives, DWG and DXF (full module), HEC-RAS (full module) | GeoJSON, TopoJSON, FlatGeobuf, GeoPackage, CSV, XLSX, GeoParquet, CityJSON (`cityjsonVersion`: `"1.1"` or `"2.0"`), CityGML (`citygmlVersion`: `"2.0"` or `"3.0"`, `citygmlLod0Surface`: `"footprint"` or `"roof-edge"`), DWG and DXF (full module), Shapefile (`.shp.zip`), KML, KMZ (`kmzResources` packs icon images), GML, GPX, PMTiles, MBTiles (`minzoom`, `maxzoom` options) |

\* FlatGeobuf files are read by terrio's own driver, with 64-bit offsets. `open` decodes a layer
whole, within WebAssembly's 4 GB of memory; with the file's bytes, that takes about four times the
file's size for lines and five for polygons (3.2 GB and 5.4 GB in native builds): an 867 MB file of
2 million OpenStreetMap lines opens in about 3 seconds in Node.js, and a 1 GB file of 2.3 million
polygons runs out of memory, but in the memory64 module (see below). `openUrl` reads files with a
spatial index by bounding box, decoding only the features found; a file without one is still read
whole. `openOapif(url, options)` reads OGC API Features services over `fetch`.

HTTP 403 fails by default. For anonymous stores returning 403 for absent metadata, explicitly
set `allowMissingMetadata403: true`; this accepts ambiguous version/existence probes. Denied
v2 `.zattrs` documents, chunks and shards always fail. A `zarr.json` 403 remains an
ambiguous absent-version probe, including its embedded v3 attributes. This strict default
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

HEC-RAS geometry and plan HDF files (the full module) open as vector layers with `open`, and with
`openVector(bytes, filename, { layers, openOptions })` to join the results HEC-RAS stored
(`openOptions: { CELL_SUMMARIES: "Maximum Water Surface" }`; see [HEC-RAS](hecras.md)). The whole
file is read in memory: opening briefly takes about twice its size, so the 32-bit module reads
plan files up to somewhat under 2 GB, and the memory64 module larger ones.

JPEG 2000 files decode with the codec of GDAL's JP2OpenJPEG driver (a Rust port of OpenJPEG), with
their GeoJP2 or GMLJP2 georeferencing: a Sentinel-2 band (`T10SEG_..._B04.jp2`, 10980 x 10980)
opens in about 6 seconds in Node.js. Written with a nodata value, a JPEG 2000 comes back as a zip
archive of the `.jp2` file and the `.aux.xml` sidecar that holds the value, as GDAL writes it;
`open` reads that archive back.

## A smaller download: `terrio-js/core`

The package holds two WebAssembly modules with the same API. `terrio-js` has every format above;
`terrio-js/core` leaves out the heaviest ones (GeoParquet and Arrow IPC, netCDF and HDF5, point
clouds, JPEG 2000, GRIB, Zarr, AVIF tiles, OpenStreetMap, CAD and HEC-RAS) and keeps GeoTIFF/COG with all its
compressions, GeoJSON and the other text formats, FlatGeobuf, GeoPackage, Shapefile, PMTiles and
MBTiles, the CRS transformations and the operations, at about half the size (measured from the
[npm package 0.15.0](https://www.npmjs.com/package/terrio-js/v/0.15.0), decimal MB; gzip 9, Brotli 11):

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
for size, and wasm-opt -Oz. The full module's sizes are in the table above.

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

## Coordinate reference systems alone: `terrio-crs`

[`terrio-crs`](crs.md#standalone-npm-package) is a package of its own, not a module of
`terrio-js`: terrio's CRS engine and its EPSG, ESRI and IAU_2015 registries, with
`transformPoints`, `describeCrs`, `crsEquals`, `listCrs`, the `crsTo...` writers, `registerGrid` and
`takeWarnings` as this package has them, and nothing that reads or writes a dataset. It suits
pages that transform coordinates or offer a CRS picker, and holds the catalog as plain JSON
(`terrio-crs/crs.json`) for pages that need no WebAssembly at all.

```js
import init, { transformPoints } from "terrio-crs";

await init();
const [xs, ys] = transformPoints([-105.0], [40.0], "EPSG:4326", "EPSG:32613");
```

| Package | `.wasm` | gzip | Brotli |
|---|---|---|---|
| `terrio-crs` | 5.11 MB | 1.96 MB | 1.68 MB |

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

## The block cache

`blockCacheMax()` returns the most bytes of decoded chunks the cache keeps (64 MiB by
default, as WebAssembly reads no environment variables; GDAL's `GDALGetCacheMax64`),
`setBlockCacheMax(bytes)` sets it (0 turns the cache off; it throws for a negative or non-integer
value) and `clearBlockCache()` empties it. The cache also keeps the bands lazy GRIB reads decode
and the Zarr chunks a window read covers in part, for as long as their array is open: a chunk
rewritten in the store meanwhile is read anew only by an array opened after the change.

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

## Operations

`translate(src, options)`, `warp(src, options)`, `mosaic(srcs, options)`, `rasterize(src, options)`,
`polygonize(src, options)`, `dem(src, processing, options)`, `calc(expression, inputs, options)`,
`proximity(src, options)`, `sieve(src, options)`, `fillNodata(src, options)`,
`interpolateNa(src, options)`, `contour(src, options)`, `footprint(src, options)`, `sample(points, rasters, options)`,
`buffer(src, distance, options)`, `centroid(src)`, `vertices(src)`, `clean(src, options)`,
`dissolve(src, options)`, `overlay(a, b, options)` and `singlepart(src)` follow the matching [commands](cli.md), with
camelCase options. So do `zonalStats`, `makeValid`, `checkGeometry`, `clipRaster`, `clipVector`, `layerAlgebra`,
`spatialJoin`, `checkCoverage`, `simplifyCoverage`, `cleanCoverage`, `blend`, `identify`, `checkDataset`,
`pipeline`, `retile`, `planRetile`, `rasterIndex`, `vectorIndex`, `rpftocCreate` and `vsiStat`.
`takeWarnings` returns the warnings collected so far. `dem` refuses a non-default value for an option that the product does not use, such as `percent: true` with `aspect`.

`rasterFromArray` declares a nodata value only when you pass `nodata`; without it, or with `null`, the raster has none. NaN in float data is a pixel value; it is nodata only when `nodata` is `NaN`. A value the data type cannot hold (-9999 for a `Uint8Array`) is left out with a warning, which `takeWarnings()` returns: integers are not clamped or rounded. For a `Float32Array` the nearest Float32 is declared, as that is what the pixels hold: 0.1 becomes 0.10000000149011612.

`Geometry` parses, formats, converts, and reprojects single geometries without a layer wrapper
(`fromGml`, `fromGeojson`, `fromWkb`, `ewkbSrid`, `fromWkt`, `toGml`, `toGeojson`, `toJsonfg`,
`toWkb`, `toEwkb`, `toWkt`, `toLinear`, `toCurve`, `toMulti`, `toSingle`, `forceTo`, `reproject`).

`pipeline` discards saved output destinations in GDALG JSON by default, retaining
in-memory materialization. `{allowSavedOutputs: true}` retains the destinations of
an explicitly trusted definition for `outputNames` and `outputBytes()`. Explicit
command strings retain their requested outputs.

`translate` reads the rasters the lazy reader opens (GeoTIFFs, JPEG 2000, GRIB, tile archives, as
a `Dataset` opened from bytes or the bytes) by window, for the output alone, from the stored
resolution its `overview` option selects where the reader exposes overviews, as `warp`'s does and
`gdal_translate -ovr`: `"AUTO"` (the default), `"AUTO-n"`, `"NONE"` or a level from 0. Rasters in
memory, and formats read whole (ASCII grids, for instance), are translated at full resolution.

`warp` with a `cutline` keeps the pixels whose centre the polygons cover. With `cutlineAllTouched: true`
it keeps every pixel they touch, as `gdalwarp -wo CUTLINE_ALL_TOUCHED=YES` (with `cropToCutline: true`
and no explicit resolution, crop tolerance can still omit neighboring pixels barely touched across an edge).

### Warp progress and cancellation

`warp(src, { progress })` invokes the callback synchronously during the call
with a nondecreasing fraction from 0 to 1. Reports arrive at the start and
after each output chunk or whole source, reaching 1 before returning the
dataset. Return `false` to cancel, including at 1. Cancellation throws an
`Error`, and anything thrown by the callback propagates unchanged.
Only the boolean `false` cancels in JavaScript; Python also cancels on other
falsy values except `None`. Progress callbacks can read the source dataset,
including its metadata and bands, or start a nested warp. The outer memory
warp retains shared source pixels without holding a binding borrow across callbacks.

```javascript
const warped = terrio.warp(source, {
  tSrs: "EPSG:4326",
  progress: (fraction) => console.log(`${Math.round(fraction * 100)}%`),
});
```

### Raster management

`createRaster(like, options)` returns a raster Dataset. Options include size,
bandCount, ot, crs, bbox, nodata, unsetNodata, burn, metadata and copyMetadata.
Encode it with `toBytes("output.tif")`; `addOverviews(bytes, options)`,
`refreshOverviews(bytes, options)` and `deleteOverviews(bytes, options)` return
updated GeoTIFF bytes. External overview files are unavailable for byte inputs.

`editRaster(bytes, options)` changes CRS, geotransform, bbox, GCPs, nodata,
metadata or statistics without resampling. Options use camelCase; GCPs are
[pixel, line, x, y, z] arrays. Histogram storage needs a sidecar and is refused.
`moveRaster(bytes, {tSrs, sSrs, errorThreshold, ignoreCogLayoutBreak})` returns
{bytes, report}; report contains geotransform, corners, errors, maxError and
updated. Without errorThreshold it reports the proposed affine change without
applying it. `updateRaster(source, destinationBytes, options)` returns updated
GeoTIFF bytes and supports resampling, clipping geometry and overview refresh.
Byte inputs/results are materialized; large-file editing should use native APIs.
`refreshOverviews` takes explicit `bbox` extents only: there is no `like` option,
so compute a template's extent from its geotransform. A `bbox` refresh of a
GeoTIFF without a geotransform is refused, as by GDAL. `createRaster` returns an
in-memory dataset, so the file-only `copyOverviews` option of the CLI and Python
is unavailable; add overviews to the encoded bytes with `addOverviews`.

### Separate raster tiles

`planRasterTiles(src, options)` returns the grid and tile count without reading
pixels and includes the destination `crs` (null when unknown). It validates
metadata-based rendering options. `rasterTiles(src, options, callback)` sends each encoded tile to
`callback(name, bytes)` and returns generation counts. Options include `tilingScheme`
(`raster`, `WebMercatorQuad`, `WorldCRS84Quad`), `grid` (for example
`{tileSize: 128, minZoom: 0, maxZoom: 2}`),
`format` (`PNG` or `GTiff`), `resampling`, `overviewResampling`, `alpha`,
`outputNodata`, `skipBlank` and `maxTiles`. The caller stores the emitted bytes.
See the [CLI tiling reference](cli.md#separate-file-raster-tiles) for supported output
and transparency policies.

### Pictures of data

`render(source, options)` draws a raster or vector dataset as `{width, height, data}`, `data` a
`Uint8ClampedArray` of RGBA pixels for `new ImageData(data, width, height)`, and
`renderPng(source, options)` returns PNG bytes. Sources are Datasets, uploaded bytes
(`Uint8Array` or `{bytes, filename}`) or GeoJSON. Options: `width`, `height`, `maxSize` (1024),
`bands`, `colormap`, `stretch`, `layers` and `attribute`, as in [`terrio preview`](cli.md#preview).
Rasters are read from the coarsest overview that still has the pixels needed.
See [Layer selection](#layer-selection) for filename aliases and selecting layers
from materialized datasets.

```js
const { width, height, data } = render(dataset, { colormap: "terrain", maxSize: 512 });
canvas.getContext("2d").putImageData(new ImageData(data, width, height), 0, 0);
```

### Indexed color conversion

`rgbToPalette(source, {colorCount: 256, bitDepth: 5, dither: true, colorMap,
outputNodata, mask})` returns an indexed Byte Dataset. Sources accept Dataset
objects or uploaded raster bytes (`Uint8Array` or `{bytes, filename}`). `colorMap`
accepts a palette Dataset/upload, color-file text, `{text, filename}`, or RGBA
integer arrays; `mask` accepts a flat Uint8Array/array of validity bytes.
`paletteToRgb(source, {rgba: true})` expands to RGBA (RGB by default), and
`attachPalette(source, colorMap)` changes only the table.
`readColorTable(source, filename)` reads integer RGBA entries from these same
palette sources. Operations materialize the input/output. See
[Palette conversion](cli.md#palette-conversion) for formats and validity rules.

Raster `toBytes` preserves dataset masks for GeoTIFF/COG without `tSrs`.
Other formats omit separate dataset masks. Reprojecting a raster
with a separate dataset mask is refused explicitly; use an alpha band instead.

Color-file text passed to palette APIs as a `Uint8Array` needs a filename hint
or `{bytes, filename: "colors.txt"}`. Plain strings and `{text, filename}` also
accept text tables. Tile-archive serialization rejects any raster with a
dataset mask, including materialized palette results; use an explicit alpha band.

### Pansharpening

```javascript
const sharp = terrio.pansharpen(pan, rgbnir, { bands: [1, 2, 3], bitdepth: 12, nodata: 0 });
const rgb = terrio.pansharpen(pan, [red, green, blue], { weights: [0.6, 0.3, 0.1] });
const sources = { "pan.tif": panBytes, "rgb.tif": spectralBytes };
const xml = terrio.pansharpenVrt("pan.tif", ["rgb.tif"], sources, { bands: [1, 2, 3] });
const virtual = terrio.openVrt(xml, sources);
const window = virtual.readBand(1, [100, 200, 64, 64]);
```

Inputs can be datasets or raster bytes. All spectral inputs contribute to intensity;
`bands` selects/reorders output bands. See [pansharpen](cli.md#pansharpen) for working
types, interpolation, nodata, bit depth and extent handling.

### Focal statistics, collars and enhancement

```javascript
const max5 = terrio.neighbors(dem, { kernel: "equal", size: 5, method: "max" });
const edges = terrio.neighbors(image, { kernel: ["gaussian", "edge2"], band: 2, ot: "Float32" });
const clean = terrio.cleanCollar(scene, { addAlpha: true });          // flood fill
const nb = terrio.nearblack(scene, { colors: ["0,0,0", "255,255,255"], pixelDistance: 0 });
const lut = terrio.enhanceLuts(image, {});                            // gdalenhance's LUT file text
const eq = terrio.enhance(image, { equalize: true });
const again = terrio.enhance(image, { config: lut });
```

`nearblack` and `cleanCollar` accept `colors` as a single string or an array of strings.

These are `terrio neighbors`, `clean-collar`, `nearblack` and `enhance` (see
[neighbors](cli.md#neighbors), [clean-collar](cli.md#clean-collar-and-nearblack) and
[enhance](cli.md#enhance)), on rasters in memory. Their results hold no mask: `addMask` is refused,
and an input's mask is not kept (use `addAlpha`). There is no in-place update; LUT files are
passed and returned as text.

### Viewshed

```javascript
const visible = terrio.viewshed(dem, 500000, 4400000, { oz: 2, tz: 0, md: 5000 });
const height = terrio.viewshed(dem, 500000, 4400000, { om: "GROUND", cc: 0 });
```

The input can be a dataset or raster bytes. `om` selects NORMAL visibility, DEM minimum
visible elevation, or GROUND minimum height above the DEM. `cc` is 1 minus refraction.
For cumulative visibility, pass `{ om: "ACCUM", os: 10 }`; `os` sets observer
spacing in pixels (default 10). JavaScript retains positional coordinates:
use `viewshed(dem, 0, 0, { om: "ACCUM", os: 10 })`; the CLI permits omitting them.
See [viewshed](cli.md#viewshed) for units, curvature, radius cropping and nodata behavior.

### Vector gridding and linear referencing

```javascript
const grid = terrio.vectorGrid(points, { algorithm: "invdistnn", zfield: "temp", radius: 50000, size: [200, 200] });
const parts = terrio.linerefCreate(route, stones, { positionField: "pos", step: 1000 });
const position = terrio.linerefPosition(parts, -1.4345, 51.9497);
const [[x, y, z]] = terrio.linerefCoordinates(parts, 15977.724709);
const sub = terrio.linerefSubline(parts, 13300, 17400);
```

Inputs are datasets, vector bytes or GeoJSON. `vectorGrid` options are camelCase versions of
the Python keywords (`minPointsPerQuadrant`...). See [vector-grid](cli.md#vector-grid) and
[lineref](cli.md#lineref).

Linear reference lookups accept `{layer: "parts"}` to select a source layer.
`linerefSubline` also accepts `layerName` to name its output layer.

Reuse a Dataset, such as `terrio.open(bytes, "parts.gpkg")`, for repeated lookups; serialized
bytes and GeoJSON are parsed on each call.

### Compare, pixel info and XYZ

```javascript
const report = terrio.compare(reference, output, { skipBinary: true });
console.log(report.difference_count, report.bands[0].pixels_differing, report.bands[0].max_abs_diff);
const values = terrio.pixelInfo(dem, [[-105.5, 39.5, "site A"]], { positionCrs: "EPSG:4326", resampling: "bilinear" });
const fromPoints = terrio.pixelInfo(dem, sitesGeoJSON, { format: "json" });
const text = terrio.xyz(dem, { srcwin: [0, 0, 10, 10], skipNodata: true });
```

Rasters are `Dataset`s (read by window) or file bytes. `compare` makes the binary comparison
when both inputs are bytes; GeoTIFF `TIFFTAG_*` items and RPC tags, `.aux.xml` metadata and subdatasets need files and are not compared
in WebAssembly. `pixelInfo` takes `[x, y]`/`[x, y, text]` positions, or a vector dataset, file
bytes or GeoJSON of points, and returns GeoJSON (an object), `json` (an array), or `csv`,
`text` and `value` strings. `xyz` returns the text. See [compare](cli.md#compare),
[pixel-info](cli.md#pixel-info) and [xyz](cli.md#xyz).

`pixelInfo(src, positions, {format: "value", fieldSep: "|"})` selects the
separator between band values. For vector file bytes, pass the GeoJSON result to
`fromGeoJSON` and serialize that Dataset with `toBytes`.

`xyz` returns the complete text as one JavaScript string. Use `srcwin`/`skip` for large
XYZ exports. Native Rust XYZ writers stream the output. Byte-based `compare` copies each
input once and reuses that buffer for binary comparison and lazy reads.

### Pixel-wise operations

```javascript
const physical = terrio.unscale(packed, { ot: "Float64" });
const rgba = terrio.nodataToAlpha(landsat, { nodata: 0 });
const groups = terrio.reclassify(nlcd, "11=1;[21,25)=2;DEFAULT=0", { ot: "Byte" });
const fromFile = terrio.reclassify(nlcd, "", { mappingFile: await (await fetch("map.txt")).text() });
const pixels = terrio.asFeatures(dem, { geometryType: "polygon", includeXy: true, skipNodata: true });
```

Inputs are datasets or raster bytes; `asFeatures` returns a vector dataset (`toGeoJSON`,
`toBytes`). WebAssembly cannot read local files, so a mapping file's text is passed as
`mappingFile` instead of `@file`. See [unscale](cli.md#unscale),
[nodata-to-alpha](cli.md#nodata-to-alpha), [reclassify](cli.md#reclassify) and
[as-features](cli.md#as-features).

For `nodataToAlpha`, non-finite overrides use the strings `"nan"`, `"inf"` or `"-inf"`
(as a scalar or in the nodata array). Raw JavaScript non-finite numbers and explicit null
are rejected before JSON serialization, so they cannot silently become a default override.

### Geolocation-array warping

Pass longitude and latitude rasters explicitly when array datasets cannot be reopened from
paths in WebAssembly. `x` and `y` accept a `Dataset`, file bytes, or `{ bytes, filename }`:

```javascript
const output = terrio.warp(swath, {
  tSrs: "EPSG:4326",
  geolocation: { x: longitude, y: latitude, pixelStep: 2, lineStep: 2, pixelCenter: true },
});
```

`xBand` and `yBand` select the 1-based coordinate bands (default 1).
Optional `srs` defaults to EPSG:4326, `pixelOffset`/`lineOffset` to 0, and steps to 1.
`pixelCenter` shifts by half an array step. `geoloc: true` requires geolocation metadata;
the explicit `geolocation` option supplies arrays for the first source. The operation remains
pure Rust in full and core WASM builds. See [CLI warping](cli.md#warp) for invalid coordinates,
antimeridian handling and boundary differences from GDAL.

## Vector datasets

```js
const merged = terrio.concat([countries, { bytes: usBytes, filename: "us.gpkg" }], { mode: "single", sourceLayerFieldName: "source" });
const parts = terrio.partition(counties, { fields: ["STATE"], format: "GPKG" }); // [{ path, bytes }]
const typed = terrio.setFieldType(countries, "Integer64", { fieldName: "POP_EST" });
const points = terrio.makePoint(trace, "longitude", "latitude", { crs: "EPSG:4326" });
const schema = terrio.exportSchema(countries); // the OGR_SCHEMA object
const empty = terrio.createVector("empty.gpkg", { schema }); // the new file's bytes
```

These are `terrio concat`, `partition`, `set-field-type`, `make-point`, `export-schema` and
`create` (GDAL's `gdal vector` commands of the same names), in memory: `partition` returns the
parts' relative paths and bytes, and `createVector` the bytes of the dataset, rather than
writing files. `exportSchema` describes the layers read (GeoPackage column declarations are
read only from files, by the command line, Python and Rust). See
[Vector datasets](cli.md#vector-datasets) for the options and GDAL's rules.

`toBytes` takes a vector dataset's layer creation options in `creationOptions`, by their GDAL
names, as `terrio convert --lco` takes them (CSV `GEOMETRY` and `SEPARATOR`, GeoJSON `RFC7946`,
XLSX `HEADER_STYLE`, GML `SRSNAME_FORMAT` and `COMPOUND_CURVE`, GeoParquet `COMPRESSION`
(`ZSTD` is compressed with `zrip`, which writes levels outside -7 to 4, the default 9 included,
at the nearest), `COMPRESSION_LEVEL`, `ROW_GROUP_SIZE`, `GEOMETRY_ENCODING`, `SORT_BY_BBOX`,
`GEOMETRY_NAME`, `WRITE_COVERING_BBOX`, `COVERING_BBOX_NAME`, `USE_PARQUET_GEO_TYPES` and `GEOPARQUET_VERSION`, FlatGeobuf `SPATIAL_INDEX`,
`TITLE` and `DESCRIPTION`, vector tile `MAXZOOM`...). A name no writer of the output takes,
or a name given twice (names are case-insensitive), is an error; as with `--lco`, outputs other than XLSX and vector
tiles accept both the CSV and the GeoJSON names, and each applies to its own format
only:

```js
const csv = points.toBytes("points.csv", { creationOptions: { GEOMETRY: "AS_XY", SEPARATOR: "SEMICOLON" } });
```

`dataset.toBytes("points.gpkg", { preserveFid: true })` writes feature IDs as
GeoPackage primary keys, including IDs substituted by a reader. See the
[GeoPackage write options](rust.md#writing) for GeoJSON limitations, signed IDs,
and matching or conflicting key attributes.

### Layer selection

An empty `layers` request keeps all layers. Duplicate requests do not duplicate
output, and source order is retained. Every requested name must match; readers,
rendering and filtering report `no layer named NAME (layers: AVAILABLE)` for a
missing name. A file with exactly one layer also accepts the filename without its
extension, without renaming the layer. This alias is a Terrio extension to GDAL
3.13.3's layer-name lookup. Native GeoPackage table names remain case-insensitive.
For ZIP archives, selection uses the main dataset member's filename (for example,
`member` for `member.shp` inside `archive.zip`), rather than the archive's name.

HEC-RAS, WFS and OAPIF retain their driver-specific selection rules and error
messages. HEC-RAS requires stored layer names; it does not accept filename aliases.

`openVector` also accepts `skipFeatures` and `maxFeatures`, applying the range
once to each selected layer. `maxFeatures: 0` retains its schema with no features.
The eager byte reader decodes the source before slicing; these options bound the
returned features, not its peak decoding memory. In Python, ranges are available
through the pyogrio facade; native `terrio.open_vector` retains its existing
whole-dataset interface without range parameters.
In-memory files refuse OAPIF service open options, including when their filename
label starts with `OAPIF:`. Use `openOapif` for a service.

`openVector(bytes, filename, {layers})` and operations receiving `{bytes, filename}`
can use the filename alias. Bare `Uint8Array` inputs use the implicit filename
`data`, so a single layer also answers to `data`; pass `{bytes, filename}` to give
it a meaningful filename alias. A materialized `Dataset` does not retain its source
filename, so subsequent operations use its actual layer names. For bytes from
`map.geojson` containing one layer named `roads`:

```js
const ds = terrio.openVector(bytes, "map.geojson", { layers: ["map"] });
terrio.render({ bytes, filename: "map.geojson" }, { layers: ["map"] });
terrio.render(ds, { layers: ["roads"] });
// terrio.render(ds, { layers: ["map"] }) throws: no layer named map (layers: roads)
ds.free();
```

### Renaming and updating vector datasets

`renameLayer(src, options)`, `editVector(src, options)` and
`updateVector(src, dst, options)` return a new `Dataset`, preserving their inputs.
Serialize the result with `toBytes` to persist it.

```javascript
const renamed = terrio.renameLayer(countries, {ascii: true, lowerCase: true});
const assigned = terrio.editVector(renamed, {crs: "EPSG:4326"});
const updated = terrio.updateVector(changes, renamed, {key: ["name"], mode: "merge"});
```

Rename accepts `inputLayer`, `outputLayer`, `ascii`, `lowerCase`,
`filenameCompatible`, `reservedCharacters`, `replacementCharacter`, `maxLength`.
Edit accepts `activeLayer`, `crs` (`"none"` removes it), `geometryType`, `unsetFid`.
CRS assignment does not transform coordinates. Dataset metadata edits require the
native path API because the memory model does not retain dataset metadata.
Update accepts `inputLayer`, `outputLayer`, `key`, `mode` (`merge`, `update-only`,
`append-only`); it matches feature IDs when `key` is omitted.

### SQL queries

`sql(src, query, options)` returns a `Dataset` using the shared [OGR SQL subset](sql.md).
Inputs may be a `Dataset`, file bytes, `{ bytes, filename }`, or GeoJSON. As in GDAL's OGR SQL,
the result keeps the geometry without the query naming it; `{ nlt: "NONE" }` drops it, as
`ogr2ogr -sql ... -nlt NONE` does (`toBytes` takes the same `nlt` option).

```js
const result = sql(countries, "SELECT ADMIN, POP_EST/1000000.0 AS millions FROM countries");
const summary = sql(countries, "SELECT COUNT(*) AS n, SUM(POP_EST) AS population FROM countries");
const table = sql(countries, "SELECT ADMIN FROM countries", { nlt: "NONE" });
```

Raw GeoJSON inputs use the layer name `layer`; use `Layer.from_geojson(..., name=...)`
(Python) or `fromGeoJSON(src, name)` (JavaScript) to assign another name.

### Vector geometry operations

`simplify(src, tolerance, { method, collapse })`, `segmentize(src, maxLength)`, `convexHull(src)`,
`concaveHull(src, ratio, { allowHoles, tight })`, `swapXy(src)`, `setGeomType(src, {
geometryType, multi, single, linear, dim, layerOnly, featureOnly, skip })`, `combine(src, {
groupBy, keepNested, addExtraFields })` and `sort(src, { method })` run the
[vector geometry commands](cli.md#vector-geometry-commands) on every layer of a `Dataset`,
file bytes or GeoJSON, and return a `Dataset`. `simplifyWkb(geometries, tolerance, {
collapse })` runs Douglas-Peucker on an array of WKB `Uint8Array`s (or `null`) directly and returns
an array of the same length.

```js
const hulls = concaveHull(combine(places, { groupBy: ["adm0_a3"] }), 0.3, { allowHoles: true });
const simple = simplify(counties, 0.01);
const sorted = sort(simple, { method: "hilbert" });
```

`zonalStats` summarizes every band of each raster unless `bands` selects some. It also takes labelled objects `{raster, time, label, band}` among its rasters (fields
`TIME_LABEL_STATISTIC`, or `TIME_LABEL_bN_STATISTIC` for a label over several bands; a `time`
or `label` is a string, a number or a `Date`, written in ISO 8601), and the statistics of the [command](cli.md#zonal-stats), quantiles and
mode included. It accepts `fractional: true`, `weights` as a dataset/upload, and optional
`weightBand` (default 1). Select `weighted_mean`, `weighted_sum` or `weighted_stddev`
in `stats` for a second aligned weighting raster; see the
[formulas and limits](cli.md#fractional-coverage-and-weighting-rasters).

`ZonalReducer` gives the results of `zonalStats` for arrays you compute yourself, a strip at a
time, without building a raster first. Zones are computed once for the grid; `windows()` lists
the `[x, y, width, height]` strips that hold zone pixels (`stripRows` rows each: by default
terrio's strip size for one float64 band of this width; give a tiled source's block height to
read each block once), and `stream()`
reduces one band fed those strips in order, as typed arrays of `width * height` pixels, row after
row:

```js
const reducer = new ZonalReducer(zones, width, height, transform, "EPSG:32631", { stats: ["mean", "median"] });
const stream = reducer.stream();
reducer.windows().forEach(([x, y, w, h], i) => {
  const [red, nir] = readStrip(x, y, w, h); // Float64Arrays of w * h pixels
  stream.add(i, nir.map((n, j) => (n - red[j]) / (n + red[j]))); // 0/0 is NaN, left out
});
const ndvi = stream.finish(); // { mean: Float64Array, median: Float64Array }, one value per zone
```

`finish()` returns an object of one `Float64Array` per statistic, keyed by its name, NaN where a
zone has no valid pixels (`count`, `variety` and `valid_fraction` are then 0). Statistics that keep values (median,
quantiles, mode, minority, variety, `frac_V`) hold each open zone's values in each stream, 8 bytes per pixel
(16 with `fractional`): feed streams one at a time to bound them. In a stream fed arrays of one 8-
or 16-bit integer type, a zone of at least 256 or 65,536 pixels counts them in a histogram of 2 or
512 KiB instead. It also takes `allTouched`, `fractional`, `layer` and `stripRows`; weighted
statistics take each window's weights, `stream.addWeighted(i, values, weights, weightNodata)`, a
typed array of the same length. `tSrs` and `decimalPlaces` are not supported: the results are
unrounded arrays, without geometries.

## Native multidimensional arrays

See [Native multidimensional arrays](multidim.md) for scientific groups, named dimensions,
lazy coordinate arrays, time/depth slicing, transposition and netCDF/Zarr numeric snapshots.

### Multidimensional mosaics

`mosaicMultidim(sources, {arrays})` builds a lazy coordinate-aligned
`MultidimDataset` from dataset handles or uploaded scientific inputs. `arrays`
selects numeric arrays by path or unambiguous name. Source handles can be freed
after construction; mosaic views keep the source data alive. See
[Multidimensional mosaics](cli.md#multidimensional-mosaics) for alignment,
priority, Int64/UInt64 handling and snapshot formats.

## Indexed raster catalogs

`openCatalog(index, sources, options)` opens an index `Dataset`, vector file bytes or GeoJSON,
with a map of location strings to raster datasets or file bytes:

```javascript
const catalog = terrio.openCatalog(tileIndex, { "left.tif": left, "right.tif": right }, {
  tr: [30, 30], sortField: "priority", cacheSize: 16,
});
const pixels = catalog.readBand(1, [100, 200, 256, 256]);
```

The index uses an in-memory R-tree in WASM; only selected sources enter the bounded cache.
Supplied lazy datasets retain window/overview reads, and encoded files are opened only when
selected. Existing dataset buffers/readers remain shared with the caller; freeing the original
Dataset does not close the catalog's handle.
Locations are keys in the supplied source map; WASM does not open filesystem paths or URLs.
Options are `locationField`, `sortField`, `sortDescending`, `tr`, `te`, `srs`, `bands`, `ot`,
`nodata`, `alphaBand`, `cacheSize` and `resampling`. Source masks/nodata and zero alpha are
transparent; tiles in other CRSs are reprojected into the index CRS. See
[CLI catalogs](cli.md#catalog) for the supported GTI subset.

## File management

```javascript
terrio.vsiWrite("/vsimem/data/a.zip", zipBytes);
terrio.vsiList("/vsizip//vsimem/data/a.zip", { recursive: true });  // [{name, type, size, ...}]
const shp = terrio.vsiRead("/vsizip//vsimem/data/a.zip/roads.shp");
terrio.vsiCopy("/vsimem/data", "/vsimem/backup", { recursive: true });
terrio.vsiSync("/vsimem/data/", "/vsimem/mirror", { recursive: true, strategy: "overwrite" });
terrio.vsiMove("/vsimem/backup", "/vsimem/old");
terrio.vsiDelete("/vsimem/old", { recursive: true });
// Remote listings through fetch: public S3 buckets, Google Cloud Storage, Azure (SAS URLs) and
// HTML index pages. Returns {entries, requests, bytes}.
const { entries } = await terrio.listUrl("s3://bucket/prefix", { recursive: true });
```

The [vsi](cli.md#vsi) commands support the in-memory file system (`/vsimem/`) and the zip archives in
it, and `listUrl` provides remote listings. WebAssembly has no local file system (local paths fail)
and no request signing: tar archives, local files, signed S3 requests and writes to object stores
are available in the native CLI, Rust and Python only. `/vsimem/` files carry no dates, so
`vsiSync` compares content when an in-memory endpoint lacks a timestamp. In browsers, a store must allow the
page's origin (CORS) for `listUrl`. Its optional `depth` must be a finite, non-negative
integer; omit it (or pass `null`) for unlimited depth. Strings and `Infinity` are rejected.

HTML index responses use a readable byte stream, a 4 KiB sniff prefix and a 4 MiB body
limit, matching the native path. Binary/ordinary web content is refused; custom `fetch`
implementations must return a standard `Response`. Object-store XML pagination is unchanged.

VSI listing bindings return structured flat entries. Nested tree presentation (`--tree`)
is currently available through the CLI; JSON serialization flags apply to CLI output.

`dataset.stacItem("https://example.com/scene.tif", {datetime: "2024-06-01T10:30:00Z"})` returns the
STAC 1.1 Item of an open raster at that location. Options: `id`, `datetime`,
`startDatetime`, `endDatetime`, `collection`, `collectionUrl`, `properties`, `aSrs`, `withProj`, `withRaster`,
`withEo`, `extensions`, `assetName`, `assetHref`, `assetMediaType`, `assetRoles`, `stats`, `densifyGeom` and
`geomPrecision`, as for [`terrio stac raster`](cli.md#stac-raster). A COG's media type is given only as
that of a GeoTIFF: set `assetMediaType` for the `cloud-optimized` profile.
`openPoints(bytes, name).stacItem(location, options)` returns the item of a point cloud, as
[`terrio stac pointcloud`](cli.md#stac-pointcloud) does, with `withPointcloud` and `withClassification`
in place of `withRaster` and `withEo`.

`validateCog(bytes, {profile: "gdal", fullCheck: true})` checks uploaded TIFF
structure without decoding pixels and returns `is_valid`, `errors`, `warnings`,
`ifd_offsets`, `data_offsets`, `overview_factors`, `structural_metadata` and
`layout_notes`. The default profile is `rio-cogeo`; `gdal` selects GDAL 3.13
rules with full leader/trailer, row-order and interleaved-mask checks enabled
for uploaded bytes unless `fullCheck: false` is supplied. External sidecars
are unavailable for a standalone byte buffer.

### Seek-optimized ZIP archives

```javascript
terrio.sozipCreate(["/vsimem/roads.gpkg", "/vsimem/dem.tif"], "/vsimem/data.zip",
  { junkPaths: true, enable: "yes", chunkSize: 65536 });
terrio.sozipList("/vsimem/data.zip");
terrio.sozipValidate("/vsimem/data.zip");
terrio.sozipOptimize("/vsimem/data.zip", "/vsimem/optimized.zip");
```

These synchronous functions operate on uploaded `/vsimem/` files in WebAssembly.
Creation and optimization return `added`, `seek_optimized` and `bytes` counts;
validation returns `valid`, `sozip_files`, `messages` and `errors`. See the
[supported options and limitations](cli.md#vsi-sozip).

### Dataset file management

`datasetFiles(path, {format})` returns the owned file set. `datasetCopy(source,
destination, {format, overwrite, allowExternalReferences})` and `datasetRename(...)` return affected paths
and copied bytes. `datasetDelete(pathOrArray, {format})` preflights the whole batch
and returns one report per input. These APIs manage `/vsimem/` datasets; archive
members may be copied out. HTTP/cloud mutation is unavailable in WebAssembly.
VRT references stay in the source directory tree by default; enable
`allowExternalReferences` only for trusted external assets. VRT deletion preserves
referenced rasters. Reports contain `recovery_files`; leftovers indicate a committed
operation whose staged cleanup needs attention. The CLI file-management section documents
companion discovery, overwrite, staging and recovery behavior shared by these APIs; see
[`dataset-copy`](cli.md#dataset-copy-dataset-rename-dataset-delete-dataset-files).

`parquetCreateMetadata(inputs, output, {overwrite: false})` creates a metadata-only Parquet
file from an array of uploaded `/vsimem/` partition paths. It returns `files`, `row_groups`,
`rows`, `bytes` and `omitted_metadata_keys`. Read the resulting bytes with `vsiRead(output)`.
Schemas and CRS must agree; GeoParquet bounds/types are merged and Arrow schema metadata
is regenerated. Direct and referenced input partitions are protected from overwrite.
See [CLI supported scope](cli.md#parquet-metadata-files); no data pages are validated.

### GeoPackage maintenance

`gpkgRepack(path)` compacts an uploaded `/vsimem/` GeoPackage in place and returns
`bytes_before`, `bytes_after`, `page_size`, `pages_before` and `pages_after`.
`gpkgRepackBytes(bytes)` returns a compacted `Uint8Array` copy of a self-contained image.
Read the in-memory result with `vsiRead(path)`. Encoded records, indexes, rowids and schema SQL
are retained. See [supported scope](cli.md#geopackage-repacking).

`importInterlisGpkg(bytes, epsg, models, ili2db)` imports INTERLIS 2.3 (XTF) bytes, up to 256 MiB, and returns
`{ data, report }`: the bytes of a GeoPackage with its relations, and the counts of what was
written and left unrelated. `models` is an object of `.ili` file names to `Uint8Array`s that types
the columns. `ili2db` set to `true` writes the [layout of ili2gpkg](cli.md#the-layout-of-ili2gpkg). See
[INTERLIS import](cli.md#interlis-import).

### GeoPackage stored tables

```javascript
const db = new terrio.GpkgTables(gpkgBytes, { maxRows: 1_000_000 });
console.log(db.encoding, db.tables().map((t) => [t.name, t.kind]));
for (const { rowid, values } of Iterator.from(db.rows("gpkg_contents"))) {
  console.log(rowid, values); // null, BigInt (integers), number (reals), string, Uint8Array
}
const fromPath = terrio.GpkgTables.openPath("/vsimem/data.gpkg");
```

`GpkgTables` reads the stored tables of a GeoPackage or any SQLite database apart from its
vector layers, catalog and extension tables included. `tables()` returns `{name, kind, columns,
rowidColumn, sql}` for each; `rows(table)` returns a `StoredRows` iterator that reads the table as
it is iterated, `{rowid, values}` for each row with each value in its SQLite storage class: an
integer is a `BigInt` and a real a number, so they stay apart. Options (`maxRows`,
`maxRecordBytes`, `maxRowBytes`, `maxTotalBytes`, `maxSchemaBytes`) bound the reads; going past
one throws. See [the policies and limits](cli.md#geopackage-stored-tables).

## GeoPackage validation

```javascript
const report = terrio.validateGpkg(gpkgBytes, { fullCheck: true, strict: false });
terrio.vsiWrite("/vsimem/data.gpkg", gpkgBytes);
const fromPath = terrio.validateGpkgPath("/vsimem/data.gpkg", { unicodeCase: false });
```

Both functions return `valid`, `complete`, `version`, `errors`, `warnings` and
`unsupported_checks`. WebAssembly path inputs use `/vsimem/`; the bytes API accepts
uploaded images directly. See the [supported rules and limitations](cli.md#geopackage-validation).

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
# needs js/node_modules and js/pkg-node (the full module and cog/): install and build them as docs/benchmarks.md says
python scripts/perf_matrix.py run --format geotiff --js  # terrio-js/cog and terrio-js against geotiff.js and GDAL, in the matrix
# --js-web adds the threads and memory64 builds, from the package node js/build.mjs builds in js/pkg
node js/crs/build.mjs                     # the npm package terrio-crs in js/pkg-crs (docs/crs.md)
node --test js/tests/crs-package.test.mjs
```

To build one module with only the scientific formats, see
[Scientific WASM builds](scientific-wasm-build.md).

## OGC API Features

`await openOapif(url, options)` drives the shared Rust paging/schema reader over
`fetch` and returns a vector Dataset:

```javascript
const lakes = await terrio.openOapif(
  "https://demo.pygeoapi.io/master/collections/lakes",
  { pageSize: 3, maxFeatures: 4 },
);
const geojson = lakes.toGeoJSON();
lakes.free();
```

Options are `layers`, `bbox`, `pageSize`, `maxFeatures`, `skipFeatures`,
`datetime`, `crs`, `preferredCrs`, `serverFeatureAxisOrder`, `ignoreSchema`,
`maxVectorBytes` and `maxPages`. Optional `headers` and `fetch` support an
authenticated same-origin service. `Accept` is reserved for the reader's
JSON/GeoJSON content negotiation; omit it from caller-supplied headers. Other
headers, including authentication headers, are forwarded. Browsers require
server CORS permission.
Fetch redirects are refused because browsers can conceal redirect destinations;
open the canonical service URL. Response streams are bounded before allocation,
and links must stay on the original origin. Native CLI/Python follow
same-origin redirects. Native reads also retry HTTP 429, 500, 502, 503 and 504
responses with backoff; `openOapif` does not retry, so a transient error status
fails the read. Supply a retrying `fetch` when a service is unreliable. See the
[CLI section](cli.md#ogc-api-features) for shared schema and CRS rules.

Signed numeric source IDs, or string IDs that conflict with a source `id`
property, are preserved in `_oapif_id` text (with an extra leading underscore
if that field already exists); generated unsigned FIDs then follow row order.

## Raster declaration budgets

Use configuration scopes to refuse inputs that declare more work than a service accepts.
The limits apply to byte opens, lazy constructors and source datasets opened while the scope is
active, including WASM's in-memory codecs. With no scope, both limits are unset.

```js
terrio.pushConfig({ TERRIO_MAX_DECLARED_BYTES: "268435456", TERRIO_MAX_BANDS: "64" });
try {
  const dataset = terrio.open(bytes, "upload.tif");
  const band = dataset.readBand(1);
} finally {
  terrio.popConfig();
}
```

Values are positive integer strings; `null` unsets an option within a scope. Scopes nest and
`popConfig()` restores the preceding values. A scope belongs to the module's calling thread
and is shared by calls on that thread; avoid overlapping scopes across asynchronous tasks.
The byte limit counts width × height × bands × sample bytes, with both components of complex
samples included; the band limit counts a complex band once. A refusal names the limit.
