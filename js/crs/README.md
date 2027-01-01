# terrio-crs

Coordinate reference systems and transformations in WebAssembly, for browsers and Node.js: the
CRS engine of [terrio](https://terrio.dev) alone, in pure Rust, without PROJ or GDAL. The module
carries the EPSG (v13.108), ESRI and IAU_2015 registries, reads WKT 1, WKT 2, PROJ strings and
PROJJSON, and selects datum operations as PROJ 9.9.1 does. It is about 5 MB (2 MB gzipped).

```sh
npm install terrio-crs
```

```js
import init, { transformPoints, describeCrs, listCrs } from "terrio-crs";

await init(); // in Node.js: await init({ module_or_path: fs.readFileSync(wasmPath) })

// x (longitude) first, as GDAL's traditional GIS order.
const [xs, ys] = transformPoints([-105.0], [40.0], "EPSG:4326", "EPSG:32613");
// Float64Array [500000], Float64Array [4427757.218...]

describeCrs("EPSG:32613").name; // "WGS 84 / UTM zone 13N"
listCrs("australian albers")[0]; // { authority: "EPSG", code: 3577, name: "GDA94 / Australian Albers", ... }
```

In Node.js the module is `node_modules/terrio-crs/terrio_crs_bg.wasm`
(`require.resolve("terrio-crs/terrio_crs_bg.wasm")`). Bundlers that follow
`new URL("terrio_crs_bg.wasm", import.meta.url)` (Vite, webpack 5, Parcel) ship it as an asset.

## Functions

| Function | Result |
| --- | --- |
| `transformPoints(xs, ys, src, dst, zs?, options?)` | `[xs, ys]`, or `[xs, ys, zs]` when `zs` are given, as `Float64Array`s |
| `operationAt(x, y, src, dst, z?, options?)` | `{ name, accuracy, grids, ballpark }`, or `undefined` on one datum |
| `bestOperationGridsAt(x, y, src, dst, z?, options?)` | `[{ name, url, direct_download, open_license, available, optional }]` |
| `bestOperationGrids3dAt(x, y, src, dst, z?, options?)` | As `bestOperationGridsAt`, including geoid models for 3D transforms |
| `describeCrs(crs)` | `{ epsg, esri, authority, name, geographic, geocentric, wkt }` |
| `listCrs(text?, options?)` | The registry's CRSs matching `text`, for searchable CRS pickers |
| `crsToProjjson(crs)` | PROJJSON v0.7 |
| `crsToProj4(crs)` | The PROJ string PROJ 9.9.1 writes, or `undefined` |
| `crsToProj4Gdal(crs)` | The PROJ string GDAL 3.13.3 writes (`+towgs84`, `+geoidgrids`), or `undefined` |
| `crsToWkt1Strict(crs)` | WKT 1 without GDAL's `EXTENSION["PROJ4", ...]`, for a `.prj` file, or `undefined` |
| `crsEquals(a, b, ignoreAxisOrder?)` | Whether `a` and `b` describe the same CRS (GDAL 3.12.1 `OSRIsSameEx`) |
| `registerGrid(name, bytes)` | Makes a datum shift or geoid grid available to transformations |
| `takeWarnings()` | The warnings recorded since the last call |
| `version()`, `epsgVersion()` | The package's version; the EPSG registry's |

A CRS is `EPSG:4326`, `ESRI:54009`, `IAU_2015:49900`, a compound `EPSG:4326+5773`, an OGC URN or
URL, a WKT definition, a PROJ string or PROJJSON. The functions have the names, arguments and
results of those of [terrio-js](https://www.npmjs.com/package/terrio-js), which also reads and
writes rasters, vectors and point clouds; this package is the one to load when coordinates and
CRSs are all a page needs.

`transformPoints` and `operationAt` options: `sCoordEpoch` and `tCoordEpoch` (the coordinate
epochs of time-dependent transformations, as decimal years), `allowBallpark`, `onlyBest` and
`promoteTo3d`, as GDAL's coordinate transformation options (`bestOperationGridsAt` and
`bestOperationGrids3dAt` accept the same options object and ignore `allowBallpark` and `onlyBest`
so missing grids are still listed). `listCrs` options: `authority`, `kind` and
`includeDeprecated`.

## The catalog without WebAssembly: `crs.json`

The package also holds the catalog as plain JSON, for a CRS picker or a lookup that needs no
transformation and so no module: `crs.json`, the 14,222 CRSs of the three registries as
`listCrs(undefined, { includeDeprecated: true })` returns them, in order of authority and code.

```js
import catalog from "terrio-crs/crs.json" with { type: "json" };
// in a page without a bundler: await (await fetch("node_modules/terrio-crs/crs.json")).json()

const current = catalog.filter((crs) => !crs.deprecated);
const utm33 = catalog.find((crs) => crs.authority === "EPSG" && crs.code === 32633);
// { authority: "EPSG", code: 32633, name: "WGS 84 / UTM zone 33N", kind: "projected",
//   deprecated: false, replaced_by: [], area_name: "Between 12°E and 18°E, ...",
//   bounds: [12, 0, 18, 84], projection_method: "Transverse Mercator", celestial_body: "Earth" }
```

`kind` is `geographic_2d`, `geographic_3d`, `geocentric`, `projected`, `vertical`, `compound` or
`other`; `bounds` is `[west, south, east, north]` in degrees, west greater than east across the
antimeridian; `replaced_by` holds the codes that replace a deprecated EPSG CRS. The file is
4.8 MB (0.50 MB gzipped, 0.19 MB with Brotli). It names and describes the CRSs; their definitions
(WKT, PROJ strings, PROJJSON) come from the module.

## Datum grids

The module fetches nothing. A transformation that PROJ runs through a grid (NAD27 to NAD83, a
geoid model) uses the grid once its bytes are registered, and otherwise falls back as GDAL does
without the grid, with a warning that names it:

```js
import { bestOperationGridsAt, registerGrid, takeWarnings, transformPoints } from "terrio-crs";

transformPoints([-100], [40], "EPSG:4267", "EPSG:4269");
takeWarnings(); // ["best coordinate operation needs a missing grid (us_noaa_nadcon5_nad27_nad83_1986_conus.tif); ..."]

for (let round = 0; round < 3; round++) {
  const missing = bestOperationGridsAt(-100, 40, "EPSG:4267", "EPSG:4269").filter((g) => !g.available);
  if (missing.length === 0) break;
  for (const g of missing) {
    if (!g.url) throw new Error(`missing grid without download URL: ${g.name}`);
    const grid = await fetch(g.url);
    if (!grid.ok) throw new Error(`cannot download ${g.name}: HTTP ${grid.status}`);
    registerGrid(g.name, new Uint8Array(await grid.arrayBuffer()));
  }
}
transformPoints([-100], [40], "EPSG:4267", "EPSG:4269"); // -100.000405598, 40.000005802, as PROJ 9.9.0
takeWarnings(); // []
```

NTv2 (`.gsb`), GTX and PROJ's GeoTIFF grids are read. Pass `onlyBest: true` to throw rather than
fall back.

## Scope

The projection methods, datum operations and known differences from PROJ and GDAL are documented
in [terrio's CRS guide](https://terrio.dev/crs/). The Rust crate is
[terrio-crs](https://crates.io/crates/terrio-crs) on crates.io.

## License

MIT. `NOTICE` lists the projects whose algorithms and data the engine adapts (PROJ, GDAL, the
EPSG dataset), and `LICENSE-THIRD-PARTY.md` the licenses of the Rust crates in the module.
