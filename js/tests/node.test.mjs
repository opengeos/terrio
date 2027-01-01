// Tests of the WebAssembly build in Node.js. Build it with
// `wasm-pack build js --target nodejs --out-dir pkg-node --out-name terrio`, then run
// `node --test js/tests/node.test.mjs`. Tests on real files run when TERRIO_TEST_DATA names the
// directory filled by scripts/fetch_test_data.sh, and compare band statistics with those GDAL
// computed (the .aux.xml files).

import assert from "node:assert/strict";
import { existsSync, readFileSync } from "node:fs";
import { createRequire } from "node:module";
import { join } from "node:path";
import { test } from "node:test";
import { runInNewContext } from "node:vm";
import { crc32 } from "node:zlib";

const require = createRequire(import.meta.url);
// TERRIO_JS_LOAD: the npm package's `load.js` (js/pkg, built by js/build.mjs), whose module the
// tests run on instead, the threaded one in Node.js (TERRIO_THREADS threads, 4 by default), or
// with TERRIO_MEMORY64=1 the memory64 one.
const terrio = process.env.TERRIO_JS_LOAD
  ? await (await import(new URL(process.env.TERRIO_JS_LOAD, import.meta.url).href)).load({
      threads: Number(process.env.TERRIO_THREADS ?? 4),
      memory64: process.env.TERRIO_MEMORY64 === "1",
      // The memory64 module was asked for: no other module stands in for it.
      onFallback: (e) => {
        if (process.env.TERRIO_MEMORY64 === "1") throw new Error(`memory64 was requested: ${e}`);
      },
    })
  : require(process.env.TERRIO_JS_PKG ?? "../pkg-node/terrio.js");
const DATA = process.env.TERRIO_TEST_DATA;

// The lighter build (`terrio-js/core`) leaves formats out: the tests that need them are skipped
// there (TERRIO_JS_PKG=../pkg-node/core/terrio.js runs the tests on it).
const { build: BUILD, features: BUILT } = terrio.features();
/** `false` when the module has these cargo features, otherwise why a test is skipped. */
function needs(...features) {
  const missing = features.filter((f) => !BUILT.includes(f));
  return missing.length > 0 && `${BUILD} is built without ${missing.join(", ")}`;
}

const SQUARES = {
  type: "FeatureCollection",
  features: [
    {
      type: "Feature",
      properties: { name: "west", value: 3 },
      geometry: { type: "Polygon", coordinates: [[[0, 0], [10, 0], [10, 10], [0, 10], [0, 0]]] },
    },
    {
      type: "Feature",
      properties: { name: "east", value: 7 },
      geometry: { type: "Polygon", coordinates: [[[20, 0], [30, 0], [30, 10], [20, 10], [20, 0]]] },
    },
  ],
};

test("periodicLongitude: false keeps bilinear inside a full-turn source's stored columns", () => {
  // Each pixel holds its centre longitude: -179.5 and 179.5 meet at the stored edge.
  const values = Float64Array.from({length: 360 * 180}, (_, i) => (i % 360) - 179.5);
  const source = terrio.rasterFromArray(values, 360, 180, [-180, 1, 0, 90, 0, -1], "EPSG:4326");
  const options = {tSrs: "+proj=longlat +datum=WGS84 +lon_0=180", te: [-10.5, 58, 10.5, 60], ts: [21, 2], ot: "Float64"};
  const turn = (d) => Math.abs((((d + 180) % 360) + 360) % 360 - 180);
  const nearest = terrio.warp(source, {...options, resampling: "near"}).readBand(1);
  const worst = (extra, difference) => {
    const out = terrio.warp(source, {...options, resampling: "bilinear", ...extra}).readBand(1);
    return Math.max(...Array.from(out, (v, i) => difference(v - nearest[i])));
  };
  assert.ok(worst({}, turn) > 90, "the periodic default blends the two edge columns");
  // The plain difference: a value from the other stored edge would be 359 away.
  assert.ok(worst({periodicLongitude: false}, Math.abs) <= 1);
});

test("warp and reprojected toBytes keep metadata items; copyMetadata: false leaves them out", () => {
  const plain = terrio.rasterFromArray(new Float64Array(64).fill(1), 8, 8, [10, 0.01, 0, 47, 0, -0.01], "EPSG:4326");
  const source = terrio.open(plain.toBytes("items.tif", {metadata: {SENSOR: "ETM"}}), "items.tif");
  const sensor = (d) => Object.fromEntries(d.info().metadata).SENSOR;
  assert.equal(sensor(terrio.warp(source, {tSrs: "EPSG:3857"})), "ETM");
  assert.equal(sensor(terrio.warp(source, {tSrs: "EPSG:3857", copyMetadata: false})), undefined);
  assert.equal(sensor(terrio.open(source.toBytes("out.tif", {tSrs: "EPSG:3857"}), "out.tif")), "ETM");
});

test("wider-source area footprints use two nonduplicated placements", () => {
  const values = Float64Array.from({length: 3610}, (_, i) => ({0: 2, 1: 4, 359: 8, 360: 1000})[i % 361] ?? 1);
  const source = terrio.rasterFromArray(values, 361, 10, [-180.5, 1, 0, 10, 0, -1], "EPSG:4326");
  const ones = terrio.rasterFromArray(new Float64Array(3610).fill(1), 361, 10, [-180.5, 1, 0, 10, 0, -1], "EPSG:4326");
  for (const gridInvariant of [true, false]) {
    const options = {tSrs: "+proj=longlat +datum=WGS84 +lon_0=180", ts: [1, 1], ot: "Float64", gridInvariant};
    assert.ok(Math.abs(terrio.warp(ones, {...options, te: [-1, 0, 1, 10], resampling: "sum"}).readBand(1)[0] - 20) < 1e-9);
    for (const [resampling, expected] of [["sum", 100], ["average", 4], ["rms", Math.sqrt(20.8)], ["min", 2], ["max", 8], ["mode", 2], ["med", 4], ["q1", 2], ["q3", 8]]) {
      const value = terrio.warp(source, {...options, te: [-1, 0, 1.5, 10], resampling}).readBand(1)[0];
      assert.ok(Math.abs(value - expected) < 1e-9, `${gridInvariant}, ${resampling}: ${value} != ${expected}`);
    }
  }
});

test("wider-source mode ties retain source-column order", () => {
  const values = new Float64Array(361).fill(-999);
  values[358] = 8;
  values[1] = 2;
  const source = terrio.rasterFromArray(values, 361, 1, [-180.5, 1, 0, 1, 0, -1], "EPSG:4326", -999);
  for (const gridInvariant of [true, false]) {
    const output = terrio.warp(source, {tSrs: "+proj=longlat +datum=WGS84 +lon_0=180",
      te: [-2, 0, 1, 1], ts: [1, 1], resampling: "mode", gridInvariant, ot: "Float64", dstNodata: -999});
    assert.equal(output.readBand(1)[0], 2);
  }
});

test("multi-turn source area windows include the complete preferred placement", () => {
  for (const width of [721, 1081]) {
    const source = terrio.rasterFromArray(Float64Array.from({length: width * 10}, (_, i) => i % width),
      width, 10, [-180.5, 1, 0, 10, 0, -1], "EPSG:4326");
    for (const gridInvariant of [true, false]) for (const [resampling, expected] of [["sum", 7200], ["average", 360]]) {
      const output = terrio.warp(source, {tSrs: "+proj=longlat +datum=WGS84 +lon_0=180",
        te: [-1, 0, 1, 10], ts: [1, 1], resampling, gridInvariant, ot: "Float64"});
      assert.ok(Math.abs(output.readBand(1)[0] - expected) < 1e-9);
    }
  }
});

test("version", () => {
  assert.match(terrio.version(), /^\d+\.\d+\.\d+/);
});

test("the module's build and its formats", () => {
  assert.ok(["flatgeobuf", "sqlite", "tiles", "lzma", "lerc", "jxl", "webp", "crs-fallback", "vector-ops"].every((f) => BUILT.includes(f)), BUILT.join());
  if (BUILD === "terrio-js/threads") assert.ok(terrio.features().threads > 1, "the thread pool is started");
  assert.ok(terrio.features().memory > 0);
  if (BUILD !== "terrio-js/core") {
    assert.ok(["jp2", "netcdf-hdf5", "parquet", "pointcloud", "zarr"].every((f) => BUILT.includes(f)), BUILT.join());
  } else {
    assert.equal(BUILD, "terrio-js/core");
    // The formats left out say which module has them.
    const xyz = { x: new Float64Array(1), y: new Float64Array(1), z: new Float64Array(1) };
    assert.throws(() => terrio.pointsFromArrays(xyz), /terrio-js\/core leaves it out, the full module \(terrio-js\) has it/);
    assert.throws(() => terrio.fromGeoJSON(SQUARES).toArrowIPC(), /without the `parquet` feature/);
    const tif = terrio.rasterFromArray(new Uint8Array(4), 2, 2, [0, 1, 0, 2, 0, -1]);
    assert.throws(() => tif.toBytes("x.jp2"), /without the `jp2` feature/);
  }
});

test("the block cache's size is set, read back and cleared", () => {
  const original = terrio.blockCacheMax();
  try {
    terrio.setBlockCacheMax(8 << 20);
    assert.equal(terrio.blockCacheMax(), 8 << 20);
    for (const bad of [-1, NaN, Infinity, 1.5, Number.MAX_SAFE_INTEGER + 2]) {
      assert.throws(() => terrio.setBlockCacheMax(bad), /setBlockCacheMax/, String(bad));
    }
    assert.equal(terrio.blockCacheMax(), 8 << 20);
    const data = new Int16Array(64 * 64).map((_, i) => i % 1000);
    const bytes = terrio.rasterFromArray(data, 64, 64, [0, 1, 0, 64, 0, -1], "EPSG:32610").toBytes("c.tif", { compress: "DEFLATE", tileSize: 16 });
    const window = [10, 10, 30, 20];
    const reads = [];
    for (const size of [8 << 20, 0]) {
      terrio.setBlockCacheMax(size);
      terrio.clearBlockCache();
      const ds = terrio.open(bytes, "c.tif");
      reads.push([...ds.readBand(1, window)], [...ds.readBand(1, window)]);
    }
    assert.equal(terrio.blockCacheMax(), 0);
    for (const r of reads) assert.deepEqual(r, reads[0]);
    assert.equal(reads[0].length, 30 * 20);
  } finally {
    terrio.setBlockCacheMax(original);
    terrio.clearBlockCache();
  }
});

test("raster info includes the interior pole in geographic bounds", () => {
  for (const [crs, pole] of [["EPSG:3413", 90], ["EPSG:3995", 90], ["EPSG:3031", -90], ["EPSG:3976", -90]]) {
    const ds = terrio.rasterFromArray(new Uint8Array(4), 2, 2, [-1e6, 1e6, 0, 1e6, 0, -1e6], crs, 255);
    const bounds = ds.info().wgs84_extent;
    assert.equal(bounds[0], -180);
    assert.equal(bounds[2], 180);
    assert.equal(bounds[pole > 0 ? 3 : 1], pole);
    ds.free();
  }
});

test("rasterFromArray declares nodata only when given", () => {
  const data = new Float32Array([NaN, -9999]);
  const args = [data, 2, 1, [0, 1, 0, 1, 0, -1], "EPSG:4326"];
  for (const ds of [terrio.rasterFromArray(...args), terrio.rasterFromArray(...args, undefined), terrio.rasterFromArray(...args, null)]) {
    for (const raster of [ds, terrio.open(ds.toBytes("x.tif"), "x.tif")]) {
      assert.equal(raster.nodata, undefined);
      assert.deepEqual([...raster.readBand(1)], [NaN, -9999]);
    }
  }
});

test("an Esri ASCII grid has a NODATA_value only when the raster declares one", () => {
  const args = [new Float32Array([-9999, 1]), 2, 1, [0, 1, 0, 1, 0, -1], undefined];
  for (const [nodata, line] of [[undefined, false], [-9999, true], [NaN, true]]) {
    const bytes = terrio.rasterFromArray(...args, nodata).toBytes("x.asc");
    assert.equal(new TextDecoder().decode(bytes).includes("NODATA_value"), line, String(nodata));
    assert.equal(terrio.open(bytes, "x.asc").nodata, nodata);
  }
});

test("Float32 nodata is the nearest Float32, in memory and in an Esri ASCII grid", () => {
  const valid = (raster) => raster.info(true).bands[0].statistics.valid_count;
  for (const nodata of [0.1, -9999.9, -3.4028235e38, NaN]) {
    const raster = terrio.rasterFromArray(new Float32Array([nodata, 1]), 2, 1, [0, 1, 0, 1, 0, -1], undefined, nodata);
    assert.equal(raster.nodata, Math.fround(nodata));
    assert.equal(valid(raster), 1, String(nodata));
    assert.equal(valid(terrio.open(raster.toBytes("x.asc"), "x.asc")), 1, `${nodata} in x.asc`);
  }
});

test("rasterFromArray drops nodata the data type cannot hold, with a warning", () => {
  const gt = [0, 1, 0, 1, 0, -1];
  const cases = [[Uint8Array, -9999], [Uint8Array, 256], [Uint8Array, 1.5], [Uint8Array, NaN], [Float32Array, 1e40]];
  for (const [Type, nodata] of cases) {
    const label = `${Type.name} nodata=${nodata}`;
    terrio.takeWarnings();
    const ds = terrio.rasterFromArray(new Type([1, 2]), 2, 1, gt, "EPSG:4326", nodata);
    const warnings = Array.from(terrio.takeWarnings());
    assert.equal(warnings.length, 1, label);
    assert.match(warnings[0], /cannot be held by \S+ pixels/, label);
    assert.equal(ds.nodata, undefined, label);
    assert.equal(terrio.open(ds.toBytes("x.tif"), "x.tif").nodata, undefined, label);
  }
  terrio.takeWarnings();
  const kept = terrio.rasterFromArray(new Uint8Array([1, 255]), 2, 1, gt, "EPSG:4326", 255);
  assert.deepEqual(Array.from(terrio.takeWarnings()), []);
  assert.equal(kept.nodata, 255);
});

test("raster from array, to GeoTIFF bytes and back", () => {
  const data = new Int16Array(2 * 3 * 4).map((_, i) => i - 5);
  const ds = terrio.rasterFromArray(data, 4, 3, [500000, 30, 0, 4100000, 0, -30], "EPSG:32610", -9999);
  assert.equal(ds.kind, "raster");
  assert.equal(ds.count, 2);
  const tif = ds.toBytes("out.tif");
  assert.deepEqual([...tif.slice(0, 4)], [0x49, 0x49, 0x2a, 0x00]);
  const back = terrio.open(tif, "out.tif");
  assert.equal(back.width, 4);
  assert.equal(back.height, 3);
  assert.equal(back.dtype, "int16");
  assert.equal(back.nodata, -9999);
  assert.equal(back.crs, "EPSG:32610");
  assert.deepEqual([...back.transform], [500000, 30, 0, 4100000, 0, -30]);
  const band2 = back.readBand(2);
  assert.ok(band2 instanceof Int16Array);
  assert.deepEqual([...band2], [...data.slice(12)]);
  assert.deepEqual([...back.readBand(1, [1, 1, 2, 2])], [0, 1, 4, 5]);
  const info = back.info(true);
  assert.deepEqual(info.size, [4, 3]);
  assert.equal(info.bands[0].statistics.min, -5);
  // Compressed and tiled, and as a COG.
  for (const options of [{ compress: "DEFLATE", tileSize: 16 }, { compress: "ZSTD" }, { format: "COG" }]) {
    const again = terrio.open(back.toBytes("c.tif", options), "c.tif");
    assert.deepEqual([...again.readBand(2)], [...band2]);
  }
  // Windows and bands, written as an ASCII grid.
  const asc = new TextDecoder().decode(back.toBytes("w.asc", { srcwin: [0, 0, 2, 2], bands: [1] }));
  assert.match(asc, /ncols\s+2/);
});

test("supplied COG overviews are written as they are, with metadata items", () => {
  // 70 x 50 pixels; overviews at gdaladdo's ceil sizes, values no resampling gives.
  const base = terrio.rasterFromArray(Float32Array.from({ length: 70 * 50 }, (_, i) => i % 97), 70, 50,
    [500000, 10, 0, 4100000, 0, -10], "EPSG:32610");
  const sizes = [[35, 25], [18, 13], [9, 7]];
  const overviewData = sizes.map(([width, height], level) =>
    ({ width, height, data: Float32Array.from({ length: width * height }, (_, i) => (level + 1) * 1000 + (i % 13)) }));
  const bytes = base.toBytes("s.tif", { format: "COG", compress: "DEFLATE", tileSize: 16, overviewData, metadata: { SOURCE: "supplied" } });
  const back = terrio.open(bytes, "s.tif");
  assert.deepEqual(back.overviews, sizes);
  for (const [i, level] of overviewData.entries()) assert.deepEqual([...back.readBand(1, undefined, i)], [...level.data]);
  assert.equal(Object.fromEntries(back.info().metadata).SOURCE, "supplied");
  // Each level smaller than the one before it, of the raster's type; not with factors.
  assert.throws(() => base.toBytes("s.tif", { format: "COG", overviewData: [{ width: 70, height: 50, data: new Float32Array(3500) }] }), /smaller/);
  assert.throws(() => base.toBytes("s.tif", { format: "COG", overviewData: [{ width: 35, height: 25, data: new Uint8Array(875) }] }), /bands and data type/);
  assert.throws(() => base.toBytes("s.tif", { overviews: [2], overviewData }), /factors/);
  // Dimensions whose product overflows (65536 * 65536 on wasm32), past the exact integers or
  // with no pixels are refused with an ordinary Error, and the module still works afterwards.
  for (const [width, height, data] of [
    [65536, 65536, new Float32Array(1)],
    [2 ** 53, 1, new Float32Array(1)],
    [1e300, 1, new Float32Array(1)],
    [Infinity, 1, new Float32Array(1)],
    [35, 25, new Float32Array(0)],
  ]) {
    assert.throws(() => base.toBytes("s.tif", { format: "COG", overviewData: [{ width, height, data }] }),
      (e) => e instanceof Error && /overviewData\[0\]/.test(e.message), `${width} x ${height}`);
  }
  const again = terrio.open(base.toBytes("s.tif", { format: "COG", compress: "DEFLATE", tileSize: 16, overviewData }), "s.tif");
  assert.deepEqual(again.overviews, sizes);
});

test("a COG written from a GeoTIFF with overviews copies them, as GDAL's COG driver does", () => {
  const base = terrio.rasterFromArray(Float32Array.from({ length: 70 * 50 }, (_, i) => (i * 7) % 97), 70, 50,
    [500000, 10, 0, 4100000, 0, -10], "EPSG:32610");
  // Factors 3 and 9 are not the halvings a COG computes.
  const source = terrio.open(base.toBytes("g.tif", { overviews: [3, 9], overviewResampling: "average", tileSize: 16 }), "g.tif");
  assert.deepEqual(source.overviews, [[24, 17], [8, 6]]);
  const copied = terrio.open(source.toBytes("c.tif", { format: "COG", compress: "DEFLATE", tileSize: 16 }), "c.tif");
  assert.deepEqual(copied.overviews, source.overviews);
  for (const i of [0, 1]) assert.deepEqual([...copied.readBand(1, undefined, i)], [...source.readBand(1, undefined, i)]);
  const computed = source.toBytes("c.tif", { format: "COG", tileSize: 16, creationOptions: { OVERVIEWS: "IGNORE_EXISTING" } });
  assert.deepEqual(terrio.open(computed, "c.tif").overviews, [[35, 25], [17, 12], [8, 6]]);
  assert.throws(() => source.toBytes("c.tif", { format: "COG", creationOptions: { OVERVIEWS: "SOMETIMES" } }), /OVERVIEWS/);
  // A masked source's own mask is not mistaken for a caller-supplied mask option, so
  // FORCE_USE_EXISTING with OVERVIEW_COUNT=0 succeeds and writes no overviews.
  const masked = terrio.open(readFileSync(new URL("../../crates/terrio/tests/data/cog_copy/mask_after_overviews.tif", import.meta.url)), "m.tif");
  const zeroOvr = terrio.open(masked.toBytes("c.tif", { format: "COG", creationOptions: { OVERVIEWS: "FORCE_USE_EXISTING", OVERVIEW_COUNT: "0" } }), "c.tif");
  assert.deepEqual(zeroOvr.overviews, []);
});

test("whole-raster toBytes keeps source items before explicit overrides and domain filtering", () => {
  const base = terrio.rasterFromArray(new Float32Array(70 * 50), 70, 50, [0, 1, 0, 50, 0, -1], "EPSG:4326");
  const source = terrio.open(base.toBytes("seed.tif", { metadata: { A: "1", B: "old" } }), "seed.tif");
  for (const creationOptions of [{ COPY_SRC_MDD: "YES" }, { SRC_MDD: "_DEFAULT_" }]) {
    const bytes = source.toBytes("whole.tif", { format: "COG", creationOptions, metadata: { B: "2" } });
    const items = Object.fromEntries(terrio.open(bytes, "whole.tif").info().metadata);
    assert.equal(items.A, "1");
    assert.equal(items.B, "2");
  }
  const filtered = source.toBytes("filtered.tif", { format: "COG", creationOptions: { COPY_SRC_MDD: "NO" }, metadata: { B: "2" } });
  const items = Object.fromEntries(terrio.open(filtered, "filtered.tif").info().metadata);
  assert.equal(items.A, undefined);
  assert.equal(items.B, "2");
  const cropped = source.toBytes("crop.tif", { srcwin: [0, 0, 10, 10], metadata: { B: "2" } });
  const cropItems = Object.fromEntries(terrio.open(cropped, "crop.tif").info().metadata);
  assert.equal(cropItems.A, undefined);
  assert.equal(cropItems.B, "2");
});

test("BIGTIFF creation options take GDAL's values: only YES makes a small raster a BigTIFF", () => {
  const base = terrio.rasterFromArray(new Float32Array(70 * 50).map((_, i) => i), 70, 50, [0, 1, 0, 50, 0, -1], "EPSG:4326");
  for (const format of ["GTiff", "COG"]) {
    for (const [BIGTIFF, version] of [["YES", 43], ["NO", 42], ["IF_NEEDED", 42], ["if_safer", 42]]) {
      const bytes = base.toBytes("b.tif", { format, compress: "DEFLATE", creationOptions: { BIGTIFF } });
      assert.equal(bytes[2] | (bytes[3] << 8), version, `${format} BIGTIFF=${BIGTIFF}`);
      assert.deepEqual(terrio.open(bytes, "b.tif").readBand(1), base.readBand(1));
    }
    assert.throws(() => base.toBytes("b.tif", { format, creationOptions: { BIGTIFF: "SOMETIMES" } }), /BIGTIFF/);
  }
});

test("Zstandard GeoTIFFs with predictors, decoded without the C library", () => {
  // Tiled and in strips, interleaved bands, the horizontal and floating-point predictors.
  const ints = new Int16Array(3 * 70 * 50).map((_, i) => ((i * 37) % 2001) - 1000);
  const floats = new Float32Array(70 * 50).map((_, i) => Math.sin(i / 7) * 1000 + i / 3);
  const cases = [
    [terrio.rasterFromArray(ints, 70, 50, [0, 1, 0, 50, 0, -1], "EPSG:4326"), "2", { tileSize: 16 }],
    [terrio.rasterFromArray(ints, 70, 50, [0, 1, 0, 50, 0, -1], "EPSG:4326"), "2", { creationOptions: { INTERLEAVE: "PIXEL" } }],
    [terrio.rasterFromArray(floats, 70, 50, [0, 1, 0, 50, 0, -1], "EPSG:4326"), "3", { tileSize: 32 }],
  ];
  for (const [ds, predictor, extra] of cases) {
    const options = { ...extra, compress: "ZSTD", creationOptions: { ...extra.creationOptions, PREDICTOR: predictor } };
    const back = terrio.open(ds.toBytes("z.tif", options), "z.tif");
    for (let b = 1; b <= ds.count; b++) {
      assert.deepEqual([...back.readBand(b)], [...ds.readBand(b)], `predictor ${predictor}, band ${b}`);
    }
  }
});

test("JPEG 2000 to bytes and back", { skip: needs("jp2") }, () => {
  // Int16 with a nodata value: the JP2 file and its .aux.xml sidecar, zipped, as GDAL keeps it.
  const dem = new Int16Array(40 * 30).map((_, i) => ((i * 37) % 3000) - 1500);
  const ds = terrio.rasterFromArray(dem, 40, 30, [500000, 10, 0, 4100000, 0, -10], "EPSG:32611", -1500);
  const zipped = ds.toBytes("dem.jp2");
  assert.deepEqual([...zipped.slice(0, 2)], [0x50, 0x4b]);
  const back = terrio.open(zipped, "dem.zip");
  assert.equal(back.dtype, "int16");
  assert.equal(back.nodata, -1500);
  assert.equal(back.crs, "EPSG:32611");
  assert.deepEqual([...back.transform], [500000, 10, 0, 4100000, 0, -10]);
  assert.deepEqual([...back.readBand(1)], [...dem]);
  // RGB bytes, without nodata: the JP2 file alone, recognized by its signature.
  const rgb = new Uint8Array(3 * 64 * 48).map((_, i) => (i * 7) % 256);
  const jp2 = terrio.rasterFromArray(rgb, 64, 48, [10, 0.001, 0, 50, 0, -0.001], "EPSG:4326").toBytes("rgb.jp2");
  assert.deepEqual([...jp2.slice(4, 8)], [0x6a, 0x50, 0x20, 0x20]);
  const img = terrio.open(jp2, "rgb");
  assert.equal(img.count, 3);
  assert.equal(img.crs, "EPSG:4326");
  assert.deepEqual([...img.readBand(3)], [...rgb.slice(2 * 64 * 48)]);
  assert.throws(() => terrio.rasterFromArray(new Float32Array(4), 2, 2, [0, 1, 0, 2, 0, -1]).toBytes("f.jp2"), /8- and 16-bit integers/);
});

test("geometries as WKT, bounds or arrays read as GeoJSON does", () => {
  const square = { type: "Polygon", coordinates: [[[0, 0], [2, 0], [2, 2], [0, 2], [0, 0]]] };
  const geometries = (v) => terrio.fromGeoJSON(v).toGeoJSON().features.map((f) => f.geometry);
  const expected = geometries(square);
  assert.deepEqual(geometries("POLYGON ((0 0, 2 0, 2 2, 0 2, 0 0))"), expected);
  assert.deepEqual(geometries([0, 0, 2, 2]), expected);
  assert.deepEqual(geometries([square, { type: "Feature", properties: {}, geometry: square }]), [...expected, ...expected]);
  terrio.takeWarnings();
  const across = terrio.fromGeoJSON([170, 0, -170, 2]).toGeoJSON().features[0].geometry;
  assert.equal(across.type, "MultiPolygon");
  assert.ok(terrio.takeWarnings().some((w) => w.includes("antimeridian")));
  assert.throws(() => terrio.fromGeoJSON("POLYGON ((0 0, 1 0"), /neither an existing file nor valid geometries/);
});

test("vector layers as Arrow IPC streams, and back", { skip: needs("parquet") }, () => {
  const ds = terrio.fromGeoJSON(SQUARES, "squares");
  for (const options of [undefined, { geometryEncoding: "geoarrow" }, { geometryEncoding: "geoarrow", coordinates: "interleaved" }]) {
    const bytes = ds.toArrowIPC(0, options);
    // An IPC stream starts with a continuation marker.
    assert.deepEqual([...bytes.slice(0, 4)], [255, 255, 255, 255]);
    const back = terrio.fromArrowIPC(bytes, "squares");
    assert.equal(back.crs, "EPSG:4326");
    const fc = back.toGeoJSON();
    assert.equal(fc.features.length, 2);
    assert.deepEqual(fc.features[1].properties, { name: "east", value: 7 });
    assert.deepEqual(fc.features[1].geometry.coordinates[0][2], [30, 10]);
  }
  assert.throws(() => ds.toArrowIPC(0, { geometryEncoding: "nope" }), /unknown geometry encoding/);
});

test("GeoParquet ZSTD is written with zrip and read back", { skip: needs("parquet") }, () => {
  const fc = { type: "FeatureCollection", features: [] };
  for (let i = 0; i < 50; i++) {
    fc.features.push({ type: "Feature", properties: { n: i, name: `p${i % 5}` }, geometry: { type: "Point", coordinates: [i * 0.5, -i * 0.25] } });
  }
  const ds = terrio.fromGeoJSON(fc, "pts");
  const frames = (bytes) => {
    let n = 0;
    for (let i = 0; i + 3 < bytes.length; i++) n += bytes[i] === 0x28 && bytes[i + 1] === 0xb5 && bytes[i + 2] === 0x2f && bytes[i + 3] === 0xfd;
    return n;
  };
  const plain = ds.toBytes("pts.parquet", { creationOptions: { COMPRESSION: "NONE", ROW_GROUP_SIZE: "16" } });
  assert.equal(frames(plain), 0);
  const opened = terrio.open(plain, "pts.parquet");
  const expected = opened.toGeoJSON();
  opened.free();
  // Levels inside and outside zrip's -7 to 4, the default (9) included.
  for (const level of [undefined, "1", "-10"]) {
    const creationOptions = { COMPRESSION: "ZSTD", ROW_GROUP_SIZE: "16", ...(level && { COMPRESSION_LEVEL: level }) };
    const bytes = ds.toBytes("pts.parquet", { creationOptions });
    // Every chunk of the 4 row groups' 3 columns (n, name, geometry) holds a compressed
    // page; the plain file, with no frame, shows the data itself holds no stray magic.
    assert.ok(frames(bytes) >= 12, `level ${level}: ${frames(bytes)} frames`);
    const back = terrio.open(bytes, "pts.parquet");
    assert.deepEqual(back.toGeoJSON(), expected);
    back.free();
  }
  ds.free();
});

test("CityJSON late root type retains vertical XYZ and unknown CRS", () => {
  const doc = {
    vertices: [[10, 20, 30], [10, 21, 30], [10, 21, 31]],
    CityObjects: { house: {
      type: "Building", attributes: { note: "a".repeat(20000) },
      geometry: [{ type: "MultiSurface", lod: "2", boundaries: [[[0, 1, 2]]] }],
    } },
    type: "CityJSON", version: "2.0",
    transform: { scale: [1, 1, 1], translate: [0, 0, 0] },
  };
  const ds = terrio.open(new TextEncoder().encode(JSON.stringify(doc)), "late.json");
  const fc = ds.toGeoJSON();
  assert.equal(fc.features.length, 1);
  assert.equal(fc.features[0].properties.city_id, "house");
  assert.deepEqual(fc.features[0].geometry.coordinates[0].slice(0, 3), doc.vertices);
  ds.free();
});

test("toGeoJSON returns every geometry type, heights, holes and null geometries", () => {
  const geometries = [
    { type: "Point", coordinates: [1, 2] },
    { type: "Point", coordinates: [1, 2, 3] },
    { type: "LineString", coordinates: [[0, 0], [1, 1, 5]] },
    { type: "Polygon", coordinates: [[[0, 0], [4, 0], [4, 4], [0, 0]], [[1, 1], [2, 1], [2, 2], [1, 1]]] },
    { type: "MultiPoint", coordinates: [[0, 0], [1, 1]] },
    { type: "MultiLineString", coordinates: [[[0, 0], [1, 1]], [[2, 2], [3, 3]]] },
    { type: "MultiPolygon", coordinates: [[[[0, 0], [1, 0], [1, 1], [0, 0]]], [[[5, 5], [6, 5], [6, 6], [5, 5]]]] },
    { type: "GeometryCollection", geometries: [{ type: "Point", coordinates: [9, 9] }, { type: "LineString", coordinates: [[0, 0], [1, 1]] }] },
    null,
  ];
  const ds = terrio.fromGeoJSON({ type: "FeatureCollection", features: geometries.map((geometry, i) => ({ type: "Feature", properties: { i }, geometry })) });
  const fc = ds.toGeoJSON();
  // In a list where only some positions have a height, the others get NaN.
  geometries[2] = { type: "LineString", coordinates: [[0, 0, NaN], [1, 1, 5]] };
  assert.deepStrictEqual(fc.features.map((f) => f.geometry), geometries);
  assert.deepStrictEqual(fc.features.map((f) => f.properties.i), geometries.map((_, i) => i));
  ds.free();
  // Coordinates also end a chunk, at 8 MB of numbers: 3 lines of 300,000 positions cross one.
  const lines = [0, 1, 2].map((i) => ({ type: "LineString", coordinates: Array.from({ length: 300000 }, (_, k) => [i, k]) }));
  const long = terrio.fromGeoJSON({ type: "FeatureCollection", features: lines.map((geometry, i) => ({ type: "Feature", properties: { i }, geometry })) });
  assert.deepStrictEqual(long.toGeoJSON().features.map((f) => f.geometry), lines);
  long.free();
});

test("toGeoJSON escapes control characters and keeps feature order across parse chunks", () => {
  // The text is parsed in chunks of about 8 MB: the long second feature ends one.
  const props = [{ s: "a\u0001b\u001f\"q\"", n: 1.5 }, { s: "x".repeat(9 << 20), n: 2 }, { s: "last", n: -3 }];
  const ds = terrio.fromGeoJSON({
    type: "FeatureCollection",
    features: props.map((p, i) => ({ type: "Feature", properties: p, geometry: { type: "Polygon", coordinates: [[[i, 0], [i + 1, 0], [i, 1], [i, 0]]] } })),
  });
  const fc = ds.toGeoJSON();
  assert.equal(fc.type, "FeatureCollection");
  assert.deepEqual(fc.features.map((f) => f.properties), props);
  assert.deepEqual(fc.features[2].geometry, { type: "Polygon", coordinates: [[[2, 0], [3, 0], [2, 1], [2, 0]]] });
  ds.free();
});

test("CityGML 3.0 reads vertical XYZ with object identity and CRS", () => {
  const xml = `<CityModel xmlns="http://www.opengis.net/citygml/3.0" xmlns:g="http://www.opengis.net/gml/3.2" xmlns:b="http://www.opengis.net/citygml/building/3.0">
    <cityObjectMember><b:Building g:id="house"><b:function>office</b:function><b:function>retail</b:function><b:lod2MultiSurface><g:MultiSurface srsName="EPSG:32632" srsDimension="3"><g:surfaceMember><g:Polygon><g:exterior><g:LinearRing><g:posList>10 20 30 10 21 30 10 21 31 10 20 30</g:posList></g:LinearRing></g:exterior></g:Polygon></g:surfaceMember></g:MultiSurface></b:lod2MultiSurface></b:Building></cityObjectMember></CityModel>`;
  const ds = terrio.open(new TextEncoder().encode(xml), "model.gml");
  const features = ds.toGeoJSON().features;
  assert.equal(features.length, 1);
  assert.equal(features[0].properties.city_id, "house");
  assert.equal(features[0].properties.lod, "2");
  assert.deepEqual(JSON.parse(features[0].properties.attributes).function, ["office", "retail"]);
  assert.deepEqual(features[0].geometry.coordinates[0].slice(0, 3), [[10, 20, 30], [10, 21, 30], [10, 21, 31]]);
  ds.free();
});

test("CityJSON skips degenerate faces without shifting semantics", () => {
  const doc = {
    type: "CityJSON", version: "2.0", vertices: [[10, 0, 0], [10, 1, 0], [10, 1, 1]],
    transform: { scale: [1, 1, 1], translate: [0, 0, 0] },
    CityObjects: { house: { type: "Building", geometry: [{ type: "MultiSurface", lod: "2.2",
      boundaries: [[[0, 0, 0]], [[0, 1, 2]]],
      semantics: { surfaces: [{ type: "GroundSurface" }, { type: "WallSurface" }], values: [0, 1] },
    }] } },
  };
  const bytes = () => new TextEncoder().encode(JSON.stringify(doc));
  const ds = terrio.open(bytes(), "tile.city.json");
  const features = ds.toGeoJSON().features;
  assert.equal(features.length, 1);
  assert.equal(features[0].properties.skipped_rings, 1);
  assert.equal(features[0].properties.skipped_faces, 1);
  assert.equal(JSON.parse(features[0].properties.surface_semantics).type, "WallSurface");
  ds.free();
  delete doc.transform;
  assert.throws(() => terrio.open(bytes(), "missing.city.json"), /transform/);
});

test("CityJSON writer selects 1.1 and 2.0 and preserves vertical face classification", () => {
  const doc = {type:"CityJSON", version:"2.0", transform:{scale:[1,1,1],translate:[0,0,0]},
    metadata:{referenceSystem:"https://www.opengis.net/def/crs/EPSG/0/7415"},
    vertices:[[10,0,0],[10,10,0],[10,10,10],[10,0,10]],
    CityObjects:{house:{type:"Building",attributes:{name:"house"},geometry:[{type:"MultiSurface",lod:"2.2",boundaries:[[[0,1,2,3]]],semantics:{surfaces:[{type:"WallSurface"}],values:[0]}}]}}};
  const source=terrio.open(new TextEncoder().encode(JSON.stringify(doc)),"source.city.json");
  for (const version of ["1.1","2.0"]) {
    const bytes=source.toBytes("output.city.json",{cityjsonVersion:version});
    const output=JSON.parse(new TextDecoder().decode(bytes));
    assert.equal(output.version,version);
    assert.equal(output.CityObjects.house.geometry[0].type,"MultiSurface");
    const restored=terrio.open(bytes,"output.city.json");
    const f=restored.toGeoJSON().features[0];
    assert.deepEqual(f.geometry.coordinates[0].slice(0,4),doc.vertices);
    assert.equal(JSON.parse(f.properties.surface_semantics).type,"WallSurface");
    restored.free();
  }
  assert.throws(()=>source.toBytes("wrong.geojson",{cityjsonVersion:"2.0"}),/applies to CityJSON/);
  assert.throws(()=>source.toBytes("wrong.city.json",{cityjsonVersion:"3.0"}),/version must be/);
  source.free();
});

test("CityGML writer selects both native versions and retains flat XYZ metadata", () => {
  const doc={type:"CityJSON",version:"2.0",transform:{scale:[1,1,1],translate:[0,0,0]},
    metadata:{referenceSystem:"https://www.opengis.net/def/crs/EPSG/0/7415"},
    vertices:[[10,0,0],[10,1,0],[10,1,1]],CityObjects:{house:{type:"Building",attributes:{label:"A & B",nested:[1,true]},
      geometry:[{type:"MultiSurface",lod:"2.2",boundaries:[[[0,1,2]]],semantics:{surfaces:[{type:"WallSurface",finish:"brick"}],values:[0]}}]}}};
  const source=terrio.open(new TextEncoder().encode(JSON.stringify(doc)),"source.city.json");
  for(const version of ["2.0","3.0"]) {
    const bytes=source.toBytes("output.citygml",{citygmlVersion:version});
    assert.match(new TextDecoder().decode(bytes),new RegExp(`citygml/${version}`));
    const restored=terrio.open(bytes,"output.citygml");
    const face=restored.toGeoJSON().features.find(f=>f.geometry);
    assert.deepEqual(face.geometry.coordinates[0].slice(0,3),doc.vertices);
    assert.equal(face.properties.city_id,"house");
    assert.equal(face.properties.lod,"2.2");
    assert.deepEqual(JSON.parse(face.properties.attributes),doc.CityObjects.house.attributes);
    assert.deepEqual(JSON.parse(face.properties.surface_semantics),{type:"WallSurface",finish:"brick"});
    restored.free();
  }
  assert.throws(()=>source.toBytes("wrong.geojson",{citygmlVersion:"2.0"}),/applies to CityGML/);
  assert.throws(()=>source.toBytes("wrong.citygml",{citygmlVersion:"1.0"}),/version must be/);
  source.free();
});

test("GML names retained CRSs and CSV reports missing CRS metadata", () => {
  const point = {type: "Feature", properties: {id: 1}, geometry: {type: "Point", coordinates: [12, 34]}};
  for (const definition of ["EPSG:32615", "ESRI:102003", "IAU_2015:49900", 'LOCAL_CS["site grid",UNIT["metre",1]]']) {
    const source = terrio.fromGeoJSON({type: "FeatureCollection", features: [point]}, "points", definition);
    try {
      if (definition.startsWith("LOCAL_CS")) {
        assert.throws(() => source.toBytes("points.gml"), /GML cannot name/);
      } else {
        const bytes = source.toBytes("points.gml");
        const [authority, code] = definition.split(":");
        assert.ok(new TextDecoder().decode(bytes).includes(`srsName="urn:ogc:def:crs:${authority}::${code}"`));
        const back = terrio.open(bytes, "points.gml");
        try {
          assert.equal(back.crs, definition);
          assert.deepEqual(back.toGeoJSON().features[0].geometry.coordinates, [12, 34]);
        } finally { back.free(); }
      }
      terrio.takeWarnings();
      source.toBytes("points.csv");
      const warnings = Array.from(terrio.takeWarnings());
      assert.equal(warnings.filter(message => message.includes("CSV does not store this layer's CRS")).length, 1);
    } finally { source.free(); }
  }
});

test("vector toBytes takes layer creation options as --lco does", () => {
  const features = [[1.5, 2.5, "a"], [3, 4, "b"]].map(([x, y, name]) => ({
    type: "Feature", properties: {name}, geometry: {type: "Point", coordinates: [x, y]},
  }));
  const source = terrio.fromGeoJSON({type: "FeatureCollection", features}, "points", "EPSG:4326");
  try {
    const text = (options) => new TextDecoder().decode(source.toBytes("points.csv", {creationOptions: options}));
    assert.deepEqual(text({GEOMETRY: "AS_XY", SEPARATOR: "SEMICOLON"}).trim().split(/\r?\n/), ["X;Y;name", "1.5;2.5;a", "3;4;b"]);
    assert.equal(text({GEOMETRY: "NONE"}).split(/\r?\n/)[0], "name");
    const geojson = JSON.parse(new TextDecoder().decode(source.toBytes("points.geojson", {creationOptions: {ID_FIELD: "name"}})));
    assert.deepEqual(geojson.features.map(f => f.id), ["a", "b"]);
    assert.throws(() => source.toBytes("points.csv", {creationOptions: {NO_SUCH_OPTION: "1"}}), /unknown layer creation option 'NO_SUCH_OPTION'/);
    assert.throws(() => source.toBytes("points.csv", {creationOptions: {GEOMETRY: "AS_XY", geometry: "AS_WKT"}}), /duplicate layer creation option/);
    assert.throws(() => source.toBytes("points.geojson", {creationOptions: {ID_FIELD: null}}), /creation option 'ID_FIELD' is null/);
    assert.throws(() => source.toBytes("points.csv", {compress: "DEFLATE"}), /apply to rasters/);
  } finally { source.free(); }
});

test("GML projected authority axes keep GIS XY through byte reads and writes", () => {
  // GDAL 3.12.1: authority identifiers use N-E for EPSG:6708 and latitude-longitude for EPSG:4326.
  for (const [code, authority, xy] of [
    [6708, [4823832.72, 561996.39], [561996.39, 4823832.72]],
    [7792, [561996.39, 4823832.72], [561996.39, 4823832.72]],
    [4326, [43.56, 12.24], [12.24, 43.56]],
  ]) {
    for (const [name, position] of [
      [`urn:ogc:def:crs:EPSG::${code}`, authority],
      [`urn:x-ogc:def:crs:EPSG:${code}`, authority],
      [`http://www.opengis.net/def/crs/EPSG/0/${code}`, authority],
      [`http://www.opengis.net/gml/srs/epsg.xml#${code}`, xy],
      [`EPSG:${code}`, xy],
    ]) {
      const xml = `<FeatureCollection><featureMember><p><geom><Point srsName="${name}" srsDimension="3"><pos>${position.join(" ")} 7</pos></Point></geom></p></featureMember></FeatureCollection>`;
      const source = terrio.open(new TextEncoder().encode(xml), "input.gml");
      const expected = [...xy, 7];
      assert.deepEqual(source.toGeoJSON().features[0].geometry.coordinates, expected, name);
      const bytes = source.toBytes("output.gml");
      // Native and WASM byte output both contain the standalone XML document.
      assert.match(new TextDecoder().decode(bytes), /^<\?xml/);
      const restored = terrio.open(bytes, "output.gml");
      assert.deepEqual(restored.toGeoJSON().features[0].geometry.coordinates, expected, name);
      restored.free();
      source.free();
    }
  }
});

test("GML open options swap axes and keep attribute text", () => {
  // GDAL 3.12.1 with the same options swaps a URN's northing-first EPSG:2180 coordinates under
  // AUTO and YES, and keeps them under NO; ALWAYS_STRING keeps 0025 and 0.1500 as written.
  const xml = new TextEncoder().encode(
    `<FeatureCollection xmlns:gml="http://www.opengis.net/gml/3.2"><featureMember><p gml:id="p.1"><n>0025</n><a>0.1500</a><geom><gml:Point srsName="urn:ogc:def:crs:EPSG::2180"><gml:pos>520000.5 640000.25</gml:pos></gml:Point></geom></p></featureMember></FeatureCollection>`,
  );
  const read = (openOptions) => {
    const ds = terrio.openVector(xml, "parcels.gml", { openOptions });
    const feature = ds.toGeoJSON().features[0];
    ds.free();
    return feature;
  };
  assert.deepEqual(read({}).geometry.coordinates, [640000.25, 520000.5]);
  assert.deepEqual(read({ SWAP_COORDINATES: "YES" }).geometry.coordinates, [640000.25, 520000.5]);
  assert.deepEqual(read({ SWAP_COORDINATES: "NO" }).geometry.coordinates, [520000.5, 640000.25]);
  assert.deepEqual(read({ INVERT_AXIS_ORDER_IF_LAT_LONG: "NO" }).geometry.coordinates, [520000.5, 640000.25]);
  assert.equal(read({}).properties.a, 0.15);
  const text = read({ GML_FIELDTYPES: "ALWAYS_STRING" }).properties;
  assert.equal(text.n, "0025");
  assert.equal(text.a, "0.1500");
  assert.throws(() => read({ SWAP_COORDINATES: "SOMETIMES" }), /SWAP_COORDINATES/);
  // This build reads no files and has no HTTP client: an XSD location cannot be read.
  assert.throws(() => read({ XSD: "parcels.xsd" }), /XSD/);
});

test("vector document kinds are checked before creating empty layers", () => {
  const encode = (text) => new TextEncoder().encode(text);
  for (const name of ["wrong.kml", "wrong.gpx"]) {
    for (const text of ["<html/>", "<svg/>", ""]) {
      assert.throws(() => terrio.open(encode(text), name), /invalid document/);
    }
  }
  for (const text of ['{"type":"FeatureCollection","features":[]}', '{"hello":"world"}', "null"]) {
    assert.throws(() => terrio.open(encode(text), "wrong.geojsonl"), /GeoJSONSeq.*invalid document/);
  }
  for (const [name, text, count] of [
    ["empty.gpx", '<gpx version="1.1"/>', 5],
    ["empty.geojsonl", "", 1],
  ]) {
    const ds = terrio.open(encode(text), name);
    assert.equal(ds.layerNames().length, count);
    ds.free();
  }
  // The JS wrapper still requires a selected layer when a valid KML has no layers.
  assert.throws(() => terrio.open(encode("<kml><Document/></kml>"), "empty.kml"), /no layer named/);
  const record = '{"type":"Feature","properties":{"n":1},"geometry":null}';
  const ds = terrio.open(encode(`${record}\n{"type":"Point","coordinates":[10,46]}\n`), "valid.geojsonl");
  assert.equal(ds.toGeoJSON().features.length, 2);
  ds.free();
  assert.throws(() => terrio.open(encode(`${record}\n{"hello":"world"}\n`), "later.geojsonl"), /GeoJSONSeq/);
});

test("OSM document kinds distinguish empty data from missing headers", { skip: needs("osm") }, () => {
  for (const name of ["wrong.osm", "wrong.osm.pbf"]) {
    for (const text of ["<html/>", "<gpx/>", ""]) {
      assert.throws(() => terrio.open(new TextEncoder().encode(text), name));
    }
  }
  const ds = terrio.open(new TextEncoder().encode('<osm version="0.6"/>'), "empty.osm");
  assert.equal(ds.layerNames().length, 5);
  ds.free();
});

test("vector from GeoJSON, to other formats and back", () => {
  const ds = terrio.fromGeoJSON(SQUARES, "squares");
  assert.equal(ds.kind, "vector");
  assert.deepEqual(ds.layerNames(), ["squares"]);
  for (const name of ["squares.fgb", "squares.geojson", "squares.kml", "squares.gml"]) {
    const bytes = ds.toBytes(name);
    const back = terrio.open(bytes, name);
    const fc = back.toGeoJSON();
    assert.equal(fc.type, "FeatureCollection", name);
    assert.equal(fc.features.length, 2, name);
    // FlatGeobuf orders features along its spatial index, as GDAL writes it.
    // KML keeps the name as the placemark's Name, as GDAL's LIBKML driver does.
    const east = fc.features.find((f) => (f.properties.name ?? f.properties.Name) === "east");
    assert.deepEqual(east.geometry.coordinates[0][2], [30, 10], name);
  }
  const filtered = terrio.open(ds.toBytes("f.fgb", { where: "value > 5", select: ["name"] }), "f.fgb");
  const fc = filtered.toGeoJSON(0);
  assert.equal(fc.features.length, 1);
  assert.deepEqual(fc.features[0].properties, { name: "east" });
  const info = filtered.info();
  assert.equal(info.layers[0].feature_count, 1);
  // nlt: "NONE" drops the geometry, as ogr2ogr -nlt NONE: a CSV without a WKT column.
  const table = new TextDecoder().decode(ds.toBytes("t.csv", { where: "value > 5", select: ["name"], nlt: "NONE" }));
  assert.equal(table, "name\neast\n");
  assert.throws(() => ds.toBytes("t.csv", { nlt: "NOTHING" }), /unknown geometry type/);
});

test("STAC items read as GDAL reads STAC GeoJSON", () => {
  const item = {
    type: "Feature",
    stac_version: "1.0.0",
    stac_extensions: ["https://stac-extensions.github.io/projection/v1.1.0/schema.json"],
    id: "S2B_13TDE_20230705_0_L2A",
    collection: "sentinel-2-l2a",
    properties: { datetime: "2023-07-05T18:03:00Z", "eo:cloud_cover": 0.5, "proj:epsg": 32613 },
    geometry: { type: "Polygon", coordinates: [[[-106, 39.6], [-104.9, 39.6], [-104.9, 40.6], [-106, 39.6]]] },
    links: [],
    assets: { red: { href: "B04.tif", type: "image/tiff; application=geotiff", roles: ["data"] } },
  };
  const ds = terrio.open(new TextEncoder().encode(JSON.stringify(item)), "item.json");
  const props = ds.toGeoJSON().features[0].properties;
  assert.equal(props.id, "S2B_13TDE_20230705_0_L2A");
  assert.equal(props["eo:cloud_cover"], 0.5);
  assert.equal(props.stac_version, "1.0.0");
  assert.equal(props.collection, "sentinel-2-l2a");
  assert.equal(props["assets.red.href"], "B04.tif");
});

test("PMTiles and MBTiles: rasters by window, vector tiles as layers", () => {
  // A 512 x 256 RGB raster on the tiles of zoom level 11 (EPSG:3857).
  const MAX_GM = 20037508.342789244;
  const res = (2 * MAX_GM) / 256 / 2048;
  const transform = [-MAX_GM + 1000 * 256 * res, res, 0, MAX_GM - 700 * 256 * res, 0, -res];
  const data = new Uint8Array(3 * 256 * 512).map((_, i) => i % 251);
  const ds = terrio.rasterFromArray(data, 512, 256, transform, "EPSG:3857");
  for (const name of ["rgb.pmtiles", "rgb.mbtiles"]) {
    const back = terrio.open(ds.toBytes(name), name);
    assert.equal(back.kind, "raster", name);
    assert.equal(back.width, 512);
    assert.equal(back.height, 256);
    assert.equal(back.crs, "EPSG:3857");
    assert.deepEqual(back.overviews, [[256, 128]]);
    const win = back.readBand(2, [10, 20, 4, 1]);
    assert.ok(win instanceof Uint8Array);
    assert.deepEqual([...win], [...data.slice(256 * 512 + 20 * 512 + 10, 256 * 512 + 20 * 512 + 14)], name);
  }
  const places = terrio.fromGeoJSON(SQUARES, "squares");
  for (const name of ["sq.pmtiles", "sq.mbtiles"]) {
    const back = terrio.open(places.toBytes(name, { maxzoom: 3 }), name);
    assert.equal(back.kind, "vector", name);
    assert.deepEqual(back.layerNames(), ["squares"]);
    const fc = back.toGeoJSON();
    assert.equal(fc.features.length, 2, name);
    assert.deepEqual(fc.features.map((f) => f.properties.name).sort(), ["east", "west"]);
  }
});

test("listCrs lists the registry CRSs", () => {
  for (const text of ["Albers", "3577", "EPSG:3577", "gda94 albers"]) {
    assert.ok(terrio.listCrs(text).some((e) => e.authority === "EPSG" && e.code === 3577), text);
  }
  const [albers] = terrio.listCrs("EPSG:3577");
  assert.equal(albers.name, "GDA94 / Australian Albers");
  assert.equal(albers.kind, "projected");
  assert.equal(albers.deprecated, false);
  assert.deepEqual(albers.replaced_by, []);
  assert.deepEqual(albers.bounds, [112.85, -43.7, 153.69, -9.86]);
  assert.equal(albers.projection_method, "Albers Equal Area");
  assert.match(albers.area_name, /^Australia - Australian Capital Territory/);
  const geographic = terrio.listCrs(undefined, { authority: "EPSG", kind: ["geographic_2d"] });
  assert.ok(geographic.length > 600 && geographic.every((e) => e.kind === "geographic_2d" && !e.deprecated));
  assert.deepEqual(terrio.listCrs("EPSG:3785"), []);
  const [pseudo] = terrio.listCrs("EPSG:3785", { includeDeprecated: true });
  assert.equal(pseudo.deprecated, true);
  assert.deepEqual(pseudo.replaced_by, [3857]);
  const both = terrio.listCrs("albers", { authority: ["epsg", "ESRI"] });
  assert.deepEqual([...new Set(both.map((e) => e.authority))].sort(), ["EPSG", "ESRI"]);
  assert.ok(terrio.listCrs(undefined, { authority: "IAU_2015" }).every((e) => e.authority === "IAU_2015"));
  assert.throws(() => terrio.listCrs(undefined, { authority: "OGC" }), /unknown CRS authority/);
  assert.throws(() => terrio.listCrs(undefined, { kind: "geographic" }), /unknown CRS kind/);
  assert.throws(() => terrio.listCrs(undefined, { authorty: "EPSG" }), /unknown field/);
  assert.throws(() => terrio.listCrs(undefined, { includeDeprecated: "yes" }), /invalid type/);
  assert.equal(terrio.describeCrs(`${albers.authority}:${albers.code}`).epsg, 3577);
});

test("operationAt and bestOperationGridsAt inspect CRS operations", () => {
  assert.deepStrictEqual(terrio.operationAt(110, 35, "EPSG:4610", "EPSG:4326"), {
    name: "Ballpark geographic offset from Xian 1980 to WGS 84",
    accuracy: null,
    grids: [],
    ballpark: true,
  });
  assert.strictEqual(terrio.operationAt(10, 45, "EPSG:4326", "EPSG:3857"), undefined);
  assert.strictEqual(
    terrio.bestOperationGridsAt(-100, 40, "EPSG:4267", "EPSG:4326")[0].name,
    "us_noaa_conus.tif"
  );
  assert.strictEqual(
    terrio.bestOperationGrids3dAt(10, 50, "EPSG:4979", "EPSG:4326+5773", 100)[0].name,
    "us_nga_egm96_15.tif"
  );
  terrio.takeWarnings();
});

test("polar inverses refuse non-finite coordinates", () => {
  for (const code of [3413, 3995, 3411, 32661, 3031, 3976, 3412, 32761, 2985]) {
    const crs = `EPSG:${code}`;
    for (const [x, y] of [[Infinity, Infinity], [Infinity, 0], [-Infinity, Infinity], [0, -Infinity], [NaN, NaN]]) {
      assert.throws(() => terrio.transformPoints([x], [y], crs, "EPSG:4326"), undefined, `${crs}: ${x}, ${y}`);
    }
  }
});

test("finite polar kilometre inputs preserve direction through normalization", () => {
  const [xs, ys] = terrio.transformPoints([1e306], [2e306], "+proj=stere +lat_0=90 +R=6371000 +units=km", "+proj=longlat +R=6371000");
  assert.ok(Math.abs(xs[0] - Math.atan2(1, -2) * 180 / Math.PI) < 1e-12);
  assert.ok(Math.abs(ys[0] + 90) < 1e-12);
});

test("KMZ selection names are unique across all linked documents", () => {
  for (const [fixture, names] of [
    ["cross_document_names.kmz", ["roads (2)", "roads", "roads (3)", "roads (4)"]],
    ["case_variant_names.kmz", ["Roads (2)", "Roads", "roads (3)", "ROADS (4)"]],
  ]) {
    const bytes = readFileSync(new URL(`../../crates/terrio/tests/data/kmz/${fixture}`, import.meta.url));
    const ds = terrio.open(bytes, "source.kmz");
    try {
      assert.deepEqual(ds.layerNames(), names);
      names.forEach((name, i) => {
        const feature = ds.toGeoJSON(name).features[0];
        assert.deepEqual(feature.geometry.coordinates, [i+1,46]);
        assert.equal(feature.properties.Name, `point ${i+1}`);
      });
    } finally { ds.free(); }
  }
});

test("ZIP archives with duplicate member names are refused", () => {
  const bytes = readFileSync(new URL("../../crates/terrio/tests/data/zip/duplicate_members.zip", import.meta.url));
  assert.throws(() => terrio.open(bytes, "vector.zip"), /several entries with the same name/);
});

test("compound CRS URNs preserve both components and GML XYZ", () => {
  // GDAL 3.13.3: two horizontal axes followed by the vertical axis.
  for (const [h, v, position, xy] of [[2154,5720,[652000,6862000],[652000,6862000]], [4269,5713,[52,4],[4,52]]]) {
    const name = `urn:ogc:def:crs,crs:EPSG::${h},crs:EPSG::${v}`;
    const crs = JSON.parse(terrio.crsToProjjson(name));
    assert.equal(crs.type, "CompoundCRS");
    assert.deepEqual(crs.components.map(c => c.id.code), [h,v]);
    assert.deepEqual(crs.components.map(c => c.coordinate_system.axis.length), [2,1]);
    const xml = `<FeatureCollection><featureMember><p><geom><Point srsName="${name}" srsDimension="3"><pos>${position.join(" ")} 35</pos></Point></geom></p></featureMember></FeatureCollection>`;
    const ds = terrio.open(new TextEncoder().encode(xml), "point.gml");
    try {
      assert.equal(JSON.parse(terrio.crsToProjjson(ds.crs)).type, "CompoundCRS");
      assert.deepEqual(ds.toGeoJSON().features[0].geometry.coordinates, [...xy,35]);
    } finally { ds.free(); }
  }
  for (const name of ["not EPSG:4326", "urn:ogc:def:crs,crs:IGNF::LAMB93,crs:EPSG::5720", "EPSG:4979+5720",
    "EPSG:4326.0:3857", "urn:ogc:def:crs:EPSG:4326:3857junk", "https://www.opengis.net/def/crs/EPSG/4326/3857junk"]) {
    assert.throws(() => terrio.describeCrs(name), /coordinate reference system:/);
  }
  const bad = `<FeatureCollection><featureMember><p><geom><Point srsName="urn:ogc:def:crs,crs:IGNF::LAMB93,crs:EPSG::5720"><pos>1 2</pos></Point></geom></p></featureMember></FeatureCollection>`;
  assert.throws(() => terrio.open(new TextEncoder().encode(bad), "point.gml"), /coordinate reference system:/);
});

test("CRS transforms", () => {
  const [xs, ys] = terrio.transformPoints([0, 180], [0, 0], "EPSG:4326", "EPSG:3857");
  assert.ok(xs instanceof Float64Array);
  assert.ok(Math.abs(xs[1] - 20037508.342789244) < 1e-6);
  assert.ok(Math.abs(ys[0]) < 1e-6);
  const crs = terrio.describeCrs("EPSG:32633");
  assert.equal(crs.epsg, 32633);
  assert.equal(JSON.parse(terrio.crsToProjjson("EPSG:32633")).conversion.name, "UTM zone 33N");
  assert.throws(() => terrio.crsToProjjson("+proj=longlat +lon_0=10 +datum=WGS84"), /lon_0/);
  // PROJ 9.9.0's projinfo -o PROJ.
  assert.equal(terrio.crsToProj4("EPSG:32633"), "+proj=utm +zone=33 +datum=WGS84 +units=m +no_defs +type=crs");
  // GDAL 3.13.3's ExportToProj4 (PROJ 9.9.0, network off): GDAL's +towgs84, none with several
  // transformations to WGS 84 (EPSG:27700), none for an engineering CRS.
  assert.equal(
    terrio.crsToProj4Gdal("EPSG:31467"),
    "+proj=tmerc +lat_0=0 +lon_0=9 +k=1 +x_0=3500000 +y_0=0 +ellps=bessel +towgs84=598.1,73.7,418.2,0.202,0.045,-2.455,6.7 +units=m +no_defs",
  );
  assert.equal(
    terrio.crsToProj4Gdal("EPSG:27700"),
    "+proj=tmerc +lat_0=49 +lon_0=-2 +k=0.9996012717 +x_0=400000 +y_0=-100000 +ellps=airy +units=m +no_defs",
  );
  assert.equal(terrio.crsToProj4Gdal('LOCAL_CS["Engineering",LOCAL_DATUM["site",0],UNIT["metre",1],AXIS["X",EAST],AXIS["Y",NORTH]]'), undefined);
  // PROJ 9.9.0's WKT1_GDAL with GDAL's axes; none where it needs the PROJ4 extension, or PROJ
  // writes no WKT 1 (geographic 3D).
  assert.match(terrio.crsToWkt1Strict("EPSG:32633"), /^PROJCS\["WGS 84 \/ UTM zone 33N",.*AUTHORITY\["EPSG","32633"\]\]$/);
  assert.equal(terrio.crsToWkt1Strict("+proj=longlat +ellps=clrk66 +nadgrids=conus +no_defs"), undefined);
  assert.equal(terrio.crsToWkt1Strict("EPSG:4979"), undefined);
  const wgs84LonLat = 'GEOGCRS["WGS 84 (lon/lat)",DATUM["World Geodetic System 1984",ELLIPSOID["WGS 84",6378137,298.257223563]],CS[ellipsoidal,2],AXIS["longitude",east,ORDER[1],ANGLEUNIT["degree",0.0174532925199433]],AXIS["latitude",north,ORDER[2],ANGLEUNIT["degree",0.0174532925199433]]]';
  assert.equal(terrio.crsEquals("EPSG:4326", terrio.crsToProjjson("EPSG:4326")), true);
  assert.equal(terrio.crsEquals("EPSG:4326", "EPSG:3857"), false);
  assert.equal(terrio.crsEquals("EPSG:4326", wgs84LonLat), false);
  assert.equal(terrio.crsEquals("EPSG:4326", wgs84LonLat, true), true);
  assert.match(crs.name, /UTM zone 33N/);
  assert.equal(crs.geographic, false);
  // PROJ 9.9.0 resolves the authority version separately from the EPSG code.
  for (const reference of [
    "urn:ogc:def:crs:EPSG:6.6:4326",
    "urn:ogc:def:crs:EPSG:9.9:4326",
    "http://www.opengis.net/def/crs/EPSG/0/4326",
    "https://opengis.net/def/crs/EPSG/6.6/4326",
  ]) {
    assert.equal(terrio.describeCrs(reference).epsg, 4326);
    const [x, y] = terrio.transformPoints([10], [40], reference, "EPSG:3857");
    assert.ok(Math.abs(x[0] - 1113194.9079327357) < 1e-7);
    assert.ok(Math.abs(y[0] - 4865942.279503175) < 1e-7);
  }
});

test("CRS benchmark projection regressions", () => {
  const reference = JSON.parse(readFileSync(new URL("../../crates/terrio-crs/tests/data/crs_benchmark.json", import.meta.url), "utf8"));
  for (const p of reference.projections) {
    const definition = p.proj + (p.id === "wintri" ? ` +lat_1=${Math.acos(2 / Math.PI) * 180 / Math.PI}` : "");
    const forward = p.points.flatMap((ll, i) => p.fwd[i] === null ? [] : [{ ll, xy: p.fwd[i], inv: p.inv[i] }]);
    const [xs, ys] = terrio.transformPoints(forward.map((p) => p.ll[0]), forward.map((p) => p.ll[1]), p.geographic, definition);
    forward.forEach((q, i) => assert.ok(Math.hypot(xs[i] - q.xy[0], ys[i] - q.xy[1]) < 1e-3, `${p.id} forward ${q.ll}`));
    p.points.forEach((ll, i) => {
      if (p.fwd[i] === null) {
        assert.throws(() => terrio.transformPoints([ll[0]], [ll[1]], p.geographic, definition), undefined, `${p.id} hidden ${ll}`);
      } else if (p.inv[i] === null) {
        let recovered;
        try {
          const [lo, la] = terrio.transformPoints([p.fwd[i][0]], [p.fwd[i][1]], definition, p.geographic);
          recovered = [lo[0], la[0]];
        } catch {
          return; // Refusing the valid boundary is also allowed by the reference contract.
        }
        const dl = ((recovered[0] - ll[0] + 540) % 360 - 180) * Math.cos(ll[1] * Math.PI / 180);
        const tolerance = Math.abs(ll[1]) === 90 ? 1e-6 : 1e-7;
        assert.ok(Math.hypot(dl, recovered[1] - ll[1]) < tolerance, `${p.id} recovered boundary ${ll}`);
      }
    });
    const inverse = forward.filter((p) => p.inv !== null);
    const [lons, lats] = terrio.transformPoints(inverse.map((p) => p.xy[0]), inverse.map((p) => p.xy[1]), definition, p.geographic);
    inverse.forEach((q, i) => {
      const dlon = ((lons[i] - q.inv[0] + 540) % 360 - 180) * Math.cos(q.inv[1] * Math.PI / 180);
      // One last bit before asin shifts the reference latitude at poles by 8.5e-7°.
      const tolerance = Math.abs(q.ll[1]) === 90 ? 1e-6 : 1e-7;
      assert.ok(Math.hypot(dlon, lats[i] - q.inv[1]) < tolerance, `${p.id} inverse ${q.ll}`);
    });
  }
});

test("CRS boolean flags preserve UTM and UPS hemispheres", () => {
  for (const [projection, north, south, lon, lat] of [["utm +zone=33", 32633, 32733, 15, -30], ["ups", 32661, 32761, 0, 85]]) {
    for (const [flag, enabled] of [["False", false], ["f", false], ["0", false], ["True", true], ["1", true]]) {
      const definition = `+proj=${projection} +south=${flag} +datum=WGS84 +units=m`;
      const expected = terrio.transformPoints([lon], [lat], "EPSG:4326", `EPSG:${enabled ? south : north}`);
      const actual = terrio.transformPoints([lon], [lat], "EPSG:4326", definition);
      assert.ok(Math.abs(actual[0][0] - expected[0][0]) < 1e-7 && Math.abs(actual[1][0] - expected[1][0]) < 1e-7, definition);
    }
  }
  assert.throws(() => terrio.describeCrs("+proj=utm +zone=33 +south=maybe"), /boolean flag/);
  for (const flag of ["True", "False"]) {
    const definition = `+init=epsg:32633 +south=${flag}`;
    assert.throws(() => terrio.describeCrs(definition), /overrides.*init/);
    assert.throws(() => terrio.transformPoints([15], [-30], "EPSG:4326", definition), /overrides.*init/);
  }
});

test("CRS transforms with heights, epochs and grids", () => {
  // Heights are kept between 2D CRSs.
  const [, , zs] = terrio.transformPoints([0], [0], "EPSG:4326", "EPSG:3857", [100]);
  assert.equal(zs[0], 100);
  // ITRF2014 at epoch 2010.0 to GDA2020 (GDAL's result with the source coordinate epoch).
  const [x, y, z] = terrio.transformPoints([135], [-25], "EPSG:9000", "EPSG:7844", [0], { sCoordEpoch: 2010 });
  assert.ok(Math.abs(x[0] - 135.0000030617912) < 1e-11);
  assert.ok(Math.abs(y[0] - -24.999994698869124) < 1e-11);
  assert.ok(Math.abs(z[0] - -0.0015074610710144043) < 1e-6);
  // A grid registered from its bytes: NAD27 to NAD83 as GDAL computes it with NADCON5.
  const grid = DATA && join(DATA, "grids", "us_noaa_nadcon5_nad27_nad83_1986_conus.tif");
  if (grid && existsSync(grid)) {
    terrio.registerGrid("us_noaa_nadcon5_nad27_nad83_1986_conus.tif", readFileSync(grid));
    const [lon, lat] = terrio.transformPoints([-100], [40], "EPSG:4267", "EPSG:4269");
    assert.ok(Math.abs(lon[0] - -100.0004055982497) < 1e-10, `${lon[0]}`);
    assert.ok(Math.abs(lat[0] - 40.00000580229538) < 1e-10, `${lat[0]}`);
  }
});

test("errors", () => {
  assert.throws(() => terrio.open(new Uint8Array([1, 2, 3]), "x.unknown"), /not recognized/);
  assert.throws(() => terrio.describeCrs("nonsense"), /cannot parse/);
  const ds = terrio.fromGeoJSON(SQUARES);
  assert.throws(() => ds.readBand(1), /not a raster/);
  for (const name of ["x.mif", "x.tab", "x.mif.zip", "x.tab.zip"]) {
    assert.throws(() => ds.toBytes(name), /MapInfo byte output is unavailable in WebAssembly/);
  }
  ds.free();
});

test("vector byte filenames match their document or archive", () => {
  const source = terrio.fromGeoJSON({type: "FeatureCollection", features: [{type: "Feature", properties: {name: "first", n: 1}, geometry: {type: "Point", coordinates: [10, 46]}}]});
  const bytes = source.toBytes("points.gml");
  assert.match(new TextDecoder().decode(bytes), /^<\?xml/);
  const restored = terrio.open(bytes, "points.gml");
  assert.deepEqual(restored.toGeoJSON().features[0].geometry.coordinates, [10, 46]);
  const archive = source.toBytes("points.shp.zip");
  for (const extension of ["gml", "mif", "tab"]) {
    assert.throws(() => terrio.open(archive, `points.${extension}`), /ZIP archive.*\.zip/);
  }
  restored.free();
  source.free();
});

/** GDAL's statistics of a band, from the .aux.xml file it wrote next to the raster. */
function gdalStatistics(path, band) {
  const xml = readFileSync(`${path}.aux.xml`, "utf8");
  const block = xml.split("<PAMRasterBand").find((b) => b.includes(`band="${band}"`));
  const get = (key) => Number(block.match(new RegExp(`key="STATISTICS_${key}">([^<]+)<`))[1]);
  return { min: get("MINIMUM"), max: get("MAXIMUM"), mean: get("MEAN") };
}

const RASTERS = ["srtm_sub.tif", "dem.tif", "cog.tif", "landsat.tif", "nlcd_knoxville.tif"];

for (const name of RASTERS) {
  test(`${name} matches GDAL's statistics`, { skip: !DATA && "TERRIO_TEST_DATA is not set" }, (t) => {
    const path = join(DATA, name);
    if (!existsSync(path) || !existsSync(`${path}.aux.xml`)) return t.skip(`${name} or its statistics are missing`);
    const ds = terrio.open(readFileSync(path), name);
    for (let b = 1; b <= ds.count; b++) {
      const values = ds.readBand(b);
      assert.equal(values.length, ds.width * ds.height);
      let [min, max, sum, n] = [Infinity, -Infinity, 0, 0];
      for (const v of values) {
        if (Number.isNaN(v) || v === ds.nodata) continue;
        min = Math.min(min, v);
        max = Math.max(max, v);
        sum += v;
        n++;
      }
      const expected = gdalStatistics(path, b);
      // GDAL prints the statistics with 14 significant digits.
      const close = (a, e) => Math.abs(a - e) <= 1e-12 * Math.max(1, Math.abs(e));
      assert.ok(close(min, expected.min), `${name} band ${b} min ${min} != ${expected.min}`);
      assert.ok(close(max, expected.max), `${name} band ${b} max ${max} != ${expected.max}`);
      assert.ok(Math.abs(sum / n - expected.mean) <= 1e-6 * Math.max(1, Math.abs(expected.mean)), `${name} band ${b} mean`);
    }
  });
}

/** A band's sum of pixels weighted by their position, `value * (index % 251)`. */
const weightedSum = (band) => band.reduce((s, v, i) => s + v * (i % 251), 0);

test("GRIB read band by band", { skip: needs("grib") }, () => {
  // Two fields of one message, the second reusing the first's bitmap (GDAL's test file).
  const name = "subgrids_reuse_bitmap.grib2";
  const ds = terrio.open(readFileSync(new URL(`../../crates/terrio/tests/data/grib/${name}`, import.meta.url)), name);
  assert.deepEqual([ds.kind, ds.width, ds.height, ds.count, ds.dtype, ds.nodata], ["raster", 20, 20, 2, "float64", 9999]);
  // The sums of GDAL 3.12.2's values (crates/terrio/tests/grib.rs).
  const sum = (band) => band.reduce((s, v) => s + v, 0);
  assert.deepEqual([sum(ds.readBand(1)), sum(ds.readBand(2))], [50706, 51294]);
  const metadata = Object.fromEntries(ds.info().metadata);
  assert.equal(metadata["BAND_1#GRIB_ELEMENT"], "UGRD");
  assert.equal(metadata["BAND_2#GRIB_ELEMENT"], "VGRD");
});

// JPEG 2000 files as GDAL 3.12.2 (JP2OpenJPEG) reads them: size, type, CRS, geotransform and each
// band's weighted sum (computed with NumPy).
const JPEG2000 = [
  // Sentinel-2 L1C and L2A bands, georeferenced by their GMLJP2 boxes.
  ["s2_l1c_B01.jp2", [1830, 1830], "uint16", "EPSG:32610", [499980, 60, 0, 4200000, 0, -60], [230149703898]],
  ["s2_l2a_B01_60m.jp2", [1830, 1830], "uint16", "EPSG:32610", [499980, 60, 0, 4200000, 0, -60], [166014464965]],
  ["s2_l2a_SCL_20m.jp2", [5490, 5490], "uint8", "EPSG:32610", [499980, 20, 0, 4200000, 0, -20], [4811992167]],
  ["s2_l2a_TCI_60m.jp2", [1830, 1830], "uint8", "EPSG:32610", [499980, 60, 0, 4200000, 0, -60], [8077143450, 8388213892, 8191826120]],
  // GMLJP2 in EPSG:4326, latitude first.
  [
    "gmljp2_dtedsm_epsg_4326_axes.jp2",
    [121, 121],
    "int16",
    "EPSG:4326",
    [42.99958333333337, 0.00827134986225895, 0, 34.00041666666663, 0, -0.00827134986225895],
    [109686149],
  ],
  // A 1-bit alpha channel, promoted to 0 and 255.
  ["stefan_full_rgba_alpha_1bit.jp2", [162, 150], "uint8", undefined, null, [65041074, 60546965, 9711194, 362353215]],
  // JPEG 2000 copies of test rasters, written by GDAL.
  ["lv_dem.jp2", [970, 498], "int16", "EPSG:3857", [-12824908, 1, 0, 4317505, 0, -1], [40594721304]],
  [
    "srtm_sub.jp2",
    [500, 400],
    "int16",
    "EPSG:4326",
    [-119.94744359355316, 0.0008084837557075694, 0, 37.81843967840713, 0, -0.0008084837557075694],
    [40199496687],
  ],
];

for (const [name, size, dtype, crs, transform, sums] of JPEG2000) {
  test(`${name} reads as GDAL reads it`, { skip: needs("jp2") || (!DATA && "TERRIO_TEST_DATA is not set") }, (t) => {
    const path = join(DATA, name);
    if (!existsSync(path)) return t.skip(`${name} is missing`);
    const ds = terrio.open(readFileSync(path), name);
    assert.deepEqual([ds.width, ds.height], size);
    assert.equal(ds.dtype, dtype);
    assert.equal(ds.crs, crs);
    if (transform) {
      ds.transform.forEach((v, i) => assert.ok(Math.abs(v - transform[i]) <= 1e-9 * Math.max(1, Math.abs(transform[i])), `${name} transform`));
    }
    const got = Array.from({ length: ds.count }, (_, b) => weightedSum(ds.readBand(b + 1)));
    assert.deepEqual(got, sums);
    // Written back as JPEG 2000, losslessly.
    const again = terrio.open(ds.toBytes("again.jp2"), "again.jp2");
    assert.deepEqual([...again.readBand(1)], [...ds.readBand(1)]);
    assert.equal(again.crs, crs);
  });
}

// GeoTIFFs in the compressions GDAL writes beyond the common ones, as GDAL reads them: each band's
// weighted sum (integer files) or sum and NaN count (Float32 files).
const GTIFF_CODECS = [
  ["rgb_jpeg_ycbcr.tif", [1679542889, 943807543, 1835727455]],
  ["rgb_jpeg.tif", [1674413809, 935764082, 1858995246]],
  ["rgb_webp.tif", [1694423642, 943937085, 1860784108]],
  ["rgb_jxl.tif", [1670997934, 927535433, 1854570638]],
  ["rgb_lerc.tif", [1670997934, 927535433, 1854570638]],
  ["rgb_lzma.tif", [1670997934, 927535433, 1854570638]],
  ["i16_lerc_deflate.tif", [40199496687]],
  ["i16_lerc_zstd.tif", [40199496687]],
  ["u16_jxl.tif", [42699017287]],
  ["f32_lerc.tif", [27721949.789093018], 247638],
  ["f32_lerc_lossy_cog.tif", [27721952.621803284], 247638],
  ["f32_jxl.tif", [27721949.789093018], 247638],
  ["f32_lzma.tif", [27721949.789093018], 247638],
];

for (const [name, expected, nans] of GTIFF_CODECS) {
  test(`gtiff_codecs/${name} reads as GDAL reads it`, { skip: !DATA && "TERRIO_TEST_DATA is not set" }, (t) => {
    const path = join(DATA, "gtiff_codecs", name);
    if (!existsSync(path)) return t.skip(`${name} is missing`);
    const ds = terrio.open(readFileSync(path), name);
    assert.equal(ds.count, expected.length);
    for (let b = 1; b <= ds.count; b++) {
      const band = ds.readBand(b);
      if (nans === undefined) {
        assert.equal(weightedSum(band), expected[b - 1], `${name} band ${b}`);
      } else {
        const valid = band.filter((v) => !Number.isNaN(v));
        assert.equal(band.length - valid.length, nans);
        const sum = valid.reduce((s, v) => s + v, 0);
        assert.ok(Math.abs(sum - expected[b - 1]) <= 1e-9 * expected[b - 1], `${name} band ${b}: ${sum}`);
      }
    }
  });
}

const VECTORS = [
  ["countries.geojson", 176],
  ["countries.kml", 176],
  ["countries.gml", 176],
  ["countries.gpkg", 176],
  // Vector tiles written by GDAL: features clipped to the tiles of zoom level 3, as GDAL reads them.
  ["countries_mvt.pmtiles", 279],
  ["countries_mvt.mbtiles", 279],
  ["las_vegas_roads.geojson", null],
  ["hike.gpx", null],
];

for (const [name, count] of VECTORS) {
  test(`${name} reads from bytes`, { skip: !DATA && "TERRIO_TEST_DATA is not set" }, (t) => {
    const path = join(DATA, name);
    if (!existsSync(path)) return t.skip(`${name} is missing`);
    const ds = terrio.open(readFileSync(path), name);
    const fc = ds.toGeoJSON();
    assert.equal(fc.type, "FeatureCollection");
    if (count !== null) assert.equal(fc.features.length, count);
    else assert.ok(fc.features.length > 0);
    // Through GeoJSON and back.
    const back = terrio.open(ds.toBytes("x.geojson"), "x.geojson").toGeoJSON();
    assert.equal(back.features.length, fc.features.length);
  });
}

test("zipped shapefiles are read from memory", { skip: !DATA && "TERRIO_TEST_DATA is not set" }, (t) => {
  const path = join(DATA, "ne_countries.zip");
  if (!existsSync(path)) return t.skip("ne_countries.zip is missing");
  // GDAL: 177 features, EPSG:4326.
  const fc = terrio.open(readFileSync(path), "ne_countries.zip").toGeoJSON();
  assert.equal(fc.features.length, 177);
  assert.ok(fc.features.some((f) => f.properties.NAME === "Côte d'Ivoire"));
});

test("points from arrays, to LAS, LAZ and COPC bytes and back", { skip: needs("pointcloud") }, () => {
  const n = 5000;
  const x = Float64Array.from({ length: n }, (_, i) => 500000 + (i % 100) * 1.25);
  const y = Float64Array.from({ length: n }, (_, i) => 4100000 + Math.floor(i / 100) * 1.5);
  const z = Float64Array.from({ length: n }, (_, i) => 100 + (i % 37) * 0.25);
  const classification = Uint8Array.from({ length: n }, (_, i) => (i % 3 === 0 ? 2 : 1));
  const intensity = Uint16Array.from({ length: n }, (_, i) => i);
  const height = Float32Array.from({ length: n }, (_, i) => i / 8);
  const pc = terrio.pointsFromArrays({ x, y, z, classification, intensity, height }, "EPSG:32610");
  assert.equal(pc.length, n);
  for (const name of ["a.las", "a.laz", "a.copc.laz"]) {
    const file = terrio.openPoints(pc.toBytes(name), name);
    assert.equal(file.format, { "a.las": "LAS", "a.laz": "LAZ", "a.copc.laz": "COPC" }[name]);
    assert.equal(file.crs, "EPSG:32610");
    assert.equal(file.pointCount, n);
    const back = file.read();
    assert.ok(back.dimensions.includes("height"));
    const sum = (a) => a.reduce((s, v) => s + Number(v), 0);
    assert.equal(sum(back.get("intensity")), sum(intensity));
    assert.ok(Math.abs(sum(back.get("z")) - sum(z)) < 1e-6);
    assert.ok(back.get("height") instanceof Float32Array);
  }
  // Filters while reading.
  const ground = terrio.readPoints(pc.toBytes("a.laz"), "a.laz", { classes: [2], bounds: [500000, 4100000, 500050, 4100030] });
  assert.ok(ground.length > 0 && ground.length < n / 3);
  assert.ok(ground.get("classification").every((c) => c === 2));
  // A DEM.
  const dem = pc.grid(2, { stat: ["min", "count"] });
  assert.equal(dem.kind, "raster");
  assert.equal(dem.count, 2);
  const counts = dem.readBand(2);
  assert.ok(counts.reduce((s, v) => s + v, 0) >= n);
  // A FlatGeobuf of points.
  const fgb = terrio.open(pc.toVectorBytes("points.fgb", ["z", "classification"]), "points.fgb");
  assert.equal(fgb.toGeoJSON().features.length, n);
});

test("PLY and E57 bytes, PDAL's filters and TIN gridding", { skip: needs("pointcloud") }, () => {
  const n = 4000;
  const x = Float64Array.from({ length: n }, (_, i) => 500000 + (i % 80) * 0.5);
  const y = Float64Array.from({ length: n }, (_, i) => 4100000 + Math.floor(i / 80) * 0.5);
  const z = Float64Array.from({ length: n }, (_, i) => 100 + (i % 80) * 0.1);
  const returnNumber = new Uint8Array(n).fill(1);
  const numberOfReturns = new Uint8Array(n).fill(1);
  const pc = terrio.pointsFromArrays({ x, y, z, return_number: returnNumber, number_of_returns: numberOfReturns }, "EPSG:32610");
  for (const name of ["a.ply", "a.e57"]) {
    const back = terrio.readPoints(pc.toBytes(name), name);
    assert.equal(back.length, n);
    assert.deepEqual(Array.from(back.get("z").slice(0, 3)), Array.from(z.slice(0, 3)));
  }
  // A tilted plane: all ground.
  const ground = pc.smrf({ cell: 1 });
  assert.ok(ground.get("classification").every((c) => c === 2));
  assert.equal(pc.range("Z[100:101)").length, 10 * 50);
  assert.equal(pc.voxelDownsize(1, "first").length, 1066);
  assert.equal(pc.outlier({ method: "radius", radius: 0.6, minK: 1 }).get("classification").filter((c) => c === 7).length, 0);
  // The other filters: ground and others; heights above an all-ground plane are 0; its normals
  // point up.
  const cloth = pc.csf(2).get("classification");
  assert.ok(cloth.every((c) => c === 1 || c === 2) && cloth.filter((c) => c === 2).length > 0);
  const morph = pc.pmf().get("classification");
  assert.ok(morph.every((c) => c === 1 || c === 2) && morph.filter((c) => c === 2).length > 0);
  assert.ok(ground.hagNn().get("height_above_ground").every((h) => h === 0));
  assert.ok(ground.hagDelaunay().get("height_above_ground").every((h) => h === 0));
  assert.equal(pc.elm().get("classification").filter((c) => c === 7).length, 0);
  assert.equal(pc.crop("([500000, 500009.9], [4100000, 4100009.9])").length, 400);
  assert.equal(pc.crop("POLYGON((500000 4100000, 500010 4100000, 500000 4100010, 500000 4100000))").length, 231);
  assert.equal(pc.decimation(4).length, n / 4);
  assert.equal(pc.expression("Z >= 100 && Z < 101").length, 10 * 50);
  assert.ok(pc.assign("Intensity = 7 WHERE Z < 101").get("intensity").filter((v) => v === 7).length === 10 * 50);
  const normals = pc.normal().get("normal_z");
  assert.ok(normals.every((v) => Math.abs(v - 1 / Math.sqrt(1.04)) < 1e-6));
  assert.ok(pc.cluster(0.6).get("cluster_id").every((c) => c === 1n));
  // PDAL's other neighbourhood filters: one dense cluster; features of a plane.
  assert.ok(pc.dbscan(0.6, 3).get("cluster_id").every((c) => c === 0n));
  const feats = pc.covarianceFeatures({ featureSet: ["Linearity", "Planarity", "Scattering"], mode: "raw" });
  const [lin, plan, scat] = ["linearity", "planarity", "scattering"].map((d) => feats.get(d));
  assert.ok(lin.every((v, i) => Math.abs(v + plan[i] + scat[i] - 1) < 1e-9));
  const ev = pc.eigenvalues(8, true);
  assert.ok(ev.get("eigenvalue0").every((v, i) => Math.abs(v + ev.get("eigenvalue1")[i] + ev.get("eigenvalue2")[i] - 1) < 1e-12));
  assert.ok(pc.approximateCoplanar().get("coplanar").some((v) => v === 1));
  assert.ok(pc.estimateRank().get("rank").every((v) => v === 2));
  assert.ok(pc.lof().get("local_outlier_factor").every((v) => v > 0));
  assert.ok(pc.nndistance(4).get("nndistance").every((v) => v >= 0.5 - 1e-12));
  assert.ok(pc.radialDensity(1).get("radial_density").every((v) => v > 0));
  assert.ok(pc.reciprocity().get("reciprocity").every((v) => v >= 0 && v <= 100));
  assert.ok(pc.miniball().get("miniball").every((v) => v >= 0 && v <= 1));
  // PDAL's filters.hexbin: the boundary of the points on hexagons, and the hexagons.
  const hex = pc.hexbin(1.4, { threshold: 3, smooth: false });
  assert.deepEqual(hex.layerNames(), ["boundary", "hexagons"]);
  const boundary = hex.toGeoJSON("boundary").features[0];
  assert.equal(boundary.geometry.type, "MultiPolygon");
  assert.equal(boundary.properties.point_count, n);
  assert.ok(boundary.properties.area > 0 && hex.toGeoJSON("hexagons").features.length === boundary.properties.hex_count);
  assert.throws(() => pc.hexbin(-1));
  // An edge length of 0: estimated from the first points, as PDAL's.
  const estimated = pc.hexbin(0, { sampleSize: 100 }).toGeoJSON("boundary").features[0].properties;
  assert.ok(estimated.edge_length > 0 && estimated.point_count === n);
  assert.ok(pc.zsmooth("Smoothed", 1).get("smoothed").every((v) => v >= 100 && v < 108));
  const ground2 = pc.skewnessBalancing().get("z");
  assert.ok(ground2.every((v, i) => i === 0 || v >= ground2[i - 1]));
  assert.equal(pc.head(5).length, 5);
  assert.equal(pc.tail(5, true).length, n - 5);
  assert.equal(pc.sort(["Z"], "DESC").get("z")[0], 107.9);
  assert.equal(pc.locate("Z", "min").get("z")[0], 100);
  assert.equal(pc.iqr("Z").length, n);
  assert.ok(pc.mad("Z", 1).length < n);
  // A raster of the plane (a row below the points: the bottom edge is outside) and squares of zones.
  const surface = Float64Array.from({ length: 40 * 26 }, (_, i) => 100 + ((i % 40) + 0.5) * 0.2);
  const plane = terrio.rasterFromArray(surface, 40, 26, [500000, 1, 0, 4100025, 0, -1], "EPSG:32610");
  assert.equal(pc.dem(plane, "Z[0.2:0.2]").length, n);
  assert.ok(pc.colorization(plane, "Red:1:10").get("red").every((v) => v >= 1000));
  const square = (x0, zone) => ({
    type: "Feature",
    properties: { name: "z", zone },
    geometry: { type: "Polygon", coordinates: [[[x0, 4100000], [x0 + 20, 4100000], [x0 + 20, 4100030], [x0, 4100030], [x0, 4100000]]] },
  });
  const zones = terrio.fromGeoJSON({ type: "FeatureCollection", features: [square(500000, 3), square(500020, 4)] }, "zones", "EPSG:32610");
  const zoned = ground.overlay(zones, "Classification").get("classification");
  assert.ok(zoned.every((c, i) => c === (x[i] <= 500020 ? 3 : 4)));
  // Linear interpolation of a plane is exact.
  const tin = pc.grid(1, { method: "linear", radius: 0 });
  const band = tin.readBand(1);
  assert.ok(band.some((v) => v !== -9999));
});

test("COPC files read by octree level", { skip: needs("pointcloud") || (!DATA && "TERRIO_TEST_DATA is not set") }, (t) => {
  const path = join(DATA, "pointcloud", "simple.copc.laz");
  if (!existsSync(path)) return t.skip("simple.copc.laz is missing");
  const file = terrio.openPoints(readFileSync(path), "simple.copc.laz");
  assert.equal(file.format, "COPC");
  // PDAL's readers.copc reads the same counts.
  assert.deepEqual([0, 1, 2, 3].map((l) => file.read({ maxLevel: l }).length), [24, 90, 287, 1065]);
  const info = file.info();
  assert.equal(info.copc.depth, 4);
  const laz = terrio.readPoints(readFileSync(join(DATA, "pointcloud", "autzen_trim.laz")), "autzen_trim.laz");
  assert.equal(laz.length, 110000);
  assert.equal(laz.get("x")[0], 637177.98);
});

// ─── Operations ─────────────────────────────────────────────────────────────────────────────────

const SKIP_DATA = !DATA && "TERRIO_TEST_DATA is not set";

/// Compares a raster with a GDAL-written reference: size, geotransform, pixel type, nodata and
/// pixels (identical, NaN equal to NaN, or within `tol`).
function sameRaster(got, refPath, { tol = 0, nodata = true } = {}) {
  const ref = terrio.open(readFileSync(refPath), refPath.split("/").pop());
  assert.deepEqual([got.width, got.height, got.count], [ref.width, ref.height, ref.count], refPath);
  assert.equal(got.dtype, ref.dtype, refPath);
  got.transform.forEach((v, i) => assert.ok(Math.abs(v - ref.transform[i]) <= 1e-9 * Math.max(1, Math.abs(v)), `${refPath}: transform ${got.transform} != ${ref.transform}`));
  // Float32 nodata values as GDAL writes them (3.402823466e+38 for the largest).
  const same = (a, b) => a === b || (got.dtype === "float32" && a !== undefined && b !== undefined && Math.fround(a) === Math.fround(b));
  if (nodata) assert.ok(same(got.nodata, ref.nodata), `${refPath}: nodata ${got.nodata} != ${ref.nodata}`);
  for (let b = 1; b <= ref.count; b++) {
    const a = got.readBand(b);
    const r = ref.readBand(b);
    let diff = 0;
    for (let i = 0; i < r.length; i++) {
      const x = a[i];
      const y = r[i];
      if (x === y || (x !== x && y !== y)) continue;
      if (tol > 0 && Math.abs(Number(x) - Number(y)) <= tol) continue;
      diff++;
    }
    assert.equal(diff, 0, `${refPath}: band ${b}, ${diff} of ${r.length} pixels differ`);
  }
}

test("neighbors, collar cleaning and LUT enhancement", () => {
  const values = new Float32Array([1, 2, 3, 4, -1, 6, 7, 8, 9]);
  const dem = terrio.rasterFromArray(values, 3, 3, [0, 1, 0, 3, 0, -1], "EPSG:32610", -1);
  const mean = terrio.neighbors(dem, { kernel: "equal" });
  assert.equal(mean.dtype, "float64");
  assert.equal(mean.readBand(1)[4], -1);
  assert.deepEqual([...terrio.neighbors(dem, { kernel: "equal", nodata: " -9999 " }).readBand(1)],
    [...terrio.neighbors(dem, { kernel: "equal", nodata: -9999 }).readBand(1)]);
  assert.throws(() => terrio.neighbors(dem, { kernel: "equal", nodata: "invalid" }), /invalid nodata/);
  assert.equal(mean.readBand(1)[0], (1 + 1 + 2 + 1 + 1 + 2 + 4 + 4) / 8);
  const two = terrio.neighbors(dem, { kernel: ["equal", "u"], method: ["max", "sum"], ot: "Float32", nodata: "none" });
  assert.equal(two.count, 2);
  assert.equal(two.readBand(1)[0], 4);
  assert.throws(() => terrio.neighbors(dem, { kernel: "sharpen", size: 5 }), /size 5/);

  // A dark, noisy collar around a bright middle.
  const img = new Uint8Array(8 * 6).map((_, i) => {
    const [x, y] = [i % 8, Math.floor(i / 8)];
    return x > 0 && x < 7 && y > 0 && y < 5 ? 150 + x : (x + y) % 5;
  });
  const scene = terrio.rasterFromArray(img, 8, 6, [0, 1, 0, 6, 0, -1], "EPSG:32610");
  const clean = terrio.cleanCollar(scene, { addAlpha: true, pixelDistance: 0 });
  assert.equal(clean.count, 2);
  assert.equal(clean.readBand(1)[0], 0);
  assert.equal(clean.readBand(2)[0], 0);
  assert.equal(clean.readBand(2)[9], 255);
  assert.equal(terrio.nearblack(scene, { colors: ["0"], colorThreshold: 4, pixelDistance: 0 }).readBand(1)[9], 151);
  assert.equal(terrio.nearblack(scene, { colors: "0", colorThreshold: 4, pixelDistance: 0 }).readBand(1)[9], 151);
  assert.throws(() => terrio.nearblack(scene, { addMask: true }), /addMask/);

  const lut = terrio.enhanceLuts(scene, {});
  assert.throws(() => terrio.enhanceLuts(scene, { config: lut }), /only computes equalization tables/);
  assert.ok(lut.startsWith("1:Band -0.5:ScaleMin 255.5:ScaleMax "));
  const eq = terrio.enhance(scene, { equalize: true });
  assert.deepEqual([...terrio.enhance(scene, { config: lut }).readBand(1)], [...eq.readBand(1)]);
  assert.deepEqual([...terrio.enhance(scene, { srcScale: [0, 256] }).readBand(1)], [...img]);
  assert.throws(() => terrio.enhance(scene, {}), /equalize/);
  assert.throws(() => terrio.cleanCollar(scene, { white: true, colors: "0" }), /exclusive/);
  for (const [nodata, expected] of [[-9999, 241], [300, 44], [Infinity, 0]]) {
    const source = terrio.rasterFromArray(new Float64Array([nodata, 128]), 2, 1,
      [0, 1, 0, 1, 0, -1], "EPSG:32610", nodata);
    assert.deepEqual([...terrio.enhance(source, { srcScale: [0, 256] }).readBand(1)], [expected, 128]);
  }
  const nodata = 1.0000000001;
  const source = terrio.rasterFromArray(new Float64Array([nodata, 1]), 2, 1,
    [0, 1, 0, 1, 0, -1], "EPSG:32610", nodata);
  const precise = terrio.enhance(source, { srcScale: [0, 256], ot: "Float64" });
  assert.equal(precise.nodata, nodata);
  assert.deepEqual([...precise.readBand(1)], [nodata, 1]);
});

test("unshifted regional warps keep ordinary affine filter scales", () => {
  const data = Float64Array.from({ length: 12 * 6 }, (_, i) => [0, 100, 4, 80, 0, 15, 3][i % 7]);
  for (const kernelVersion of ["3.12", "3.13"]) for (const gridInvariant of [true, false]) {
    for (const resampling of ["bilinear", "cubic", "cubicspline", "lanczos"]) {
      const outputs = [];
      for (const crs of ["EPSG:4326", "EPSG:3857"]) {
        const source = terrio.rasterFromArray(data, 12, 6, [0, 1, 0, 6, 0, -1], crs);
        const out = terrio.warp(source, { tSrs: crs, te: [-2, 0, 6, 6], ts: [4, 3],
          resampling, kernelVersion, gridInvariant, ot: "Float64", dstNodata: -999 });
        try { outputs.push([...out.readBand(1)]); }
        finally { out.free(); source.free(); }
      }
      outputs[0].forEach((value, i) => assert.ok(Math.abs(value - outputs[1][i]) < 1e-10));
    }
  }
});

test("regional longitude warps read equivalent stored columns", () => {
  const field = Float64Array.from({ length: 40 * 4 }, (_, i) => i % 40 < 20 ? 1 : 2);
  const source = terrio.rasterFromArray(field, 40, 4, [160, 1, 0, 2, 0, -1], "EPSG:4326");
  const resolution = 0.0833333333;
  const rounded = terrio.rasterFromArray(new Float64Array(4320 * 4).fill(1), 4320, 4,
    [0, resolution, 0, 2 * resolution, 0, -resolution], "EPSG:4326");
  try {
    for (const gridInvariant of [true, false]) {
      for (const resampling of ["near", "bilinear", "average", "sum"]) {
        const out = terrio.warp(source, { tSrs: "EPSG:4326", te: [-180, -2, 180, 2], ts: [360, 4],
          resampling, dstNodata: -999, ot: "Float64", gridInvariant });
        try {
          const values = [...out.readBand(1)];
          for (let row = 0; row < 4; row++) {
            assert.ok(values.slice(row * 360, row * 360 + 20).every(value => Math.abs(value - 2) < 1e-9));
            assert.ok(values.slice(row * 360 + 340, (row + 1) * 360).every(value => Math.abs(value - 1) < 1e-9));
            assert.ok(values.slice(row * 360 + 20, row * 360 + 340).every(value => value === -999));
          }
        } finally { out.free(); }
      }
      const radius = 6378137;
      const top = radius * Math.log(Math.tan(Math.PI / 4 + resolution * Math.PI / 180));
      const out = terrio.warp(rounded, { tSrs: "EPSG:3857", te: [-Math.PI * radius, -top, Math.PI * radius, top],
        ts: [360, 2], resampling: "near", dstNodata: -999, ot: "Float64", gridInvariant });
      try { assert.ok([...out.readBand(1)].every(value => value === 1)); }
      finally { out.free(); }
    }
  } finally { source.free(); rounded.free(); }
});

test("regional cut windows retain early columns of continuous footprints", () => {
  const field = Float64Array.from({ length: 40 * 200 }, (_, i) => 1 + i % 40 + 3 * Math.floor(i / 40));
  const source = terrio.rasterFromArray(field, 40, 200, [180, 0.05, 0, 10, 0, -0.05], "EPSG:4326");
  try {
    for (const gridInvariant of [true, false]) for (const [resampling, expected] of [["average", 349], ["sum", 279200]]) {
      const [xs, ys] = terrio.transformPoints([179.625, 219.625], [5, 4], "EPSG:4326", "EPSG:3832");
      const out = terrio.warp(source, { tSrs: "EPSG:3832", te: [xs[0], ys[1], xs[1], ys[0]],
        ts: [1, 1], resampling, gridInvariant, ot: "Float64", dstNodata: -999 });
      try { assert.ok(Math.abs(out.readBand(1)[0] - expected) < (resampling === "sum" ? 1e-5 : 1e-9)); }
      finally { out.free(); }
    }
  } finally { source.free(); }
});

test("global longitude warps fill the seam and count both sides of zero", () => {
  const field = new Float64Array(360 * 20).map((_, i) => i % 360 === 0 ? 4 : i % 360 === 359 ? 2 : 1);
  const source = terrio.rasterFromArray(field, 360, 20, [0, 1, 0, 10, 0, -1], "EPSG:4326");
  const world = terrio.rasterFromArray(new Float64Array(360 * 180).fill(1), 360, 180,
    [-180, 1, 0, 90, 0, -1], "EPSG:4326");
  try {
    for (const gridInvariant of [true, false]) {
      for (const resampling of ["near", "bilinear", "cubic"]) {
        const out = terrio.warp(world, { tSrs: "EPSG:3995", te: [-262500, 1200000, 262500, 1250000],
          ts: [21, 2], resampling, dstNodata: -999, ot: "Float64", gridInvariant });
        try { assert.ok([...out.readBand(1)].every((value) => Math.abs(value - 1) < 1e-10)); }
        finally { out.free(); }
      }
      for (const [resampling, expected] of [["sum", 1.8], ["average", 3.6]]) {
        const out = terrio.warp(source, { tSrs: "EPSG:4326", te: [-0.1, 0, 0.4, 1], ts: [1, 1],
          resampling, dstNodata: -999, ot: "Float64", gridInvariant });
        try { assert.ok(Math.abs(out.readBand(1)[0] - expected) < 1e-10); }
        finally { out.free(); }
      }
    }
  } finally { source.free(); world.free(); }
});

test("operations on in-memory rasters and layers", () => {
  const data = new Float32Array(20 * 10).map((_, i) => (i % 20) * 10 + Math.floor(i / 20));
  const dem = terrio.rasterFromArray(data, 20, 10, [500000, 30, 0, 4100000, 0, -30], "EPSG:32610", -9999);
  const warped = terrio.warp(dem, { tSrs: "EPSG:4326", resampling: "bilinear" });
  assert.equal(warped.crs, "EPSG:4326");
  const t = terrio.translate(dem, { srcwin: [2, 3, 5, 4], ot: "Int16" });
  assert.deepEqual([t.width, t.height, t.dtype], [5, 4, "int16"]);
  assert.equal(t.readBand(1)[0], 23);
  const half = terrio.translate(dem, { outsize: ["50%", "50%"] });
  assert.deepEqual([half.width, half.height], [10, 5]);
  const hs = terrio.dem(dem, "hillshade", { z: 2 });
  assert.equal(hs.dtype, "uint8");
  const relief = terrio.dem(dem, "color-relief", { colorTable: "0 0 0 255\n300 255 0 0\n", alpha: true });
  assert.equal(relief.count, 4);
  const sum = terrio.calc("A + B * 2", { A: dem, B: dem }, { type: "Float32" });
  assert.equal(sum.readBand(1)[21], data[21] * 3);
  assert.throws(() => terrio.calc("A", { A: dem }, { bands: { Z: 1 } }), /not an input/);
  const parts = [terrio.translate(dem, { srcwin: [0, 0, 10, 10] }), terrio.translate(dem, { srcwin: [10, 0, 10, 10] })];
  const merged = terrio.mosaic(parts, {});
  assert.deepEqual([...merged.readBand(1)], [...dem.readBand(1)]);
  // Bytes as inputs, and the input left usable.
  const fromBytes = terrio.warp([dem.toBytes("a.tif"), dem], { tSrs: "EPSG:32610" });
  assert.equal(fromBytes.width, 20);
  assert.equal(dem.width, 20);

  const mask = terrio.calc("A > 150", { A: dem }, { type: "Byte", nodata: "none" });
  const prox = terrio.proximity(mask, { distunits: "GEO" });
  assert.equal(prox.dtype, "float32");
  const sieved = terrio.sieve(mask, { threshold: 3, connectedness: 8 });
  assert.equal(sieved.width, 20);
  const polys = terrio.polygonize(mask, { field: "v" });
  assert.equal(polys.kind, "vector");
  const fc = polys.toGeoJSON();
  assert.ok(fc.features.length >= 2);
  assert.ok("v" in fc.features[0].properties);
  // Rasterize GeoJSON, a dataset or bytes; cut a raster with GeoJSON polygons.
  const squares = terrio.fromGeoJSON(SQUARES);
  for (const src of [SQUARES, squares, squares.toBytes("s.fgb")]) {
    const r = terrio.rasterize(src, { attribute: "value", tr: [1, 1], te: [0, 0, 30, 10], ot: "Byte" });
    assert.deepEqual([r.width, r.height], [30, 10]);
    assert.equal(r.readBand(1)[0], 3);
    assert.equal(r.readBand(1)[29], 7);
    const withNodata = terrio.rasterize(src, { burn: 7, tr: [1, 1], te: [0, 0, 30, 10], ot: "Byte", nodata: 255 });
    assert.deepEqual(new Set(withNodata.readBand(1)), new Set([7, 255]));
    const initialized = terrio.rasterize(src, { burn: 7, tr: [1, 1], te: [0, 0, 30, 10], ot: "Byte", nodata: 255, init: 0 });
    assert.deepEqual(new Set(initialized.readBand(1)), new Set([7, 0]));
  }
  const like = terrio.rasterize(SQUARES, { burn: [5], like: terrio.rasterize(SQUARES, { burn: 1, ts: [60, 20] }) });
  assert.deepEqual([like.width, like.height], [60, 20]);
  const background = terrio.rasterize(SQUARES, { burn: 100, init: 100, tr: [1, 1], te: [0, 0, 30, 10], ot: "Float32" });
  for (const input of [background, background.toBytes("dem.tif")]) {
    const edited = terrio.rasterize(SQUARES, { attribute: "value", background: input });
    assert.equal(edited.dtype, "float32");
    assert.equal(edited.readBand(1)[0], 3);
    assert.equal(edited.readBand(1)[15], 100);
    assert.equal(edited.readBand(1)[29], 7);
    const lowered = terrio.rasterize(SQUARES, { burn: -2.5, add: true, background: input });
    assert.equal(lowered.readBand(1)[0], 97.5);
    assert.equal(lowered.readBand(1)[15], 100);
    assert.equal(background.readBand(1)[0], 100);
  }
  assert.throws(() => terrio.rasterize(SQUARES, { burn: 1, background, init: 0 }), /background cannot/);
  assert.throws(() => terrio.rasterize(SQUARES, { burn: 1, background, like }), /background cannot/);
  const packed = terrio.rasterize(SQUARES, { burn: 1, init: 1, like: background, ot: "Byte" })
    .toBytes("packed.tif", { creationOptions: { NBITS: "1" } });
  const unpacked = terrio.rasterize(SQUARES, { burn: 2, background: packed });
  const writtenEdit = terrio.open(unpacked.toBytes("edited.tif"), "edited.tif");
  assert.equal(writtenEdit.readBand(1)[0], 2);
  assert.equal(writtenEdit.readBand(1)[15], 1);
  const cut = terrio.warp(terrio.rasterize(SQUARES, { burn: 1, tr: [1, 1], te: [0, 0, 30, 10], ot: "Byte", init: 9 }), {
    cutline: { type: "Polygon", coordinates: [[[0, 0], [5, 0], [5, 5], [0, 5], [0, 0]]] },
    cropToCutline: true,
  });
  assert.deepEqual([cut.width, cut.height], [5, 5]);
  // Reference: GDAL 3.13.3 `gdalwarp -wo CUTLINE_ALL_TOUCHED=YES`.
  // The triangle covers the centres of 6 pixels and touches 4 more, those its long side crosses.
  const grid = terrio.rasterize(SQUARES, { burn: 1, tr: [1, 1], te: [0, 0, 6, 6], ot: "Byte", init: 9 });
  const triangle = { type: "Polygon", coordinates: [[[0, 0], [3.9, 0], [0, 3.9], [0, 0]]] };
  const keptMask = (options) =>
    Array.from(terrio.warp(grid, { cutline: triangle, dstNodata: 0, ...options }).readBand(1), (v) => (v !== 0 ? 1 : 0));
  const centreMask = [
    0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0,
    1, 0, 0, 0, 0, 0,
    1, 1, 0, 0, 0, 0,
    1, 1, 1, 0, 0, 0,
  ];
  const touchedMask = [
    0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0,
    1, 0, 0, 0, 0, 0,
    1, 1, 0, 0, 0, 0,
    1, 1, 1, 0, 0, 0,
    1, 1, 1, 1, 0, 0,
  ];
  assert.deepEqual(keptMask({}), centreMask);
  assert.deepEqual(keptMask({ cutlineAllTouched: false }), centreMask);
  assert.deepEqual(keptMask({ cutlineAllTouched: true }), touchedMask);
  terrio.takeWarnings();
  terrio.warp(grid, { cutlineAllTouched: true });
  assert.ok(Array.from(terrio.takeWarnings()).some((w) => w.includes("cutline_all_touched")));
  assert.throws(() => terrio.warp(dem, { unknown: 1 }), /unknown field/);
  assert.throws(() => terrio.dem(dem, "color-relief"), /colorTable/);
  // An option the product does not use is refused by its name; its default is not.
  assert.throws(() => terrio.dem(dem, "aspect", { percent: true }), /percent applies to slope only/);
  assert.throws(() => terrio.dem(dem, "slope", { azimuth: 315 }), /azimuth applies to hillshade only/);
  assert.throws(() => terrio.dem(dem, "slope", { zeroForFlat: true }), /zeroForFlat applies to aspect only/);
  assert.throws(
    () => terrio.dem(dem, "color-relief", { colorTable: "0 0 0 255\n300 255 0 0\n", computeEdges: true }),
    /computeEdges applies to the terrain products/,
  );
  assert.equal(terrio.dem(dem, "TPI", { percent: false, z: 1, kernelVersion: "3.12" }).count, 1);
  assert.throws(() => terrio.translate(squares, {}), /vector dataset/);
});

const GDAL_OPS = [
  ["translate srcwin", "translate_srcwin.tif", (r) => terrio.translate(r("usgs_dem.tif"), { srcwin: [100, 200, 500, 400] })],
  ["translate outsize", "translate_outsize.tif", (r) => terrio.translate(r("las_vegas_dem.tif"), { outsize: ["25%", "25%"] })],
  ["translate bands and type", "translate_bands.tif", (r) => terrio.translate(r("landsat.tif"), { bands: [3, 1], ot: "Int16" })],
  ["translate scale", "translate_scale.tif", (r) => terrio.translate(r("usgs_dem.tif"), { ot: "Byte", scale: [1000, 4000, 0, 255] })],
  ["warp to EPSG:4326 with nodata", "warp_4326.tif", (r) => terrio.warp(r("las_vegas_dem.tif"), { gridInvariant: false, tSrs: "EPSG:4326", srcNodata: 0, dstNodata: -1 })],
  ["warp to EPSG:3857", "warp_3857.tif", (r) => terrio.warp(r("usgs_dem.tif"), { gridInvariant: false, tSrs: "EPSG:3857" })],
  [
    "warp with a cutline",
    "warp_cutline.tif",
    (r) => terrio.warp(r("las_vegas_dem.tif"), { gridInvariant: false, cutline: JSON.parse(readFileSync(join(DATA, "wasm_refs", "cutline.geojson"), "utf8")), cropToCutline: true, dstNodata: -9999 }),
  ],
  ["mosaic", "mosaic.tif", (r) => terrio.mosaic([r("wasm_refs/part2.tif"), r("wasm_refs/part1.tif")])],
  ...["hillshade", "slope", "aspect", "TRI", "TPI", "roughness"].map((m) => [`dem ${m}`, `dem_${m}.tif`, (r) => terrio.dem(r("srtm_sub.tif"), m)]),
  ["dem multidirectional hillshade", "dem_hillshade_multi.tif", (r) => terrio.dem(r("srtm_sub.tif"), "hillshade", { multidirectional: true, computeEdges: true })],
  ["dem slope ZevenbergenThorne", "dem_slope_zt.tif", (r) => terrio.dem(r("srtm_sub.tif"), "slope", { percent: true, alg: "ZevenbergenThorne" })],
  ["dem color relief", "dem_color.tif", (r) => terrio.dem(r("srtm_sub.tif"), "color-relief", { colorTable: readFileSync(join(DATA, "wasm_refs", "colors.txt"), "utf8"), alpha: true })],
  [
    "calc NDVI",
    "calc_ndvi.tif",
    (r) => {
      const l = r("landsat.tif");
      return terrio.calc("(B.astype(float32) - A) / (B.astype(float32) + A)", { A: l, B: l }, { bands: { A: 3, B: 4 }, type: "Float32" });
    },
  ],
  ["calc Int16 wrap-around", "calc_wrap.tif", (r) => terrio.calc("A * 20", { A: r("srtm_sub.tif") })],
  ["proximity", "proximity.tif", (r) => terrio.proximity(r("nlcd_knoxville.tif"), { values: [11] })],
  ["sieve", "sieve.tif", (r) => terrio.sieve(r("nlcd_knoxville.tif"), { threshold: 10 })],
  ["rasterize burn", "rasterize_burn.tif", (r) => terrio.rasterize(readFileSync(join(DATA, "countries.geojson")), { burn: 1, tr: [0.1, 0.1], ot: "Byte" })],
  ["rasterize attribute", "rasterize_attribute.tif", (r) => terrio.rasterize({ bytes: readFileSync(join(DATA, "TN_Counties.geojson")), filename: "TN_Counties.geojson" }, { attribute: "POPULATION", tr: [0.002, 0.002], ot: "Int32" })],
];

for (const [name, ref, run, options] of GDAL_OPS) {
  test(`${name}: GDAL's pixels`, { skip: SKIP_DATA }, (t) => {
    const refPath = join(DATA, "wasm_refs", ref);
    if (!existsSync(refPath)) return t.skip("the GDAL references are missing: run scripts/fetch_test_data.sh with GDAL");
    const cache = new Map();
    const read = (f) => {
      if (!cache.has(f)) cache.set(f, terrio.open(readFileSync(join(DATA, f)), f.split("/").pop()));
      return cache.get(f);
    };
    sameRaster(run(read), refPath, options);
  });
}

test("polygonize: GDAL's polygons", { skip: SKIP_DATA }, (t) => {
  const refPath = join(DATA, "wasm_refs", "polygonize.fgb");
  if (!existsSync(refPath)) return t.skip("the GDAL references are missing");
  const nlcd = terrio.open(readFileSync(join(DATA, "nlcd_knoxville.tif")), "nlcd_knoxville.tif");
  const mine = terrio.polygonize(nlcd).toGeoJSON().features;
  const gdal = terrio.open(readFileSync(refPath), "polygonize.fgb").toGeoJSON().features;
  assert.equal(mine.length, gdal.length);
  const perValue = (fs) => {
    const m = new Map();
    for (const f of fs) m.set(f.properties.DN, (m.get(f.properties.DN) ?? 0) + 1);
    return [...m.entries()].sort((a, b) => a[0] - b[0]);
  };
  assert.deepEqual(perValue(mine), perValue(gdal));
});

test("a FlatGeobuf larger than 100 MB", { skip: SKIP_DATA }, (t) => {
  const path = join(DATA, "big_counties.fgb");
  if (!existsSync(path)) return t.skip("big_counties.fgb is missing");
  const bytes = readFileSync(path);
  assert.ok(bytes.length > 100e6);
  const ds = terrio.open(bytes, "big_counties.fgb");
  const info = ds.info();
  assert.equal(info.layers[0].feature_count, 9 * 3221);
  const sub = terrio.open(ds.toBytes("sub.fgb", { limit: 5 }), "sub.fgb");
  assert.equal(sub.toGeoJSON().features.length, 5);
});

// A working set larger than 4 GB, which only the memory64 module holds: a 2 GB raster, copied in,
// written as a GeoTIFF of as many bytes (the raster, a copy of it and the tiles in memory at
// once), and read back by window. Opt in with TERRIO_LARGE_TESTS=1 (about 16 GB of memory).
test("a raster of 2 GB, written and read back (memory64)", {
  skip: (BUILD !== "terrio-js/memory64" && "not the memory64 module") || (!process.env.TERRIO_LARGE_TESTS && "TERRIO_LARGE_TESTS is not set"),
}, () => {
  const [w, h] = [45000, 45000];
  const pixels = new Uint8Array(w * h);
  for (let r = 0; r < h; r++) pixels.fill(r % 251, r * w, (r + 1) * w);
  const ds = terrio.rasterFromArray(pixels, w, h, [0, 1, 0, h, 0, -1], "EPSG:3857");
  const tif = ds.toBytes("big.tif", { tileSize: 1024 });
  assert.ok(tif.length > w * h);
  assert.ok(terrio.features().memory > 2 ** 32, `${terrio.features().memory} bytes of memory`);
  // Its memory goes back to the module (which keeps it, as WebAssembly memories do not shrink).
  ds.free();
  const back = terrio.open(tif, "big.tif");
  assert.deepEqual([back.width, back.height], [w, h]);
  assert.deepEqual([...back.readBand(1, [w - 2, h - 3, 2, 3])], [(h - 3) % 251, (h - 3) % 251, (h - 2) % 251, (h - 2) % 251, (h - 1) % 251, (h - 1) % 251]);
  back.free();
});

// ─── Remote files ───────────────────────────────────────────────────────────────────────────────

test("openOapif cancellation does not wait for an unread tee sibling", async () => {
  for (const status of [503, 200]) {
    let cancelled = 0;
    const fetch = async () => ({
      status,
      body: {
        cancel() { cancelled++; return new Promise(() => {}); },
        getReader() { return {
          read: async () => ({ done: false, value: new Uint8Array(1024) }),
          cancel() { cancelled++; return new Promise(() => {}); },
        }; },
      },
    });
    let timer;
    try {
      await assert.rejects(Promise.race([
        terrio.openOapif("https://example.test/collections", { fetch, maxVectorBytes: 64 }),
        new Promise((_, reject) => { timer = setTimeout(() => reject(new Error("cancel hung")), 1000); }),
      ]), status === 503 ? /HTTP status 503/ : /byte budget/);
      assert.equal(cancelled, 1);
    } finally { clearTimeout(timer); }
  }
});

test("openOapif follows real HTTP pages and preserves schema and range", async () => {
  const { createServer } = await import("node:http");
  const requests = [];
  const server = createServer((req, res) => {
    const url = new URL(req.url, "http://localhost");
    requests.push({ path: req.url, header: req.headers["x-test"] });
    let value;
    if (url.pathname === "/collections") {
      value = { collections: [{ id: "places", links: [
        { rel: "items", href: "/collections/places/items", type: "application/geo+json" },
        { rel: "describedby", href: "/schema", type: "application/schema+json" },
      ] }] };
    } else if (url.pathname === "/schema") {
      value = { type: "object", properties: { name: { type: "string" }, missing: { type: "integer" } } };
    } else {
      const start = Number(url.searchParams.get("offset") ?? 0);
      const end = Math.min(start + Number(url.searchParams.get("limit") ?? 2), 5);
      value = { type: "FeatureCollection", numberMatched: 5,
        features: Array.from({ length: end - start }, (_, n) => ({ type: "Feature", id: n + start,
          properties: { name: `p${n + start}` }, geometry: { type: "Point", coordinates: [10 + n + start, 20 + n + start, 3] } })),
        links: end < 5 ? [{ rel: "next", href: `?offset=${end}&limit=2` }] : [],
      };
    }
    res.writeHead(200, { "Content-Type": "application/json" });
    res.end(JSON.stringify(value));
  });
  await new Promise(resolve => server.listen(0, "127.0.0.1", resolve));
  try {
    const result = await terrio.openOapif(`http://127.0.0.1:${server.address().port}/collections`, {
      pageSize: 2, skipFeatures: 1, maxFeatures: 3, headers: { "X-Test": "present" },
    });
    const geojson = result.toGeoJSON();
    assert.deepEqual(geojson.features.map(f => f.properties.name), ["p1", "p2", "p3"]);
    assert.deepEqual(geojson.features[0].properties, { name: "p1", missing: null });
    assert.deepEqual(geojson.features[0].geometry.coordinates, [11, 21, 3]);
    assert.equal(requests.length, 4);
    assert.ok(requests.every(r => r.header === "present"));
    result.free();
  } finally {
    server.closeAllConnections();
    await new Promise(resolve => server.close(resolve));
  }
});

/// Serves a directory over HTTP with range requests, counting the bytes sent.
async function serve(dir) {
  const { createServer } = await import("node:http");
  const { statSync, openSync, readSync, closeSync } = await import("node:fs");
  const stats = { requests: 0, bytes: 0 };
  const server = createServer((req, res) => {
    const path = join(dir, decodeURIComponent(req.url.split("?")[0]));
    let size;
    try {
      size = statSync(path).size;
    } catch {
      res.writeHead(404);
      return res.end();
    }
    stats.requests++;
    const m = /bytes=(\d*)-(\d+)?/.exec(req.headers.range ?? "");
    // As hosts that compress (GitHub Pages): the length given is that of the compressed file.
    if (req.method === "HEAD" && /gzip/.test(req.headers["accept-encoding"] ?? "")) {
      res.writeHead(200, { "Content-Encoding": "gzip", "Content-Length": size >> 1 });
      return res.end();
    }
    if (req.method === "HEAD" || !m || (m[1] === "" && !m[2])) {
      res.writeHead(200, { "Content-Length": size });
      if (req.method === "HEAD") return res.end();
      stats.bytes += size;
      return res.end(readFileSync(path));
    }
    // `bytes=-n`: the last n bytes.
    const a = m[1] === "" ? Math.max(0, size - +m[2]) : +m[1];
    const b = m[1] === "" ? size - 1 : Math.min(m[2] ? +m[2] : size - 1, size - 1);
    const buf = Buffer.alloc(b - a + 1);
    const fd = openSync(path, "r");
    readSync(fd, buf, 0, buf.length, a);
    closeSync(fd);
    stats.bytes += buf.length;
    res.writeHead(206, { "Content-Range": `bytes ${a}-${b}/${size}`, "Content-Length": buf.length });
    res.end(buf);
  });
  await new Promise((r) => server.listen(0, "127.0.0.1", r));
  return { url: `http://127.0.0.1:${server.address().port}/`, stats, close: () => server.close() };
}

test("long adjacent tile runs use parallel pieces only in server runtimes", { timeout: 30000 }, async () => {
  const { createServer } = await import("node:http");
  const data = Uint8Array.from({ length: 2048 * 2048 }, (_, i) => i % 251);
  const raster = terrio.rasterFromArray(data, 2048, 2048, [0, 1, 0, 2048, 0, -1], "EPSG:4326");
  const bytes = raster.toBytes("tiles.tif", { format: "COG", compress: "NONE", tileSize: 256 });
  let reading = false;
  let active = 0;
  let peak = 0;
  let ranges = [];
  const pending = new Set();
  const server = createServer((req, res) => {
    const match = /^bytes=(\d+)-(\d+)$/.exec(req.headers.range ?? "");
    assert.ok(match, "a range request is required");
    const first = Number(match[1]);
    const last = Math.min(Number(match[2]), bytes.length - 1);
    const body = bytes.subarray(first, last + 1);
    let sent = false;
    let timer;
    const send = () => {
      if (sent) return;
      sent = true;
      clearTimeout(timer);
      pending.delete(send);
      res.writeHead(206, { "Content-Length": body.length, "Content-Range": `bytes ${first}-${last}/${bytes.length}` });
      res.end(body);
    };
    if (!reading) return send();
    ranges.push([first, body.length]);
    peak = Math.max(peak, ++active);
    res.once("finish", () => active--);
    // A single request is eventually released, so the unfixed code fails the concurrency
    // assertion. Parallel pieces release one another, without a wall-clock performance test.
    timer = setTimeout(send, 250);
    pending.add(send);
    if (pending.size >= 2) for (const finish of [...pending]) finish();
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const url = `http://127.0.0.1:${server.address().port}/tiles.tif`;
  const document = Object.getOwnPropertyDescriptor(globalThis, "document");
  const totals = [];
  try {
    for (const browser of [false, true]) {
      const ds = await terrio.openUrl(url, { blockSize: 16384 });
      ranges = [];
      peak = 0;
      reading = true;
      if (browser) Object.defineProperty(globalThis, "document", { configurable: true, value: {} });
      const values = await ds.readBand(1);
      if (document) Object.defineProperty(globalThis, "document", document);
      else delete globalThis.document;
      reading = false;
      assert.deepEqual(values, data);
      assert.ok(ranges.length > 0);
      if (browser) assert.equal(peak, 1, "browser connection policy keeps the merged run whole");
      else assert.ok(peak >= 2 && peak <= 12, `expected parallel pieces, saw ${peak}: ${JSON.stringify(ranges)}`);
      totals.push(ranges.reduce((sum, [, length]) => sum + length, 0));
      const requests = ds.stats().requests;
      assert.deepEqual(await ds.readBand(1), data);
      assert.equal(ds.stats().requests, requests, "warm reads reuse all fetched pieces");
      ds.free();
    }
    assert.equal(totals[0], totals[1], "splitting changes requests, not bytes fetched");
  } finally {
    if (document) Object.defineProperty(globalThis, "document", document);
    else delete globalThis.document;
    for (const finish of [...pending]) finish();
    server.closeAllConnections();
    await new Promise((resolve) => server.close(resolve));
    raster.free();
  }
});

test("remote reads send at most 12 range requests at once", async () => {
  const { mkdtempSync, writeFileSync, rmSync } = await import("node:fs");
  const { tmpdir } = await import("node:os");
  const dir = mkdtempSync(join(tmpdir(), "terrio-remote-"));
  // 30,000 small squares: a strip across them is scattered over the file (Hilbert order).
  const grid = { type: "FeatureCollection", features: [] };
  for (let i = 0; i < 200; i++) {
    for (let j = 0; j < 150; j++) {
      const [x, y] = [-180 + i * 1.8, -90 + j * 1.2];
      grid.features.push({ type: "Feature", properties: { id: i * 150 + j }, geometry: { type: "Polygon", coordinates: [[[x, y], [x + 1, y], [x + 1, y + 1], [x, y + 1], [x, y]]] } });
    }
  }
  writeFileSync(join(dir, "grid.fgb"), terrio.fromGeoJSON(grid, "grid").toBytes("grid.fgb"));
  const server = await serve(dir);
  try {
    let [inFlight, peak] = [0, 0];
    const counting = (...args) => {
      peak = Math.max(peak, ++inFlight);
      return fetch(...args).finally(() => inFlight--);
    };
    const ds = await terrio.openUrl(server.url + "grid.fgb", { blockSize: 512, fetch: counting });
    const ids = (await ds.read({ bbox: [-180, 0, 180, 0.5] })).toGeoJSON().features.map((f) => f.properties.id);
    const expected = grid.features
      .filter((f) => f.geometry.coordinates[0][0][1] <= 0.5 && f.geometry.coordinates[0][2][1] >= 0)
      .map((f) => f.properties.id);
    assert.equal(expected.length, 200);
    assert.deepEqual(ids.sort((a, b) => a - b), expected.sort((a, b) => a - b));
    assert.ok(ds.stats().requests > 12, `${ds.stats().requests} requests`);
    assert.ok(peak <= 12, `${peak} requests at once`);
  } finally {
    server.close();
    rmSync(dir, { recursive: true });
  }
});

/// A FlatGeobuf of 30,000 small squares in `dir`: a strip across them is scattered over the file
/// (Hilbert order), so a read of it takes many range requests.
function writeGrid(dir, writeFileSync) {
  const grid = { type: "FeatureCollection", features: [] };
  for (let i = 0; i < 200; i++) {
    for (let j = 0; j < 150; j++) {
      const [x, y] = [-180 + i * 1.8, -90 + j * 1.2];
      grid.features.push({ type: "Feature", properties: { id: i * 150 + j }, geometry: { type: "Polygon", coordinates: [[[x, y], [x + 1, y], [x + 1, y + 1], [x, y + 1], [x, y]]] } });
    }
  }
  writeFileSync(join(dir, "grid.fgb"), terrio.fromGeoJSON(grid, "grid").toBytes("grid.fgb"));
  return join(dir, "grid.fgb");
}

test("remote reads start a request as soon as one ends, not when a batch does", { timeout: 30000 }, async () => {
  const { mkdtempSync, writeFileSync, rmSync } = await import("node:fs");
  const { tmpdir } = await import("node:os");
  const dir = mkdtempSync(join(tmpdir(), "terrio-remote-"));
  writeGrid(dir, writeFileSync);
  const server = await serve(dir);
  try {
    // The 12th request in flight at once is held (3 s at most) until another one starts: with
    // batches of 12, none would start before it ends. (The round of the features read has more
    // than 12 ranges.)
    let [inFlight, holding, heldDone, startedWhileHeld, release] = [0, false, false, false, null];
    const held = new Promise((r) => (release = r));
    const counting = async (url, init) => {
      inFlight++;
      try {
        if (holding && !heldDone) {
          startedWhileHeld = true;
          release();
        } else if (inFlight === 12 && !holding) {
          holding = true;
          await Promise.race([held, new Promise((r) => setTimeout(r, 3000))]);
          heldDone = true;
        }
        return await fetch(url, init);
      } finally {
        inFlight--;
      }
    };
    const ds = await terrio.openUrl(server.url + "grid.fgb", { blockSize: 512, fetch: counting });
    const features = (await ds.read({ bbox: [-180, 0, 180, 0.5] })).toGeoJSON().features;
    assert.equal(features.length, 200);
    assert.ok(holding, "no round had 12 requests in flight");
    assert.ok(startedWhileHeld, "no request started while one of the 12 was held");
  } finally {
    server.close();
    rmSync(dir, { recursive: true });
  }
});

test("a server that ignores Range sends the file once, not once per request in flight", { timeout: 30000 }, async () => {
  const { mkdtempSync, writeFileSync, readFileSync: read, rmSync } = await import("node:fs");
  const { tmpdir } = await import("node:os");
  const dir = mkdtempSync(join(tmpdir(), "terrio-remote-"));
  const bytes = read(writeGrid(dir, writeFileSync));
  const server = await serve(dir);
  try {
    // Ranges are answered until 10 requests are in flight at once (the round of the features
    // read); from then on, the whole file
    // (200): the responses after the first come once its body is read, and are cancelled unread.
    let [inFlight, ignoring, first, pulled, cancelled, firstRead] = [0, false, true, 0, 0, null];
    const firstDone = new Promise((r) => (firstRead = r));
    const whole = async (url, init) => {
      inFlight++;
      try {
        ignoring ||= inFlight >= 10;
        return ignoring ? await wholeFile() : await fetch(url, init);
      } finally {
        inFlight--;
      }
    };
    const wholeFile = async () => {
      const mine = first;
      first = false;
      if (!mine) await firstDone;
      let sent = false;
      const body = new ReadableStream({
        pull(c) {
          if (sent) {
            c.close();
            if (mine) setTimeout(firstRead, 0);
            return;
          }
          sent = true;
          pulled++;
          c.enqueue(bytes);
        },
        cancel() {
          cancelled++;
        },
      }, { highWaterMark: 0 }); // pulled when read, not when made
      return new Response(body, { status: 200, headers: { "Content-Length": String(bytes.length) } });
    };
    const ds = await terrio.openUrl(server.url + "grid.fgb", { blockSize: 512, fetch: whole });
    const features = (await ds.read({ bbox: [-180, 0, 180, 0.5] })).toGeoJSON().features;
    assert.equal(features.length, 200);
    assert.ok(ignoring, "no round had 10 requests in flight");
    assert.equal(pulled, 1, `${pulled} whole files read`);
    assert.ok(cancelled >= 1, `${cancelled} bodies cancelled`);
  } finally {
    server.close();
    rmSync(dir, { recursive: true });
  }
});

test("a failed range request cancels the bodies being read", { timeout: 20000 }, async () => {
  const { mkdtempSync, writeFileSync, rmSync } = await import("node:fs");
  const { tmpdir } = await import("node:os");
  const dir = mkdtempSync(join(tmpdir(), "terrio-remote-"));
  writeGrid(dir, writeFileSync);
  const server = await serve(dir);
  try {
    // Once 10 requests are in flight at once (the round of the features read): bodies that never
    // end unless cancelled, and a 500 for the request after the first of them. The read fails at once instead of waiting for them.
    let [inFlight, broken, n, cancelled] = [0, false, 0, 0];
    const failing = async (url, init) => {
      inFlight++;
      try {
        broken ||= inFlight >= 10;
        if (!broken) return await fetch(url, init);
        if (++n === 2) return new Response("", { status: 500 });
        const body = new ReadableStream({ start(c) { c.enqueue(new Uint8Array(8)); }, cancel() { cancelled++; } });
        return new Response(body, { status: 206 });
      } finally {
        inFlight--;
      }
    };
    const ds = await terrio.openUrl(server.url + "grid.fgb", { blockSize: 512, fetch: failing });
    await assert.rejects(ds.read({ bbox: [-180, 0, 180, 0.5] }), /HTTP status 500/);
    assert.ok(broken, "no round had 10 requests in flight");
    assert.ok(cancelled >= 1, `${cancelled} bodies cancelled`);
  } finally {
    server.close();
    rmSync(dir, { recursive: true });
  }
});

test("remote file ranges validate exposed positions and allow hidden headers", async () => {
  const { mkdtempSync, statSync, writeFileSync, rmSync } = await import("node:fs");
  const { tmpdir } = await import("node:os");
  const dir = mkdtempSync(join(tmpdir(), "terrio-range-validation-"));
  writeGrid(dir, writeFileSync);
  const server = await serve(dir);
  try {
    const url = server.url + "grid.fgb";
    const shifted = async (url, options) => {
      const response = await fetch(url, options);
      if (response.status !== 206) return response;
      const headers = new Headers(response.headers);
      headers.set("Content-Range", headers.get("Content-Range").replace(
        /bytes (\d+)-(\d+)\//,
        (_, first, last) => `bytes ${BigInt(first) + 1n}-${BigInt(last) + 1n}/`,
      ));
      return new Response(response.body, { status: 206, headers });
    };
    await assert.rejects(terrio.openUrl(url, { blockSize: 512, fetch: shifted }), /Content-Range/);
    let corrupt = false;
    const late = await terrio.openUrl(url, {
      blockSize: 512, fetch: (url, options) => corrupt ? shifted(url, options) : fetch(url, options),
    });
    corrupt = true;
    await assert.rejects(late.read({ bbox: [-180, 0, 180, 0.5] }), /Content-Range/);
    const hidden = await terrio.openUrl(url, {
      blockSize: 512, fetch: async (url, options) => {
        const response = await fetch(url, options);
        const headers = new Headers(response.headers);
        headers.delete("Content-Range");
        return new Response(response.body, { status: response.status, headers });
      },
    });
    const fullSize = statSync(join(dir, "grid.fgb")).size;
    assert.equal(hidden.size, fullSize);
    const layer = await hidden.read({ bbox: [-180, 0, 180, 0.5] });
    assert.equal(layer.toGeoJSON().features.length, 200);
    // A 206 HEAD with a capped Content-Length uses the total from an exposed Content-Range.
    const capped = await terrio.openUrl(url, {
      blockSize: 512, fetch: async (url, options) => {
        if (options?.method === "HEAD") {
          return new Response(null, {
            status: 206,
            headers: { "Content-Range": `bytes 0-511/${fullSize}`, "Content-Length": "512" },
          });
        }
        const response = await fetch(url, options);
        const headers = new Headers(response.headers);
        headers.delete("Content-Range");
        return new Response(response.body, { status: response.status, headers });
      },
    });
    assert.equal(capped.size, fullSize);
    // A 206 HEAD with an unknown Content-Range total (`*`) is rejected rather than trusting a partial length.
    await assert.rejects(terrio.openUrl(url, {
      blockSize: 512, fetch: async (url, options) => {
        if (options?.method === "HEAD") {
          return new Response(null, {
            status: 206,
            headers: { "Content-Range": "bytes 0-511/*", "Content-Length": "512" },
          });
        }
        const response = await fetch(url, options);
        const headers = new Headers(response.headers);
        headers.delete("Content-Range");
        return new Response(response.body, { status: response.status, headers });
      },
    }), /Content-Length/);
    // A server that rejects Range on HEAD falls back to a plain HEAD.
    let headFallback = false;
    const noRangedHead = await terrio.openUrl(url, {
      blockSize: 512, fetch: async (url, options) => {
        if (options?.method === "HEAD") {
          if (options.headers?.Range) return new Response(null, { status: 400 });
          headFallback = true;
          return new Response(null, { status: 200, headers: { "Content-Length": String(fullSize) } });
        }
        const response = await fetch(url, options);
        const headers = new Headers(response.headers);
        headers.delete("Content-Range");
        return new Response(response.body, { status: response.status, headers });
      },
    });
    assert.ok(headFallback);
    assert.equal(noRangedHead.size, fullSize);
  } finally {
    server.close();
    rmSync(dir, { recursive: true });
  }
});

// The CRS is known once open, before any read, and is that of the file read whole.
test("remote vector files give their CRS", async () => {
  const { mkdtempSync, writeFileSync, rmSync } = await import("node:fs");
  const { tmpdir } = await import("node:os");
  const dir = mkdtempSync(join(tmpdir(), "terrio-remote-crs-"));
  const custom = "+proj=laea +lat_0=12 +lon_0=34 +datum=WGS84 +units=m";
  const point = { type: "Point", coordinates: [500000, 4000000] };
  const server = await serve(dir);
  try {
    for (const format of needs("parquet") ? ["fgb"] : ["fgb", "parquet"]) {
      for (const [i, crs] of ["EPSG:32632", "EPSG:4326", custom, undefined].entries()) {
        const name = `${i}.${format}`;
        const written = terrio.fromGeoJSON(point, "a", crs);
        const bytes = written.toBytes(name);
        writeFileSync(join(dir, name), bytes);
        const remote = await terrio.openUrl(server.url + name);
        const opened = remote.crs;
        assert.equal(opened, terrio.open(bytes, name).crs, name);
        assert.equal((await remote.read({})).crs, opened, name);
        if (i < 2) assert.equal(opened, crs);
        if (i === 2) assert.match(opened, /Azimuthal/);
      }
    }
  } finally {
    server.close();
    rmSync(dir, { recursive: true });
  }
});

test("remote files read with range requests", async () => {
  const { mkdtempSync, writeFileSync, rmSync } = await import("node:fs");
  const { tmpdir } = await import("node:os");
  const dir = mkdtempSync(join(tmpdir(), "terrio-remote-"));
  // A COG, a FlatGeobuf, a GeoParquet file, PMTiles and COPC, written by terrio.
  const data = new Float32Array(1500 * 1200).map((_, i) => i % 7919);
  const dem = terrio.rasterFromArray(data, 1500, 1200, [500000, 10, 0, 4100000, 0, -10], "EPSG:32610", -1);
  writeFileSync(join(dir, "dem.tif"), dem.toBytes("dem.tif", { format: "COG", compress: "DEFLATE" }));
  const cells = { type: "FeatureCollection", features: [] };
  for (let i = 0; i < 50; i++) {
    for (let j = 0; j < 30; j++) {
      const [x, y] = [-170 + i * 6, -80 + j * 5];
      cells.features.push({ type: "Feature", properties: { id: i * 30 + j }, geometry: { type: "Polygon", coordinates: [[[x, y], [x + 4, y], [x + 4, y + 4], [x, y + 4], [x, y]]] } });
    }
  }
  const layer = terrio.fromGeoJSON(cells, "cells");
  writeFileSync(join(dir, "cells.fgb"), layer.toBytes("cells.fgb"));
  const [parquet, points] = [!needs("parquet"), !needs("pointcloud")];
  if (parquet) writeFileSync(join(dir, "cells.parquet"), layer.toBytes("cells.parquet"));
  writeFileSync(join(dir, "cells.pmtiles"), layer.toBytes("cells.pmtiles", { maxzoom: 4 }));
  const n = 20000;
  const pts = { x: new Float64Array(n), y: new Float64Array(n), z: new Float64Array(n) };
  for (let i = 0; i < n; i++) [pts.x[i], pts.y[i], pts.z[i]] = [(i * 7919) % 1000, (i * 104729) % 1000, i % 50];
  if (points) writeFileSync(join(dir, "pts.copc.laz"), terrio.pointsFromArrays(pts, "EPSG:32610").toBytes("pts.copc.laz"));
  const server = await serve(dir);
  try {
    const cog = await terrio.openUrl(server.url + "dem.tif", { blockSize: 16384 });
    assert.deepEqual([cog.kind, cog.format, cog.width, cog.height, cog.crs], ["raster", "GTiff", 1500, 1200, "EPSG:32610"]);
    assert.ok(cog.overviews.length > 0);
    const w = await cog.readBand(1, [600, 500, 100, 80]);
    assert.ok(w instanceof Float32Array);
    assert.deepEqual([...w], [...dem.readBand(1, [600, 500, 100, 80])]);
    // The headers and the two tiles under the window.
    assert.ok(cog.stats().bytes < cog.size / 3, `${cog.stats().bytes} of ${cog.size} bytes`);
    const ovr = await cog.readBand(1, undefined, 0);
    assert.equal(ovr.length, cog.overviews[0][0] * cog.overviews[0][1]);
    const sub = await cog.read({ window: [0, 0, 64, 32] });
    assert.deepEqual([sub.kind, sub.width, sub.height], ["raster", 64, 32]);
    // Reads awaited together, with a cache too small to keep their blocks: they run in turn, so
    // that one read's trimming does not evict the blocks another fetched and still needs.
    const busy = await terrio.openUrl(server.url + "dem.tif", { blockSize: 4096, cacheSize: 4096 });
    const windows = [[0, 0, 300, 200], [1200, 1000, 300, 200], [600, 500, 100, 80], [50, 900, 200, 250]];
    const reads = await Promise.all(windows.map((w) => busy.readBand(1, w)));
    windows.forEach((w, k) => assert.deepEqual([...reads[k]], [...dem.readBand(1, w)], `window ${w}`));

    const fgb = await terrio.openUrl(server.url + "cells.fgb");
    assert.equal(fgb.info().feature_count, 1500);
    const before = fgb.stats().bytes;
    // The squares that intersect the box, edges included (as ogr2ogr -spat keeps them).
    const expected = cells.features
      .filter((f) => {
        const [[x0, y0], , [x1, y1]] = f.geometry.coordinates[0];
        return x0 <= 10 && x1 >= 0 && y0 <= 10 && y1 >= 0;
      })
      .map((f) => f.properties.id);
    assert.equal(expected.length, 9);
    const hits = (await fgb.read({ bbox: [0, 0, 10, 10] })).toGeoJSON().features;
    assert.deepEqual(hits.map((f) => f.properties.id).sort((a, b) => a - b), expected);
    // An inverted bbox searches the index by its corners' extent.
    const flipped = (await fgb.read({ bbox: [10, 10, 0, 0] })).toGeoJSON().features;
    assert.deepEqual(flipped.map((f) => f.properties.id).sort((a, b) => a - b), expected);
    assert.ok(fgb.stats().bytes - before < fgb.size / 4);

    const pq = parquet && (await terrio.openUrl(server.url + "cells.parquet"));
    let small, misnamed;
    if (pq) {
      // Opened from its end, where the footer is: one request, not the first block and then the end.
      const requests = server.stats.requests;
      small = await terrio.openUrl(server.url + "cells.parquet", { blockSize: 4096 });
      assert.equal(server.stats.requests - requests, 1);
      assert.deepEqual(small.info().rowGroups, pq.info().rowGroups);
      // The end asked for, answered with other bytes whose header hides the total: refused, not
      // stored as the end.
      const whole = readFileSync(join(dir, "cells.parquet"));
      const misplaced = async (url, init) => {
        if (init?.headers?.Range === "bytes=-8192") {
          return new Response(whole.subarray(0, 8192), { status: 206, headers: { "Content-Range": "bytes 0-8191/*" } });
        }
        return fetch(url, init);
      };
      await assert.rejects(terrio.openUrl(server.url + "cells.parquet", { blockSize: 4096, fetch: misplaced }), /Content-Range/);
      // Another format under a GeoParquet name: found by its first bytes, as before.
      writeFileSync(join(dir, "dem.parquet"), readFileSync(join(dir, "dem.tif")));
      misnamed = await terrio.openUrl(server.url + "dem.parquet");
      assert.deepEqual([misnamed.kind, misnamed.width], ["raster", 1500]);
      const groups = pq.info().rowGroups;
      assert.equal(groups.reduce((s, g) => s + g.rows, 0), 1500);
      const last = await pq.read({ rowGroups: [groups.length - 1] });
      assert.equal(last.toGeoJSON().features.length, groups.at(-1).rows);
      const inBox = (await pq.read({ bbox: [0, 0, 10, 10] })).toGeoJSON().features;
      assert.deepEqual(inBox.map((f) => f.properties.id).sort((a, b) => a - b), expected);
      // An inverted bbox is taken by its corners' extent.
      const inverted = (await pq.read({ bbox: [10, 10, 0, 0] })).toGeoJSON().features;
      assert.deepEqual(inverted.map((f) => f.properties.id).sort((a, b) => a - b), expected);
      const ids = (await pq.read({ columns: ["ID"], bbox: [0, 0, 10, 10] })).toGeoJSON().features;
      assert.deepEqual(ids.map((f) => f.properties.id).sort((a, b) => a - b), expected);
      const shapes = (await pq.read({ columns: [] })).toGeoJSON().features;
      assert.equal(shapes.length, 1500);
      assert.equal(shapes[0].properties, null); // no fields
      assert.ok(shapes[0].geometry);
      await assert.rejects(pq.read({ columns: ["nope"] }), /nope/);
    }

    const tiles = await terrio.openUrl(server.url + "cells.pmtiles");
    assert.equal(tiles.kind, "tiles");
    const tile = await tiles.getTile(0, 0, 0);
    assert.ok(tile instanceof Uint8Array && tile.length > 0);
    assert.equal(await tiles.getTile(4, 15, 0), undefined);
    const vt = await tiles.read({ zoom: 4, bbox: [0, 0, 1e6, 1e6] });
    assert.ok(vt.toGeoJSON().features.length > 0);

    const copc = points && (await terrio.openUrl(server.url + "pts.copc.laz"));
    if (copc) {
      assert.deepEqual([copc.kind, copc.format, copc.crs], ["pointcloud", "COPC", "EPSG:32610"]);
      const box = await copc.read({ bounds: [100, 100, 300, 300] });
      const all = terrio.readPoints(readFileSync(join(dir, "pts.copc.laz")), "pts.copc.laz", { bounds: [100, 100, 300, 300] });
      assert.equal(box.length, all.length);
      const coarse = await copc.read({ maxLevel: 0 });
      assert.equal(coarse.length, terrio.readPoints(readFileSync(join(dir, "pts.copc.laz")), "pts.copc.laz", { maxLevel: 0 }).length);
    }

    await assert.rejects(terrio.openUrl(server.url + "missing.tif"), /404/);
    // The requests the server saw are those terrio counted.
    const counted = [cog, busy, fgb, pq, small, misnamed, tiles, copc].filter(Boolean).reduce((s, d) => s + d.stats().bytes, 0);
    assert.equal(counted, server.stats.bytes);
  } finally {
    server.close();
    rmSync(dir, { recursive: true });
  }
});

test("translate reads the overview -ovr selects", () => {
  // A Float32 COG with overviews, as bytes and opened: an output of an overview's size reads that
  // overview by default (AUTO), as gdal_translate does, and full resolution with NONE.
  const [w, h] = [1024, 1024];
  const data = new Float32Array(w * h).map((_, i) => (i * 7919) % 1000);
  const mem = terrio.rasterFromArray(data, w, h, [0, 1, 0, 1024, 0, -1], "EPSG:3857");
  const bytes = mem.toBytes("pyramid.tif", { format: "COG", compress: "DEFLATE" });
  const opened = terrio.open(bytes, "pyramid.tif");
  const ovr = opened.overviews;
  assert.ok(ovr.length >= 1, JSON.stringify(ovr));
  const [ow, oh] = ovr[0];
  const level = [...opened.readBand(1, undefined, 0)];
  for (const src of [opened, bytes, { bytes, filename: "pyramid.tif" }]) {
    for (const overview of [undefined, "AUTO", "AUTO-0", 0, "0"]) {
      const out = terrio.translate(src, { outsize: [ow, oh], resampling: "average", overview });
      assert.deepEqual([out.width, out.height], [ow, oh]);
      assert.deepEqual([...out.readBand(1)], level, `overview ${overview}`);
    }
    const full = terrio.translate(src, { outsize: [ow, oh], resampling: "average", overview: "NONE" });
    assert.notDeepEqual([...full.readBand(1)], level);
    assert.deepEqual([...full.readBand(1)], [...terrio.translate(mem, { outsize: [ow, oh], resampling: "average" }).readBand(1)]);
    // A window, from a level named, at that level's resolution.
    const win = terrio.translate(src, { srcwin: [100, 60, 400, 300], overview: 0 });
    assert.deepEqual([win.width, win.height], [200, 150]);
  }
  assert.throws(() => terrio.translate(opened, { overview: "invalid" }), /overview/i);
  // Bytes of a format decoded whole are translated at full resolution, as before.
  const asc = new TextEncoder().encode("ncols 4\nnrows 2\nxllcorner 0\nyllcorner 0\ncellsize 1\n1 2 3 4\n5 6 7 8\n");
  const small = terrio.translate({ bytes: asc, filename: "grid.asc" }, { srcwin: [1, 0, 2, 2] });
  assert.deepEqual([...small.readBand(1)], [2, 3, 6, 7]);
  // Bytes that are not a raster are still refused.
  assert.throws(() => terrio.translate({ bytes: new Uint8Array([73, 73, 42, 0, 0, 0, 0, 0]), filename: "bad.tif" }, {}));
  // A level is refused, before any whole decode, for bytes the lazy reader cannot open.
  for (const overview of [0, "AUTO-1"]) {
    assert.throws(
      () => terrio.translate({ bytes: new Uint8Array([73, 73, 42, 0, 0, 0, 0, 0]), filename: "bad.tif" }, { overview }),
      /needs a raster read by window; 'bad\.tif' is read whole \(/,
    );
  }
});

test("translate AUTO-0 keeps the whole-read byte fallback", () => {
  const asc = new TextEncoder().encode("ncols 4\nnrows 2\nxllcorner 0\nyllcorner 0\ncellsize 1\n1 2 3 4\n5 6 7 8\n");
  for (const overview of ["AUTO", "AUTO-0"]) {
    const out = terrio.translate({ bytes: asc, filename: "grid.asc" }, { srcwin: [1, 0, 2, 2], overview });
    assert.deepEqual([...out.readBand(1)], [2, 3, 6, 7]);
  }
  const invalid = { bytes: new Uint8Array([73, 73, 42, 0, 0, 0, 0, 0]), filename: "bad.tif" };
  let autoError;
  try {
    terrio.translate(invalid, { overview: "AUTO" });
  } catch (error) {
    autoError = error.message;
  }
  assert.ok(autoError, "invalid TIFF bytes must fail in the whole-read backend");
  assert.throws(() => terrio.translate(invalid, { overview: "AUTO-0" }), { message: autoError });
});

test("fixed empty resampled windows keep typed nodata and masks", () => {
  for (const Type of [Uint8Array, Uint16Array, Float32Array, Float64Array]) {
    const nodata = Type === Float32Array || Type === Float64Array ? 7.25 : 7;
    const source = terrio.rasterFromArray(new Type(20000).fill(1), 100, 100,
      [0, 1, 0, 100, 0, -1], "EPSG:4326", nodata);
    const options = { bands: [2, 1, 2], size: [512, 512], window: [99.9999, 0, 0.0001, 100], overview: "NONE" };
    const pixels = source.readResampled(options);
    const masks = source.readResampledMasks(options);
    assert.ok(pixels instanceof Type);
    assert.equal(pixels.length, 3 * 512 * 512);
    assert.ok(pixels.every((value) => value === nodata));
    assert.equal(masks.length, pixels.length);
    assert.ok(masks.every((value) => value === 0));
  }
});

test("native 64-bit TIFF nodata masks preserve exact integer tags", () => {
  // Minimal uncompressed TIFFs, with an ASCII nodata tag independent of JavaScript Number.
  // Their native integer values and masks were also checked with GDAL 3.10.3.
  const fixture = (nodata, adjacent, signed) => {
    const text = new TextEncoder().encode(`${nodata}\0`);
    // Offsets are filled in once the IFD size is known from the tag list itself.
    const tags = [
      [256, 4, 1, 4], [257, 4, 1, 1], [258, 3, 1, 64], [259, 3, 1, 1],
      [262, 3, 1, 1], [273, 4, 1, null], [277, 3, 1, 1], [278, 4, 1, 1],
      [279, 4, 1, 32], [339, 3, 1, signed ? 2 : 1], [42113, 2, text.length, null],
    ];
    const tagCount = tags.length;
    const textOffset = 8 + 2 + tagCount * 12 + 4;
    const dataOffset = Math.ceil((textOffset + text.length) / 8) * 8;
    tags.find(([tag]) => tag === 273)[3] = dataOffset;
    tags.find(([tag]) => tag === 42113)[3] = textOffset;
    const bytes = new Uint8Array(dataOffset + 32);
    const view = new DataView(bytes.buffer);
    view.setUint16(0, 0x4949, true);
    view.setUint16(2, 42, true);
    view.setUint32(4, 8, true);
    view.setUint16(8, tagCount, true);
    tags.forEach(([tag, type, count, value], i) => {
      const at = 10 + i * 12;
      view.setUint16(at, tag, true);
      view.setUint16(at + 2, type, true);
      view.setUint32(at + 4, count, true);
      view.setUint32(at + 8, value, true);
    });
    bytes.set(text, textOffset);
    [nodata, adjacent, nodata, 10n].forEach((value, i) => {
      if (signed) view.setBigInt64(dataOffset + i * 8, value, true);
      else view.setBigUint64(dataOffset + i * 8, value, true);
    });
    return bytes;
  };
  for (const [nodata, adjacent, signed] of [
    [18446744073709551614n, 18446744073709551615n, false],
    [9007199254740993n, 9007199254740992n, false],
    [9007199254740993n, 9007199254740992n, true],
    [-9007199254740993n, -9007199254740992n, true],
  ]) {
    const source = terrio.open(fixture(nodata, adjacent, signed), "integer.tif");
    try {
      const options = { bands: [1], size: [4, 1], overview: "NONE" };
      assert.deepEqual([...source.readResampledMasks(options)], [0, 255, 0, 255]);
      const together = source.readResampledWithMasks(options);
      assert.deepEqual([...together.data], [nodata, adjacent, nodata, 10n]);
      assert.deepEqual([...together.masks], [0, 255, 0, 255]);
      assert.deepEqual([...source.readResampledMasks({ ...options, window: [1, 0, 2, 1] })], [255, 255, 0, 0]);
    } finally {
      source.free();
    }
  }
});

test("resampled reads from overviews, local and remote", async () => {
  const { mkdtempSync, writeFileSync, rmSync } = await import("node:fs");
  const { tmpdir } = await import("node:os");
  const dir = mkdtempSync(join(tmpdir(), "terrio-resampled-"));
  // Two UInt16 bands, nodata 0 in a block, as a COG (with overviews).
  const [w, h] = [1500, 1200];
  const data = new Uint16Array(2 * w * h).map((_, i) => 1 + (i % 7919));
  for (let y = 100; y < 300; y++) for (let x = 200; x < 400; x++) data[y * w + x] = 0;
  const mem = terrio.rasterFromArray(data, w, h, [500000, 10, 0, 4100000, 0, -10], "EPSG:32610", 0);
  const bytes = mem.toBytes("dem.tif", { format: "COG", compress: "DEFLATE" });
  writeFileSync(join(dir, "dem.tif"), bytes);
  const local = terrio.open(bytes, "dem.tif");
  const ovr = local.overviews;
  assert.ok(ovr.length >= 2, JSON.stringify(ovr));
  const server = await serve(dir);
  try {
    const remote = await terrio.openUrl(server.url + "dem.tif", { blockSize: 16384 });
    for (const ds of [local, remote]) {
      const read = async (o) => await ds.readResampled(o);
      // A window of the output's size is a plain read.
      const plain = await read({ bands: [2], window: [600, 500, 100, 80], size: [100, 80] });
      assert.ok(plain instanceof Uint16Array);
      assert.deepEqual([...plain], [...local.readBand(2, [600, 500, 100, 80])]);
      // An output of an overview's size reads that overview (AUTO, and the level named).
      const [ow, oh] = ovr[1];
      const level = local.readBand(1, undefined, 1);
      for (const overview of [undefined, "AUTO", 1, "1"]) {
        const got = await read({ bands: [1], size: [ow, oh], resampling: "average", overview });
        assert.deepEqual([...got], [...level], `overview ${overview}`);
      }
      // Nearest neighbour from full resolution samples GDAL's pixel centres: 2i + 1 at half size.
      const half = await read({ bands: [1], window: [0, 0, 400, 300], size: [200, 150], overview: "NONE" });
      for (const [i, j] of [[0, 0], [10, 7], [199, 149], [150, 60]]) {
        assert.equal(half[j * 200 + i], data[(2 * j + 1) * w + 2 * i + 1], `pixel ${i}, ${j}`);
      }
      // Several bands, band after band; masks 0 where nodata weighs everything.
      const both = await read({ size: [150, 120], resampling: "average" });
      assert.equal(both.length, 2 * 150 * 120);
      const masks = await ds.readResampledMasks({ size: [150, 120], resampling: "average" });
      assert.ok(masks instanceof Uint8Array);
      assert.equal(masks.length, 2 * 150 * 120);
      assert.equal(masks[15 * 150 + 30], 0);
      assert.equal(both[15 * 150 + 30], 0);
      assert.equal(masks[100 * 150 + 100], 255);
      const together = await ds.readResampledWithMasks({ size: [150, 120], resampling: "average" });
      assert.deepEqual([...together.data], [...both]);
      assert.deepEqual([...together.masks], [...masks]);
      // A fractional window.
      const frac = await read({ bands: [1], window: [10.5, 20.25, 400.5, 300.75], size: [61, 52], resampling: "bilinear" });
      assert.equal(frac.length, 61 * 52);
      // Nearest neighbour samples the fractional window's pixel centres, not the truncated one's.
      const [fw, fh, fx, fy, fxs, fys] = [27, 23, 10.5, 20.25, 40.5, 30.75];
      const near = await read({ bands: [1], window: [fx, fy, fxs, fys], size: [fw, fh], overview: "NONE" });
      const pick = (o, n, size) => Array.from({ length: size }, (_, i) => Math.floor((i + 0.5) * (n / size) + o + 1e-10));
      const [cols, rows] = [pick(fx, fxs, fw), pick(fy, fys, fh)];
      const [tcols, trows] = [pick(10, 40, fw), pick(20, 30, fh)];
      assert.ok(cols.some((c, i) => c !== tcols[i]) && rows.some((r, j) => r !== trows[j]));
      const expect = rows.flatMap((r) => cols.map((c) => data[r * w + c]));
      assert.deepEqual([...near], expect);
      // Errors.
      await assert.rejects(async () => read({ bands: [1] }), /size/);
      await assert.rejects(async () => read({ size: [10, 10], resampling: "gauss" }), /resampling/);
      await assert.rejects(async () => read({ size: [10, 10], overview: "SOME" }), /overview/i);
      await assert.rejects(async () => read({ size: [10, 10], outSize: [1, 1] }), /unknown field/);
      await assert.rejects(async () => read({ size: [10, 10], bands: [3] }), /band/);
    }
    // Remote: the same pixels as local; a small output fetches an overview's tiles, not the image.
    const small = await terrio.openUrl(server.url + "dem.tif", { blockSize: 16384 });
    const got = await small.readResampled({ size: [150, 120], resampling: "average" });
    assert.deepEqual([...got], [...local.readResampled({ size: [150, 120], resampling: "average" })]);
    const reduced = small.stats().bytes;
    const full = await terrio.openUrl(server.url + "dem.tif", { blockSize: 16384 });
    await full.readResampled({ size: [150, 120], resampling: "average", overview: "NONE" });
    assert.ok(reduced * 4 < full.stats().bytes, `${reduced} bytes from the overview, ${full.stats().bytes} from full resolution`);
  } finally {
    server.close();
    rmSync(dir, { recursive: true });
  }
});

test("a remote GeoTIFF opens in one request of its first block", async () => {
  const { mkdtempSync, writeFileSync, rmSync } = await import("node:fs");
  const { tmpdir } = await import("node:os");
  const dir = mkdtempSync(join(tmpdir(), "terrio-open-"));
  const data = Uint16Array.from({ length: 1024 * 768 }, (_, i) => i % 4093);
  const dem = terrio.rasterFromArray(data, 1024, 768, [500000, 10, 0, 4100000, 0, -10], "EPSG:32610");
  writeFileSync(join(dir, "dem.tif"), dem.toBytes("dem.tif", { format: "COG", compress: "DEFLATE", tileSize: 128 }));
  const server = await serve(dir);
  try {
    const dataset = await terrio.openUrl(server.url + "dem.tif", { blockSize: 16384 });
    // Its headers are in the first block: the open is that one range request, and the size and
    // overviews come with it.
    assert.deepEqual(dataset.stats(), { requests: 1, bytes: 16384 });
    assert.deepEqual([dataset.width, dataset.height, dataset.count, dataset.dtype], [1024, 768, 1, "uint16"]);
    assert.ok(dataset.overviews.length > 0);
    // The CRS, from the remote dataset and from a read's dataset.
    const window = [100, 200, 64, 32];
    const read = await dataset.read({ window });
    assert.equal(dataset.crs, "EPSG:32610");
    assert.equal(read.crs, "EPSG:32610");
    assert.deepEqual([...await dataset.readBand(1, window)], [...read.readBand(1)]);
    assert.deepEqual([...read.readBand(1)], [...dem.readBand(1, window)]);
  } finally {
    server.close();
    rmSync(dir, { recursive: true });
  }
});

// Opening a GeoTIFF reads its CRS from the EPSG table. The table is in chunks that compress on their
// own, and the open decompresses a few of them, not the table (7.7 MB, indexed): the process's peak
// resident size rises by about 1 MB over the open, by 14 to 21 MB when the whole table is read.
test("opening a remote GeoTIFF reads its CRS from a few chunks of the EPSG table", { skip: process.env.TERRIO_JS_LOAD && "runs the module itself" }, async () => {
  const { mkdtempSync, writeFileSync, rmSync } = await import("node:fs");
  const { tmpdir } = await import("node:os");
  const { execFile } = await import("node:child_process");
  const { fileURLToPath } = await import("node:url");
  const dir = mkdtempSync(join(tmpdir(), "terrio-chunks-"));
  const raster = terrio.rasterFromArray(Uint8Array.from({ length: 256 * 256 }, (_, i) => i % 251), 256, 256, [500000, 10, 0, 4100000, 0, -10], "EPSG:32633");
  writeFileSync(join(dir, "c.tif"), raster.toBytes("c.tif", { format: "COG", compress: "DEFLATE" }));
  const server = await serve(dir);
  const script = `
    import { createRequire } from "node:module";
    const [pkg, url] = process.argv.slice(1);
    const terrio = createRequire(import.meta.url)(pkg);
    const before = process.resourceUsage().maxRSS;
    const remote = await terrio.openUrl(url);
    const after = process.resourceUsage().maxRSS;
    console.log(JSON.stringify({ crs: remote.crs, growth: (after - before) / 1024 }));
  `;
  try {
    const pkg = fileURLToPath(new URL(process.env.TERRIO_JS_PKG ?? "../pkg-node/terrio.js", import.meta.url));
    const { stdout } = await new Promise((resolve, reject) =>
      execFile(process.execPath, ["--input-type=module", "-e", script, pkg, server.url + "c.tif"], (e, stdout, stderr) =>
        e ? reject(new Error(`${e.message}\n${stderr}`)) : resolve({ stdout })));
    const { crs, growth } = JSON.parse(stdout);
    assert.equal(crs, "EPSG:32633");
    assert.ok(growth < 8, `opening grew the process by ${growth.toFixed(1)} MB`);
  } finally {
    server.close();
    rmSync(dir, { recursive: true });
  }
});

test("remote real files read with range requests, as GDAL reads them", { skip: needs("parquet", "pointcloud") || SKIP_DATA }, async (t) => {
  if (!existsSync(join(DATA, "ne_places_rg.parquet"))) return t.skip("ne_places_rg.parquet is missing");
  const server = await serve(DATA);
  try {
    const cog = await terrio.openUrl(server.url + "usgs_dem.tif");
    const local = terrio.open(readFileSync(join(DATA, "usgs_dem.tif")), "usgs_dem.tif");
    const w = await cog.readBand(1, [1500, 1500, 512, 512]);
    assert.deepEqual([...w], [...local.readBand(1, [1500, 1500, 512, 512])]);
    const o = await cog.readBand(1, [0, 0, 400, 400], 1);
    assert.deepEqual([...o], [...local.readBand(1, [0, 0, 400, 400], 1)]);
    assert.ok(cog.stats().bytes < cog.size / 8, `${cog.stats().bytes} of ${cog.size}`);
    // GDAL's -spat results.
    const fgb = await terrio.openUrl(server.url + "UScounties.fgb");
    const ids = (await fgb.read({ bbox: [-100, 35, -95, 40] })).toGeoJSON().features.length;
    assert.equal(ids, 138);
    assert.ok(fgb.stats().bytes < fgb.size / 4);
    const pq = await terrio.openUrl(server.url + "ne_places_rg.parquet");
    assert.deepEqual(pq.info().rowGroups.map((g) => g.rows), [1000, 1000, 1000, 1000, 1000, 1000, 1000, 342]);
    assert.equal((await pq.read({ bbox: [0, 40, 20, 55] })).toGeoJSON().features.length, 306);
    const copc = await terrio.openUrl(server.url + "pointcloud/madison.copc.laz");
    const h = copc.info();
    const [cx, cy] = [(h.min[0] + h.max[0]) / 2, (h.min[1] + h.max[1]) / 2];
    const opts = { bounds: [cx - 100, cy - 100, cx + 100, cy + 100], maxLevel: 3 };
    const remote = await copc.read(opts);
    const whole = terrio.readPoints(readFileSync(join(DATA, "pointcloud", "madison.copc.laz")), "madison.copc.laz", opts);
    assert.equal(remote.length, whole.length);
    assert.deepEqual([...remote.get("z").slice(0, 100)], [...whole.get("z").slice(0, 100)]);
    assert.ok(copc.stats().bytes < copc.size / 3);
    const pm = await terrio.openUrl(server.url + "cb_2018_us_zcta510_500k.pmtiles");
    const vt = await pm.read({ zoom: 7, bbox: [-9000000, 4000000, -8900000, 4100000] });
    assert.ok(vt.toGeoJSON().features.length > 0);
    assert.ok(pm.stats().bytes < pm.size / 10);
  } finally {
    server.close();
  }
});

test("an Icechunk repository is opened by its link", { skip: needs("zarr"), timeout: 60000 }, async () => {
  const server = await serve((await import("node:url")).fileURLToPath(new URL("../../crates/terrio/tests/data/icechunk/", import.meta.url)));
  try {
    for (const [url, options] of [["v2", { format: "Zarr" }], ["v2/", { format: "Zarr" }], ["v1", { format: "Zarr" }]]) {
      const z = await terrio.openUrl(server.url + url, { array: "dem", ...options });
      assert.deepEqual([z.kind, z.format, z.width, z.height, z.count], ["raster", "Zarr", 70, 80, 1], url);
      assert.deepEqual(Array.from(await z.readBand(1, [2, 3, 2, 1])), [3 * 7919 + 4 * 31, 3 * 7919 + 9 * 31]);
    }
    // Known by its name too: there is no store of this one.
    await assert.rejects(terrio.openUrl(server.url + "none.icechunk", { array: "dem" }), /no Zarr metadata/);
  } finally {
    server.close();
  }
});

test("remote Zarr stores are read by window", { skip: needs("zarr"), timeout: 60000 }, async () => {
  const { mkdtempSync, mkdirSync, writeFileSync, rmSync, cpSync } = await import("node:fs");
  const { tmpdir } = await import("node:os");
  const dir = mkdtempSync(join(tmpdir(), "terrio-zarr-"));
  // A v3 array of 64 x 64 UInt16 values row * 100 + col, in shards of 32 x 32 holding inner chunks
  // of 8 x 8 (each shard's index of offsets and lengths at its end, then its CRC32C).
  const value = (r, c) => r * 100 + c;
  const crc32c = (bytes) => {
    let crc = ~0;
    for (const b of bytes) {
      crc ^= b;
      for (let k = 0; k < 8; k++) crc = crc & 1 ? (crc >>> 1) ^ 0x82f63b78 : crc >>> 1;
    }
    return ~crc >>> 0;
  };
  mkdirSync(join(dir, "s.zarr/a"), { recursive: true });
  writeFileSync(join(dir, "s.zarr/zarr.json"), JSON.stringify({ zarr_format: 3, node_type: "group", attributes: {} }));
  writeFileSync(
    join(dir, "s.zarr/a/zarr.json"),
    JSON.stringify({
      zarr_format: 3, node_type: "array", shape: [64, 64], data_type: "uint16", fill_value: 0, dimension_names: ["y", "x"],
      chunk_grid: { name: "regular", configuration: { chunk_shape: [32, 32] } },
      chunk_key_encoding: { name: "default", configuration: { separator: "/" } },
      attributes: { "spatial:transform": [10, 0, 500000, 0, -10, 4600000], "proj:code": "EPSG:32630" },
      codecs: [{ name: "sharding_indexed", configuration: {
        chunk_shape: [8, 8], codecs: [{ name: "bytes", configuration: { endian: "little" } }],
        index_codecs: [{ name: "bytes", configuration: { endian: "little" } }, { name: "crc32c" }], index_location: "end" } }],
    }),
  );
  for (const [sy, sx] of [[0, 0], [0, 1], [1, 0], [1, 1]]) {
    const body = new Uint16Array(32 * 32);
    const index = new DataView(new ArrayBuffer(16 * 16));
    for (let k = 0; k < 16; k++) {
      const [iy, ix] = [Math.floor(k / 4), k % 4];
      for (let r = 0; r < 8; r++) for (let c = 0; c < 8; c++) body[k * 64 + r * 8 + c] = value(sy * 32 + iy * 8 + r, sx * 32 + ix * 8 + c);
      index.setBigUint64(k * 16, BigInt(k * 128), true);
      index.setBigUint64(k * 16 + 8, 128n, true);
    }
    const idx = new Uint8Array(index.buffer);
    const crc = new DataView(new ArrayBuffer(4));
    crc.setUint32(0, crc32c(idx), true);
    mkdirSync(join(dir, `s.zarr/a/c/${sy}`), { recursive: true });
    writeFileSync(join(dir, `s.zarr/a/c/${sy}/${sx}`), Buffer.concat([new Uint8Array(body.buffer), idx, new Uint8Array(crc.buffer)]));
  }
  const server = await serve(dir);
  try {
    const z = await terrio.openUrl(server.url + "s.zarr", { array: "a", cacheSize: 0 });
    assert.deepEqual([z.kind, z.format, z.width, z.height, z.crs], ["raster", "Zarr", 64, 64, "EPSG:32630"]);
    const opened = z.stats().requests;
    // A window across two shards: their indexes, then the inner chunks it needs.
    const w = await z.readBand(1, [28, 10, 8, 4]);
    assert.deepEqual([w[0], w[31]], [value(10, 28), value(13, 35)]);
    assert.equal(z.stats().requests - opened, 4);
    // Another window of those shards: their indexes are kept.
    const v = await z.readBand(1, [40, 12, 2, 2]);
    assert.equal(v[3], value(13, 41));
    assert.equal(z.stats().requests - opened, 5);
    const fragment = await terrio.openUrl(server.url + "s.zarr?token=test#view", { array: "a", fetch: (url, options) => {
      assert.equal(new URL(url).searchParams.get("token"), "test");
      assert.equal(new URL(url).hash, "");
      return fetch(url, options);
    } });
    assert.equal((await fragment.readBand(1, [28, 10, 1, 1]))[0], value(10, 28));
    cpSync(join(dir, "s.zarr/a"), join(dir, "s.zarr/a#?"), { recursive: true });
    const encoded = await terrio.openUrl(server.url + "s.zarr", { array: "a#?" });
    assert.equal((await encoded.readBand(1, [28, 10, 1, 1]))[0], value(10, 28));
    // A denied shard must not be mistaken for an absent shard and replaced by fill values.
    const denied = await terrio.openUrl(server.url + "s.zarr", {
      array: "a", headers: { Authorization: "Bearer test" }, allowMissingMetadata403: true,
      fetch: (url, options) => url.includes("/c/") ? Promise.resolve(new Response("", { status: 403 })) : fetch(url, options),
    });
    await assert.rejects(denied.readBand(1, [0, 0, 1, 1]), /403/);
    // Rejected batches release every response without buffering an error body.
    let cancelled = 0;
    let shardRequests = 0;
    const failedBatch = await terrio.openUrl(server.url + "s.zarr", {
      array: "a",
      fetch: (url, options) => {
        if (!url.includes("/c/")) return fetch(url, options);
        const body = new ReadableStream({ cancel() { cancelled++; } });
        return Promise.resolve(new Response(body, { status: shardRequests++ === 0 ? 403 : 206 }));
      },
    });
    await assert.rejects(failedBatch.readBand(1, [0, 0, 64, 64]), /403/);
    assert.equal(shardRequests, 4);
    assert.equal(cancelled, shardRequests);
    // A body cancelled by another request's failure is cut short: it is not kept for later reads.
    // Shard indexes are suffix reads, whose length is checked only when Content-Range is exposed.
    let phase = 1;
    const cutShort = await terrio.openUrl(server.url + "s.zarr", {
      array: "a", cacheSize: 0,
      fetch: async (url, options) => {
        if (phase === 2 || !url.includes("/c/")) return fetch(url, options);
        if (url.endsWith("/c/0/0")) {
          await new Promise((resolve) => setTimeout(resolve, 50));
          return new Response("", { status: 403 });
        }
        const bytes = new Uint8Array(await (await fetch(url, options)).arrayBuffer());
        return new Response(new ReadableStream({ start(c) { c.enqueue(bytes.slice(0, 8)); } }), { status: 206 });
      },
    });
    await assert.rejects(cutShort.readBand(1, [0, 0, 64, 64]), /403/);
    phase = 2;
    assert.equal((await cutShort.readBand(1, [40, 0, 1, 1]))[0], value(0, 40));
    const shortRange = await terrio.openUrl(server.url + "s.zarr", {
      array: "a", fetch: (url, options) => url.includes("/c/")
        ? Promise.resolve(new Response(new Uint8Array(1), { status: 206 })) : fetch(url, options),
    });
    await assert.rejects(shortRange.readBand(1, [1, 1, 1, 1]), /range response|index|shard/i);
    const unknownTotal = await terrio.openUrl(server.url + "s.zarr", {
      array: "a", fetch: async (url, options) => {
        const response = await fetch(url, options);
        if (!url.includes("/c/")) return response;
        const headers = new Headers(response.headers);
        headers.set("Content-Range", headers.get("Content-Range").replace(/\/\d+$/, "/*"));
        return new Response(response.body, { status: 206, headers });
      },
    });
    assert.equal((await unknownTotal.readBand(1, [1, 1, 1, 1]))[0], 101);
    const misplacedRange = await terrio.openUrl(server.url + "s.zarr", {
      array: "a", fetch: async (url, options) => {
        const response = await fetch(url, options);
        if (!url.includes("/c/")) return response;
        const headers = new Headers(response.headers);
        headers.set("Content-Range", "bytes 0-259/2308");
        return new Response(response.body, { status: 206, headers });
      },
    });
    await assert.rejects(misplacedRange.readBand(1, [1, 1, 1, 1]), /Content-Range/);
    const overflowingRange = await terrio.openUrl(server.url + "s.zarr", {
      array: "a", fetch: (url, options) => url.includes("/c/")
        ? Promise.resolve(new Response(new Uint8Array(), {
          status: 206, headers: { "Content-Range": "bytes 0-18446744073709551615/*" },
        })) : fetch(url, options),
    });
    await assert.rejects(overflowingRange.readBand(1, [1, 1, 1, 1]), /Content-Range/);
    const forbiddenMetadata = (url, options) => url.endsWith("/.zmetadata")
      ? Promise.resolve(new Response("", { status: 403 })) : fetch(url, options);
    await assert.rejects(terrio.openUrl(server.url + "s.zarr", { array: "a", fetch: forbiddenMetadata }), /403/);
    const anonymous = await terrio.openUrl(server.url + "s.zarr", {
      array: "a", fetch: forbiddenMetadata, allowMissingMetadata403: true,
    });
    assert.equal((await anonymous.readBand(1, [1, 1, 1, 1]))[0], 101);
    mkdirSync(join(dir, "v2.zarr"));
    writeFileSync(join(dir, "v2.zarr/.zarray"), JSON.stringify({
      zarr_format: 2, shape: [2, 2], chunks: [2, 2], dtype: "<u2", compressor: null,
      fill_value: 0, order: "C", filters: null,
    }));
    await assert.rejects(terrio.openUrl(server.url + "v2.zarr", {
      allowMissingMetadata403: true,
      fetch: (url, options) => url.endsWith("/.zattrs")
        ? Promise.resolve(new Response("", { status: 403 })) : fetch(url, options),
    }), /403/);
    await assert.rejects(terrio.openUrl(server.url + "missing.zarr?token=secret#view"), e =>
      /no Zarr metadata/.test(e.message) && !e.message.includes("secret"));
    // A tiny inner chunk beyond 4 GiB: the WASM heap only holds its index and one 128-byte chunk.
    const largeOffset = 2 ** 32 + 128;
    const largeIndex = Buffer.alloc(260, 255);
    largeIndex.writeBigUInt64LE(BigInt(largeOffset), 0);
    largeIndex.writeBigUInt64LE(128n, 8);
    largeIndex.writeUInt32LE(crc32c(largeIndex.subarray(0, 256)), 256);
    const seen = [];
    const large = await terrio.openUrl(server.url + "s.zarr", {
      array: "a",
      fetch: (url, options) => {
        if (!url.includes("/c/")) return fetch(url, options);
        const range = new Headers(options.headers).get("Range");
        seen.push(range);
        return Promise.resolve(new Response(range.startsWith("bytes=-") ? largeIndex : new Uint8Array(new Uint16Array(64).fill(37).buffer), { status: 206 }));
      },
    });
    assert.equal((await large.readBand(1, [0, 0, 1, 1]))[0], 37);
    assert.ok(seen.includes(`bytes=${largeOffset}-${largeOffset + 127}`), seen.join(", "));
    // Explicit format takes precedence over the misleading suffix.
    const tif = terrio.rasterFromArray(new Uint16Array([1, 2, 3, 4]), 2, 2, [0, 1, 0, 2, 0, -1]);
    writeFileSync(join(dir, "image.zarr"), tif.toBytes("image.tif"));
    const explicit = await terrio.openUrl(server.url + "image.zarr", { format: "GTiff" });
    assert.deepEqual(Array.from(await explicit.readBand(1)), [1, 2, 3, 4]);
    await assert.rejects(terrio.openUrl(server.url + "missing.zarr"), /no Zarr metadata/);
  } finally {
    server.close();
    rmSync(dir, { recursive: true, force: true });
  }
});

// Public files (opt in with TERRIO_NETWORK_TESTS=1): the bytes fetched show that only the ranges
// needed are read.
test("remote public files", { skip: !process.env.TERRIO_NETWORK_TESTS && "TERRIO_NETWORK_TESTS is not set" }, async () => {
  const cog = await terrio.openUrl("https://prd-tnm.s3.amazonaws.com/StagedProducts/Elevation/1/TIFF/current/n40w106/USGS_1_n40w106.tif");
  assert.equal((await cog.readBand(1, [1500, 1500, 512, 512])).length, 512 * 512);
  assert.equal((await cog.readBand(1, undefined, 2)).length, cog.overviews[2][0] * cog.overviews[2][1]);
  const pm = await terrio.openUrl("https://r2-public.protomaps.com/protomaps-sample-datasets/cb_2018_us_zcta510_500k.pmtiles");
  assert.ok((await pm.getTile(7, 37, 48)).length > 0);
  const copc = await terrio.openUrl("https://s3.amazonaws.com/hobu-lidar/autzen-classified.copc.laz");
  assert.ok((await copc.read({ maxLevel: 1 })).length > 0);
  const fgb = await terrio.openUrl("https://flatgeobuf.org/test/data/UScounties.fgb");
  assert.equal((await fgb.read({ bbox: [-100, 35, -95, 40] })).toGeoJSON().features.length, 138);
  for (const d of [cog, pm, copc, fgb]) {
    const { requests, bytes } = d.stats();
    console.log(`${d.url}: ${requests} requests, ${bytes} of ${d.size} bytes (${((100 * bytes) / d.size).toFixed(2)}%)`);
    assert.ok(bytes < d.size / 4);
  }
});

// ─── More formats in memory ─────────────────────────────────────────────────────────────────────

test("netCDF, HDF5 and Zarr in memory; LERC, JPEG XL and JPEG GeoTIFFs", { skip: needs("netcdf-hdf5", "zarr") }, () => {
  const data = new Int16Array(2 * 30 * 20).map((_, i) => (i * 37) % 2000);
  const ds = terrio.rasterFromArray(data, 30, 20, [500000, 30, 0, 4100000, 0, -30], "EPSG:32610", -9999);
  for (const [name, options] of [
    ["x.nc", {}],
    ["x.nc", { creationOptions: { FORMAT: "NC4", COMPRESS: "DEFLATE" } }],
    ["x.zarr", {}],
    ["x.zarr", { creationOptions: { FORMAT: "ZARR_V3" }, compress: "ZSTD" }],
  ]) {
    const bytes = ds.toBytes(name, options);
    // Zarr stores come back zipped.
    const back = terrio.open(bytes, name.endsWith(".zarr") ? "x.zip" : name);
    assert.deepEqual([back.width, back.height, back.count, back.crs], [30, 20, 2, "EPSG:32610"], name);
    assert.deepEqual([...back.transform], [500000, 30, 0, 4100000, 0, -30], name);
    assert.deepEqual([...back.readBand(2)], [...data.slice(600)], name);
  }
  // A netCDF-4 file is HDF5: read through the HDF5 driver by its name.
  const nc4 = ds.toBytes("x.nc", { creationOptions: { FORMAT: "NC4" } });
  assert.equal(terrio.open(nc4, "x.h5").width, 30);
  // Lossless GeoTIFF compressions, and JPEG.
  const bytes8 = new Uint8Array(3 * 64 * 48).map((_, i) => (i % 64) * 2 + Math.floor(i / 64) % 48);
  const rgb = terrio.rasterFromArray(bytes8, 64, 48, [0, 1, 0, 48, 0, -1], "EPSG:3857");
  for (const options of [{ compress: "LERC" }, { compress: "LERC_ZSTD", tileSize: 16 }, { compress: "JXL" }, { format: "COG", compress: "LERC_DEFLATE" }]) {
    const back = terrio.open(rgb.toBytes("c.tif", options), "c.tif");
    for (let b = 1; b <= 3; b++) assert.deepEqual([...back.readBand(b)], [...rgb.readBand(b)], JSON.stringify(options));
  }
  const floats = terrio.rasterFromArray(new Float32Array(40 * 30).map((_, i) => Math.sin(i) * 100), 40, 30, [0, 1, 0, 30, 0, -1], "EPSG:4326");
  const lossy = terrio.open(floats.toBytes("f.tif", { compress: "LERC", creationOptions: { MAX_Z_ERROR: 0.01 } }), "f.tif").readBand(1);
  const exact = floats.readBand(1);
  assert.ok(lossy.every((v, i) => Math.abs(v - exact[i]) <= 0.01 + 1e-6));
  const jpeg = terrio.open(rgb.toBytes("j.tif", { compress: "JPEG", creationOptions: { JPEG_QUALITY: 90 } }), "j.tif");
  const [a, b] = [jpeg.readBand(1), rgb.readBand(1)];
  const meanError = a.reduce((s, v, i) => s + Math.abs(v - b[i]), 0) / a.length;
  assert.ok(meanError < 3, `JPEG mean error ${meanError}`);
  assert.throws(() => floats.toBytes("j.tif", { compress: "JPEG" }), /JPEG is written for/);
});

test("packed unsigned TIFF exports retain bit width and row-edge samples", () => {
  for (const [bits, ArrayType] of [[1, Uint8Array], [4, Uint8Array], [7, Uint8Array],
    [9, Uint16Array], [15, Uint16Array], [17, Uint32Array], [24, Uint32Array], [31, Uint32Array]]) {
    const values = ArrayType.from({ length: 37 * 19 }, (_, i) => (i * 104729 + Math.floor(i / 37) * 15485863) % (2 ** bits));
    const source = terrio.rasterFromArray(values, 37, 19, [500000, 10, 0, 5800000, 0, -10], "EPSG:32633");
    for (const format of ["GTiff", "COG"]) {
      const bytes = source.toBytes("packed.tif", { format, tileSize: 16, compress: "DEFLATE", creationOptions: { NBITS: String(bits) } });
      const tags = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
      const ifd = tags.getUint32(4, true), count = tags.getUint16(ifd, true);
      let storedBits;
      for (let i = 0; i < count; i++) {
        const entry = ifd + 2 + i * 12;
        if (tags.getUint16(entry, true) === 258) storedBits = tags.getUint16(entry + 8, true);
      }
      assert.equal(storedBits, bits, `${format} BitsPerSample`);
      const back = terrio.open(bytes, "packed.tif");
      assert.deepEqual(back.readBand(1), source.readBand(1));
      assert.deepEqual([...back.transform], [...source.transform]);
      const copy = back.toBytes("copy.tif", { compress: "DEFLATE" });
      const copyTags = new DataView(copy.buffer, copy.byteOffset, copy.byteLength);
      const copyIfd = copyTags.getUint32(4, true), copyCount = copyTags.getUint16(copyIfd, true);
      let copiedBits;
      for (let i = 0; i < copyCount; i++) {
        const entry = copyIfd + 2 + i * 12;
        if (copyTags.getUint16(entry, true) === 258) copiedBits = copyTags.getUint16(entry + 8, true);
      }
      assert.equal(copiedBits, bits, "copy inherits NBITS");
      back.free();
    }
    source.free();
  }
});

test("rasters written into netCDF-4 groups", { skip: needs("netcdf-hdf5") }, () => {
  const a = terrio.rasterFromArray(new Float32Array(30 * 20).map((_, i) => i / 7), 30, 20, [500000, 30, 0, 4100000, 0, -30], "EPSG:32610");
  const b = terrio.rasterFromArray(new Int16Array(8 * 6).map((_, i) => i - 9), 8, 6, [-105, 0.5, 0, 40, 0, -0.5], "EPSG:4326", -9999);
  const nc = new terrio.NetcdfGroups();
  nc.add("/terrain/a", a);
  nc.add("/b", b);
  assert.equal(nc.length, 2);
  const bytes = nc.toBytes({ COMPRESS: "DEFLATE" });
  for (const [path, src] of [["/terrain/a/Band1", a], ["/b/Band1", b]]) {
    const back = terrio.open(bytes, `NETCDF:"x.nc":${path}`);
    assert.deepEqual([back.width, back.height, back.crs], [src.width, src.height, src.crs], path);
    assert.deepEqual([...back.readBand(1)], [...src.readBand(1)], path);
  }
  const twice = new terrio.NetcdfGroups();
  twice.add("/g", a);
  twice.add("g", b);
  assert.throws(() => twice.toBytes(), /two rasters in the netCDF group/);
  assert.throws(() => new terrio.NetcdfGroups().toBytes(), /no rasters/);
});

test("Zarr stores and netCDF/HDF5 products as GDAL reads them", { skip: needs("netcdf-hdf5", "zarr") || SKIP_DATA }, async (t) => {
  const { readdirSync, statSync } = await import("node:fs");
  const srtm = terrio.open(readFileSync(join(DATA, "srtm_sub.tif")), "srtm_sub.tif");
  const same = (ds, label) => {
    assert.deepEqual([ds.width, ds.height, ds.crs], [srtm.width, srtm.height, srtm.crs], label);
    ds.transform.forEach((v, i) => assert.ok(Math.abs(v - srtm.transform[i]) < 1e-9, `${label} transform`));
    assert.deepEqual([...ds.readBand(1)], [...srtm.readBand(1)], label);
  };
  same(terrio.open(readFileSync(join(DATA, "srtm_sub.nc")), "srtm_sub.nc"), "srtm_sub.nc");
  // Zarr stores written by GDAL, as key-value stores (v2 Blosc, v3 Zstandard).
  const store = (dir) => {
    const m = new Map();
    const walk = (d, prefix) => {
      for (const f of readdirSync(d)) {
        const p = join(d, f);
        if (statSync(p).isDirectory()) walk(p, `${prefix}${f}/`);
        else m.set(`${prefix}${f}`, readFileSync(p));
      }
    };
    walk(dir, "");
    return m;
  };
  for (const z of ["srtm_sub_v3.zarr", "srtm_sub_blosc.zarr"]) {
    if (existsSync(join(DATA, z))) same(terrio.openZarr(store(join(DATA, z))), z);
  }
  // Subdatasets of an HDF5 (JPSS ATMS, with a user block) and a netCDF-4 product (Sentinel-5P).
  const refs = [
    ["h5_bt.tif", "SATMS_j01_d20230101_t0000026_e0000343_b26525_c20230101002941202701_oeac_ops.h5", "HDF5:\"x.h5\"://All_Data/ATMS-SDR_All/BrightnessTemperature"],
    ["nc4_methane.tif", "S5P_OFFL_L2__CH4____20230101T000319_20230101T014449_27036_03_020400_20230103T110255.nc", "NETCDF:\"x.nc\":/PRODUCT/methane_mixing_ratio"],
  ];
  for (const [ref, file, name] of refs) {
    if (!existsSync(join(DATA, "wasm_refs", ref)) || !existsSync(join(DATA, file))) {
      t.diagnostic(`${ref} or ${file} is missing`);
      continue;
    }
    const ds = terrio.open(readFileSync(join(DATA, file)), name);
    const gdal = terrio.open(readFileSync(join(DATA, "wasm_refs", ref)), ref);
    assert.deepEqual([ds.width, ds.height, ds.count, ds.dtype], [gdal.width, gdal.height, gdal.count, gdal.dtype], ref);
    for (let b = 1; b <= gdal.count; b++) {
      const [x, y] = [ds.readBand(b), gdal.readBand(b)];
      assert.ok(x.every((v, i) => v === y[i] || (v !== v && y[i] !== y[i])), `${ref} band ${b}`);
    }
  }
});

test("warp progress is synchronous, cancellable and scoped to each call", () => {
  const row = Array(256).fill(7).join(" ");
  const rows = Array(16).fill(row).join("\n");
  const plain = terrio.open(
    new TextEncoder().encode(`ncols 256\nnrows 16\nxllcorner 0\nyllcorner 0\ncellsize 1\n${rows}\n`),
    "source.asc",
  );
  const bytes = plain.toBytes("source.tif");
  const seen = [];
  const out = terrio.warp(bytes, {
    wm: 2000,
    progress(fraction) {
      seen.push(fraction);
      if (fraction === 0) {
        const nested = [];
        terrio.warp(plain, { progress: (value) => nested.push(value) }).free();
        assert.equal(nested[0], 0);
        assert.equal(nested.at(-1), 1);
        assert.throws(() => terrio.warp(plain, { progress: () => false }), /cancelled/i);
      }
    },
  });
  assert.equal(seen[0], 0);
  assert.equal(seen.at(-1), 1);
  assert.ok(seen.some((fraction) => fraction > 0 && fraction < 1));
  assert.ok(seen.every((fraction, index) => index === 0 || fraction >= seen[index - 1]));
  assert.deepEqual(out.readBand(1), plain.readBand(1));
  out.free();

  for (const stop of [0, 0.5, 1]) {
    const reported = [];
    assert.throws(() => terrio.warp(bytes, {
      wm: 2000,
      progress(fraction) {
        reported.push(fraction);
        return fraction < stop;
      },
    }), /cancelled/i);
    assert.ok(reported.at(-1) >= stop);
    if (stop < 1) assert.ok(reported.at(-1) < 1);
  }

  const failure = new RangeError("callback failed");
  assert.throws(() => terrio.warp(plain, {
    progress(fraction) {
      if (fraction === 1) throw failure;
    },
  }), (error) => error === failure);
  assert.throws(() => terrio.warp(plain, { progress: true }), /progress must be a function/);
  terrio.warp(plain).free();
  plain.free();
});

test("warp progress allows source reads and operations without retaining a borrow", () => {
  const source = terrio.open(
    new TextEncoder().encode("ncols 2\nnrows 2\nxllcorner 0\nyllcorner 0\ncellsize 1\n1 2\n3 4\n"),
    "source.asc",
  );
  const expected = source.readBand(1);
  const seen = [];
  const output = terrio.warp(source, {
    progress(fraction) {
      seen.push(fraction);
      assert.equal(source.width, 2);
      assert.deepEqual(source.readBand(1), expected);
      assert.ok(source.info());
      const translated = terrio.translate(source);
      assert.deepEqual(translated.readBand(1), expected);
      translated.free();
      if (fraction === 0) {
        const nested = terrio.warp(source);
        assert.deepEqual(nested.readBand(1), expected);
        nested.free();
      }
    },
  });
  assert.equal(seen[0], 0);
  assert.equal(seen.at(-1), 1);
  assert.equal(source.width, 2);
  assert.ok(source.info());
  assert.deepEqual(output.readBand(1), source.readBand(1));
  output.free();
  source.free();
});

test("warp selects stored overviews for datasets, bytes and repeated shared inputs", () => {
  const rows = Array.from({ length: 32 }, (_, y) => Array.from({ length: 32 }, (_, x) => y * y + x + 0.25).join(" ")).join("\n");
  const plain = terrio.open(new TextEncoder().encode(`ncols 32\nnrows 32\nxllcorner 0\nyllcorner 0\ncellsize 1\n${rows}\n`), "source.asc");
  const bytes = plain.toBytes("pyramid.tif", { overviews: [2, 4, 8], overviewResampling: "average" });
  const lazy = terrio.open(bytes, "pyramid.tif");
  const expected = [...lazy.readBand(1, undefined, 1)];
  for (const src of [lazy, bytes, { bytes, filename: "pyramid.tif" }, [lazy, lazy], [bytes, lazy]]) {
    for (const overview of [undefined, "AUTO", 1, "1"]) {
      const out = terrio.warp(src, { ts: [8, 8], overview });
      assert.deepEqual([...out.readBand(1)], expected);
      assert.deepEqual([...out.transform], [0, 4, 0, 32, 0, -4]);
      out.free();
    }
  }
  const full = terrio.warp(lazy, { ts: [8, 8], overview: "NONE" });
  assert.notDeepEqual([...full.readBand(1)], expected);
  const loaded = terrio.warp([plain, plain], { ts: [8, 8], overview: "NONE" });
  assert.deepEqual([...loaded.readBand(1)], [...full.readBand(1)]);
  loaded.free();
  const fine = terrio.warp(lazy, { ts: [8, 8], overview: "AUTO-1" });
  const explicit = terrio.warp(lazy, { ts: [8, 8], overview: 0 });
  assert.deepEqual([...fine.readBand(1)], [...explicit.readBand(1)]);
  assert.throws(() => terrio.warp(lazy, { overview: "invalid" }), /overview selection/);
  plain.free(); lazy.free(); full.free(); fine.free(); explicit.free();
});

test("SQL computed columns, DISTINCT and summary aggregates", () => {
  const src = { type: "FeatureCollection", features: [2, 2, null].map((v) => ({
    type: "Feature", geometry: { type: "Point", coordinates: [0, 0] }, properties: { v },
  })) };
  const computed = terrio.sql(src, "SELECT v*2 AS doubled FROM layer").toGeoJSON();
  assert.equal(computed.features[0].properties.doubled, 4);
  // As in OGR SQL, the projection keeps the geometry; nlt: "NONE" drops it.
  assert.equal(computed.features[0].geometry.type, "Point");
  const dropped = terrio.sql(src, "SELECT v*2 AS doubled FROM layer", { nlt: "NONE" }).toGeoJSON();
  assert.ok(dropped.features.every((f) => f.geometry === null));
  assert.throws(() => terrio.sql(src, "SELECT v FROM layer", { nlt: "NOTHING" }), /unknown geometry type/);
  const summary = terrio.sql(src, "SELECT COUNT(*) AS n, SUM(v) AS total FROM layer").toGeoJSON();
  assert.deepEqual(summary.features[0].properties, { n: 3, total: 4 });
  assert.equal(summary.features[0].geometry, null);
  assert.equal(terrio.sql(src, "SELECT DISTINCT v FROM layer").toGeoJSON().features.length, 2);
  for (const statement of ["SELECT v,v AS v FROM layer", "SELECT v AS n,COUNT(*) AS n FROM layer GROUP BY v"]) {
    assert.throws(() => terrio.sql(src, statement), /duplicate output field/);
  }
  const grouped = terrio.sql(src, "SELECT v, COUNT(*) AS n, SUM(v) AS total FROM layer GROUP BY v ORDER BY v").toGeoJSON();
  assert.deepEqual(grouped.features.map(f => f.properties), [{v:null, n:1, total:null}, {v:2, n:2, total:4}]);
  assert.ok(grouped.features.every(f => f.geometry === null));
  const spatial = terrio.sql(src, "SELECT ST_Centroid(ST_Buffer(geometry,1)) AS shape, ST_Area(geometry) AS area FROM layer LIMIT 1").toGeoJSON().features[0];
  assert.deepEqual(spatial.properties, {area:0});
  assert.equal(spatial.geometry.type, "Point");
  assert.ok(spatial.geometry.coordinates.every(n => Math.abs(n)<1e-12));
});

test("vector dataset commands: concat, partition, setFieldType, makePoint, schemas", () => {
  const places = (name) => ({ type: "FeatureCollection", name, features: [["TN", 1, "-86.5"], ["NY", 2, "-74"], ["TN", 3, "x"]].map(
    ([state, n, lon], i) => ({ type: "Feature", geometry: { type: "Point", coordinates: [i, i] }, properties: { state, n, lon, lat: 36 } }),
  ) });
  const a = terrio.fromGeoJSON(places("a"), "a");
  const merged = terrio.concat([a, { bytes: a.toBytes("b.gpkg"), filename: "b.gpkg" }], { mode: "single", sourceLayerFieldName: "src" });
  assert.deepEqual(merged.layerNames(), ["merged"]);
  const features = merged.toGeoJSON().features;
  assert.equal(features.length, 6);
  assert.equal(features[5].properties.src, "b_a"); // {AUTO_NAME}: the file and layer names
  assert.throws(() => terrio.concat([a], { outputLayer: "x" }), /merge-per-layer-name/);
  assert.throws(() => terrio.concat([a], { mode: "single", sourceLayerFieldName: "state" }), /source-layer field.*already exists/);

  const parts = terrio.partition(a, { fields: ["state"], format: "GeoJSON" });
  assert.deepEqual(parts.map((p) => p.path), ["a/state=TN/part_0000000001.json", "a/state=NY/part_0000000001.json"]);
  assert.equal(terrio.open(parts[0].bytes, "p.json").toGeoJSON().features.length, 2);

  const typed = terrio.setFieldType(a, "String", { fieldName: "n" }).toGeoJSON();
  assert.equal(typed.features[2].properties.n, "3");
  assert.throws(() => terrio.setFieldType(a, "Real", { fieldName: "nope" }), /cannot find field/);

  const two = terrio.fromGeoJSON({ type: "FeatureCollection", features: places("a").features.slice(0, 2) });
  const pts = terrio.makePoint(two, "lon", "lat", { crs: "EPSG:4326" }).toGeoJSON();
  assert.deepEqual(pts.features[1].geometry.coordinates, [-74, 36]);
  assert.throws(() => terrio.makePoint(a, "lon", "lat"), /invalid value/);

  const bytes = terrio.createVector("new.gpkg", { outputLayer: "sites", geometryType: "POINT", crs: "EPSG:32633", fields: ["name:STRING(20)", "total:INTEGER64"] });
  const schema = terrio.exportSchema({ bytes, filename: "new.gpkg" });
  assert.equal(schema.layers[0].name, "sites");
  assert.equal(schema.layers[0].geometryFields[0].type, "Point");
  assert.deepEqual(schema.layers[0].geometryFields[0].coordinateSystem, { authid: "EPSG:32633" });
  assert.deepEqual(schema.layers[0].fields.map((f) => f.type), ["String", "Integer64"]);
  const copy = terrio.createVector("copy.gpkg", { schema });
  assert.deepEqual(terrio.exportSchema({ bytes: copy, filename: "copy.gpkg" }), schema);
  for (const base of [{ schema }, { like: a }]) {
    for (const explicit of [{ fields: [] }, { geometryType: "POINT" }, { crs: "EPSG:4326" }, { fid: "rowid" }]) {
      assert.throws(() => terrio.createVector("invalid.gpkg", { ...base, ...explicit }), /give one of schema, like, or explicit fields/);
    }
  }
  a.free(); merged.free();
});

test("exportSchema reports the Z a FlatGeobuf header declares on an empty layer", () => {
  // GDAL writes this from an empty GeoJSON with `ogr2ogr -f FlatGeobuf empty_z.fgb empty.geojson -nlt PointZ`:
  // no features, so only the header declares Z.
  const emptyZ = new Uint8Array(Buffer.from("ZmdiA2ZnYgEEAgAAIAAAAAAAGgAUAAgAAAAEAAUAAAAAAAAADAAAAAYAEAAaAAAAAQEAABAAAAAIAAAAIAAAAAAAAAAFAAAAZW1wdHkADgAUAAQACAAMAAAAEAAOAAAApAEAAOYQAACQAQAABAAAAIABAABHRU9HQ1JTWyJXR1MgODQiLERBVFVNWyJXb3JsZCBHZW9kZXRpYyBTeXN0ZW0gMTk4NCIsRUxMSVBTT0lEWyJXR1MgODQiLDYzNzgxMzcsMjk4LjI1NzIyMzU2MyxMRU5HVEhVTklUWyJtZXRyZSIsMV1dXSxQUklNRU1bIkdyZWVud2ljaCIsMCxBTkdMRVVOSVRbImRlZ3JlZSIsMC4wMTc0NTMyOTI1MTk5NDMzXV0sQ1NbZWxsaXBzb2lkYWwsMl0sQVhJU1siZ2VvZGV0aWMgbGF0aXR1ZGUgKExhdCkiLG5vcnRoLE9SREVSWzFdLEFOR0xFVU5JVFsiZGVncmVlIiwwLjAxNzQ1MzI5MjUxOTk0MzNdXSxBWElTWyJnZW9kZXRpYyBsb25naXR1ZGUgKExvbikiLGVhc3QsT1JERVJbMl0sQU5HTEVVTklUWyJkZWdyZWUiLDAuMDE3NDUzMjkyNTE5OTQzM11dLElEWyJFUFNHIiw0MzI2XV0AAAAABgAAAFdHUyA4NAAABAAAAEVQU0cAAAAA", "base64"));
  assert.equal(terrio.exportSchema({ bytes: emptyZ, filename: "empty_z.fgb" }).layers[0].geometryFields[0].type, "PointZ");
  // Raw bytes are named "data"; the driver is still found from their content.
  const raw = terrio.exportSchema(emptyZ);
  assert.equal(raw.layers[0].geometryFields[0].type, "PointZ");
  assert.equal(raw.layers[0].name, "empty");
});

test("unscale, nodataToAlpha, reclassify and asFeatures", () => {
  const gt = [100, 10, 0, 50, 0, -10];
  const src = terrio.rasterFromArray(new Uint8Array([1, 2, 255, 40]), 2, 2, gt, "EPSG:32611", 255);
  const alpha = terrio.nodataToAlpha(src);
  assert.equal(alpha.count, 2);
  assert.deepEqual([...alpha.readBand(2)], [255, 255, 0, 255]);
  assert.deepEqual([...terrio.nodataToAlpha(src, null).readBand(2)], [255, 255, 0, 255]);
  assert.deepEqual([...terrio.nodataToAlpha(src, { nodata: 1 }).readBand(2)], [0, 255, 255, 255]);
  assert.throws(() => terrio.nodataToAlpha(src, { nodata: null }), /null/);
  assert.throws(() => terrio.nodataToAlpha(src, { nodata: [null] }), /null/);
  const special = terrio.rasterFromArray(new Float64Array([NaN, Infinity, -Infinity, 3]), 2, 2, gt);
  // Raw non-finite numbers and their strings select the same pixels.
  for (const [nodata, expected] of [["nan", [0, 255, 255, 255]], ["inf", [255, 0, 255, 255]], ["-inf", [255, 255, 0, 255]],
    [NaN, [0, 255, 255, 255]], [Infinity, [255, 0, 255, 255]], [-Infinity, [255, 255, 0, 255]], [[NaN], [0, 255, 255, 255]]]) {
    assert.deepEqual([...terrio.nodataToAlpha(special, { nodata }).readBand(2)], expected, String(nodata));
  }
  const fractional = terrio.rasterFromArray(new Float32Array([0.1, 0.2]), 2, 1, gt, "EPSG:32611", 0.1);
  assert.equal(terrio.asFeatures(fractional, { skipNodata: true }).toGeoJSON().features.length, 1);
  assert.deepEqual(Object.keys(terrio.asFeatures(src, { bands: [1, 1] }).toGeoJSON().features[0].properties), ["BAND_1"]);
  const rc = terrio.reclassify(src, "[0,3)=1;[3,50]=2;NO_DATA=NO_DATA");
  assert.deepEqual([...rc.readBand(1)], [1, 1, 255, 2]);
  const fromFile = terrio.reclassify(src, "", { mappingFile: "# c\n[0,3)=7\nDEFAULT=PASS_THROUGH\n", ot: "Int16" });
  assert.equal(fromFile.dtype, "int16");
  assert.deepEqual([...fromFile.readBand(1)], [7, 7, 255, 40]);
  assert.throws(() => terrio.reclassify(src, "1=2"), /no specified mapping/);
  assert.throws(() => terrio.reclassify(src, "@map.txt"), /mappingFile/);
  const nanSource = terrio.rasterFromArray(new Float32Array([NaN, 1]), 2, 1,
    [0, 1, 0, 1, 0, -1], "EPSG:32610", NaN);
  const intervals = Array.from({length: 81}, (_, i) => (i * 37) % 81)
    .map(i => i === 80 ? "NO_DATA=0" : `${i}=${i}`).join(";");
  assert.throws(() => terrio.reclassify(nanSource, intervals), /overlaps/);
  assert.throws(() => terrio.reclassify(src, "1=2", {mappingFile: "1=3"}), /not both/);
  const scaled = terrio.unscale(src.toBytes("s.tif"), { ot: "Float64" });
  assert.equal(scaled.dtype, "float64");
  const fc = terrio.asFeatures(src, { geometryType: "polygon", skipNodata: true, includeRowCol: true }).toGeoJSON();
  assert.equal(fc.features.length, 3);
  assert.deepEqual(fc.features[2].properties, { ROW: 1, COL: 1, BAND_1: 40 });
  assert.deepEqual(fc.features[0].geometry.coordinates[0][1], [100, 40]);
  assert.throws(() => terrio.asFeatures(src, { geometryType: "line" }), /geometry type/);
});

test("viewshed visibility, height and byte input", () => {
  const dem = terrio.rasterFromArray(new Float64Array([0, 0, 10, 0, 0]), 5, 1, [0, 10, 0, 10, 0, -10], "EPSG:32611");
  assert.deepEqual([...terrio.viewshed(dem, 5, 5, { cc: 0 }).readBand(1)], [255, 255, 255, 0, 0]);
  const ground = terrio.viewshed(dem.toBytes("dem.tif"), 5, 5, { cc: 0, om: "GROUND" });
  assert.equal(ground.dtype, "float64");
  assert.deepEqual([...ground.readBand(1)], [0, 0, 0, 14, 18]);
  assert.equal(terrio.viewshed(dem, 5, 5, { md: 20 }).width, 3);
  assert.deepEqual([...terrio.viewshed(dem, 0, 0, { om: "ACCUM", os: 2, cc: 0 }).readBand(1)], [170, 170, 255, 170, 170]);
  assert.throws(() => terrio.viewshed(dem, 0, 0, { om: "ACCUM", os: 0 }), /spacing/);
});

test("warp from subsampled pixel-center geolocation arrays", () => {
  const values = Float64Array.from({ length: 12 }, (_, i) => i + 1);
  const source = terrio.rasterFromArray(values, 4, 3, [0, 1, 0, 3, 0, -1]);
  const x = terrio.rasterFromArray(new Float64Array([0, 0, 0, 0, 11, 13, 11, 13]), 2, 2, [0, 1, 0, 2, 0, -1]);
  const y = terrio.rasterFromArray(new Float64Array([0, 0, 0, 0, 49, 49, 47, 47]), 2, 2, [0, 1, 0, 2, 0, -1]);
  const result = terrio.warp(source, {
    geolocation: { x, y, xBand: 2, yBand: 2, pixelStep: 2, lineStep: 2, pixelCenter: true },
    te: [10, 47, 14, 50], ts: [4, 3], tSrs: "EPSG:4326", et: 0,
  });
  assert.deepEqual([...result.readBand(1)], [...values]);
  assert.throws(() => terrio.warp(source, { geoloc: true }), /no geolocation arrays/);
});

test("operations write a geotransform only when the source has one", () => {
  // Whether the first image of a little-endian TIFF has a ModelTiepoint tag.
  const referenced = (bytes) => {
    const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
    const ifd = view.getUint32(4, true);
    return Array.from({ length: view.getUint16(ifd, true) }, (_, i) => view.getUint16(ifd + 2 + 12 * i, true)).includes(33922);
  };
  const grid = terrio.open(new TextEncoder().encode("ncols 3\nnrows 3\nxllcorner 0\nyllcorner 0\ncellsize 1\nNODATA_value -9999\n0 1 2\n3 -9999 5\n6 7 8\n"), "holes.asc");
  for (const [creationOptions, expected] of [[{ GEOREFERENCED: "NO" }, false], [{}, true]]) {
    const src = terrio.open(grid.toBytes("source.tif", { creationOptions }), "source.tif");
    assert.equal(referenced(src.toBytes("copy.tif")), expected);
    assert.equal(referenced(src.toBytes("copy.tif", { format: "COG" })), expected);
    assert.equal(referenced(terrio.fillNodata(src).toBytes("filled.tif")), expected);
  }
});

test("fillNodata: holes, nearest ties, explicit masks and invalid options", () => {
  const src = terrio.open(new TextEncoder().encode("ncols 3\nnrows 3\nxllcorner 0\nyllcorner 0\ncellsize 1\nNODATA_value -9999\n0 1 2\n3 -9999 5\n6 7 8\n"), "holes.asc");
  const out = terrio.fillNodata(src, { maxDistance: 1 });
  // ASCII grids read as Float64, with Float32 arithmetic for filled samples.
  assert.equal(out.readBand(1)[4], Math.fround(13 / 3));
  assert.equal(terrio.fillNodata(src, { interpolation: "nearest" }).readBand(1)[4], 1);
  const mask = terrio.open(new TextEncoder().encode("ncols 3\nnrows 3\nxllcorner 0\nyllcorner 0\ncellsize 1\n0 0 0\n0 0 0\n0 0 0\n"), "mask.asc");
  assert.deepEqual([...terrio.fillNodata(src, { mask }).readBand(1)], [...src.readBand(1)]);
  const bytes = src.toBytes("holes.tif");
  for (const input of [bytes, { bytes, filename: "holes.tif" }]) {
    const filled = terrio.fillNodata(input, { maxDistance: 1 });
    assert.equal(filled.readBand(1)[4], Math.fround(13 / 3));
    filled.free();
  }
  assert.equal(src.readBand(1)[4], -9999);
  assert.throws(() => terrio.fillNodata(src, { maxDistance: -1 }), /nonnegative/);
  src.free(); out.free(); mask.free();
});

test("interpolateNa: methods, masks and invalid options", { skip: needs("vector-ops") }, () => {
  const src = terrio.open(new TextEncoder().encode("ncols 3\nnrows 3\nxllcorner 0\nyllcorner 0\ncellsize 1\nNODATA_value -9999\n0 1 2\n3 -9999 5\n-9999 7 8\n"), "holes.asc");
  const filled = (input, options) => {
    const out = terrio.interpolateNa(input, options);
    const values = [...out.readBand(1)];
    out.free();
    return values;
  };
  assert.deepEqual(filled(src), [0, 1, 2, 3, 3, 5, 3, 7, 8]);
  for (const method of ["linear", "cubic"]) {
    const values = filled(src, { method });
    assert.ok(Math.abs(values[4] - 4) < 1e-5);
    assert.equal(values[6], -9999); // outside the convex hull
  }
  const bytes = src.toBytes("holes.tif");
  assert.deepEqual(filled({ bytes, filename: "holes.tif" }, {}), filled(src));
  const mask = terrio.open(new TextEncoder().encode("ncols 3\nnrows 3\nxllcorner 0\nyllcorner 0\ncellsize 1\n1 0 1\n1 1 1\n1 1 1\n"), "mask.asc");
  assert.deepEqual(filled(src, { mask }), [0, 0, 2, 3, -9999, 5, -9999, 7, 8]);
  const withNan = terrio.open(new TextEncoder().encode("ncols 3\nnrows 2\nxllcorner 0\nyllcorner 0\ncellsize 1\nNODATA_value -9999\n0.5 nan 2.5\n0.5 -9999 2.5\n"), "nan.asc");
  assert.ok(Number.isNaN(filled(withNan, { method: "linear" })[1]));
  assert.deepEqual(filled(withNan, { method: "linear", nanMissing: true }), [0.5, 1.5, 2.5, 0.5, 1.5, 2.5]);
  withNan.free();
  assert.throws(() => terrio.interpolateNa(src, { method: "quintic" }), /nearest, linear, cubic/);
  assert.throws(() => terrio.interpolateNa(src, { maxDistance: 1 }), /maxDistance/);
  src.free(); mask.free();
});

test("native multidimensional views retain integer precision and store lifetimes", { skip: needs("netcdf-hdf5", "zarr") }, () => {
  const encode = (value) => new TextEncoder().encode(JSON.stringify(value));
  const files = { ".zgroup": encode({ zarr_format: 2 }), ".zattrs": encode({}) };
  const base = 9007199254741001n;
  files["cube/.zarray"] = encode({ zarr_format: 2, shape: [2, 2, 3], chunks: [1, 2, 3], dtype: "<i8", compressor: null, fill_value: null, order: "C", filters: null });
  files["cube/.zattrs"] = encode({ _ARRAY_DIMENSIONS: ["time", "y", "x"] });
  for (let time = 0; time < 2; time++) {
    const raw = new Uint8Array(6 * 8);
    const view = new DataView(raw.buffer);
    for (let i = 0; i < 6; i++) view.setBigInt64(i * 8, base + BigInt(time * 6 + i), true);
    files[`cube/${time}.0.0`] = raw;
  }
  const ds = terrio.openMultidim(files);
  assert.ok(ds.arrayPaths.includes("/cube"));
  const array = ds.array("cube");
  // Vec<usize> shapes use BigUint64Array in memory64; these fixture sizes are exact Numbers.
  assert.deepEqual(Array.from(array.shape, Number), [2, 2, 3]);
  const positional = array.iselAxis(0, 1).sliceAxis(1, 1, 1);
  assert.deepEqual([...positional.read()], [7n, 10n].map((n) => base + n));
  positional.free();
  const view = array.isel("time", 1).transpose(["x", "y"]);
  assert.deepEqual(Array.from(view.shape, Number), [3, 2]);
  assert.ok(view.read() instanceof BigInt64Array);
  assert.deepEqual([...view.read()], [6n, 9n, 7n, 10n, 8n, 11n].map((n) => base + n));
  const nc = terrio.openMultidim(ds.toBytes());
  assert.deepEqual([...nc.array("cube").read()], [...array.read()]);
  const back = terrio.openMultidim(nc.toZarrStore());
  assert.deepEqual([...back.array("cube").read()], [...array.read()]);
  ds.free(); array.free();
  assert.equal(view.read()[0], base + 6n);
  view.free(); nc.free(); back.free();
});

test("openCatalog: lazy windows and z-order with named in-memory sources", () => {
  const index = { type: "FeatureCollection", features: [["left", 0, 2], ["right", 2, 1], ["missing", 100, 3]].map(([location, x, z]) => ({
    type: "Feature", properties: { location, z }, geometry: { type: "Polygon", coordinates: [[[x, 0], [x + 4, 0], [x + 4, 4], [x, 4], [x, 0]]] },
  })) };
  const left = terrio.rasterFromArray(new Float32Array(16).fill(10), 4, 4, [0, 1, 0, 4, 0, -1], "EPSG:4326");
  const right = terrio.rasterFromArray(new Float32Array(16).fill(20), 4, 4, [2, 1, 0, 4, 0, -1], "EPSG:4326");
  const catalog = terrio.openCatalog(index, { left, right }, { tr: [1, 1], te: [0, 0, 6, 4], sortField: "z", cacheSize: 1 });
  assert.deepEqual([catalog.width, catalog.height, catalog.count], [6, 4, 1]);
  assert.deepEqual([...catalog.readBand(1)].slice(0, 6), [10, 10, 10, 10, 20, 20]);
  assert.deepEqual([...catalog.readBand(1, [4, 0, 2, 2])], [20, 20, 20, 20]);
  assert.throws(() => terrio.openCatalog(index, { left }, { cacheSize: 0 }), /positive/);
  catalog.free(); left.free(); right.free();
});


test("openCatalog: selected data band retains the required source alpha", () => {
  const index = { type: "FeatureCollection", features: [{ type: "Feature", properties: { location: "source" },
    geometry: { type: "Polygon", coordinates: [[[0, 0], [4, 0], [4, 4], [0, 4], [0, 0]]] } }] };
  const values = new Float64Array(96);
  for (let band = 0; band < 5; band++) values.fill((band + 1) * 10, band * 16, (band + 1) * 16);
  values.fill(255, 80); values[80] = 0;
  const source = terrio.rasterFromArray(values, 4, 4, [0, 1, 0, 4, 0, -1], "EPSG:4326");
  const catalog = terrio.openCatalog(index, { source }, { tr: [1, 1], te: [0, 0, 4, 4], bands: 6, alphaBand: 6 });
  assert.equal(catalog.dtype, "uint8");
  assert.deepEqual([...catalog.readBand(3)], [0, ...Array(15).fill(30)]);
  const untagged = terrio.openCatalog(index, { source }, { tr: [1, 1], te: [0, 0, 4, 4], bands: 5 });
  source.free();
  assert.deepEqual([...untagged.readBand(3)], Array(16).fill(30));
  assert.deepEqual([...catalog.readBand(3)], [0, ...Array(15).fill(30)]);
  catalog.free(); untagged.free();
});

test("openVrt refuses every source missing from its supplied map", () => {
  const source = terrio.rasterFromArray(new Uint8Array([7, 7, 7, 7]), 2, 2, [0, 1, 0, 2, 0, -1]);
  const bytes = source.toBytes("source.tif");
  for (const name of ["/private/source.tif", "../source.tif", "C:\\private\\source.tif", "https://example.invalid/source.tif"]) {
    const xml = `<VRTDataset rasterXSize="2" rasterYSize="2"><VRTRasterBand dataType="Byte"><SimpleSource><SourceFilename>${name}</SourceFilename><SourceBand>1</SourceBand></SimpleSource></VRTRasterBand></VRTDataset>`;
    assert.throws(() => terrio.openVrt(xml, {}), /supplied.*source map/);
    assert.throws(() => terrio.openVrt(xml, { "unrelated.tif": bytes }), /supplied.*source map/);
    const mapped = terrio.openVrt(xml, { [name]: bytes });
    assert.deepEqual([...mapped.readBand(1)], [7, 7, 7, 7]);
    mapped.free();
  }
  source.free();
});

test("openVrt opens a supplied VRT against the same map only", () => {
  const source = terrio.rasterFromArray(new Uint8Array([7, 7, 7, 7]), 2, 2, [0, 1, 0, 2, 0, -1]);
  const bytes = source.toBytes("source.tif");
  const vrt = (name) => `<VRTDataset rasterXSize="2" rasterYSize="2"><VRTRasterBand dataType="Byte"><SimpleSource><SourceFilename>${name}</SourceFilename><SourceBand>1</SourceBand></SimpleSource></VRTRasterBand></VRTDataset>`;
  const text = (xml) => new TextEncoder().encode(xml);
  assert.throws(() => terrio.openVrt(vrt("inner.vrt"), { "inner.vrt": text(vrt("https://example.invalid/x.tif")) }), /supplied.*source map/);
  assert.throws(() => terrio.openVrt(vrt("a.vrt"), { "a.vrt": text(vrt("a.vrt")) }), /references itself/);
  const nested = terrio.openVrt(vrt("inner.vrt"), { "inner.vrt": text(vrt("source.tif")), "source.tif": bytes });
  assert.deepEqual([...nested.readBand(1)], [7, 7, 7, 7]);
  nested.free();
  source.free();
});

test("openZarr refuses rooted keys, traversal, and normalized aliases", { skip: !BUILT.includes("zarr") }, () => {
  const files = {
    ".zgroup": JSON.stringify({ zarr_format: 2 }),
    "b/.zarray": JSON.stringify({ zarr_format: 2, shape: [2, 2], chunks: [2, 2], dtype: "|u1", compressor: null, fill_value: 0, order: "C", filters: null }),
    "b/.zattrs": JSON.stringify({ _ARRAY_DIMENSIONS: ["y", "x"] }),
    "b/0.0": new Uint8Array([3, 3, 3, 3]),
  };
  const safe = terrio.openZarr(files);
  assert.deepEqual([...safe.readBand(1)], [3, 3, 3, 3]);
  safe.free();
  for (const prefix of ["/", "\\", "C:/", "C:\\", "./C:/", "../", "s/../../"]) {
    const rooted = Object.fromEntries(Object.entries(files).map(([key, value]) => [prefix + key, value]));
    assert.throws(() => terrio.openZarr(rooted), /relative/);
  }
  assert.throws(() => terrio.openZarr({ ...files, "b/./0.0": new Uint8Array([9, 9, 9, 9]) }), /unique/);
});

test("openVrt resolves uploaded sources and reads derived windows lazily", () => {
  const src = terrio.open(new TextEncoder().encode("ncols 3\nnrows 3\nxllcorner 0\nyllcorner 0\ncellsize 1\n0 1 2\n3 4 5\n6 7 8\n"), "source.asc");
  const bytes = src.toBytes("upload.tif");
  const xml = '<VRTDataset rasterXSize="3" rasterYSize="3"><GeoTransform>0,1,0,3,0,-1</GeoTransform><VRTRasterBand dataType="Float64" subClass="VRTDerivedRasterBand"><PixelFunctionType>sum</PixelFunctionType><PixelFunctionArguments k="2"/><SimpleSource><SourceFilename>upload.tif</SourceFilename><SourceBand>1</SourceBand></SimpleSource></VRTRasterBand></VRTDataset>';
  const out = terrio.openVrt(xml, { "upload.tif": bytes });
  assert.deepEqual([...out.readBand(1, [1, 1, 2, 2])], [6, 7, 9, 10]);
  assert.throws(() => terrio.openVrt(xml.replace("sum", "external_custom_function"), { "upload.tif": bytes }), /external_custom_function/);
  const fractional = terrio.rasterFromArray(new Float64Array([1.250000000001, 2.75]), 2, 1, [0, 1, 0, 1, 0, -1]);
  const bands = ["Byte", "Float32", "Float64"].map(type => `<VRTRasterBand dataType="${type}"><SimpleSource><SourceFilename>source.tif</SourceFilename><SourceBand>1</SourceBand></SimpleSource></VRTRasterBand>`).join("");
  const mixed = terrio.openVrt(`<VRTDataset rasterXSize="2" rasterYSize="1">${bands}</VRTDataset>`, { "source.tif": fractional.toBytes("source.tif") });
  assert.equal(mixed.dtype, "float64");
  assert.deepEqual([...mixed.readBand(1)], [1, 3]);
  assert.deepEqual([...mixed.readBand(2)], [Math.fround(1.250000000001), Math.fround(2.75)]);
  assert.deepEqual([...mixed.readBand(3)], [1.250000000001, 2.75]);
  mixed.free(); fractional.free();
  src.free(); out.free();
});

test("pansharpen weights, selected bands and unequal resolutions", () => {
  const pan = terrio.rasterFromArray(new Uint16Array(16).fill(80), 4, 4, [0, 1, 0, 4, 0, -1], "EPSG:32611");
  const spectral = terrio.rasterFromArray(new Uint16Array([20, 20, 20, 20, 40, 40, 40, 40]), 2, 2, [0, 2, 0, 4, 0, -2], "EPSG:32611");
  const out = terrio.pansharpen(pan, spectral, { ot: "Float64" });
  assert.equal(out.dtype, "float64");
  assert.deepEqual([...out.readBand(1)], new Array(16).fill(53));
  assert.deepEqual([...out.readBand(2)], new Array(16).fill(107));
  const selected = terrio.pansharpen(pan.toBytes("pan.tif"), [spectral], { weights: [0.75, 0.25], bands: [2] });
  assert.deepEqual([...selected.readBand(1)], new Array(16).fill(128));
  assert.throws(() => terrio.pansharpen(pan, spectral, { weights: [1] }), /weight/);
  pan.free(); spectral.free(); out.free(); selected.free();
});



test("pansharpenVrt creates a lazy uploaded-source virtual raster", () => {
  const pan = terrio.rasterFromArray(new Uint16Array(64).fill(80), 8, 8, [0, 1, 0, 8, 0, -1], "EPSG:32611");
  const spectral = terrio.rasterFromArray(new Uint16Array([...new Array(16).fill(20), ...new Array(16).fill(40)]), 4, 4, [0, 2, 0, 8, 0, -2], "EPSG:32611");
  const sources = { "pan.tif": pan.toBytes("pan.tif"), "spectral.tif": spectral.toBytes("spectral.tif") };
  const xml = terrio.pansharpenVrt("pan.tif", ["spectral.tif"], sources, { bands: [2, 1, 2] });
  assert.match(xml, /VRTPansharpenedDataset/);
  const sharp = terrio.openVrt(xml, sources);
  assert.deepEqual([...sharp.readBand(1, [2, 3, 3, 2])], new Array(6).fill(107));
  assert.equal(sharp.count, 3);
  pan.free(); spectral.free(); sharp.free();
});


test("pansharpenVrt keeps direct source masks and ignores them in temporary upsampling", () => {
  const pan = terrio.rasterFromArray(new Uint16Array(16).fill(80), 4, 4, [0, 1, 0, 4, 0, -1], "EPSG:32611");
  // GDAL-generated 2x2 UInt16 bands filled with 20/40 and an all-zero internal TIFF mask.
  const masked = new Uint8Array(Buffer.from("SUkqAAgAAAAQAAABAwABAAAAAgAAAAEBAwABAAAAAgAAAAIBAwACAAAAEAAQAAMBAwABAAAAAQAAAAYBAwABAAAAAQAAABEBBAABAAAAFgIAABUBAwABAAAAAgAAABYBAwABAAAAAgAAABcBBAABAAAAEAAAABwBAwABAAAAAQAAAFIBAwABAAAAAAAAAFMBAwACAAAAAQABAA6DDAADAAAAzgAAAIKEDAAGAAAA5gAAAK+HAwAgAAAAFgEAALGHAgAeAAAAVgEAAHQBAAAAAAAAAAAAQAAAAAAAAABAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAABBAAAAAAAAAAAABAAEAAAAHAAAEAAABAAEAAQQAAAEAAQACBLGHFgAAAAEIsYcHABYABggAAAEAjiMADAAAAQBjfwQMAAABACkjV0dTIDg0IC8gVVRNIHpvbmUgMTFOfFdHUyA4NHwADQD+AAQAAQAAAAQAAAAAAQMAAQAAAAIAAAABAQMAAQAAAAIAAAACAQMAAQAAAAEAAAADAQMAAQAAAAgAAAAGAQMAAQAAAAQAAAARAQQAAQAAACYCAAAVAQMAAQAAAAEAAAAWAQMAAQAAAAIAAAAXAQQAAQAAAA0AAAAcAQMAAQAAAAEAAAA9AQMAAQAAAAEAAABTAQMAAQAAAAEAAAAAAAAAFAAoABQAKAAUACgAFAAoAHicAQIA/f8AAAACAAE=", "base64"));
  const sources = { "pan.tif": pan.toBytes("pan.tif"), "spectral.tif": masked };
  const xml = terrio.pansharpenVrt("pan.tif", ["spectral.tif"], sources, {});
  const out = terrio.openVrt(xml, sources);
  assert.deepEqual([...out.readBand(1)], new Array(16).fill(53));
  assert.deepEqual([...out.readBand(1, [1, 1, 2, 1])], [0, 0]);
  pan.free(); out.free();
});

test("openCatalog: defers unused encoded sources and preserves supplied lazy datasets", () => {
  const index = { type: "FeatureCollection", features: [["left", 0], ["right", 2]].map(([location, x]) => ({
    type: "Feature", properties: { location }, geometry: { type: "Polygon", coordinates: [[[x, 0], [x + 4, 0], [x + 4, 4], [x, 4], [x, 0]]] },
  })) };
  const source = terrio.rasterFromArray(new Uint8Array(16).fill(10), 4, 4, [0, 1, 0, 4, 0, -1], "EPSG:4326");
  const bytes = source.toBytes("source.tif");
  const lazy = terrio.open(bytes, "source.tif");
  for (const left of [lazy, { bytes, filename: "source.tif" }]) {
    const catalog = terrio.openCatalog(index, { left, right: { bytes: new Uint8Array(12), filename: "invalid.tif" } }, { tr: [1, 1], te: [0, 0, 6, 4], bands: 1 });
    assert.deepEqual([...catalog.readBand(1, [0, 0, 1, 1])], [10]);
    catalog.free();
  }
  assert.deepEqual([...lazy.readBand(1, [0, 0, 1, 1])], [10]);
  lazy.free(); source.free();
});

test("CAD DWG/DXF byte roundtrips preserve drawing coordinates, labels and holes", { skip: needs("cad") }, () => {
  const source = terrio.open(new TextEncoder().encode(JSON.stringify({
    type: "FeatureCollection",
    features: [
      { type: "Feature", properties: { Layer: "survey", Text: "日本語" }, geometry: { type: "Point", coordinates: [12, 34, 56] } },
      { type: "Feature", properties: { Layer: "survey" }, geometry: { type: "Polygon", coordinates: [
        [[0, 0], [10, 0], [10, 10], [0, 10], [0, 0]],
        [[2, 2], [4, 2], [4, 4], [2, 4], [2, 2]],
      ] } },
      { type: "Feature", properties: { Text: "" }, geometry: { type: "Point", coordinates: [1, 2, 3] } },
      { type: "Feature", properties: { Text: "annotation", EntityType: "POINT" }, geometry: { type: "Point", coordinates: [1, 2, 3] } },
      { type: "Feature", properties: { Text: "multi\\Pline", EntityType: "MTEXT" }, geometry: { type: "Point", coordinates: [1, 2, 3] } },
    ],
  })), "drawing.geojson");
  for (const ext of ["dxf", "dwg"]) {
    const bytes = source.toBytes(`drawing.${ext}`);
    const back = terrio.open(bytes, `drawing.${ext}`);
    assert.deepEqual(back.layerNames(), ["entities"]);
    const features = back.toGeoJSON().features;
    assert.equal(features.length, 5);
    assert.deepEqual(features[0].geometry.coordinates, [12, 34, 56]);
    assert.equal(features[0].properties.Layer, "survey");
    assert.equal(features[0].properties.Text, "日本語");
    assert.equal(features[1].geometry.type, "Polygon");
    assert.equal(features[1].geometry.coordinates.length, 2);
    assert.deepEqual(features.slice(2).map((f) => f.properties.EntityType), ["POINT", "POINT", "MTEXT"]);
    assert.equal(features[4].properties.Text, "multi\\Pline");
    back.free();
  }
  source.free();
});

// ─── HEC-RAS geometry and plan HDF files (the HECRAS driver) ────────────────────────────────────

test("HEC-RAS plans from memory as vector layers, with open options", { skip: needs("hecras") }, () => {
  // The synthetic plan of crates/terrio/tests/data/hecras (scripts/make_hecras_fixture.py).
  const plan = readFileSync(new URL("../../crates/terrio/tests/data/hecras/results_mesh_xs.h5", import.meta.url));
  const ds = terrio.open(plan, "results_mesh_xs.h5");
  assert.equal(ds.kind, "vector");
  assert.deepEqual(ds.layerNames().slice(0, 3), ["mesh_cells", "mesh_cell_points", "mesh_faces"]);
  // The stored projection text, with no EPSG code guessed.
  assert.ok(ds.info().layers[0].crs.wkt.startsWith('PROJCS["Synthetic"'), JSON.stringify(ds.info().layers[0].crs));
  const joined = terrio.openVector(plan, "results_mesh_xs.h5", {
    layers: ["mesh_cells", "cross_sections"],
    openOptions: { CELL_SERIES: "Water Surface", XS_RESULTS: "Water Surface", TIME_STEP: 1 },
  });
  assert.deepEqual(joined.layerNames(), ["mesh_cells", "cross_sections"]);
  const cells = joined.toGeoJSON("mesh_cells");
  assert.deepEqual(cells.features.map((f) => f.properties.water_surface), [12.75, 12.25]);
  assert.deepEqual(cells.features.map((f) => f.properties.cell_id), [0, 1]);
  // A list option may be an array of names.
  const listed = terrio.openVector(plan, "results_mesh_xs.h5", {
    layers: ["mesh_cells"],
    openOptions: { CELL_SERIES: ["Water Surface"], TIME_STEP: 1 },
  });
  assert.deepEqual(listed.toGeoJSON("mesh_cells").features.map((f) => f.properties.water_surface), [12.75, 12.25]);
  // A value the file does not store is an error, never an empty layer.
  assert.throws(() => terrio.openVector(plan, "x.hdf", { layers: ["mesh_cells"], openOptions: { CELL_SERIES: "Depth", TIME_STEP: 0 } }));
  assert.throws(() => terrio.openVector(plan, "x.hdf", { openOptions: { NO_SUCH_OPTION: "1" } }));
});

test("GeoPackage declaration limits count logical pixels rather than padded tile storage", () => {
  const transform = [0, 1, 0, 16, 0, -1];
  for (const Type of [Uint8Array, Uint16Array, Int16Array, Float32Array]) {
    const values = Type.from({ length: 512 }, (_, i) => (i % 100) + 0.25);
    const source = terrio.rasterFromArray(values, 32, 16, transform, "EPSG:4326");
    const bytes = source.toBytes("coverage.gpkg");
    terrio.pushConfig({ TERRIO_MAX_DECLARED_BYTES: String(values.byteLength), TERRIO_MAX_BANDS: "1" });
    try {
      const back = terrio.open(bytes, "coverage.gpkg");
      assert.equal(back.dtype, source.dtype);
      assert.deepEqual([...back.readBand(1)], [...values]);
      assert.deepEqual([...back.transform], transform);
      back.free();
      terrio.pushConfig({ TERRIO_MAX_DECLARED_BYTES: String(values.byteLength - 1) });
      try { assert.throws(() => terrio.open(bytes, "coverage.gpkg"), /TERRIO_MAX_DECLARED_BYTES/); }
      finally { terrio.popConfig(); }
    } finally { terrio.popConfig(); source.free(); }
  }
});

test("declared raster budgets apply to WASM byte opens and restore with their scope", () => {
  const grid = new TextEncoder().encode("ncols 2\nnrows 2\nxllcorner 0\nyllcorner 0\ncellsize 1\n1 2\n3 4\n");
  const source = terrio.rasterFromArray(new Uint8Array(12).fill(7), 2, 2, [0, 1, 0, 2, 0, -1]);
  const tiff = source.toBytes("rgb.tif");
  const cases = [[grid, "grid.asc", 32, 1], [tiff, "rgb.tif", 12, 3]];
  for (const [bytes, name, declared, bands] of cases) {
    terrio.pushConfig({ TERRIO_MAX_DECLARED_BYTES: String(declared), TERRIO_MAX_BANDS: String(bands) });
    try {
      assert.ok(terrio.open(bytes, name));
      terrio.pushConfig({ TERRIO_MAX_DECLARED_BYTES: String(declared - 1) });
      try { assert.throws(() => terrio.open(bytes, name), /TERRIO_MAX_DECLARED_BYTES/); }
      finally { assert.equal(terrio.popConfig(), true); }
      assert.ok(terrio.open(bytes, name));
    } finally { assert.equal(terrio.popConfig(), true); }
  }
  terrio.pushConfig({ TERRIO_MAX_BANDS: "2" });
  try { assert.throws(() => terrio.open(tiff, "rgb.tif"), /TERRIO_MAX_BANDS/); }
  finally { terrio.popConfig(); }
  // The grid is refused from its declaration, before its deliberately invalid cells are parsed.
  const corrupt = new TextEncoder().encode("ncols=200\n# header comment\nunknown ignored\nnrows=200\ncellsize 1\ninvalid pixels\n");
  terrio.pushConfig({ TERRIO_MAX_DECLARED_BYTES: "16" });
  try { assert.throws(() => terrio.open(corrupt, "bad.asc"), /TERRIO_MAX_DECLARED_BYTES/); }
  finally { terrio.popConfig(); }
  assert.deepEqual([...terrio.open(grid, "grid.asc").readBand(1)], [1, 2, 3, 4]);
});

test("ASCII byte opens enforce intrinsic allocation bounds with optional limits unset", () => {
  for (const options of [{ TERRIO_MAX_DECLARED_BYTES: null, TERRIO_MAX_BANDS: null },
    { TERRIO_MAX_DECLARED_BYTES: null, TERRIO_MAX_BANDS: "1" }]) {
    terrio.pushConfig(options);
    try {
      // wasm64 can address the single-row cases; use an overflowing decoded shape there.
      const shapes = process.env.TERRIO_MEMORY64 === "1"
        ? [[3000000000, 3000000000]]
        : [[1000000000, 1], [400000000, 1], [3000000000, 3000000000]];
      for (const [cols, rows] of shapes) {
        const bytes = new TextEncoder().encode(`ncols ${cols}\nnrows ${rows}\nxllcorner 0\nyllcorner 0\ncellsize 1\n0\n`);
        assert.throws(() => terrio.open(bytes, "oversized.asc"), /too large to allocate/);
      }
    } finally { terrio.popConfig(); }
  }
});

test("ASCII byte preflight preserves unknown null lines and later dimensions", () => {
  for (const token of ["nan", "inf", "*"]) {
    const header = `ncols 2\nnrows 1\nxllcorner 0\nyllcorner 0\ncellsize 1\n${token} ${"ignored".repeat(12000)}\nncols 3\n`;
    terrio.pushConfig({ TERRIO_MAX_DECLARED_BYTES: "23" });
    try { assert.throws(() => terrio.open(new TextEncoder().encode(`${header}invalid pixels\n`), "grid.asc"), /TERRIO_MAX_DECLARED_BYTES/); }
    finally { terrio.popConfig(); }
    terrio.pushConfig({ TERRIO_MAX_DECLARED_BYTES: "24" });
    try { assert.deepEqual([...terrio.open(new TextEncoder().encode(`${header}1 2 3\n`), "grid.asc").readBand(1)], [1, 2, 3]); }
    finally { terrio.popConfig(); }
  }
});

test("ASCII byte limits precede invalid UTF-8 pixels", () => {
  const header = new TextEncoder().encode("ncols 2\nnrows 2\nxllcorner 0\nyllcorner 0\ncellsize 1\n1 2\n3 ");
  const bytes = new Uint8Array([...header, 0xff]);
  terrio.pushConfig({ TERRIO_MAX_DECLARED_BYTES: "31" });
  try { assert.throws(() => terrio.open(bytes, "pixels.asc"), /TERRIO_MAX_DECLARED_BYTES/); }
  finally { terrio.popConfig(); }
  terrio.pushConfig({ TERRIO_MAX_DECLARED_BYTES: "32" });
  try { assert.throws(() => terrio.open(bytes, "pixels.asc"), /UTF-8/); }
  finally { terrio.popConfig(); }
});

test("coordinate operation safeguards and warnings", () => {
  terrio.takeWarnings();
  const [x, y] = terrio.transformPoints([110], [35], "EPSG:4610", "EPSG:4326");
  assert.equal(x[0], 110);
  assert.equal(y[0], 35);
  assert.ok(Array.from(terrio.takeWarnings()).some((w) => w.includes("ballpark")));
  assert.throws(() => terrio.transformPoints([110], [35], "EPSG:4610", "EPSG:4326", undefined, { allowBallpark: false }), /ALLOW_BALLPARK/);
  assert.throws(() => terrio.transformPoints([600000], [200000], "EPSG:21781", "EPSG:2056", undefined, { onlyBest: true }), /ONLY_BEST/);
  // Refused transformations raise; the error carries the message, so they do not warn too.
  assert.deepEqual(Array.from(terrio.takeWarnings()), []);
  // CRS and driver warnings land in the same queue, oldest first.
  terrio.fromGeoJSON([170, 0, -170, 2]);
  terrio.transformPoints([110], [35], "EPSG:4610", "EPSG:4326");
  const combined = Array.from(terrio.takeWarnings());
  const driverIndex = combined.findIndex((w) => w.includes("antimeridian"));
  const crsIndex = combined.findIndex((w) => w.includes("ballpark"));
  assert.ok(driverIndex >= 0 && crsIndex > driverIndex, JSON.stringify(combined));
  assert.deepEqual(Array.from(terrio.takeWarnings()), []);
});

test("complex TIFF memory copies retain exact Int32 components and sample tags", () => {
  // Independent baseline TIFF: two CInt32 pixels, one complex sample per pixel.
  const tags = [[256,3,2],[257,3,1],[258,3,64],[259,3,1],[262,3,1],
    [273,4,0],[277,3,1],[278,4,1],[279,4,16],[284,3,1],[339,3,5]];
  const pixelsAt = 8 + 2 + 12 * tags.length + 4;
  tags.find(t => t[0] === 273)[2] = pixelsAt;
  const input = new Uint8Array(pixelsAt + 16);
  const view = new DataView(input.buffer);
  input.set([73,73,42,0]); view.setUint32(4,8,true); view.setUint16(8,tags.length,true);
  tags.forEach(([tag,type,value],i) => {
    const at = 10 + 12*i;
    view.setUint16(at,tag,true); view.setUint16(at+2,type,true); view.setUint32(at+4,1,true);
    if (type === 3) view.setUint16(at+8,value,true); else view.setUint32(at+8,value,true);
  });
  [16777217,-16777221,-16777219,16777223].forEach((v,i) => view.setInt32(pixelsAt+4*i,v,true));
  const source = terrio.open(input,"complex.tif");
  for (const format of ["GTiff","COG"]) {
    const bytes = source.toBytes("copy.tif", { format });
    const out = new DataView(bytes.buffer,bytes.byteOffset,bytes.byteLength);
    const ifd = out.getUint32(4,true), n = out.getUint16(ifd,true);
    const value = tag => {
      for (let i=0; i<n; i++) {
        const at = ifd + 2 + 12*i;
        if (out.getUint16(at,true) === tag) return out.getUint16(at+8,true);
      }
      assert.fail(`missing tag ${tag}`);
    };
    assert.equal(value(277),1); assert.equal(value(258),64); assert.equal(value(339),5);
    const copy = terrio.open(bytes,"copy.tif");
    assert.deepEqual([...copy.readBand(1)],[16777217,-16777219]);
    assert.deepEqual([...copy.readBand(2)],[-16777221,16777223]);
  }
});

for (const extension of ["mbtiles", "pmtiles"]) {
  test(`${extension}: JPEG quality parses complete numbers`, { skip: needs("tiles") }, () => {
    const side = 256;
    const values = new Uint8Array(3 * side * side).map((_, i) => (i * 37 + Math.floor(i / side)) % 251);
    const halfWorld = 20037508.342789244;
    const resolution = 2 * halfWorld / side / 2048;
    const transform = [-halfWorld + 1000 * side * resolution, resolution, 0, halfWorld - 700 * side * resolution, 0, -resolution];
    const image = terrio.rasterFromArray(values, side, side, transform, "EPSG:3857");
    const encode = quality => image.toBytes(`image.${extension}`, {creationOptions: {TILE_FORMAT: "JPEG", QUALITY: quality}});
    try {
      for (const quality of ["50abc", "nan", "0", "500"]) {
        assert.throws(() => encode(quality), /QUALITY=.*not a legal value in the range 1-100/);
      }
      for (const [quality, canonical] of [["1e2", "100"], ["7.5e1", "75"], ["80.9", "80"]]) {
        assert.deepEqual(encode(quality), encode(canonical));
      }
    } finally { image.free(); }
  });
}

test("JPEG 2000 quality and reversible options reach the WASM encoder", { skip: needs("jp2") }, () => {
  const n = 64 * 64;
  const values = new Uint8Array(3 * n).map((_, i) => (i * 37 + Math.floor(i / 64)) % 251);
  const image = terrio.rasterFromArray(values, 64, 64, [0, 1, 0, 64, 0, -1]);
  const low = image.toBytes("low.jp2", { creationOptions: { QUALITY: "10", REVERSIBLE: "NO" } });
  const high = image.toBytes("high.jp2", { creationOptions: { quality: "50" } });
  assert.notDeepEqual(low, high);
  assert.notDeepEqual([...terrio.open(low, "low.jp2").readBand(1)], [...values.slice(0, n)]);
  for (const options of [{}, { QUALITY: "100" }, { QUALITY: "10,100", REVERSIBLE: "YES" }]) {
    const exact = terrio.open(image.toBytes("exact.jp2", { creationOptions: options }), "exact.jp2");
    for (let b = 1; b <= 3; b++) assert.deepEqual([...exact.readBand(b)], [...values.slice((b - 1) * n, b * n)]);
  }
  for (const quality of ["nan", "100.000001", "1e-36"]) {
    assert.throws(() => image.toBytes("bad.jp2", { creationOptions: { QUALITY: quality } }), /QUALITY/);
  }
  const almost = terrio.open(image.toBytes("almost.jp2", { creationOptions: { QUALITY: "99.999999" } }), "almost.jp2");
  assert.notDeepEqual([...almost.readBand(1)], [...values.slice(0, n)]);
});

test("WebP shared lossy encoder preserves TIFF alpha at different qualities", () => {
  const n = 32 * 32;
  const rgba = new Uint8Array(4 * n).map((_, i) => (i * 31 + Math.floor(i / 32)) % 256);
  const image = terrio.rasterFromArray(rgba, 32, 32, [0, 1, 0, 32, 0, -1]);
  const low = image.toBytes("low.tif", { compress: "WEBP", creationOptions: { QUALITY: "10" } });
  const high = image.toBytes("high.tif", { compress: "WEBP", creationOptions: { QUALITY: "90" } });
  assert.notDeepEqual(low, high);
  for (const bytes of [low, high]) {
    const decoded = terrio.open(bytes, "tile.tif");
    assert.deepEqual([...decoded.readBand(4)], [...rgba.slice(3 * n)]);
    assert.notDeepEqual([...decoded.readBand(1)], [...rgba.slice(0, n)]);
  }
});

test("GDAL 3.13 terrain and native WebP creation options", () => {
  const values = new Float32Array([942.315, 946.702, 951.43, 945.132, 943.95, 959.37, 948.15, 954.318, 960.01]);
  const dem = terrio.rasterFromArray(values, 3, 3, [500000, 3.5, 0, 4100000, 0, -3.5], "EPSG:32610");
  assert.ok(Math.abs(terrio.dem(dem, "slope", { kernelVersion: "3.13" }).readBand(1)[4] - 64.0974) < 1e-5);
  const rgb = new Uint8Array(3 * 20 * 12).map((_, i) => i * 37 % 251);
  const image = terrio.rasterFromArray(rgb, 20, 12, [0, 1, 0, 12, 0, -1]);
  assert.throws(() => image.toBytes("bad.tif", { compress: "WEBP", creationOptions: { WEBP_LOSSLESS: "maybe" } }), /WEBP_LOSSLESS/);
  assert.throws(() => image.toBytes("bad.tif", { compress: "WEBP", creationOptions: { QUALITY: "abc" } }), /invalid QUALITY/);
  const bytes = image.toBytes("webp.tif", { compress: "WEBP", creationOptions: { WEBP_LOSSLESS: "YES" } });
  const decoded = terrio.open(bytes, "webp.tif");
  for (let band = 1; band <= 3; band++) assert.deepEqual([...decoded.readBand(band)], [...rgb.slice((band-1)*240, band*240)]);
  const low = image.toBytes("low.tif", { compress: "WEBP", creationOptions: { WEBP_LEVEL: "10" } });
  const high = image.toBytes("high.tif", { compress: "WEBP", creationOptions: { WEBP_LEVEL: "95" } });
  assert.notDeepEqual(low, high);
  assert.notDeepEqual([...terrio.open(low, "low.tif").readBand(1)], [...terrio.open(high, "high.tif").readBand(1)]);
  const grid = terrio.rasterFromArray(new Float32Array(65 * 35).map((_, i) => i % 71), 65, 35, [0,1,0,35,0,-1]);
  const cog = terrio.open(grid.toBytes("gdal.tif", { format: "COG", tileSize: 16, creationOptions: { COG_OVERVIEW_POLICY: "GDAL_3_13" } }), "gdal.tif");
  assert.deepEqual(cog.info().overviews, [[32,17],[16,8]]);
});

test("geocentric XYZ coordinates and vector reprojection retain all three ordinates", () => {
  const reference = JSON.parse(readFileSync(new URL("../../crates/terrio-crs/tests/data/geocentric_reference.json", import.meta.url)));
  for (const c of reference.cases) {
    const actual = terrio.transformPoints(c.points.map(p => p[0]), c.points.map(p => p[1]), c.src, c.dst, c.points.map(p => p[2]), { sCoordEpoch: c.source_epoch ?? undefined });
    for (let i = 0; i < c.points.length; i++) {
      for (let axis = 0; axis < 3; axis++) assert.ok(Math.abs(actual[axis][i] - c.expected[i][axis]) <= c.tolerance[axis], `${c.name}, point ${i}, axis ${axis}`);
    }
  }
  assert.equal(terrio.describeCrs("EPSG:4978").geocentric, true);
  assert.equal(terrio.describeCrs("EPSG:4978").geographic, false);
  const layer = terrio.fromGeoJSON({ type: "FeatureCollection", features: [{ type: "Feature", geometry: { type: "Point", coordinates: [147, -42, 100] }, properties: { id: 7 } }] });
  const out = terrio.open(layer.toBytes("xyz.geojson", { tSrs: "EPSG:4978" }), "xyz.geojson");
  const point = out.toGeoJSON().features[0].geometry.coordinates;
  for (const [i, expected] of [-3981230.6461390946, 2585441.4118733606, -4245670.74916175].entries()) assert.ok(Math.abs(point[i] - expected) < 0.001);
});

test("Shapefile ZIP reports unreadable projection sidecars", () => {
  for (const encoding of ["latin1", "utf16", "bad_crc"]) {
    const bytes = readFileSync(new URL(`../../crates/terrio/tests/data/shapefile/prj_${encoding}.zip`, import.meta.url));
    terrio.takeWarnings();
    const ds = terrio.open(bytes, "points.zip");
    try {
      assert.ok(ds.crs == null);
      const features = ds.toGeoJSON().features;
      assert.deepEqual(features.map(f => f.geometry.coordinates), [[10,46],[11,46],[12,46]]);
      assert.deepEqual(features.map(f => f.properties.id), [0,1,2]);
      const warnings = Array.from(terrio.takeWarnings());
      assert.equal(warnings.length, 1);
      assert.match(warnings[0], /pts\.prj/);
      assert.match(warnings[0], encoding === "bad_crc" ? /cannot be read.*(?:checksum|crc)/i : /not UTF-8 text/);
    } finally { ds.free(); }
  }
});

test("Shapefile ZIP writes point, line and polygon with scalar attributes and nulls", () => {
  for (const geometry of [
    { type: "Point", coordinates: [8.5, 47.4] },
    { type: "Point", coordinates: [8.5, 47.4, 123.5] },
    { type: "LineString", coordinates: [[0, 0], [2, 3], [5, 1]] },
    { type: "Polygon", coordinates: [[[0, 0], [0, 5], [5, 5], [5, 0], [0, 0]], [[1, 1], [2, 1], [2, 2], [1, 2], [1, 1]]] },
  ]) {
    const source = { type: "FeatureCollection", features: [
      { type: "Feature", geometry, properties: { name: "Zürich", id: 12345678901, real: 2.5, flag: true } },
      { type: "Feature", geometry: null, properties: { name: null, id: null, real: null, flag: null } },
    ] };
    const ds = terrio.fromGeoJSON(source, "source", "EPSG:4326");
    assert.equal(ds.toGeoJSON().features[0].properties.name, "Zürich");
    const bytes = ds.toBytes("places.shp.zip");
    assert.deepEqual(Array.from(bytes.slice(0, 4)), [80, 75, 3, 4]);
    const back = terrio.open(bytes, "places.shp.zip");
    assert.equal(back.info().layers[0].crs.epsg, 4326);
    assert.deepEqual(back.layerNames(), ["places"]);
    const actual = back.toGeoJSON();
    assert.deepEqual(actual.features.map(f => f.geometry), source.features.map(f => f.geometry));
    assert.deepEqual(actual.features.map(f => f.properties), source.features.map(f => f.properties));
    assert.throws(() => ds.toBytes("places.shp"), /shp.zip/);
    assert.ok(ds.toBytes("places.zip", { format: "ESRI Shapefile" }).length > 0);
  }
  const point = (text) => terrio.fromGeoJSON({ type: "FeatureCollection", features: [
    { type: "Feature", geometry: { type: "Point", coordinates: [1, 2] }, properties: { url: text } },
  ] });
  assert.equal(terrio.open(point("é".repeat(127)).toBytes("p.shp.zip"), "p.zip").toGeoJSON().features[0].properties.url, "é".repeat(127));
  assert.equal(terrio.open(point("*").toBytes("p.shp.zip"), "p.zip").toGeoJSON().features[0].properties.url, "*");
  assert.throws(() => point("https://example.org/" + "a".repeat(254)).toBytes("p.shp.zip"), /254 UTF-8 bytes/);
  assert.throws(() => point("é".repeat(128)).toBytes("p.shp.zip"), /254 UTF-8 bytes/);
});

test("PROJJSON CRS definitions match GDAL in traditional GIS order", () => {
  const reference = JSON.parse(readFileSync(new URL("../../crates/terrio-crs/tests/data/projjson_reference.json", import.meta.url)));
  for (const c of reference.cases) {
    const actual = terrio.transformPoints(c.points.map(p => p[0]), c.points.map(p => p[1]), JSON.stringify(c.src), JSON.stringify(c.dst));
    for (let i = 0; i < c.points.length; i++) {
      for (let axis = 0; axis < 2; axis++) assert.ok(Math.abs(actual[axis][i] - c.expected[i][axis]) <= c.tolerance[axis], `${c.name}, point ${i}, axis ${axis}`);
    }
  }
  assert.throws(() => terrio.describeCrs('{"type":"VerticalCRS","name":"unsupported"}'), /PROJJSON/);
});

test("PROJJSON identity comes from the definition and base type is optional", () => {
  for (const code of [4326, 32633, 2154]) {
    const definition = JSON.parse(terrio.crsToProjjson(`EPSG:${code}`));
    definition.id = {authority: "EPSG", code: 3857};
    if (definition.base_crs) delete definition.base_crs.type;
    assert.equal(terrio.describeCrs(JSON.stringify(definition)).epsg, code);
    delete definition.id;
    assert.equal(terrio.describeCrs(JSON.stringify(definition)).epsg, code);
  }
});

test("IAU_2015 planetary coordinates match the full GDAL registry oracle", () => {
  const reference = JSON.parse(readFileSync(new URL("../../crates/terrio-crs/tests/data/iau_reference.json", import.meta.url)));
  for (const c of reference.cases) {
    const source = `IAU_2015:${c.base}`, target = `IAU_2015:${c.code}`;
    const result = terrio.transformPoints(c.points.map(p => p[0]), c.points.map(p => p[1]), source, target);
    for (let i = 0; i < c.points.length; i++) {
      for (let axis = 0; axis < 2; axis++) assert.ok(Math.abs(result[axis][i] - c.forward[i][axis]) <= 0.001, `${target} forward ${i}/${axis}`);
      if (c.inverse[i] === null) continue; // Native tests cover domain refusals/recovery.
      const inverse = terrio.transformPoints([c.forward[i][0]], [c.forward[i][1]], target, source);
      for (let axis = 0; axis < 2; axis++) {
        let delta = inverse[axis][0] - c.inverse[i][axis];
        if (axis === c.longitude_axis) delta = ((delta + 180) % 360 + 360) % 360 - 180;
        assert.ok(Math.abs(delta) <= 1e-8, `${target} inverse ${i}/${axis}: ${delta}`);
      }
    }
  }
  for (const c of reference.extras) {
    const result = terrio.transformPoints(c.points.map(p => p[0]), c.points.map(p => p[1]), c.source, c.target);
    const inverse = terrio.transformPoints(c.forward.map(p => p[0]), c.forward.map(p => p[1]), c.target, c.source);
    for (let i = 0; i < c.points.length; i++) for (let axis = 0; axis < 2; axis++) {
      assert.ok(Math.abs(result[axis][i] - c.forward[i][axis]) * c.metres_per_unit <= 0.001, c.name);
      assert.ok(Math.abs(inverse[axis][i] - c.inverse[i][axis]) <= 1e-8, c.name);
    }
  }
  assert.deepEqual(terrio.describeCrs("IAU:2015:49900").authority, ["IAU_2015", 49900]);
  assert.equal(terrio.describeCrs("IAU_2015:49900").epsg, null);
  assert.throws(() => terrio.describeCrs("IAU:2020:49900"), /IAU/);
  assert.throws(() => terrio.transformPoints([0], [0], "IAU_2015:49900", "EPSG:4326"), /celestial body/);
});


test("IAU_2015 strict datum selection", () => {
  assert.throws(() => terrio.transformPoints([45], [-10], "IAU_2015:49900", "IAU_2015:49901", undefined, { allowBallpark: false }), /ALLOW_BALLPARK/);
  const result = terrio.transformPoints([45], [-10], "IAU_2015:49901", "IAU_2015:49902", undefined, { allowBallpark: false });
  assert.ok(Math.abs(result[0][0] - 10) < 1e-8);
  assert.ok(Math.abs(result[1][0] - 44.6617680466192) < 1e-8);
});


test("edited IAU_2015 WKT parameters override its root identifier", () => {
  const source = "IAU_2015:49910";
  const wkt = terrio.describeCrs(source).wkt;
  const edited = wkt.replace('PARAMETER["False easting",0,', 'PARAMETER["False easting",1234,');
  assert.notEqual(wkt, edited);
  assert.equal(terrio.describeCrs(edited).authority, null);
  const [x, y] = terrio.transformPoints([0], [0], source, edited);
  assert.ok(Math.abs(x[0] - 1234) < 1e-8);
  assert.ok(Math.abs(y[0]) < 1e-8);
});


test("near-sided and tilted perspective projections match PROJ", () => {
  const reference = JSON.parse(readFileSync(new URL("../../crates/terrio-crs/tests/data/perspective_reference.json", import.meta.url), "utf8"));
  for (const c of reference.cases) {
    const visible = c.samples.filter(s => s[2] !== null);
    const result = terrio.transformPoints(visible.map(s => s[0]), visible.map(s => s[1]), c.source, c.target);
    for (let i = 0; i < visible.length; i++) for (let j = 0; j < 2; j++) {
      assert.ok(Math.abs(result[j][i] - visible[i][2][j]) * c.metres_per_unit <= 0.001, `${c.name} forward ${i}/${j}`);
    }
    const reversible = visible.filter(s => s[3] !== null);
    const inverse = terrio.transformPoints(reversible.map(s => s[2][0]), reversible.map(s => s[2][1]), c.target, c.source);
    for (let i = 0; i < reversible.length; i++) {
      const [lon, lat] = reversible[i][3];
      const dlon = ((inverse[0][i] - lon + 540) % 360 - 180) * Math.cos(lat * Math.PI / 180);
      assert.ok(Math.abs(dlon) <= 1e-8 && Math.abs(inverse[1][i] - lat) <= 1e-8, `${c.name} inverse ${i}`);
    }
    const invisible = c.samples.find(s => s[2] === null);
    assert.throws(() => terrio.transformPoints([invisible[0]], [invisible[1]], c.source, c.target));
    for (const [point, expected] of c.inverse_samples) if (expected === null) {
      assert.throws(() => terrio.transformPoints([point[0]], [point[1]], c.target, c.source));
    }
  }
});

test("interrupted Goode homolosine matches PROJ", () => {
  const reference = JSON.parse(readFileSync(new URL("../../crates/terrio-crs/tests/data/igh_reference.json", import.meta.url), "utf8"));
  for (const c of reference.cases) {
    const samples = c.samples;
    for (const target of [c.target, c.wkt2, c.wkt1, c.wkt1_esri]) {
      const result = terrio.transformPoints(samples.map(s => s[0]), samples.map(s => s[1]), c.source, target);
      for (let i = 0; i < samples.length; i++) for (let j = 0; j < 2; j++) {
        assert.ok(Math.abs(result[j][i] - samples[i][2][j]) * c.metres_per_unit <= 0.001, `${c.name} forward ${i}/${j}`);
      }
    }
    const reversible = samples.filter(s => s[3] !== null);
    const inverse = terrio.transformPoints(reversible.map(s => s[2][0]), reversible.map(s => s[2][1]), c.target, c.source);
    for (let i = 0; i < reversible.length; i++) {
      const [lon, lat] = reversible[i][3];
      const dlon = ((inverse[0][i] - lon + 540) % 360 - 180) * Math.cos(lat * Math.PI / 180);
      assert.ok(Math.abs(dlon) <= 1e-8 && Math.abs(inverse[1][i] - lat) <= 1e-8, `${c.name} inverse ${i}`);
    }
    const refused = samples.filter(s => s[3] === null).map(s => s[2]).concat(c.inverse_samples.filter(([, e]) => e === null).map(([p]) => p));
    for (const point of refused) {
      assert.throws(() => terrio.transformPoints([point[0]], [point[1]], c.target, c.source), undefined, `${c.name} inverse ${point}`);
    }
  }
});

test("general oblique transformation matches PROJ", () => {
  const reference = JSON.parse(readFileSync(new URL("../../crates/terrio-crs/tests/data/ob_tran_reference.json", import.meta.url), "utf8"));
  for (const c of reference.cases) {
    const samples = c.samples.filter(s => s[2] !== null).map(s =>
      s[3] === null && ["moll", "wag4", "wag5"].some(p => c.target.split(/\s+/).includes(`+o_proj=${p}`)) ? [...s.slice(0, 3), s.slice(0, 2)] : s);
    for (const target of [c.target, c.wkt2, c.wkt1]) {
      const result = terrio.transformPoints(samples.map(s => s[0]), samples.map(s => s[1]), c.source, target);
      for (let i = 0; i < samples.length; i++) for (let j = 0; j < 2; j++) {
        assert.ok(Math.abs(result[j][i] - samples[i][2][j]) * c.metres_per_unit <= 0.001, `${c.name} forward ${i}/${j}`);
      }
    }
    for (const s of c.samples.filter(s => s[2] === null)) {
      assert.throws(() => terrio.transformPoints([s[0]], [s[1]], c.source, c.target), undefined, `${c.name} forward ${s[0]} ${s[1]}`);
    }
    const reversible = samples.filter(s => s[3] !== null);
    const invert = ([x, y]) => terrio.transformPoints([x], [y], c.target, c.source);
    const singleResults = new Map();
    for (let i = 0; i < reversible.length; i++) {
      const inverse = invert(reversible[i][2]);
      singleResults.set(reversible[i], [inverse[0][0], inverse[1][0]]);
      const [lon, lat] = reversible[i][3];
      const dlon = ((inverse[0][0] - lon + 540) % 360 - 180) * Math.cos(lat * Math.PI / 180);
      // At a geographic pole longitude is indeterminate, so only latitude is checked, and asin
      // near 1 loses about sqrt(epsilon) radians: WASM's libm lands 8.5e-7 degrees off the pole.
      const pole = Math.abs(reversible[i][1]) === 90;
      assert.ok(pole || Math.abs(dlon) <= 1e-8, `${c.name} inverse longitude ${i}`);
      assert.ok(Math.abs(inverse[1][0] - lat) <= (pole ? 1e-6 : 1e-8), `${c.name} inverse latitude ${i}`);
    }
    // One batched call over every reversible sample, including the antimeridian.
    const batch = terrio.transformPoints(reversible.map(s => s[2][0]), reversible.map(s => s[2][1]), c.target, c.source);
    for (let i = 0; i < reversible.length; i++) {
      assert.deepEqual([batch[0][i], batch[1][i]], singleResults.get(reversible[i]), `${c.name} batch/single inverse ${i}`);
    }
    const pastPole = point => c.refuses_past_pole && Math.abs((point[1] * c.metres_per_unit - c.false_northing_metres) / c.radius_metres) > Math.PI / 2;
    const refused = samples.filter(s => s[3] === null).map(s => s[2]).concat(c.inverse_samples.filter(([p, e]) => e === null || pastPole(p)).map(([p]) => p));
    for (const point of refused) {
      assert.throws(() => terrio.transformPoints([point[0]], [point[1]], c.target, c.source), undefined, `${c.name} inverse ${point}`);
    }
  }
});

test("general oblique Mollweide and Wagner inverse edges", () => {
  const source = "+proj=longlat +R=6371000";
  for (const projection of ["moll", "wag4", "wag5"]) {
    const target = `+proj=ob_tran +o_proj=${projection} +o_lon_p=0 +o_lat_p=45 +lon_0=147 +R=6371000`;
    const lon = [-33, -33, 147], lat = [-75, -30, -60];
    const [x, y] = terrio.transformPoints(lon, lat, source, target);
    const [backLon, backLat] = terrio.transformPoints(x, y, target, source);
    for (let i = 0; i < lon.length; i++) {
      assert.ok(Math.abs((backLon[i] - lon[i] + 540) % 360 - 180) <= 1e-8, `${projection} longitude ${i}`);
      assert.ok(Math.abs(backLat[i] - lat[i]) <= 1e-8, `${projection} latitude ${i}`);
    }
  }
});

test("quadrilateralized spherical cube matches PROJ", () => {
  const reference = JSON.parse(readFileSync(new URL("../../crates/terrio-crs/tests/data/qsc_reference.json", import.meta.url), "utf8"));
  for (const c of reference.cases) {
    const samples = c.samples;
    for (const target of [c.target, c.wkt2, c.wkt1, c.wkt1_esri]) {
      const result = terrio.transformPoints(samples.map(s => s[0]), samples.map(s => s[1]), c.source, target);
      for (let i = 0; i < samples.length; i++) for (let j = 0; j < 2; j++) {
        assert.ok(Math.abs(result[j][i] - samples[i][2][j]) * c.metres_per_unit <= 0.001, `${c.name} forward ${i}/${j}`);
      }
    }
    // PROJ refuses no qsc point (the generator checks it), so every sample has its values.
    const pairs = samples.map(s => [s[2], s[3]]).concat(c.inverse_samples);
    const inverse = terrio.transformPoints(pairs.map(p => p[0][0]), pairs.map(p => p[0][1]), c.target, c.source);
    // At the antipode of the face centre the inverse goes through acos near 180 degrees and moves
    // by about 1e-6 degrees with the last bit of the northing: it is checked by its projection.
    const antipodal = new Set(c.antipodal_samples);
    for (let i = 0; i < pairs.length; i++) {
      const [lon, lat] = pairs[i][1];
      const dlon = ((inverse[0][i] - lon + 540) % 360 - 180) * Math.cos(lat * Math.PI / 180);
      const tolerance = antipodal.has(i) ? 1e-5 : 1e-8;
      assert.ok(Math.abs(dlon) <= tolerance && Math.abs(inverse[1][i] - lat) <= tolerance, `${c.name} inverse ${i}`);
      if (antipodal.has(i)) {
        const again = terrio.transformPoints([inverse[0][i]], [inverse[1][i]], c.source, c.target);
        for (let j = 0; j < 2; j++) assert.ok(Math.abs(again[j][0] - pairs[i][0][j]) * c.metres_per_unit <= 0.001, `${c.name} antipode ${i}`);
      }
    }
  }
});

test("HEALPix and rHEALPix match PROJ", () => {
  const reference = JSON.parse(readFileSync(new URL("../../crates/terrio-crs/tests/data/healpix_reference.json", import.meta.url), "utf8"));
  const near = (actual, [lon, lat]) => Math.abs(((actual[0] - lon + 540) % 360 - 180) * Math.cos(lat * Math.PI / 180)) <= 1e-8 && Math.abs(actual[1] - lat) <= 1e-8;
  for (const c of reference.cases) {
    // PROJ projects every point (the generator checks it).
    const samples = c.samples;
    for (const target of [c.target, c.wkt2, c.wkt1, c.wkt1_esri]) {
      const result = terrio.transformPoints(samples.map(s => s[0]), samples.map(s => s[1]), c.source, target);
      for (let i = 0; i < samples.length; i++) for (let j = 0; j < 2; j++) {
        assert.ok(Math.abs(result[j][i] - samples[i][2][j]) * c.metres_per_unit <= 0.001, `${c.name} forward ${i}/${j}`);
      }
    }
    // On the edge of the image the last bit moves the point in or out of it (the platform's
    // libm, and PROJ 9.9.0's US survey foot in these methods' own +units, 0.304800609601219,
    // where terrio has 1200/3937): there either is right, and a point terrio unprojects must be
    // the projected one. As in crates/terrio-crs/tests/healpix.rs.
    const edge = new Set(c.edge_samples);
    const invert = ([x, y]) => terrio.transformPoints([x], [y], c.target, c.source);
    const pairs = samples.filter((s, i) => !edge.has(i)).map(s => [s[2], s[3]]).concat(c.inverse_samples);
    const reversible = pairs.filter(([, e]) => e !== null);
    const inverse = terrio.transformPoints(reversible.map(p => p[0][0]), reversible.map(p => p[0][1]), c.target, c.source);
    for (let i = 0; i < reversible.length; i++) {
      assert.ok(near([inverse[0][i], inverse[1][i]], reversible[i][1]), `${c.name} inverse ${i}`);
    }
    for (const [point] of pairs.filter(([, e]) => e === null)) {
      assert.throws(() => invert(point), undefined, `${c.name} inverse ${point}`);
    }
    for (const i of edge) {
      let result;
      try {
        result = invert(samples[i][2]);
      } catch {
        continue;
      }
      assert.ok(near([result[0][0], result[1][0]], samples[i]), `${c.name} edge ${i}`);
    }
  }
});

test("ISEA matches PROJ", () => {
  const reference = JSON.parse(readFileSync(new URL("../../crates/terrio-crs/tests/data/isea_reference.json", import.meta.url), "utf8"));
  // 1e-5 within 0.001 degrees of a pole, where the latitude is the arcsine of a number near 1
  // (crates/terrio-crs/tests/isea.rs).
  const near = (actual, [lon, lat]) => {
    const tolerance = Math.abs(lat) > 89.999 ? 1e-5 : 1e-8;
    return Math.abs(((actual[0] - lon + 540) % 360 - 180) * Math.cos(lat * Math.PI / 180)) <= tolerance && Math.abs(actual[1] - lat) <= tolerance;
  };
  for (const c of reference.cases) {
    const samples = c.samples;
    for (const target of [c.target, c.wkt2, c.wkt1, c.wkt1_esri]) {
      const result = terrio.transformPoints(samples.map(s => s[0]), samples.map(s => s[1]), c.source, target);
      for (let i = 0; i < samples.length; i++) for (let j = 0; j < 2; j++) {
        assert.ok(Math.abs(result[j][i] - samples[i][2][j]) * c.metres_per_unit <= 0.001, `${c.name} forward ${i}/${j}`);
      }
    }
    // PROJ's inverse, refused outside the unfolded net. As in crates/terrio-crs/tests/isea.rs.
    const pairs = samples.map(s => [s[2], s[3]]).concat(c.inverse_samples);
    const reversible = pairs.filter(([, e]) => e !== null);
    if (reversible.length > 0) {
      const inverse = terrio.transformPoints(reversible.map(p => p[0][0]), reversible.map(p => p[0][1]), c.target, c.source);
      for (let i = 0; i < reversible.length; i++) {
        assert.ok(near([inverse[0][i], inverse[1][i]], reversible[i][1]), `${c.name} inverse ${i}`);
      }
    }
    for (const [point] of pairs.filter(([, e]) => e === null)) {
      assert.throws(() => terrio.transformPoints([point[0]], [point[1]], c.target, c.source), undefined, `${c.name} inverse ${point}`);
    }
  }
});

test("vector geometry operations: simplify, segmentize, hulls, swap-xy, set-geom-type, combine, sort", () => {
  const line = {
    type: "FeatureCollection",
    features: [
      { type: "Feature", properties: { k: "a" }, geometry: { type: "LineString", coordinates: [[0, 0], [5, 0.1], [10, 0]] } },
      { type: "Feature", properties: { k: "a" }, geometry: { type: "Point", coordinates: [1, 2] } },
      { type: "Feature", properties: { k: "b" }, geometry: null },
    ],
  };
  const simple = terrio.simplify(line, 1).toGeoJSON();
  assert.deepEqual(simple.features[0].geometry.coordinates, [[0, 0], [10, 0]]);
  assert.equal(simple.features[2].geometry, null);
  const dp = terrio.simplify(line, 1, { method: "douglas-peucker", collapse: "drop" }).toGeoJSON();
  assert.deepEqual(dp.features[0].geometry.coordinates, [[0, 0], [10, 0]]);
  assert.throws(() => terrio.simplify(line, 1, { method: "visvalingam" }), /method/);
  assert.throws(() => terrio.simplify(line, 1, { method: "douglas-peucker", collapse: "maybe" }), /collapse/);
  // LINESTRING (0 0, 5 0.05, 10 0) as WKB, simplified directly; null stays null.
  const wkb = new Uint8Array(9 + 48);
  const view = new DataView(wkb.buffer);
  view.setUint8(0, 1);
  view.setUint32(1, 2, true);
  view.setUint32(5, 3, true);
  [0, 0, 5, 0.05, 10, 0].forEach((v, i) => view.setFloat64(9 + 8 * i, v, true));
  const [out, none] = terrio.simplifyWkb([wkb, null], 0.1);
  assert.equal(out.length, 9 + 32);
  assert.deepEqual(Array.from(out.slice(9 + 16)), Array.from(wkb.slice(9 + 32)));
  assert.equal(none, null);
  assert.throws(() => terrio.simplifyWkb([wkb.slice(0, 20)], 0.1), /WKB/);
  assert.throws(() => terrio.simplifyWkb([wkb], 0.1, { method: "preserve-topology" }), /method/);
  const dense = terrio.segmentize(line, 3).toGeoJSON();
  assert.equal(dense.features[0].geometry.coordinates.length, 5);
  assert.equal(terrio.convexHull(line).toGeoJSON().features[1].geometry.type, "Point");
  const pts = {
    type: "Feature",
    properties: {},
    geometry: { type: "MultiPoint", coordinates: [[0, 0], [10, 1], [11, 10], [1, 12], [5, 5], [5, 9], [2, 3], [8, 3]] },
  };
  assert.equal(terrio.concaveHull(pts, 0, { allowHoles: false }).toGeoJSON().features[0].geometry.type, "Polygon");
  const hugeCoordinates = [[0, 0], [1e155, 1e155], [2e155, 0]];
  const hugeLine = { type: "Feature", properties: {}, geometry: { type: "LineString", coordinates: hugeCoordinates } };
  assert.deepEqual(terrio.simplify(hugeLine, 0.3).toGeoJSON().features[0].geometry.coordinates, hugeCoordinates);
  const pinched = {
    type: "Feature", properties: {}, geometry: { type: "Polygon", coordinates: [
      [[0, 0], [10, 0], [10, 10], [0, 10], [0, 5], [0, 0]],
      [[0, 5], [3, 3], [3, 7], [0, 5]],
    ] },
  };
  const pinchedHull = terrio.concaveHull(pinched, 0.3, { tight: true, allowHoles: true }).toGeoJSON().features[0].geometry;
  assert.equal(pinchedHull.type, "Polygon");
  assert.deepEqual(pinchedHull.coordinates.map((ring) => ring.length), [6, 4]);
  const touchingIsland = {
    type: "Feature", properties: {}, geometry: { type: "MultiPolygon", coordinates: [
      [[[0, 0], [10, 0], [10, 10], [0, 10], [0, 0]], [[2, 2], [8, 1], [9, 9], [1, 8], [2, 2]]],
      [[[2, 2], [4, 2], [4, 4], [2, 4], [2, 2]]],
    ] },
  };
  const touchingHull = terrio.concaveHull(touchingIsland, 0, { tight: true, allowHoles: true }).toGeoJSON().features[0].geometry;
  assert.equal(touchingHull.type, "MultiPolygon");
  assert.deepEqual(touchingHull.coordinates.map((polygon) => polygon.length).sort(), [1, 2]);
  const holeOwner = touchingHull.coordinates.find((polygon) => polygon.length === 2);
  assert.deepEqual([...new Set(holeOwner[0].map((point) => point.join(",")))].sort(), ["0,0", "0,10", "10,0", "10,10"]);
  assert.equal(holeOwner[1].length, 5);
  assert.deepEqual(holeOwner[1][0], holeOwner[1].at(-1));
  assert.deepEqual([...new Set(holeOwner[1].map((point) => point.join(",")))].sort(), ["1,8", "2,2", "8,1", "9,9"]);
  // GEOS observation: polygon erosion at 0.1 keeps both triangles separate.
  const triangles = {
    type: "Feature", properties: {},
    geometry: { type: "MultiPolygon", coordinates: [
      [[[18, -5], [15, -6], [12, -2], [18, -5]]],
      [[[8, 3], [13, 3], [10, 4], [8, 3]]],
    ] },
  };
  const polygonHull = terrio.concaveHull(triangles, 0.1).toGeoJSON().features[0].geometry;
  const triangleVertices = (geometry) => geometry.coordinates.map((polygon) => {
    assert.equal(polygon.length, 1);
    return [...new Set(polygon[0].map((p) => JSON.stringify(p)))].sort().join(";");
  }).sort();
  assert.equal(polygonHull.type, "MultiPolygon");
  assert.deepEqual(triangleVertices(polygonHull), triangleVertices(triangles.geometry));
  assert.deepEqual(terrio.swapXy(line).toGeoJSON().features[1].geometry.coordinates, [2, 1]);
  const multi = terrio.setGeomType(line, { multi: true }).toGeoJSON();
  assert.equal(multi.features[0].geometry.type, "MultiLineString");
  assert.equal(terrio.setGeomType(line, { geometryType: "POINT", skip: true }).toGeoJSON().features.length, 2);
  const curved = terrio.setGeomType("CIRCULARSTRING (1 0, 0 1, 0 -1)", {});
  assert.equal(curved.toGeoJSON().features[0].geometry.type, "LineString");
  assert.ok(curved.toGeoJSON().features[0].geometry.coordinates.length > 40);
  const promoted = terrio.setGeomType(line, { curve: true });
  assert.equal(promoted.toGeoJSON().features[0].geometry.type, "LineString");
  const linearized = terrio.setGeomType("CIRCULARSTRING (0 0, 1 1, 2 0)", { linear: true }).toGeoJSON();
  assert.equal(linearized.features[0].geometry.type, "LineString");
  assert.equal(linearized.features[0].geometry.coordinates.length, 46);
  const groups = terrio.combine(line, { groupBy: ["k"] }).toGeoJSON();
  assert.deepEqual(groups.features.map((f) => f.properties.k), ["a", "b"]);
  assert.equal(groups.features[0].geometry.type, "GeometryCollection");
  const sorted = terrio.sort(line, { method: "strtree" }).toGeoJSON();
  assert.equal(sorted.features[2].geometry, null);
  assert.throws(() => terrio.sort(line, { method: "nope" }), /sort method/);
  assert.throws(() => terrio.simplify(line, -1), /tolerance/);
});

test("vectorGrid and linear referencing (gdal_grid, ogrlineref)", () => {
  const pts = (rows, field = "v") => ({
    type: "FeatureCollection",
    features: rows.map(([x, y, v]) => ({ type: "Feature", properties: { [field]: v }, geometry: { type: "Point", coordinates: [x, y] } })),
  });
  const src = pts([[0.5, 0.5, 1], [1.5, 0.5, 2], [0.5, 1.5, 3], [1.5, 1.5, 4]]);
  const r = terrio.vectorGrid(src, { algorithm: "nearest", zfield: "v", extent: [0, 0, 2, 2], size: [2, 2] });
  assert.deepEqual([r.width, r.height], [2, 2]);
  assert.deepEqual(Array.from(r.readBand(1)), [3, 4, 1, 2]);
  const count = terrio.vectorGrid(src, { algorithm: "count", radius: 5, zfield: "v", extent: [0, 0, 2, 2], size: [1, 1], ot: "Byte" });
  assert.equal(count.readBand(1)[0], 4);
  const idw = terrio.vectorGrid(src, { algorithm: "invdist:power=1", zfield: "v", extent: [0, 0, 2, 2], size: [1, 1] });
  assert.ok(Math.abs(idw.readBand(1)[0] - 2.5) < 1e-12);
  assert.throws(() => terrio.vectorGrid(src, { algorithm: "kriging" }));
  const named = terrio.fromGeoJSON(src, "a");
  assert.throws(() => terrio.vectorGrid(named, { algorithm: "nearest", layers: ["a", "missing"] }), /missing/);
  const common = { zfield: "v", extent: [0, 0, 2, 2], size: [2, 2] };
  const keyword = terrio.vectorGrid(src, { ...common, algorithm: "invdist", minPointsPerQuadrant: 1, maxPoints: 5 });
  const string = terrio.vectorGrid(src, { ...common, algorithm: "invdist:min_points_per_quadrant=1:max_points=5" });
  assert.deepEqual([...keyword.readBand(1)], [...string.readBand(1)]);
  const line = { type: "FeatureCollection", features: [{ type: "Feature", properties: {}, geometry: { type: "LineString", coordinates: [[0, 0], [1000, 0], [1000, 1000]] } }] };
  const stones = pts([[200, 0, 1200], [1000, 200, 2000], [1000, 700, 2500]], "pos");
  const projectedLine = terrio.fromGeoJSON(line, undefined, "EPSG:3857");
  const projectedStones = terrio.fromGeoJSON(stones, undefined, "EPSG:3857");
  const parts = terrio.linerefCreate(projectedLine, projectedStones, { positionField: "pos", step: 500 });
  const fc = parts.toGeoJSON();
  assert.deepEqual(fc.features.map((f) => f.properties.beg), [1000, 1500, 2000, 2500]);
  assert.ok(Math.abs(terrio.linerefPosition(parts, 100, 0) - (1000 + 100 / 1.15)) < 1e-9);
  const [[x, y]] = terrio.linerefCoordinates(parts, 2250);
  assert.ok(Math.abs(x - 1000) < 1e-9 && Math.abs(y - 450) < 1e-9);
  assert.throws(() => terrio.linerefPosition(parts, 100, 0, {layer: "missing"}), /no layer named/);
  const sub = terrio.linerefSubline(parts, 1100, 2100, {layerName: "selected"}).toGeoJSON();
  assert.equal(sub.features.length, 1);
  assert.ok(Math.abs(sub.features[0].geometry.coordinates[0][0] - 115) < 1e-9);
});

test("compare, pixelInfo and xyz", () => {
  const values = Float64Array.from({ length: 20 }, (_, i) => i);
  const a = terrio.rasterFromArray(values, 5, 4, [100, 10, 0, 240, 0, -10], "EPSG:32611");
  const edited = Float64Array.from(values);
  edited[7] += 2.5;
  const b = terrio.rasterFromArray(edited, 5, 4, [100, 10, 0, 240, 0, -10], "EPSG:32611");
  assert.equal(terrio.compare(a, a).difference_count, 0);
  const c = terrio.compare(a, b);
  assert.deepEqual(c.differences.map((d) => d.message), ["1: pixels differing: 1", "1: maximum pixel value difference: 2.500000"]);
  assert.equal(c.bands[0].pixels_differing, 1);
  const bytes = a.toBytes("a.tif");
  assert.equal(terrio.compare(bytes, bytes).difference_count, 0);
  const otherBytes = b.toBytes("b.tif");
  assert.equal(terrio.compare(bytes, otherBytes).differences[0].kind, "binary");
  const reads = [0, 0];
  const named = (payload, index) => ({ get bytes() { reads[index]++; return payload; }, filename: `${index}.tif` });
  assert.equal(terrio.compare(named(bytes, 0), named(otherBytes, 1)).differences[0].kind, "binary");
  assert.deepEqual(reads, [1, 1]);
  assert.equal(terrio.compare(bytes, b, {skipBinary: true, skipMetadata: true}).difference_count, c.difference_count);
  assert.equal(terrio.compare(a, otherBytes, {skipBinary: true, skipMetadata: true}).difference_count, c.difference_count);

  const twoBands = terrio.rasterFromArray(new Float64Array([0, 10]), 1, 1, [0, 1, 0, 1, 0, -1]);
  assert.equal(terrio.pixelInfo(twoBands, [[0, 0]], {format: "value", fieldSep: "|"}), "0|10\n");
  const g = terrio.pixelInfo(a, [[125, 225, "site"]], { positionCrs: "dataset", resampling: "bilinear" });
  assert.equal(g.crs.properties.name, "urn:ogc:def:crs:EPSG::32611");
  assert.equal(g.features[0].properties.extra_content, "site");
  const marked = terrio.pixelInfo(a, [[0.5, 0.5, "\0NaN"]]);
  assert.equal(marked.features[0].properties.extra_content, "\0NaN");
  assert.equal(g.features[0].properties.bands[0].raw_value, 7);
  assert.equal(terrio.pixelInfo(a, [[0.5, 0.5]], { format: "text" }), "Report:\n  Location: (0P,0L)\n  Band 1:\n    Value: 0\n");
  const points = { type: "FeatureCollection", features: [{ type: "Feature", properties: { id: 3 }, geometry: { type: "Point", coordinates: [125, 225] } }] };
  const fromLayer = terrio.pixelInfo(a, points, { positionCrs: "dataset", format: "json" });
  assert.equal(fromLayer[0].bands[0].value, 7);

  assert.equal(terrio.xyz(a, { skip: [2], srcwin: [0, 0, 5, 1] }), "105.000 235.000 0\n125.000 235.000 2\n145.000 235.000 4\n");
});

test("promoteTo3d transforms ellipsoidal heights of a 2D CRS", () => {
  // GDAL 3.12.2 / PROJ 9.8.1, RD New to WGS 84 3D, without grids.
  const args = [[85000], [447000], "EPSG:28992", "EPSG:4979", [0]];
  const normal = terrio.transformPoints(...args);
  const promoted = terrio.transformPoints(...args, { promoteTo3d: true });
  assert.equal(normal[2][0], 0);
  assert.ok(Math.abs(promoted[2][0] - 43.57639261614531) < 0.001);
  assert.ok(Math.abs(promoted[0][0] - 4.367683424792349) < 1e-8);
  assert.ok(Math.abs(promoted[1][0] - 52.006949098822965) < 1e-8);
});

test("promoteTo3d applies to vector toBytes and preserves 2D geometry", () => {
  const source = terrio.fromGeoJSON({ type: "FeatureCollection", features: [
    { type: "Feature", properties: {}, geometry: { type: "Point", coordinates: [85000, 447000, 0] } },
    { type: "Feature", properties: {}, geometry: { type: "Point", coordinates: [85000, 447000, 100] } },
    { type: "Feature", properties: {}, geometry: { type: "Point", coordinates: [85000, 447000] } },
  ] }, "points", "EPSG:28992");
  const convert = promoteTo3d => terrio.open(source.toBytes("points.geojson", {
    tSrs: "EPSG:4979", promoteTo3d,
  }), "points.geojson").toGeoJSON().features.map(feature => feature.geometry.coordinates);
  assert.deepEqual(convert(false).map(point => point[2]), [0, 100, undefined]);
  const promoted = convert(true);
  for (const [index, height] of [[0, 43.57639261614531], [1, 143.576799856499]]) {
    assert.ok(Math.abs(promoted[index][2] - height) < 0.001, `height ${index}: ${promoted[index][2]}`);
  }
  assert.equal(promoted[2].length, 2);
});

test("unterminated quoted PROJ values raise an error", () => {
  assert.throws(() => terrio.transformPoints([10], [40], "EPSG:4326",
    '+proj=tmerc +datum=WGS84 +title="abc +k=0.9996'), /unterminated quoted PROJ value/);
});

test("vsi: in-memory files, zip archives in memory and refused targets", () => {
  terrio.vsiWrite("/vsimem/jsvsi/a/b.txt", new TextEncoder().encode("bee"));
  terrio.vsiWrite("/vsimem/jsvsi/c.txt", new Uint8Array([1, 2, 3]));
  const all = terrio.vsiList("/vsimem/jsvsi", { recursive: true });
  assert.deepEqual(all.map(e => [e.name, e.type, e.size]), [["a", "directory", null], ["a/b.txt", "file", 3], ["c.txt", "file", 3]]);
  assert.equal(terrio.vsiCopy("/vsimem/jsvsi", "/vsimem/jsvsi2", { recursive: true }).copied, 2);
  assert.equal(new TextDecoder().decode(terrio.vsiRead("/vsimem/jsvsi2/a/b.txt")), "bee");
  terrio.vsiMove("/vsimem/jsvsi2/c.txt", "/vsimem/jsvsi2/d.txt");
  assert.equal(terrio.vsiStat("/vsimem/jsvsi2/c.txt"), null);
  assert.equal(terrio.vsiStat("/vsimem/jsvsi2/d.txt").size, 3);
  assert.equal(terrio.vsiSync("/vsimem/jsvsi/", "/vsimem/jsvsi3", { recursive: true, strategy: "overwrite" }).copied, 2);
  assert.equal(terrio.vsiSync("/vsimem/jsvsi/", "/vsimem/jsvsi3", { recursive: true }).unchanged, 2);
  assert.equal(terrio.vsiDelete("/vsimem/jsvsi2", { recursive: true }).deleted, 2);
  assert.throws(() => terrio.vsiDelete("/vsimem/", true), /refusing/);
  assert.throws(() => terrio.vsiDelete("/vsimem/jsvsi"), /recursive/);
  // A Shapefile ZIP written by terrio, listed and read in memory.
  const ds = terrio.fromGeoJSON({ type: "FeatureCollection", features: [
    { type: "Feature", geometry: { type: "Point", coordinates: [1, 2] }, properties: { n: 1 } },
  ] }, "pts", "EPSG:4326");
  terrio.vsiWrite("/vsimem/jsvsi/pts.zip", ds.toBytes("pts.shp.zip"));
  const members = terrio.vsiList("/vsizip//vsimem/jsvsi/pts.zip").map(e => e.name);
  assert.ok(["pts.shp", "pts.shx", "pts.dbf", "pts.prj"].every(m => members.includes(m)), members.join());
  assert.deepEqual(Array.from(terrio.vsiRead("/vsizip//vsimem/jsvsi/pts.zip/pts.shp").slice(0, 4)), [0, 0, 39, 10]);
  assert.throws(() => terrio.vsiDelete("/vsizip//vsimem/jsvsi/pts.zip/pts.shp"), /read only/);
  assert.throws(() => terrio.vsiWrite("local.txt", new Uint8Array(1)), /WebAssembly/);
  terrio.vsiDelete("/vsimem/jsvsi", true);
  terrio.vsiDelete("/vsimem/jsvsi3", true);
});

test("vsi: memory root remains a directory after refused writes", () => {
  for (const path of ["/vsimem", "/vsimem/"]) {
    assert.throws(() => terrio.vsiWrite(path, new Uint8Array([1])), /root/);
    assert.equal(terrio.vsiStat(path).type, "directory");
  }
});

test("vsi: finite-depth listUrl requests delimiter pages only to its boundary", async () => {
  const seen = [];
  const fetch = async url => {
    seen.push(url);
    const query = new URL(url).searchParams;
    assert.equal(query.get("delimiter"), "/");
    const prefix = query.get("prefix");
    if (prefix === "dir/") {
      return new Response("<ListBucketResult><CommonPrefixes><Prefix>dir/sub/</Prefix></CommonPrefixes></ListBucketResult>");
    }
    assert.equal(prefix, "dir/sub/");
    return new Response("<ListBucketResult><Contents><Key>dir/sub/a.tif</Key><Size>5</Size></Contents><CommonPrefixes><Prefix>dir/sub/deeper/</Prefix></CommonPrefixes></ListBucketResult>");
  };
  const result = await terrio.listUrl("s3://bkt/dir", { recursive: true, depth: 2, fetch });
  assert.deepEqual(result.entries.map(e => e.name), ["sub", "sub/a.tif", "sub/deeper"]);
  assert.equal(seen.length, 2);
});

test("vsi: listUrl failures do not expose SAS credentials", async () => {
  await assert.rejects(
    terrio.listUrl("https://account.blob.core.windows.net/container/dir?sig=PRIVATE_TEST_SIGNATURE", {
      fetch: async () => new Response("failed", {status: 500}),
    }),
    error => !error.message.includes("PRIVATE_TEST_SIGNATURE") && error.message.includes("500"),
  );
});

test("vsi: listUrl lists object stores and HTML index pages through fetch", async () => {
  const pages = {
    "https://bkt.s3.amazonaws.com/?list-type=2&prefix=dir%2F":
      "<ListBucketResult><IsTruncated>true</IsTruncated><Contents><Key>dir/a/b.tif</Key><Size>5</Size><ETag>&quot;e1&quot;</ETag>" +
      "<LastModified>2024-01-01T01:42:27.000Z</LastModified></Contents><NextContinuationToken>t2</NextContinuationToken></ListBucketResult>",
    "https://bkt.s3.amazonaws.com/?continuation-token=t2&list-type=2&prefix=dir%2F":
      "<ListBucketResult><Contents><Key>dir/c.tif</Key><Size>7</Size></Contents></ListBucketResult>",
    "https://example.com/data/": '<title>Index of /data</title><a href="../">up</a><a href="x.tif">x</a><a href="sub/">sub</a>',
    "https://example.com/data/sub/": '<title>Index of /data/sub</title><a href="y.tif">y</a>',
  };
  const seen = [];
  const fetch = async (url) => {
    seen.push(url);
    return url in pages ? new Response(pages[url], { status: 200, headers: {"Content-Type": url.startsWith("https://example.com") ? "text/html" : "application/xml"} }) : new Response("missing", { status: 404 });
  };
  const s3 = await terrio.listUrl("s3://bkt/dir", { recursive: true, fetch });
  assert.deepEqual(s3.entries.map(e => [e.name, e.size]), [["a", null], ["a/b.tif", 5], ["c.tif", 7]]);
  assert.equal(s3.entries[1].lastModificationDate, "2024-01-01 01:42:27Z");
  assert.equal(s3.entries[1].etag, "e1");
  assert.equal(s3.requests, 2);
  const html = await terrio.listUrl("https://example.com/data", { recursive: true, fetch });
  assert.deepEqual(html.entries.map(e => e.name), ["sub", "sub/y.tif", "x.tif"]);
  assert.equal((await terrio.listUrl("https://example.com/data", { fetch })).entries.length, 2);
  await assert.rejects(terrio.listUrl("https://example.com/nothing/", { fetch }), /404/);
});

test("promoteTo3d transforms ellipsoidal heights of a 2D CRS", () => {
  // GDAL 3.12.2 / PROJ 9.8.1, RD New to WGS 84 3D, without grids.
  const args = [[85000], [447000], "EPSG:28992", "EPSG:4979", [0]];
  const normal = terrio.transformPoints(...args);
  const promoted = terrio.transformPoints(...args, { promoteTo3d: true });
  assert.equal(normal[2][0], 0);
  assert.ok(Math.abs(promoted[2][0] - 43.57639261614531) < 0.001);
  assert.ok(Math.abs(promoted[0][0] - 4.367683424792349) < 1e-8);
  assert.ok(Math.abs(promoted[1][0] - 52.006949098822965) < 1e-8);
});

test("promoteTo3d applies to vector toBytes and preserves 2D geometry", () => {
  const source = terrio.fromGeoJSON({ type: "FeatureCollection", features: [
    { type: "Feature", properties: {}, geometry: { type: "Point", coordinates: [85000, 447000, 0] } },
    { type: "Feature", properties: {}, geometry: { type: "Point", coordinates: [85000, 447000, 100] } },
    { type: "Feature", properties: {}, geometry: { type: "Point", coordinates: [85000, 447000] } },
  ] }, "points", "EPSG:28992");
  const convert = promoteTo3d => terrio.open(source.toBytes("points.geojson", {
    tSrs: "EPSG:4979", promoteTo3d,
  }), "points.geojson").toGeoJSON().features.map(feature => feature.geometry.coordinates);
  assert.deepEqual(convert(false).map(point => point[2]), [0, 100, undefined]);
  const promoted = convert(true);
  for (const [index, height] of [[0, 43.57639261614531], [1, 143.576799856499]]) {
    assert.ok(Math.abs(promoted[index][2] - height) < 0.001, `height ${index}: ${promoted[index][2]}`);
  }
  assert.equal(promoted[2].length, 2);
});

test("unterminated quoted PROJ values raise an error", () => {
  assert.throws(() => terrio.transformPoints([10], [40], "EPSG:4326",
    '+proj=tmerc +datum=WGS84 +title="abc +k=0.9996'), /unterminated quoted PROJ value/);
});


test("vector dataset commands: rename, edit and key update preserve source datasets", () => {
  const geo = (rows) => ({ type: "FeatureCollection", features: rows.map(([name, n], i) => ({ type: "Feature", properties: {name, n}, geometry: {type: "Point", coordinates: [i, i]} })) });
  const original = terrio.concat([geo([["x", 1], ["y", 2]])], {mode: "single", outputLayer: "Café"});
  const renamed = terrio.renameLayer(original, {ascii: true, lowerCase: true});
  assert.equal(terrio.exportSchema(renamed).layers[0].name, "cafe");
  assert.equal(terrio.exportSchema(original).layers[0].name, "Café");
  const edited = terrio.editVector(renamed, {crs: "EPSG:3857"});
  assert.equal(terrio.exportSchema(edited).layers[0].geometryFields[0].coordinateSystem.authid, "EPSG:3857");
  const updated = terrio.updateVector(geo([["x", 9], ["z", 3]]), renamed, {key: ["name"]});
  assert.equal(updated.info().layers[0].feature_count, 3);
  assert.equal(renamed.info().layers[0].feature_count, 2);
  assert.throws(() => terrio.editVector(original, {metadata: ["A=B"]}), /unknown field/);
});

test("raster management: create, overviews and update bytes", () => {
  const target = terrio.createRaster(null, {size: [64, 64], ot: "Float32", burn: [7], crs: "EPSG:3857", bbox: [0, 0, 64, 64]});
  let bytes = terrio.addOverviews(target.toBytes("target.tif"), {levels: [2, 4], resampling: "average", compression: "DEFLATE"});
  assert.deepEqual(terrio.open(bytes, "target.tif").overviews, [[32, 32], [16, 16]]);
  bytes = terrio.refreshOverviews(bytes, {bbox: [[0, 0, 32, 32]]});
  const source = terrio.createRaster(null, {size: [16, 16], ot: "Float32", burn: [3], crs: "EPSG:3857", bbox: [16, 32, 32, 48]});
  bytes = terrio.updateRaster(source, bytes);
  const updated = terrio.open(bytes, "target.tif");
  assert.equal(updated.readBand(1)[16 * 64 + 16], 3);
  assert.equal(updated.readBand(1)[0], 7);
  assert.deepEqual(updated.overviews, [[32, 32], [16, 16]]);
  assert.deepEqual(terrio.open(terrio.deleteOverviews(bytes), "target.tif").overviews, []);
  const histogram = updated.info(false, true).bands[0].histogram;
  assert.ok(histogram.buckets.reduce((a, b) => a + b, 0) > 0);
});

test("raster management edit and move preserve pixel values", () => {
  const original = terrio.createRaster(null, {size: [8, 6], burn: [7], crs: "EPSG:3857", bbox: [0, 0, 8, 6]}).toBytes("input.tif");
  const edited = terrio.editRaster(original, {nodata: 255, metadata: {SOURCE: "A & <B>"}, stats: true});
  assert.deepEqual(terrio.open(edited, "edited.tif").readBand(1), terrio.open(original, "input.tif").readBand(1));
  const moved = terrio.moveRaster(edited, {tSrs: "EPSG:3857", errorThreshold: 0.01});
  assert.equal(moved.report.updated, true);
  assert.ok(moved.report.maxError < 1e-10);
  assert.deepEqual(terrio.open(moved.bytes, "moved.tif").readBand(1), terrio.open(original, "input.tif").readBand(1));
  assert.throws(() => terrio.editRaster(original, {histogram: true}), /sidecar/);
});

test("vsi: HTML listing cancels binary and oversized streams", async () => {
  let canceled = false;
  let reads = 0;
  const binary = new ReadableStream({
    pull(controller) { reads++; controller.enqueue(new Uint8Array(4096)); },
    cancel() { canceled = true; },
  }, {highWaterMark: 0});
  await assert.rejects(terrio.listUrl("https://example.test/binary", {fetch: async () => new Response(binary)}), /not a listable/);
  assert.equal(reads, 1);
  assert.equal(canceled, true);
  await assert.rejects(terrio.listUrl("https://example.test/large", {
    fetch: async () => new Response("<title>Index of /</title><a href='x'>x</a>", {headers: {"Content-Type": "text/html", "Content-Length": String(8 << 20)}}),
  }), /4 MiB/);
  let sent = 0;
  const oversized = new ReadableStream({
    pull(controller) {
      const block = new Uint8Array(65536).fill(32);
      if (sent++ === 0) block.set(new TextEncoder().encode("<title>Index of /</title><a href='x'>x</a>"));
      controller.enqueue(block);
    },
  }, {highWaterMark: 0});
  await assert.rejects(terrio.listUrl("https://example.test/stream", {
    fetch: async () => new Response(oversized, {headers: {"Content-Type": "text/html"}}),
  }), /4 MiB/);
  assert.equal(sent, 65);
});

test("object-store listing rejects binary and oversized response bodies", async () => {
  await assert.rejects(terrio.listUrl("s3://bucket/dir", {fetch: async () => new Response("not XML")}), /not an XML/);
  await assert.rejects(terrio.listUrl("s3://bucket/dir", {
    fetch: async () => new Response("<ListBucketResult/>", {headers: {"Content-Length": String(17 << 20)}}),
  }), /exceeds 16 MiB/);
});

test("cloud listing rejects malformed authority components before fetch", async () => {
  let requests = 0;
  const fetch = async () => { requests += 1; return new Response("<ListBucketResult/>"); };
  for (const url of ["s3://evil.example#/dir", "s3://user@host/dir", "az://evil.example#/container/dir"]) {
    await assert.rejects(terrio.listUrl(url, {fetch, headers: {Authorization: "test-value"}}), /invalid .* name/);
  }
  assert.equal(requests, 0);
});

test("object-store listing rejects HTML and error roots returned with status 200", async () => {
  for (const body of ["<html><body>Sign in</body></html>", "<Error><Message>Denied</Message></Error>"]) {
    await assert.rejects(terrio.listUrl("s3://bucket/dir", {fetch: async () => new Response(body)}), /not an XML object-store listing/);
  }
});

test("dataset indexes retain rotated corners, source identities and GTI metadata", () => {
  // Independent GDAL 3.13.3 Byte TIFF: 4x6 zeros, affine rotation and EPSG:4326.
  const raster = terrio.open(Uint8Array.from(Buffer.from("SUkqAAgAAAAPAAABAwABAAAABAAAAAEBAwABAAAABgAAAAIBAwABAAAACAAAAAMBAwABAAAAAQAAAAYBAwABAAAAAQAAABEBBAABAAAAmgEAABUBAwABAAAAAQAAABYBAwABAAAABgAAABcBBAABAAAAGAAAABwBAwABAAAAAQAAAFMBAwABAAAAAQAAANiFDAAQAAAAwgAAAK+HAwAgAAAAQgEAALCHDAACAAAAggEAALGHAgAIAAAAkgEAAAAAAAAAAAAAAAAAQAAAAAAAAOA/AAAAAAAAAAAAAAAAAAAkQAAAAAAAANA/AAAAAAAACMAAAAAAAAAAAAAAAAAAADRAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAADwPwEAAQAAAAcAAAQAAAEAAgABBAAAAQABAAAIAAABAOYQAQixhwcAAAAGCAAAAQCOIwkIsIcBAAEACwiwhwEAAACIbXSWHaRyQAAAAECmVFhBV0dTIDg0fAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=", "base64")), "rotated.tif");
  const index = terrio.rasterIndex({"tile.tif": raster}, {
    sourceCrsFieldName: "srs", minPixelSize: 2.7, bandCount: 1, ot: "Byte", nodata: [255],
    fetchMetadata: [["{PIXEL_SIZE}", "pixel_size", "Real"]],
  });
  assert.throws(() => terrio.rasterIndex({"tile.tif": raster}, {nodata: [1, 2, 3]}), /inferred/);
  assert.throws(() => terrio.rasterIndex({"tile.tif": raster}, {colorInterpretations: ["red", "green", "blue"]}), /inferred/);
  for (const key of ["minPixelSize", "maxPixelSize", "bandCount"]) {
    for (const value of [NaN, Infinity, -Infinity]) {
      assert.throws(() => terrio.rasterIndex({"tile.tif": raster}, {[key]: value}), /finite/);
    }
  }
  assert.equal(index.count, 1);
  assert.equal(index.metadata.NODATA, "255");
  const feature = index.layer().toGeoJSON().features[0];
  assert.equal(feature.properties.srs, "EPSG:4326");
  assert.ok(Math.abs(feature.properties.pixel_size - Math.sqrt(209 / 24)) < 1e-12);
  assert.deepEqual(feature.geometry.coordinates[0], [[10, 20], [18, 21], [21, 3], [13, 2], [10, 20]]);
  for (const [name, feature] of [["index.gpkg", "sqlite"], ["index.fgb", "flatgeobuf"]]) {
    if (needs(feature)) continue;
    const bytes = index.toBytes(name);
    const decoded = terrio.open(bytes, name);
    assert.equal(decoded.toGeoJSON().features.length, 1);
    assert.equal(decoded.layerNames()[0], "index");
  }
  const archive = terrio.rasterIndex({"tile.tif": raster}).toBytes("index.shp.zip");
  assert.equal(terrio.open(archive, "index.shp.zip").toGeoJSON().features.length, 1);
  const mixed = terrio.vectorIndex({
    "roads.json": terrio.fromGeoJSON(SQUARES, "roads"),
    "counties.json": terrio.fromGeoJSON(SQUARES, "counties"),
  }, {sourceLayerNames: ["roads"]});
  assert.equal(mixed.count, 1);
  assert.equal(mixed.layer().toGeoJSON().features[0].properties.location, "roads.json,0");
  const vectors = terrio.vectorIndex({"squares.json": SQUARES});
  assert.equal(vectors.layer().toGeoJSON().features[0].properties.location, "squares.json,0");
  assert.deepEqual(vectors.layer().toGeoJSON().features[0].geometry.coordinates[0], [[0, 0], [0, 10], [30, 10], [30, 0], [0, 0]]);
  assert.throws(() => terrio.vectorIndex({"a.json": SQUARES}, {sourceLayerIndexes: [9]}), /layer/);
  assert.throws(() => terrio.rasterIndex({"a.tif": raster}, {typo: true}), /unknown field/);
});

test("dataset indexes on real uploaded files", {skip: !DATA && "TERRIO_TEST_DATA is not set"}, () => {
  const bytes = readFileSync(join(DATA, "cog.tif"));
  const raster = terrio.open(bytes, "cog.tif");
  const index = terrio.rasterIndex({"cog.tif": {bytes, filename: "cog.tif"}}, {sourceCrsFieldName: "srs"});
  const polygon = index.layer().toGeoJSON().features[0];
  assert.equal(polygon.properties.location, "cog.tif");
  assert.equal(polygon.properties.srs, raster.crs);
  assert.equal(terrio.open(index.toBytes("catalog.geojson"), "catalog.geojson").toGeoJSON().features.length, 1);
  const roads = readFileSync(join(DATA, "TN_Counties.geojson"));
  const vectors = terrio.vectorIndex({"counties.geojson": {bytes: roads, filename: "counties.geojson"}});
  assert.equal(vectors.count, 1);
});

test("raster blend alpha and options", () => {
  const base = terrio.rasterFromArray(new Uint8Array([30, 80, 170, 255]), 1, 1, [10, 1, 0, 20, 0, -1]);
  const overlay = terrio.rasterFromArray(new Uint8Array([250, 20, 0, 0]), 1, 1, [10, 1, 0, 20, 0, -1]);
  const out = terrio.blend(base, overlay);
  assert.deepEqual([1,2,3,4].map(b => out.readBand(b)[0]), [30, 80, 170, 255]);
  assert.throws(() => terrio.blend(base, overlay, { operator: "bad" }), /operator/);
  assert.throws(() => terrio.blend(base, overlay, { opacity: 101 }), /opacity/);
  out.free(); overlay.free(); base.free();
});

test("palette blend survives windows and in-memory TIFF writes", () => {
  // Independent tiny TIFF fixture: one indexed Byte band, an RGB color map,
  // and 4x6 uncompressed samples. Index 1 is RGB (30,80,170).
  const entries = [
    [256, 4, 1, 4], [257, 4, 1, 6], [258, 3, 1, 8],
    [259, 3, 1, 1], [262, 3, 1, 3], [273, 4, 1, 1682],
    [277, 3, 1, 1], [278, 4, 1, 6], [279, 4, 1, 24],
    [284, 3, 1, 1], [320, 3, 768, 146],
  ];
  const bytes = new Uint8Array(1706);
  const view = new DataView(bytes.buffer);
  bytes.set([73, 73, 42, 0]);
  view.setUint32(4, 8, true);
  view.setUint16(8, entries.length, true);
  entries.forEach(([tag, type, count, value], i) => {
    const offset = 10 + 12 * i;
    view.setUint16(offset, tag, true);
    view.setUint16(offset + 2, type, true);
    view.setUint32(offset + 4, count, true);
    view.setUint32(offset + 8, value, true);
  });
  [30, 80, 170].forEach((value, channel) => view.setUint16(146 + 2 * (256 * channel + 1), value * 257, true));
  bytes.fill(1, 1682);
  const source = terrio.open(bytes, "palette.tif");
  for (const window of [null, [1, 1, 2, 2]]) {
    const copy = terrio.open(source.toBytes("copy.tif", window ? {srcwin: window} : {}), "copy.tif");
    const w = copy.width, h = copy.height;
    const transparent = terrio.rasterFromArray(new Uint8Array(w * h * 4), w, h, [0, 1, 0, h, 0, -1]);
    const blended = terrio.blend(copy, transparent);
    assert.equal(blended.count, 4);
    assert.deepEqual([1, 2, 3, 4].map(b => blended.readBand(b)[0]), [30, 80, 170, 255]);
    const gray = terrio.open(copy.toBytes("gray.tif", {compress: "JPEG"}), "gray.tif");
    const grayBlend = terrio.blend(gray, transparent);
    assert.equal(grayBlend.count, 1);
    grayBlend.free(); gray.free(); blended.free(); transparent.free(); copy.free();
  }
  source.free();
});

test("GeoPackage repack preserves real features in bytes and memory", { skip: !DATA || needs("sqlite") }, () => {
  const bytes = readFileSync(join(DATA, "countries.gpkg"));
  const source = terrio.open(bytes, "countries.gpkg");
  const expected = source.toGeoJSON();
  source.free();
  const compact = terrio.gpkgRepackBytes(bytes);
  const packed = terrio.open(compact, "packed.gpkg");
  assert.deepEqual(packed.toGeoJSON(), expected);
  packed.free();
  const path = "/vsimem/gpkg-repack-js.gpkg ";
  const neighbor = path.trimEnd();
  try {
    terrio.vsiWrite(neighbor, new Uint8Array([11, 22, 33]));
    terrio.vsiWrite(path, bytes);
    assert.equal(terrio.vsiStat(path).name, path);
    const report = terrio.gpkgRepack(path);
    assert.equal(report.bytes_before, bytes.length);
    assert.equal(report.bytes_after, terrio.vsiRead(path).length);
    const dataset = terrio.open(terrio.vsiRead(path), "result.gpkg");
    assert.deepEqual(dataset.toGeoJSON(), expected);
    dataset.free();
    terrio.vsiWrite(path, new Uint8Array([1, 2, 3]));
    assert.throws(() => terrio.gpkgRepack(path), /SQLite/);
    assert.deepEqual(terrio.vsiRead(path), new Uint8Array([1, 2, 3]));
    assert.throws(() => terrio.gpkgRepackBytes(bytes.slice(0, 100)), /page|truncated/);
    assert.deepEqual([...terrio.vsiRead(neighbor)], [11, 22, 33]);
  } finally {
    if (terrio.vsiStat(path)) terrio.vsiDelete(path);
    if (terrio.vsiStat(neighbor)) terrio.vsiDelete(neighbor);
  }
});

test("GeoPackage repack accepts opaque uploaded filenames", { skip: !DATA || needs("sqlite") }, () => {
  const path = "/vsimem/gpkg-repack-upload.zip";
  const bytes = readFileSync(join(DATA, "countries.gpkg"));
  terrio.vsiWrite(path, bytes);
  try {
    const report = terrio.gpkgRepack(path);
    const compact = terrio.vsiRead(path);
    assert.equal(report.bytes_after, compact.length);
    const actual = terrio.open(compact, "compact.gpkg");
    const expected = terrio.open(bytes, "source.gpkg");
    assert.deepEqual(actual.toGeoJSON(), expected.toGeoJSON());
    actual.free();
    expected.free();
  } finally { terrio.vsiDelete(path); }
});

test("coordinate-aligned multidimensional mosaics retain lazy source lifetimes", {skip: needs("netcdf-hdf5", "zarr")}, () => {
  const encode = value => new TextEncoder().encode(JSON.stringify(value));
  function store(time, base) {
    const files = {".zgroup": encode({zarr_format: 2}), ".zattrs": encode({})};
    for (const [name, shape, dimensions, values] of [
      ["time", [1], ["time"], [BigInt(time)]], ["x", [2], ["x"], [0n, 1n]],
      ["wind", [1, 2], ["time", "x"], [base, base+1n]],
      ["extra", [1, 2], ["time", "x"], [base+6n, base+7n]],
      ["latitude", [1, 2], ["time", "x"], [BigInt(time), BigInt(time)+1n]],
      ["longitude", [1, 2], ["time", "x"], [1n,2n]],
    ]) {
      files[`${name}/.zarray`] = encode({zarr_format: 2, shape, chunks: shape, dtype: "<i8", compressor: null, fill_value: null, order: "C", filters: null});
      files[`${name}/.zattrs`] = encode({_ARRAY_DIMENSIONS: dimensions, ...(name === "wind" ? {coordinates: "latitude longitude"} : {})});
      const bytes = new Uint8Array(values.length*8), view = new DataView(bytes.buffer);
      values.forEach((value,index) => view.setBigInt64(index*8, value, true));
      files[`${name}/${shape.map(() => 0).join(".")}`] = bytes;
    }
    return files;
  }
  const base = 9007199254740993n;
  const a = terrio.openMultidim(store(10, base)), b = terrio.openMultidim(store(17, base+2n));
  const output = terrio.mosaicMultidim([b, a, store(12, base+4n)], {arrays: ["wind"]});
  a.free(); b.free();
  assert.throws(() => output.array("extra"), /no numeric array|not found|missing/);
  assert.equal(output.array("wind").info().attributes.coordinates, "latitude longitude");
  assert.deepEqual([...output.array("latitude").read()], [10n,11n,12n,13n,17n,18n]);
  assert.deepEqual([...output.array("time").read()], [10n,12n,17n]);
  assert.deepEqual([...output.array("wind").read()], [base,base+1n,base+4n,base+5n,base+2n,base+3n]);
  const view = output.array("wind").slice("time", 0, 2, 2).transpose(["x", "time"]);
  assert.deepEqual([...view.read()], [base,base+2n,base+1n,base+3n]);
  const back = terrio.openMultidim(output.toBytes());
  assert.deepEqual([...back.array("wind").read()], [...output.array("wind").read()]);
  assert.throws(() => terrio.mosaicMultidim([], {}), /at least one/);
  assert.throws(() => terrio.mosaicMultidim([output], {arrays: ["missing"]}), /missing/);
  output.free(); view.free(); back.free();
});

test("palette conversion APIs preserve colors, masks and serialized tables", () => {
  const source = terrio.rasterFromArray(new Uint8Array([248, 0, 0, 248, 0, 0]), 2, 1, [10, 1, 0, 20, 0, -1]);
  const colors = [[248, 0, 0, 255], [0, 248, 0, 255]];
  const indexed = terrio.rgbToPalette(source, {colorMap: colors, bitDepth: 8, dither: false});
  assert.deepEqual([...indexed.readBand(1)], [0, 1]);
  const expanded = terrio.paletteToRgb({bytes: indexed.toBytes("indexed.tif"), filename: "indexed.tif"});
  assert.deepEqual([...expanded.readBand(1)], [248, 0]);
  assert.deepEqual([...expanded.readBand(2)], [0, 248]);
  const attached = terrio.attachPalette(indexed, [[1, 2, 3, 255], [4, 5, 6, 255]]);
  assert.deepEqual(terrio.readColorTable(attached)[0], [1, 2, 3, 255]);
  assert.deepEqual([...attached.readBand(1)], [0, 1]);
  const masked = terrio.rgbToPalette(source, {mask: new Uint8Array([0, 255])});
  const rgba = terrio.paletteToRgb(masked, {rgba: true});
  assert.deepEqual([...rgba.readBand(4)], [0, 255]);
  assert.deepEqual(terrio.readColorTable("0 1 2 3 255\n2 red 128")[2], [255, 0, 0, 128]);
  assert.deepEqual(terrio.readColorTable('\ufeff<qgis><rasterrenderer type="paletted"><paletteEntry value="0" color="#010203" alpha="128"/></rasterrenderer></qgis>')[0], [1,2,3,128]);
  assert.throws(() => terrio.rgbToPalette(source, {bitDepth: 6}), /bit depth/);
  assert.throws(() => terrio.rgbToPalette(source, {mask: [0]}), /mask/);
  assert.throws(() => terrio.rgbToPalette(source, {outputNodata: NaN}), /finite/);
  for (const ds of [source, indexed, expanded, attached, masked, rgba]) ds.free();
});


/** A zip archive of one stored file. */
function storedZip(name, bytes) {
  const encoded = Buffer.from(name);
  const crc = Buffer.alloc(4);
  crc.writeUInt32LE(crc32(bytes));
  // The version needed, flags, method, time and date, then the checksum, sizes and name length.
  const fields = Buffer.concat([Buffer.from([20, 0, 0, 0, 0, 0, 0, 0, 0x21, 0]), crc, Buffer.alloc(12)]);
  fields.writeUInt32LE(bytes.length, 14);
  fields.writeUInt32LE(bytes.length, 18);
  fields.writeUInt16LE(encoded.length, 22);
  const local = Buffer.concat([Buffer.from("PK\x03\x04", "latin1"), fields, encoded, bytes]);
  const central = Buffer.concat([Buffer.from("PK\x01\x02\x14\x00", "latin1"), fields, Buffer.alloc(14), encoded]);
  const end = Buffer.alloc(22);
  end.write("PK\x05\x06", "latin1");
  end.writeUInt16LE(1, 8);
  end.writeUInt16LE(1, 10);
  end.writeUInt32LE(central.length, 12);
  end.writeUInt32LE(local.length, 16);
  return new Uint8Array(Buffer.concat([local, central, end]));
}

test("a masked GeoTIFF in a zip archive keeps its mask", () => {
  const bytes = readFileSync(new URL("../../crates/terrio/tests/data/approx_min_max_mask_blocks.tif", import.meta.url));
  const plain = terrio.open(bytes, "masked.tif");
  const options = {size: [plain.width, plain.height]};
  const masks = plain.readResampledMasks(options);
  assert.ok(masks.includes(0) && masks.includes(255));
  const zipped = terrio.open(storedZip("masked.tif", bytes), "masked.zip");
  assert.deepEqual(zipped.readResampledMasks(options), masks);
  const copy = terrio.open(zipped.toBytes("copy.tif"), "copy.tif");
  assert.deepEqual(copy.readResampledMasks(options), masks);
  for (const dataset of [plain, zipped, copy]) dataset.free();
});

test("masked sources warp with their mask and refuse reprojection", () => {
  const bytes = new Uint8Array(Buffer.from("SUkqAAgAAAANAAABAwABAAAAAgAAAAEBAwABAAAAAgAAAAIBAwABAAAACAAAAAMBAwABAAAAAQAAAAYBAwABAAAAAQAAABEBBAABAAAA8gAAABUBAwABAAAAAQAAABYBAwABAAAAAgAAABcBBAABAAAABAAAABwBAwABAAAAAQAAAFMBAwABAAAAAQAAAA6DDAADAAAAqgAAAIKEDAAGAAAAwgAAAPYAAAAAAAAAAADwPwAAAAAAAPA/AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAABAAAAAAAAAAAABAQEBDQD+AAQAAQAAAAQAAAAAAQMAAQAAAAIAAAABAQMAAQAAAAIAAAACAQMAAQAAAAEAAAADAQMAAQAAAAgAAAAGAQMAAQAAAAQAAAARAQQAAQAAAJgBAAAVAQMAAQAAAAEAAAAWAQMAAQAAAAIAAAAXAQQAAQAAAA0AAAAcAQMAAQAAAAEAAAA9AQMAAQAAAAEAAABTAQMAAQAAAAEAAAAAAAAAeJwBAgD9/0DAAUIBAQ==", "base64"));
  const dataset = terrio.open(bytes, "masked.tif");
  // GDAL 3.13.2: the full-resolution path and repeated-source compositing use the mask.
  for (const source of [dataset, bytes, [dataset, dataset]]) {
    const warped = terrio.warp(source, {ts: [2, 2], overview: "NONE"});
    assert.deepEqual([...warped.readBand(1)], [0, 1, 1, 1]);
    warped.free();
  }
  assert.throws(() => dataset.toBytes("output.tif", {tSrs: "EPSG:3857"}), /does not preserve dataset masks/);
  const copy = terrio.open(dataset.toBytes("output.tif"), "copy.tif");
  assert.throws(() => copy.toBytes("reprojected.tif", {tSrs: "EPSG:3857"}), /does not preserve dataset masks/);
  // Public validity is observable through the alpha band after palette expansion.
  const colored = terrio.attachPalette(copy, [[10, 20, 30, 255], [40, 50, 60, 255]]);
  const rgba = terrio.paletteToRgb(colored, {rgba:true});
  const reopened = terrio.open(rgba.toBytes("mask.tif"), "mask.tif");
  assert.deepEqual([...reopened.readBand(4)], [0,255,255,255]);
  for (const value of [colored,rgba,reopened]) value.free();
  assert.ok(dataset.toBytes("output.asc").length > 0);
  for (const extension of ["pmtiles","mbtiles"]) {
    assert.throws(() => copy.toBytes(`output.${extension}`), /dataset masks/);
  }
  copy.free();
  dataset.free();
});

test("palette binary options bypass JSON serialization", () => {
  const source = terrio.rasterFromArray(new Uint8Array([248, 0, 0, 248, 0, 0]), 2, 1, [0, 1, 0, 1, 0, -1]);
  const indexed = terrio.rgbToPalette(source, {colorCount: 2});
  const colorMap = indexed.toBytes("palette.tif");
  const mask = new Uint8Array([0, 255]);
  colorMap.toJSON = mask.toJSON = () => { throw new Error("binary options must not be serialized"); };
  const output = terrio.rgbToPalette(source, {colorMap, mask, outputNodata: 0});
  assert.equal(output.readBand(1)[0], 0);
  assert.throws(() => terrio.rgbToPalette(source, {unknown: true}), /unknown field/);
  source.free(); indexed.free(); output.free();
});

test("palette XML nesting fails as an error without trapping", () => {
  assert.throws(() => terrio.readColorTable("<a>".repeat(100000), "colors.qml"), /256 element levels/);
});

test("stacItem describes a raster at its location", () => {
  const raster = terrio.createRaster(null, {size: [8, 4], burn: [7], crs: "EPSG:32611", bbox: [500000, 3999960, 500080, 4000000]});
  const item = raster.stacItem("https://example.com/a.tif", {datetime: "2024-06-01", collection: "c", properties: {gsd: 10}, withProj: true});
  assert.equal(item.id, "a");
  assert.equal(item.assets.data.href, "https://example.com/a.tif");
  assert.deepEqual(item.properties["proj:shape"], [4, 8]);
  assert.equal(item.properties.datetime, "2024-06-01T00:00:00Z");
  assert.equal(item.properties.gsd, 10);
  assert.equal(item.links[0].rel, "collection");
  assert.equal(item.assets.data.bands[0].statistics.mean, 7);
  assert.equal(raster.stacItem("a.tif", {datetime: "2024-06-01", stats: "sample"}).assets.data.bands[0].statistics.mean, 7);
  assert.equal(raster.stacItem("a.tif", {datetime: "2024-06-01", stats: "none"}).assets.data.bands[0].statistics, undefined);
  const plain = raster.stacItem("a.tif", {datetime: "2024-06-01"});
  assert.deepEqual([plain.stac_extensions, Object.keys(plain.properties)], [[], ["datetime"]]);
  assert.throws(() => raster.stacItem("a.tif", {datetime: "2024-06-01", withPointcloud: true}), /not for rasters/);
  const season = raster.stacItem("a.tif", {datetime: "2024-02-01", startDatetime: "2024-01-01", endDatetime: "2024-03-01"}).properties;
  assert.deepEqual([season.datetime, season.start_datetime, season.end_datetime], ["2024-02-01T00:00:00Z", "2024-01-01T00:00:00Z", "2024-03-01T00:00:00Z"]);
  const linked = raster.stacItem("https://example.com/a.tif?sig=x", {datetime: "2024-06-01", assetHref: "../a.tif"});
  assert.deepEqual([linked.id, linked.assets.data.href], ["a", "../a.tif"]);
  assert.throws(() => raster.stacItem("a.tif", {}), /give a datetime/);
  assert.throws(() => raster.stacItem("a.tif", {unknown: true}), /unknown field/);
  raster.free();
});

test("stacItem describes a point cloud", { skip: needs("pointcloud") }, () => {
  const axis = Float64Array.from({length: 10}, (_, i) => i);
  const points = terrio.pointsFromArrays({x: axis.map(v => 500000 + v), y: axis.map(v => 4000000 + v), z: axis}, "EPSG:32617");
  const file = terrio.openPoints(points.toBytes("a.las"), "a.las");
  const item = file.stacItem("https://example.com/a.las", {datetime: "2024-06-01", withProj: true, withPointcloud: true});
  assert.equal(item.properties["pc:count"], 10);
  assert.equal(item.properties["proj:code"], "EPSG:32617");
  assert.equal(item.assets.data.type, "application/vnd.las");
  assert.equal(item.properties["pc:statistics"][2].average, 4.5);
  const moved = file.stacItem("a.las", {datetime: "2024-06-01", withProj: true, aSrs: "EPSG:32618"});
  assert.equal(moved.properties["proj:code"], "EPSG:32618");
  const classes = file.stacItem("a.las", {datetime: "2024-06-01", withClassification: true}).properties["classification:classes"];
  assert.equal(classes.reduce((n, c) => n + c.count, 0), item.properties["pc:count"]);
  const header = file.stacItem("a.las", {datetime: "2024-06-01", withPointcloud: true, stats: "none"});
  assert.deepEqual([header.properties["pc:count"], header.properties["pc:statistics"]], [10, undefined]);
  assert.deepEqual(Object.keys(file.stacItem("a.las", {datetime: "2024-06-01"}).properties), ["datetime"]);
  file.free(); points.free();
});

test("COG validation profiles inspect uploaded block trailers", () => {
  const raster = terrio.createRaster(null, {size: [64, 64], burn: [7]});
  const bytes = raster.toBytes("input.tif", {format: "COG", compress: "DEFLATE"});
  assert.equal(terrio.validateCog(bytes, {profile: "gdal"}).is_valid, true);
  assert.equal(terrio.validateCog(bytes).is_valid, true);
  const damaged = bytes.slice();
  damaged[damaged.length - 1] ^= 1;
  const report = terrio.validateCog(damaged, {profile: "gdal"});
  assert.equal(report.is_valid, false);
  assert.ok(report.errors.some(error => error.includes("trailer")));
  assert.equal(terrio.validateCog(damaged, {profile: "gdal", fullCheck: false}).is_valid, true);
  assert.throws(() => terrio.validateCog(bytes, {profile: "unknown"}), /unknown variant/);
  raster.free();
});

test("identify inspects bounded upload prefixes and filename hints", () => {
  const raster = terrio.createRaster(null, {size: [2, 2], burn: [1], crs: "EPSG:4326", bbox: [0, 0, 2, 2]});
  const bytes = raster.toBytes("source.tif");
  assert.equal(terrio.identify(bytes, "renamed.bin").driver, "GTiff");
  assert.deepEqual(terrio.identify({bytes, filename: "source.tif"}).kinds, ["raster"]);
  assert.equal(terrio.identify(new TextEncoder().encode("x,y\n1,2\n"), "points.csv").driver, "CSV");
  assert.equal(terrio.identify(new TextEncoder().encode("unknown"), "wrong.tif"), null);
  assert.equal(terrio.identify(new TextEncoder().encode('{"nested":{"type":"Point"}}'), "config.json"), null);
  const beyondPrefix = new TextEncoder().encode(" ".repeat(16 * 1024) + '{"type":"FeatureCollection"}');
  assert.equal(terrio.identify(beyondPrefix, "data.json"), null);
  assert.throws(() => terrio.identify({bytes: "not an array"}), /Uint8Array/);
  raster.free();
});

test("dataset file management includes companions and guards batch deletion", () => {
  const root = "/vsimem/js-dataset-files";
  const source = `${root}/source.csv`, target = `${root}/target.csv`, moved = `${root}/moved.csv`;
  const encode = text => new TextEncoder().encode(text);
  terrio.vsiWrite(source, encode("x,y\n1,2\n"));
  terrio.vsiWrite(`${root}/source.csvt`, encode("Real,Real"));
  terrio.vsiWrite(`${root}/source.txt`, encode("keep"));
  try {
    assert.equal(terrio.datasetFiles(source).driver, "CSV");
    assert.equal(terrio.datasetCopy(source, target).files.length, 2);
    assert.throws(() => terrio.datasetCopy(source, target), /exists/);
    terrio.datasetRename(target, moved);
    assert.equal(terrio.vsiStat(target), null);
    assert.deepEqual(terrio.vsiRead(`${root}/moved.csvt`), encode("Real,Real"));
    assert.throws(() => terrio.datasetDelete([moved, `${root}/missing.csv`]), /does not exist/);
    assert.ok(terrio.vsiStat(moved));
    assert.equal(terrio.datasetDelete([source, moved]).length, 2);
    assert.deepEqual(terrio.vsiList(root).map(entry => entry.name), ["source.txt"]);
  } finally { terrio.vsiDelete(root, {recursive: true}); }
});

test("dataset TIFF copies preserve bytes without loading pixel codecs", () => {
  const root = "/vsimem/js-dataset-tiff";
  const raster = terrio.createRaster(null, {size: [2, 2], burn: [7], crs: "EPSG:4326", bbox: [0, 0, 2, 2]});
  const bytes = raster.toBytes("source.tif");
  terrio.vsiWrite(`${root}/source.tif`, bytes);
  try {
    terrio.datasetCopy(`${root}/source.tif`, `${root}/copy.tif`);
    assert.deepEqual(terrio.vsiRead(`${root}/copy.tif`), bytes);
    assert.throws(() => terrio.datasetRename(`${root}/source.tif`, `${root}/source.tif`, {overwrite:true}), /overlap/);
  } finally { raster.free(); terrio.vsiDelete(root, {recursive:true}); }
});

test("TIFF tag counts cannot truncate to the WebAssembly address width", () => {
  const bytes = new Uint8Array(52);
  const view = new DataView(bytes.buffer);
  bytes.set([73, 73, 43, 0, 8, 0, 0, 0]);
  view.setBigUint64(8, 16n, true);
  view.setBigUint64(16, 1n, true);
  view.setUint16(24, 33550, true); // ModelPixelScale, DOUBLE
  view.setUint16(26, 12, true);
  const count = BUILD === "terrio-js/memory64" ? (1n << 64n) - 1n : (1n << 32n) + 3n;
  view.setBigUint64(28, count, true);
  view.setBigUint64(36, 52n, true);
  assert.throws(() => terrio.translate({bytes, filename: "huge-tag.tif"}, {}), /TIFF tag length overflow/);
});

test("dataset inventory does not require readable later TIFF directories", () => {
  const root = "/vsimem/js-first-image-inventory";
  const source = `${root}/source.tif`, copied = `${root}/copied.tif`, moved = `${root}/moved.tif`;
  const raster = terrio.createRaster(null, {size: [2, 2], burn: [7], crs: "EPSG:4326", bbox: [0, 0, 2, 2]});
  try {
    const bytes = raster.toBytes("source.tif");
    const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
    const littleEndian = view.getUint16(0) === 0x4949;
    assert.equal(view.getUint16(2, littleEndian), 42);
    const first = view.getUint32(4, littleEndian);
    const count = view.getUint16(first, littleEndian);
    view.setUint32(first + 2 + count * 12, bytes.length + 4096, littleEndian);
    terrio.vsiWrite(source, bytes);
    terrio.vsiWrite(`${root}/source.tfw`, new TextEncoder().encode("unowned world file"));
    assert.deepEqual(terrio.datasetFiles(source).files, [source]);
    assert.throws(() => terrio.translate({bytes, filename: "source.tif"}, {}));
    terrio.datasetCopy(source, copied);
    assert.deepEqual(terrio.vsiRead(copied), bytes);
    assert.equal(terrio.vsiStat(`${root}/copied.tfw`), null);
    terrio.datasetRename(copied, moved);
    terrio.datasetDelete([moved, source]);
    assert.ok(terrio.vsiStat(`${root}/source.tfw`));
  } finally { raster.free(); terrio.vsiDelete(root, {recursive: true}); }
});

test("dataset VRT references require explicit external scope permission", () => {
  const root = "/vsimem/js-vrt-reference-scope";
  const source = `${root}/inputs/source.vrt`, output = `${root}/copy.vrt`;
  const encode = text => new TextEncoder().encode(text);
  terrio.vsiWrite(`${root}/source.raw`, new Uint8Array([1,2,3,4]));
  terrio.vsiWrite(source, encode(`<VRTDataset rasterXSize="2" rasterYSize="2"><VRTRasterBand band="1" dataType="Byte" subClass="VRTRawRasterBand"><SourceFilename relativeToVRT="0">${root}/source.raw</SourceFilename><ImageOffset>0</ImageOffset><PixelOffset>1</PixelOffset><LineOffset>2</LineOffset></VRTRasterBand></VRTDataset>`));
  try {
    assert.throws(() => terrio.datasetCopy(source, output), /source directory tree/);
    assert.equal(terrio.vsiStat(output), null);
    const report = terrio.datasetCopy(source, output, {allowExternalReferences:true});
    assert.deepEqual(report.recovery_files, []);
    assert.deepEqual(terrio.vsiRead(`${root}/copy.raw`), new Uint8Array([1,2,3,4]));
    assert.ok(terrio.vsiStat(`${root}/source.raw`));
    terrio.vsiWrite(`${root}/inputs/local.raw`, new Uint8Array([9,8,7,6]));
    terrio.vsiWrite(`${root}/inputs/local.vrt`, encode('<VRTDataset rasterXSize="2" rasterYSize="2"><VRTRasterBand band="1" dataType="Byte" subClass="VRTRawRasterBand"><SourceFilename>local.raw</SourceFilename><ImageOffset>0</ImageOffset><PixelOffset>1</PixelOffset><LineOffset>2</LineOffset></VRTRasterBand></VRTDataset>'));
    terrio.datasetCopy(`${root}/inputs/local.vrt`, `${root}/local-copy.vrt`);
    assert.deepEqual([...terrio.vsiRead(`${root}/local-copy.raw`)], [9,8,7,6]);
  } finally { terrio.vsiDelete(root, {recursive:true}); }
});


test("palette memory paths keep trailing spaces distinct", () => {
  const root = "/vsimem/palette-space-identity";
  for (const [name, index] of [["source.tif",0],["source.tif ",1]]) {
    const source = terrio.rasterFromArray(new Uint8Array([index]), 1, 1, [0,1,0,1,0,-1]);
    const indexed = terrio.attachPalette(source, [[10,20,30,255],[200,210,220,255]]);
    terrio.vsiWrite(`${root}/${name}`, indexed.toBytes("source.tif"));
    source.free(); indexed.free();
  }
  try {
    assert.equal(terrio.vsiStat(`${root}/source.tif `).name, `${root}/source.tif `);
    const source = terrio.open(terrio.vsiRead(`${root}/source.tif `), "source.tif");
    const result = terrio.paletteToRgb(source);
    assert.deepEqual([...result.readBand(1)], [200]);
    result.free(); source.free();
  } finally { terrio.vsiDelete(root, true); }
});

test("Parquet metadata aggregation on uploaded real partitions", { skip: !DATA || needs("parquet") }, () => {
  const root = "/vsimem/js-parquet-metadata";
  const input = readFileSync(join(DATA, "countries.parquet"));
  terrio.vsiWrite(`${root}/a.parquet`, input);
  terrio.vsiWrite(`${root}/b.parquet`, input);
  try {
    const report = terrio.parquetCreateMetadata([`${root}/a.parquet`, `${root}/b.parquet`], `${root}/_metadata`, {});
    assert.equal(report.files, 2);
    assert.equal(report.rows, 352);
    assert.equal(report.row_groups, 2);
    assert.equal(new TextDecoder().decode(terrio.vsiRead(`${root}/_metadata`).slice(0, 4)), "PAR1");
    assert.throws(() => terrio.parquetCreateMetadata([`${root}/a.parquet`], `${root}/_metadata`, {}), /exists/);
    assert.throws(() => terrio.parquetCreateMetadata([`${root}/_metadata`], `${root}/a.parquet`, { overwrite: true }), /overlap/);
    assert.deepEqual(terrio.vsiRead(`${root}/a.parquet`), new Uint8Array(input));
    assert.equal(terrio.parquetCreateMetadata([`${root}/a.parquet`], `${root}/_metadata`, { overwrite: true }).rows, 176);
  } finally {
    terrio.vsiDelete(root, { recursive: true });
  }
});

test("checkDataset decodes all exposed uploaded content", () => {
  const raster = terrio.createRaster(null, {size: [4, 3], burn: [7], crs: "EPSG:4326", bbox: [0, 0, 4, 3]});
  const bytes = raster.toBytes("input.tif");
  const summary = terrio.checkDataset(bytes, "input.tif", {overviews: true, masks: true});
  assert.equal(summary.raster_samples, 12);
  assert.equal(summary.features, 0);
  assert.throws(() => terrio.checkDataset(new TextEncoder().encode("II*\0broken"), "broken.tif"));
  assert.throws(() => terrio.checkDataset(bytes, "input.tif", {misspelled: true}), /unknown field/);
  const vector = new TextEncoder().encode('{"type":"FeatureCollection","features":[{"type":"Feature","properties":{},"geometry":{"type":"Point","coordinates":[0,0]}}]}');
  assert.equal(terrio.checkDataset(vector, "points.geojson").features, 1);
  assert.throws(() => terrio.checkDataset(vector.subarray(0, vector.length - 8), "points.geojson"));
  raster.free();
});

test("checkDataset reads real raster, vector and scientific uploads", {skip: needs("flatgeobuf") || needs("netcdf-hdf5") || (!DATA && "TERRIO_TEST_DATA is not set")}, () => {
  const raster = terrio.checkDataset(new Uint8Array(readFileSync(join(DATA, "cog.tif"))), "cog.tif");
  assert.ok(raster.raster_samples > 0);
  const vector = terrio.checkDataset(new Uint8Array(readFileSync(join(DATA, "countries.fgb"))), "countries.fgb");
  assert.ok(vector.features > 100);
  const scientific = terrio.checkDataset(new Uint8Array(readFileSync(join(DATA, "wind_global.nc"))), "wind.nc");
  assert.equal(scientific.arrays, 4);
  assert.equal(scientific.array_elements, 2 * 181 * 360 + 181 + 360);
  const md = terrio.openMultidim(new Uint8Array(readFileSync(join(DATA, "wind_global.nc"))));
  assert.deepEqual(md.check(), scientific);
  md.free();
  if (BUILT.includes("pointcloud")) {
    for (const name of ["autzen_trim.las", "autzen_trim.laz"]) {
      const path = join(DATA, "pointcloud", name);
      if (!existsSync(path)) continue;
      const bytes = new Uint8Array(readFileSync(path));
      const header = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
      const legacy = header.getUint32(107, true);
      const expected = header.getUint8(25) >= 4 && legacy === 0 ? Number(header.getBigUint64(247, true)) : legacy;
      assert.ok(expected > 0);
      assert.equal(terrio.checkDataset(bytes, name).points, expected);
    }
  }
});

// Different pixel values prove that whitespace never aliases another supplied source.
test("openVrt preserves filename whitespace in uploaded sources", () => {
  const sources = {};
  for (const [name, value] of [["source.tif", 1], ["source.tif ", 9], [" source.tif ", 7]]) {
    const raster = terrio.rasterFromArray(new Uint8Array([value]), 1, 1, [0, 1, 0, 1, 0, -1]);
    sources[name] = raster.toBytes("source.tif");
    raster.free();
  }
  for (const [text, expected] of [
    ["source.tif ", 9], [" source.tif", 1], ["&#32;source.tif ", 7],
    ["<![CDATA[ source.tif ]]>", 7], ["<![CDATA[source.tif]]> ", 1],
  ]) {
    const xml = `<VRTDataset rasterXSize="1" rasterYSize="1"><VRTRasterBand dataType="Byte" band="1"><SimpleSource><SourceFilename>${text}</SourceFilename><SourceBand>1</SourceBand></SimpleSource></VRTRasterBand></VRTDataset>`;
    const output = terrio.openVrt(xml, sources);
    assert.deepEqual([...output.readBand(1)], [expected]);
    output.free();
  }
});


test("dataset memory paths preserve edge spaces without aliasing", () => {
  const root = "/vsimem/dataset-space-identity";
  const source = `${root}/source.tif `;
  const plain = `${root}/source.tif`;
  const output = `${root}/copy.tif `;
  const encoded = [];
  for (const value of [9,1]) {
    const raster = terrio.rasterFromArray(new Uint8Array([value]), 1, 1, [0,1,0,1,0,-1]);
    encoded.push(raster.toBytes("source.tif"));
    raster.free();
  }
  terrio.vsiWrite(source, encoded[0]);
  terrio.vsiWrite(plain, encoded[1]);
  try {
    terrio.datasetCopy(source, output);
    assert.deepEqual(terrio.vsiRead(output), encoded[0]);
    terrio.datasetDelete(source);
    assert.deepEqual(terrio.vsiRead(plain), encoded[1]);
  } finally {
    terrio.vsiDelete(root, true);
  }
});

test("sozip: create, list, validate and optimize in memory", () => {
  const lines = [];
  for (let i = 0; i < 20000; i++) lines.push(`${i},${(i * 7919) % 10007}`);
  const big = new TextEncoder().encode(lines.join("\n"));
  terrio.vsiWrite("/vsimem/jssozip/big.csv", big);
  terrio.vsiWrite("/vsimem/jssozip/small.txt", new TextEncoder().encode("small"));
  terrio.vsiWrite("/vsimem/jssozip/out.zip", new Uint8Array());
  const r = terrio.sozipCreate(["/vsimem/jssozip/big.csv", "/vsimem/jssozip/small.txt"], "/vsimem/jssozip/out.zip",
    { enable: "yes", chunkSize: 4096, junkPaths: true });
  assert.equal(r.seek_optimized, 1);
  const members = terrio.sozipList("/vsimem/jssozip/out.zip");
  assert.deepEqual(members.map(m => [m.name, m.sozip_chunk_size]), [["big.csv", 4096], ["small.txt", null]]);
  const before = terrio.vsiRead("/vsimem/jssozip/out.zip");
  assert.throws(() => terrio.sozipCreate(["/vsimem/jssozip/big.csv"], "/vsimem/jssozip/out.zip", { overwrite: true, chunkSize: 0 }), /chunk size/);
  assert.throws(() => terrio.sozipOptimize("/vsimem/jssozip/out.zip", "/vsimem/jssozip/opt.zip", { chunkSize: 0 }), /chunk size/);
  assert.deepEqual(terrio.vsiRead("/vsimem/jssozip/out.zip"), before);
  assert.throws(() => terrio.sozipOptimize("/vsimem/jssozip/out.zip", "/vsimem/jssozip/opt.zip", { junkPaths: true }), /unknown field/);
  const v = terrio.sozipValidate("/vsimem/jssozip/out.zip");
  assert.ok(v.valid);
  assert.deepEqual(v.sozip_files, ["big.csv"]);
  assert.deepEqual(terrio.vsiRead("/vsizip//vsimem/jssozip/out.zip/big.csv"), big);
  terrio.sozipOptimize("/vsimem/jssozip/out.zip", "/vsimem/jssozip/opt.zip", { enable: "yes", chunkSize: 8192 });
  assert.equal(terrio.sozipList("/vsimem/jssozip/opt.zip")[0].sozip_chunk_size, 8192);
  terrio.vsiDelete("/vsimem/jssozip", true);
});

test("validateGpkg reports complete verdicts for bytes and memory paths", {
  skip: needs("sqlite") || (!DATA || !existsSync(join(DATA, "countries.gpkg")) ? "requires real GeoPackage data" : false),
}, () => {
  const bytes = new Uint8Array(readFileSync(join(DATA, "countries.gpkg")));
  const before = bytes.slice();
  const report = terrio.validateGpkg(bytes);
  assert.equal(report.valid, true, JSON.stringify(report));
  assert.equal(report.complete, true);
  assert.deepEqual(report.errors, []);
  const path = "/vsimem/js-gpkg-validation.gpkg";
  terrio.vsiWrite(path, bytes);
  try {
    assert.deepEqual(terrio.validateGpkgPath(path), report);
    assert.equal(terrio.validateGpkgPath(path, { fullCheck: true }).complete, true);
    assert.deepEqual(terrio.vsiRead(path), before);
  } finally {
    terrio.vsiDelete(path);
  }
  assert.deepEqual(bytes, before);
  const invalid = terrio.validateGpkg(new Uint8Array([1, 2, 3]));
  assert.equal(invalid.valid, false);
  assert.equal(invalid.complete, true);
  assert.equal(invalid.errors[0].requirement, 1);
  assert.throws(() => terrio.validateGpkg(bytes, { unknownOption: true }), /unknown field/);
});

test("GpkgTables reads stored tables with their SQLite storage classes", { skip: needs("sqlite") }, () => {
  const dir = new URL("../../crates/terrio/tests/data/gpkg_tables/", import.meta.url);
  // The issue's reproduction; the Rust and Python tests compare every table with SQLite.
  const db = new terrio.GpkgTables(new Uint8Array(readFileSync(new URL("tables.gpkg", dir))));
  assert.equal(db.encoding, "UTF-8");
  assert.deepEqual(db.tables().map((t) => t.name), ["gpkg_contents", "gpkg_geometry_columns", "gpkg_spatial_ref_sys", "features", "extension_metadata"]);
  const features = db.tables()[3];
  assert.equal(features.rowidColumn, "fid");
  assert.deepEqual(features.columns, [{ name: "fid", type: "INTEGER" }, { name: "name", type: "TEXT" }]);
  assert.deepEqual(Iterator.from(db.rows("features")).toArray(), [{ rowid: 1n, values: [1n, "example"] }]);
  assert.deepEqual(Iterator.from(db.rows("extension_metadata")).toArray(), [{ rowid: 1n, values: [Uint8Array.of(0, 255)] }]);
  assert.deepEqual(Iterator.from(db.rows("gpkg_geometry_columns")).toArray(), []);
  const bytes = new Uint8Array(readFileSync(new URL("storage.gpkg", dir)));
  const storage = new terrio.GpkgTables(bytes);
  // Integers are BigInt and reals numbers, so the storage classes stay distinct.
  const mixed = Iterator.from(storage.rows("mixed values")).toArray();
  assert.deepEqual(mixed[0], { rowid: -5n, values: [-5n, null, 1, 12n, "123", new Uint8Array()] });
  assert.deepEqual(mixed[4].values.slice(0, 4), [4n, 65535n, Infinity, 2 ** 70]);
  assert.equal(mixed[8].values[1], 9223372036854775807n);
  assert.throws(() => storage.rows("wr"), /WITHOUT ROWID|without rowid/i);
  const rows = new terrio.GpkgTables(bytes, { maxRows: 3 }).rows("implicit");
  assert.equal(rows.table, "implicit");
  for (let i = 0; i < 3; i++) assert.equal(rows.next().done, false);
  assert.throws(() => rows.next(), /max_rows/);
  assert.equal(rows.next().done, true);
  assert.throws(() => new terrio.GpkgTables(bytes, { maxRowz: 1 }), /unknown field/);
  const path = "/vsimem/js-gpkg-tables.gpkg";
  terrio.vsiWrite(path, bytes);
  try {
    assert.equal(terrio.GpkgTables.openPath(path).tables().length, 14);
  } finally {
    terrio.vsiDelete(path);
  }
});

test("clipVector preserves attributes, boundary points and interpolated line Z", () => {
  const src = {type: "FeatureCollection", features: [
    {type: "Feature", properties: {name: "road"}, geometry: {type: "LineString", coordinates: [[-1,1,0],[3,1,40]]}},
    {type: "Feature", properties: {name: "boundary"}, geometry: {type: "Point", coordinates: [0,2,7]}},
    {type: "Feature", properties: {name: "outside"}, geometry: {type: "Point", coordinates: [5,5]}},
  ]};
  const polygon = {type: "Polygon", coordinates: [[[0,0],[2,0],[2,2],[0,2],[0,0]]]};
  for (const options of [{bbox: [0,0,2,2]}, {geometry: polygon}, {geometry: "POLYGON ((0 0,2 0,2 2,0 2,0 0))"}]) {
    const out = terrio.clipVector(src, options);
    const features = out.toGeoJSON().features;
    assert.deepEqual(features.map(f => f.properties.name), ["road", "boundary"]);
    assert.deepEqual(features[0].geometry, {type: "LineString", coordinates: [[0,1,10],[2,1,30]]});
    assert.deepEqual(features[1].geometry, {type: "Point", coordinates: [0,2,7]});
    out.free();
  }
  const template = {type: "FeatureCollection", features: [
    {type: "Feature", properties: {keep: 1}, geometry: polygon},
    {type: "Feature", properties: {keep: 0}, geometry: {type:"Polygon",coordinates:[[[4,4],[6,4],[6,6],[4,6],[4,4]]]}},
  ]};
  const out = terrio.clipVector(src, {like: template, likeWhere: "keep=1"});
  assert.equal(out.toGeoJSON().features.length, 2);
  out.free();
  const raster = terrio.rasterFromArray(new Uint8Array(4), 2, 2, [0,1,0,2,0,-1], "EPSG:4326");
  for (const like of [raster, {bytes: raster.toBytes("template.tif"), filename:"template.tif"}, {bytes:raster.toBytes("template.gpkg"),filename:"template.gpkg"}]) {
    const clipped = terrio.clipVector(src, {like});
    assert.equal(clipped.toGeoJSON().features.length, 2);
    clipped.free();
  }
  raster.free();
  assert.throws(() => terrio.clipVector(src, {}), /exactly one/);
  assert.throws(() => terrio.clipVector(src, {bbox:[0,0,0,1]}), /bbox/);
  assert.throws(() => terrio.clipVector(src, {bbox:[0,0,2,2], layers:["missing"]}), /no layer/);
});

test("clipRaster clips by bbox, geometry, template, alpha and preserves masks", () => {
  const data = new Float32Array(100);
  for (let i = 0; i < 100; i++) data[i] = i + 1;
  const raster = terrio.rasterFromArray(data, 10, 10, [0, 10, 0, 100, 0, -10], "EPSG:3857", -9999);
  // Bbox clip on both a Dataset and raw GeoTIFF bytes.
  const tiffBytes = raster.toBytes("src.tif");
  for (const src of [raster, tiffBytes, { bytes: tiffBytes, filename: "src.tif" }]) {
    const out = terrio.clipRaster(src, { bbox: [10, 50, 40, 80] });
    assert.deepEqual([out.width, out.height, out.count], [3, 3, 1]);
    assert.deepEqual(Array.from(out.transform), [10, 10, 0, 80, 0, -10]);
    assert.deepEqual(Array.from(out.readBand(1)), [22, 23, 24, 32, 33, 34, 42, 43, 44]);
    out.free();
  }
  // Triangle polygon masks pixels outside to nodata, while onlyBbox keeps the whole rectangle.
  const triangle = { type: "Polygon", coordinates: [[[10, 80], [40, 80], [10, 50], [10, 80]]] };
  const polyClip = terrio.clipRaster(raster, { geometry: triangle, geometryCrs: "EPSG:3857" });
  assert.deepEqual([polyClip.width, polyClip.height], [3, 3]);
  const polyVals = Array.from(polyClip.readBand(1));
  assert.equal(polyVals[0], 22);
  assert.equal(polyVals[8], -9999);
  polyClip.free();
  const bboxOnly = terrio.clipRaster(raster, { geometry: triangle, geometryCrs: "EPSG:3857", onlyBbox: true });
  assert.deepEqual(Array.from(bboxOnly.readBand(1)), [22, 23, 24, 32, 33, 34, 42, 43, 44]);
  bboxOnly.free();
  // addAlpha appends an alpha band that is 0 outside the polygon.
  const withAlpha = terrio.clipRaster(raster, { geometry: triangle, geometryCrs: "EPSG:3857", addAlpha: true });
  assert.equal(withAlpha.count, 2);
  const alpha = Array.from(withAlpha.readBand(2));
  assert.equal(alpha[0], 255);
  assert.equal(alpha[8], 0);
  withAlpha.free();
  // Vector template with likeWhere, and raster template.
  const template = {
    type: "FeatureCollection",
    features: [
      { type: "Feature", properties: { keep: 1 }, geometry: { type: "Polygon", coordinates: [[[10, 50], [40, 50], [40, 80], [10, 80], [10, 50]]] } },
      { type: "Feature", properties: { keep: 0 }, geometry: { type: "Polygon", coordinates: [[[60, 10], [90, 10], [90, 40], [60, 40], [60, 10]]] } },
    ],
  };
  const tmpl = terrio.fromGeoJSON(template, undefined, "EPSG:3857");
  const byVec = terrio.clipRaster(raster, { like: tmpl, likeWhere: "keep=1" });
  assert.deepEqual(Array.from(byVec.readBand(1)), [22, 23, 24, 32, 33, 34, 42, 43, 44]);
  byVec.free();
  tmpl.free();
  const subRaster = terrio.rasterFromArray(new Uint8Array(9), 3, 3, [10, 10, 0, 80, 0, -10], "EPSG:3857");
  const byRas = terrio.clipRaster(raster, { like: subRaster });
  assert.deepEqual(Array.from(byRas.readBand(1)), [22, 23, 24, 32, 33, 34, 42, 43, 44]);
  byRas.free();
  subRaster.free();
  // allowBboxOutsideSource pads outside pixels with nodata; default rejects overhang.
  assert.throws(() => terrio.clipRaster(raster, { bbox: [-10, 80, 20, 100] }), /within the source/);
  const padded = terrio.clipRaster(raster, { bbox: [-10, 80, 20, 100], allowBboxOutsideSource: true });
  assert.deepEqual([padded.width, padded.height], [3, 2]);
  assert.equal(padded.readBand(1)[0], -9999);
  assert.equal(padded.readBand(1)[1], 1);
  padded.free();
  // Dataset mask is preserved by bbox clip (kept in GeoTIFF, refused by reprojected toBytes).
  const masked = terrio.open(
    readFileSync(new URL("../../crates/terrio/tests/data/cog_copy/mask_after_overviews.tif", import.meta.url)),
    "m.tif",
  );
  const [x0, dx, , y0, , dy] = masked.transform;
  const subBbox = [x0, y0 + 2 * dy, x0 + 2 * dx, y0];
  const expectedMask = Array.from(masked.readResampledMasks({ window: [0, 0, 2, 2], size: [2, 2], bands: [1] }));
  const maskedClip = terrio.clipRaster(masked, { bbox: subBbox });
  assert.deepEqual([maskedClip.width, maskedClip.height], [2, 2]);
  assert.deepEqual(Array.from(maskedClip.readResampledMasks({ size: [2, 2], bands: [1] })), expectedMask);
  const clippedTif = terrio.open(maskedClip.toBytes("clipped.tif"), "clipped.tif");
  assert.deepEqual(Array.from(clippedTif.readResampledMasks({ size: [2, 2], bands: [1] })), expectedMask);
  clippedTif.free();
  assert.throws(() => maskedClip.toBytes("reproj.tif", { tSrs: "EPSG:4326" }), /mask/i);
  maskedClip.free();
  masked.free();
  // Option validation.
  assert.throws(() => terrio.clipRaster(raster, {}), /exactly one/);
  assert.throws(() => terrio.clipRaster(raster, { bbox: [0, 0, 10, 10], geometry: triangle }), /exactly one/);
  assert.throws(() => terrio.clipRaster(raster, { geometry: triangle, bboxCrs: "EPSG:3857" }), /bboxCrs/);
  assert.throws(() => terrio.clipRaster(raster, { bbox: [0, 0, 10, 10], geometryCrs: "EPSG:3857" }), /geometryCrs/);
  assert.throws(() => terrio.clipRaster(raster, { bbox: [0, 0, 10, 10], likeWhere: "keep=1" }), /like/);
  assert.throws(() => terrio.clipRaster(raster, { bbox: [0, 0, 10, 10], unknownOpt: true }), /unknown/);
  raster.free();
});

test("checkCoverage uses GDAL schema and flags overlaps and narrow gaps", () => {
  const coverage = (shift) => ({type: "FeatureCollection", features: [
    {type: "Feature", properties: {name: "west"}, geometry: {type: "Polygon", coordinates: [[[0,0],[1,0],[1,2],[0,2],[0,0]]]}},
    {type: "Feature", properties: {name: "east"}, geometry: {type: "Polygon", coordinates: [[[1+shift,0],[2+shift,0],[2+shift,2],[1+shift,2],[1+shift,0]]]}}
  ]});
  assert.equal(terrio.checkCoverage(coverage(0)).toGeoJSON().features.length, 0);
  const all = terrio.checkCoverage(coverage(0), {includeValid: true}).toGeoJSON().features;
  assert.ok(all.every(f => f.properties === null));
  assert.ok(all.every(f => f.geometry.coordinates.length === 0));
  assert.equal(terrio.checkCoverage(coverage(-0.1)).toGeoJSON().features.length, 2);
  assert.equal(terrio.checkCoverage(coverage(0.1)).toGeoJSON().features.length, 0);
  const gap = terrio.checkCoverage(coverage(0.1), {maximumGapWidth: 0.2}).toGeoJSON().features;
  assert.equal(gap.length, 2);
  assert.ok(gap.every(f => f.geometry.type === "MultiLineString"));
  assert.throws(() => terrio.checkCoverage(coverage(0), {maximumGapWidth: -1}), /maximum_gap_width/);
});


test("simplifyCoverage simplifies shared edges and preserves exterior boundaries", () => {
  const source = {type: "FeatureCollection", features: [
    {type: "Feature", properties: {name: "west"}, geometry: {type: "Polygon", coordinates: [[[0,0],[2,0],[1.8,1],[2.2,2],[1.8,3],[2,4],[0,4],[0,0]]]}},
    {type: "Feature", properties: {name: "east"}, geometry: {type: "Polygon", coordinates: [[[2,0],[4,0],[4,4],[2,4],[1.8,3],[2.2,2],[1.8,1],[2,0]]]}}
  ]};
  const result = terrio.simplifyCoverage(source, 1, {preserveBoundary: true});
  const features = result.toGeoJSON().features;
  assert.equal(features.length, 2);
  assert.deepEqual(features.map(f => f.properties.name), ["west", "east"]);
  assert.ok(features.every(f => f.geometry.coordinates[0].length === 5));
  assert.equal(terrio.checkCoverage(result).toGeoJSON().features.length, 0);
  const polygon = {type:"Polygon",coordinates:[[[0,0],[2,0],[4,0],[6,0],[6,2],[6,4],[4,4],[2,4],[0,4],[0,2],[0,0]]]};
  assert.equal(terrio.simplifyCoverage(polygon, 100).toGeoJSON().features[0].geometry.coordinates[0].length, 4);
  assert.throws(() => terrio.simplifyCoverage(source, -1), /tolerance/);
});


test("GPKG toBytes can retain declared geometry types", () => {
  const source = terrio.fromGeoJSON({type:"FeatureCollection",features:[{type:"Feature",properties:{},geometry:{type:"Point",coordinates:[1,2]}}]});
  const bytes = source.toBytes("unknown.gpkg", {preserveDeclaredGeometryType:true});
  assert.deepEqual(terrio.open(bytes,"unknown.gpkg").toGeoJSON().features[0].geometry, {type:"Point",coordinates:[1,2]});
  assert.throws(() => source.toBytes("out.geojson", {preserveDeclaredGeometryType:true}), /GPKG/);
});

test("GPKG toBytes can preserve source feature IDs", { skip: needs("sqlite") }, () => {
  const features = [91, 205].map((id, i) => ({
    type: "Feature", id, properties: {}, geometry: { type: "Point", coordinates: [i, i] },
  }));
  const source = terrio.fromGeoJSON({ type: "FeatureCollection", features }, "points");
  for (const preserveFid of [false, true]) {
    const result = terrio.open(source.toBytes("points.gpkg", { preserveFid }), "points.gpkg");
    try {
      const id = preserveFid ? 91 : 1;
      const bytes = result.toBytes("selected.geojson", { where: `FID = ${id}` });
      const [feature] = JSON.parse(new TextDecoder().decode(bytes)).features;
      assert.deepEqual(feature.geometry.coordinates, [0, 0]);
    } finally {
      result.free();
    }
  }
  features[0].properties.fid = 701;
  const conflicting = terrio.fromGeoJSON({ type: "FeatureCollection", features }, "points");
  assert.throws(() => conflicting.toBytes("points.gpkg", { preserveFid: true }), /conflicts with feature ID 91/);
  assert.throws(() => source.toBytes("points.geojson", { preserveFid: true }), /GPKG/);
  conflicting.free();
  source.free();
});

test("GPKG toBytes uses valid optional M declarations for mixed layouts", () => {
  const source = terrio.open(new TextEncoder().encode('WKT\n"POINT M (1 2 3)"\n"POINT (4 5)"\n'), "mixed.csv");
  for (const preserve of [false, true]) {
    const bytes = source.toBytes("mixed.gpkg", {preserveDeclaredGeometryType: preserve});
    const report = terrio.validateGpkg(bytes, {fullCheck: true});
    assert.equal(report.valid, true, JSON.stringify(report));
    assert.equal(report.complete, true);
  }
  source.free();
});

test("checkCoverage emits XY diagnostics for elevated polygons", () => {
  const geometry = {type: "Polygon", coordinates: [[[0,0,1],[2,0,2],[0,2,3],[0,0,1]]]};
  const feature = {type: "Feature", properties: {}, geometry};
  const output = terrio.checkCoverage({type: "FeatureCollection", features: [feature, feature]}).toGeoJSON().features;
  assert.equal(output.length, 2);
  assert.ok(output.every(f => f.geometry.coordinates.flat().every(point => point.length === 2)));
});

test("rasterTiles streams encoded files and planRasterTiles reads metadata", () => {
  const raster = terrio.createRaster(null, {size: [5, 3], ot: "Byte", burn: [7], crs: "EPSG:4326", bbox: [0, 0, 5, 3]});
  const options = {tilingScheme: "raster", grid: {tileSize: 2}, resampling: "nearest"};
  const plan = terrio.planRasterTiles(raster, options);
  assert.equal(plan.levels.length, 1);
  assert.equal(plan.crs, "EPSG:4326");
  assert.throws(() => terrio.planRasterTiles(raster, {...options, resampling: "not-a-resampler"}), /resampling/i);
  let count = 0;
  const report = terrio.rasterTiles(raster, options, (name, bytes) => {
    assert.match(name, /^1\/\d+\/\d+\.png$/);
    assert.deepEqual(Array.from(bytes.slice(0, 8)), [137, 80, 78, 71, 13, 10, 26, 10]);
    const header = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
    assert.equal(header.getUint32(16), 2);
    assert.equal(header.getUint32(20), 2);
    count++;
  });
  assert.equal(report.written, 6);
  assert.equal(count, 6);
  terrio.rasterTiles(raster, {...options, format: "GTiff"}, (name, bytes) => {
    const tile = terrio.open(bytes, name);
    assert.equal(tile.readBand(1)[0], 7);
    assert.equal(tile.readBand(1).length, 4);
    tile.free();
  });
  let uploaded = 0;
  terrio.rasterTiles({bytes: raster.toBytes("input.tif"), filename: "input.tif"}, {...options, format: "GTiff"}, (name, bytes) => {
    const tile = terrio.open(bytes, name);
    assert.equal(tile.readBand(1)[0], 7);
    uploaded++;
    tile.free();
  });
  assert.equal(uploaded, 6);
  const failure = new Error("save failed");
  assert.throws(() => terrio.rasterTiles(raster, options, () => { throw failure; }), (error) => error === failure);
  raster.free();
});

test("rasterTiles builds lower zooms from child tiles or the source, and writes WebP", () => {
  const raster = terrio.createRaster(null, {size: [8, 8], ot: "Byte", burn: [7], crs: "EPSG:4326", bbox: [0, 0, 8, 8]});
  const options = {tilingScheme: "raster", grid: {tileSize: 2, minZoom: 0}, resampling: "nearest"};
  for (const overviewSource of ["tiles", "source"]) {
    for (const format of ["GTiff", "WEBP"]) {
      const names = [];
      const report = terrio.rasterTiles(raster, {...options, overviewSource, format}, (name, bytes) => {
        if (format === "WEBP") {
          // The WASM build writes WebP (and PNG) but does not read them back.
          assert.equal(new TextDecoder().decode(bytes.slice(8, 12)), "WEBP");
        } else {
          const tile = terrio.open(bytes, name);
          assert.equal(tile.readBand(1)[0], 7);
          tile.free();
        }
        names.push(name);
      });
      assert.equal(report.written, 1 + 4 + 16);
      // From tiles, generation is depth first and the root follows its children; from the
      // source, levels are generated from zoom 0 up.
      const root = `0/0/0.${format === "GTiff" ? "tif" : "webp"}`;
      assert.equal(overviewSource === "tiles" ? names.at(-1) : names[0], root);
    }
  }
  assert.throws(() => terrio.planRasterTiles(raster, {...options, overviewSource: "parents"}), /variant/i);
  raster.free();
});

test("rasterTiles keeps valid floating zero tiles with nonzero nodata", () => {
  const raster = terrio.createRaster(null, {size: [3, 3], ot: "Float32", burn: [0], nodata: -999999, crs: "EPSG:4326", bbox: [0, 0, 3, 3]});
  const report = terrio.rasterTiles(raster, {tilingScheme: "raster", grid: {tileSize: 2}, format: "GTiff", resampling: "nearest", skipBlank: true}, (name, bytes) => {
    const tile = terrio.open(bytes, name);
    assert.deepEqual(Array.from(tile.readBand(1)), [0, 0, 0, 0]);
    tile.free();
  });
  assert.equal(report.written, 4);
  raster.free();
});

test("rasterTiles handles per-channel nodata without hiding valid RGB channels", () => {
  const raster = terrio.createRaster(null, {size: [2, 2], bandCount: 3, ot: "Byte", burn: [255, 20, 30], nodata: 255, crs: "EPSG:4326", bbox: [0, 0, 2, 2]});
  const report = terrio.rasterTiles(raster, {tilingScheme: "raster", grid: {tileSize: 2}, format: "GTiff", alpha: true, resampling: "nearest"}, (name, bytes) => {
    const tile = terrio.open(bytes, name);
    for (const [band, value] of [[1, 0], [2, 20], [3, 30], [4, 255]]) {
      assert.deepEqual(Array.from(tile.readBand(band)), [value, value, value, value]);
    }
    tile.free();
  });
  assert.equal(report.written, 1);
  raster.free();
});


test("simplifyCoverage selects one layer or copies inactive layers", () => {
  const geometry={type:"Polygon",coordinates:[[[0,0],[2,0],[2,2],[0,2],[0,0]]]};
  const data=name=>terrio.fromGeoJSON({type:"FeatureCollection",features:[{type:"Feature",properties:{},geometry}]},name);
  const source=terrio.concat([data("a"),data("b")],{mode:"stack"});
  const names=source.layerNames();
  const selected=terrio.simplifyCoverage(source,0,{layer:names[0]});
  assert.deepEqual(selected.layerNames(),[names[0]]);
  const copied=terrio.simplifyCoverage(source,0,{activeLayer:names[0]});
  assert.deepEqual(copied.layerNames(),names);
  assert.throws(()=>terrio.simplifyCoverage(source,0,{layer:"missing"}),/not found/);
  assert.throws(()=>terrio.simplifyCoverage(source,0,{layer:names[0],activeLayer:names[0]}),/mutually exclusive/);
});

test("GPKG toBytes registers optional Z for mixed height layouts", () => {
  const source=terrio.open(new TextEncoder().encode('WKT\n"POINT Z (1 2 3)"\n"POINT (4 5)"\n'),"mixed.csv");
  for(const preserve of [false,true]) {
    const bytes=source.toBytes("mixed.gpkg",{preserveDeclaredGeometryType:preserve});
    const report=terrio.validateGpkg(bytes,{fullCheck:true});
    assert.equal(report.valid,true,JSON.stringify(report));
  }
});


test("GPKG toBytes preserves valid typed-empty polygon bodies", () => {
  const source=terrio.fromGeoJSON({type:"FeatureCollection",features:[
    {type:"Feature",properties:{},geometry:{type:"Polygon",coordinates:[[[0,0,1],[2,0,2],[0,2,3],[0,0,1]]]}},
    {type:"Feature",properties:{},geometry:{type:"Polygon",coordinates:[[]]}}
  ]});
  assert.equal(source.toGeoJSON().features[1].geometry.type,"Polygon");
  const bytes=source.toBytes("empty.gpkg");
  const report=terrio.validateGpkg(bytes,{fullCheck:true});
  assert.equal(report.valid,true,JSON.stringify(report));
});

test("layerAlgebra implements seven operations and lower-dimension policy", () => {
  const data=(coordinates,id)=>({type:"FeatureCollection",features:[{type:"Feature",properties:{id},geometry:{type:"LineString",coordinates}}]});
  const a=data([[0,0],[3,3]],1),b=data([[0,3],[3,0]],2);
  for (const [operation,count] of [["intersection",1],["union",3],["sym-difference",2],["identity",2],["update",2],["clip",1],["erase",1]]) {
    const result=terrio.layerAlgebra(a,b,operation);
    assert.equal(result.toGeoJSON().features.length,count);
    if(operation==="update") assert.deepEqual(result.toGeoJSON().features[1].properties,{id:2});
    result.free();
  }
  assert.equal(terrio.layerAlgebra(a,b,"intersection",{keepLowerDimensionGeometries:false}).toGeoJSON().features.length,0);
  assert.equal(terrio.layerAlgebra(a,b,"clip",{keepLowerDimensionGeometries:false}).toGeoJSON().features.length,1);
  assert.throws(()=>terrio.layerAlgebra(a,b,"unknown"),/operation must/);
  assert.throws(()=>terrio.layerAlgebra(a,b,"clip",{unknown:true}),/unknown field/);
});

test("layerAlgebra selects one layer from each source", () => {
  const g={type:"FeatureCollection",features:[{type:"Feature",properties:{id:1},geometry:{type:"Point",coordinates:[1,2]}}]};
  const a=terrio.fromGeoJSON(g,"a"),b=terrio.fromGeoJSON(g,"b");
  const combined=terrio.concat([a,b],{mode:"stack"}),names=combined.layerNames();
  const result=terrio.layerAlgebra(combined,combined,"intersection",{layer:names[0],methodLayer:names[1],inputPrefix:"a_",methodPrefix:"b_"});
  assert.deepEqual(result.toGeoJSON().features[0].properties,{a_id:1,b_id:1});
  assert.throws(()=>terrio.layerAlgebra(combined,a,"clip"),/one layer/);
  assert.throws(()=>terrio.layerAlgebra(a,b,"clip",{methodLayer:"missing"}),/not found/);
});

test("spatialJoin joins the fields of the features met", () => {
  const point=x=>({type:"Point",coordinates:[x,0]}),square=(x0,x1)=>({type:"Polygon",coordinates:[[[x0,-1],[x1,-1],[x1,1],[x0,1],[x0,-1]]]});
  const data=rows=>({type:"FeatureCollection",features:rows.map(([properties,geometry])=>({type:"Feature",properties,geometry}))});
  const points=data([0,1,2,3].map(n=>[{n,name:`p${n}`},point(n)])),zones=data([[{name:"a"},square(0.5,3)],[{name:"b"},square(1.5,2.5)]]);
  const pairs=(left,right,options)=>terrio.spatialJoin(left,right,options).toGeoJSON().features.map(f=>[f.properties.n,f.properties.name_right]);
  assert.deepEqual(pairs(points,zones),[[1,"a"],[2,"a"],[2,"b"],[3,"a"]]);
  assert.deepEqual(pairs(points,zones,{predicate:"within"}),[[1,"a"],[2,"a"],[2,"b"]]);
  assert.deepEqual(pairs(points,zones,{how:"left"}),[[0,null],[1,"a"],[2,"a"],[2,"b"],[3,"a"]]);
  assert.equal(terrio.spatialJoin(zones,points,{predicate:"contains"}).toGeoJSON().features.length,3);
  const both=terrio.concat([terrio.fromGeoJSON(points,"points"),terrio.fromGeoJSON(zones,"zones")],{mode:"stack"}),[layer,rightLayer]=both.layerNames();
  assert.equal(terrio.spatialJoin(both,both,{layer,rightLayer}).toGeoJSON().features.length,4);
  assert.throws(()=>terrio.spatialJoin(points,both),/one layer/);
  assert.throws(()=>terrio.spatialJoin(points,zones,{predicate:"near"}),/intersects, within or contains/);
  assert.throws(()=>terrio.spatialJoin(points,zones,{how:"right"}),/inner or left/);
  assert.throws(()=>terrio.spatialJoin(points,zones,{unknown:true}),/unknown field/);
});

test("pipeline composes vector aliases and exports deferred files", () => {
  const input = terrio.fromGeoJSON({type:"FeatureCollection",features:[0,3].map(score=>({type:"Feature",properties:{score,name:`point-${score}`},geometry:{type:"Point",coordinates:[score,1]}}))});
  const before = input.toGeoJSON();
  const result = terrio.pipeline("read source ! filter --where 'score > 1' ! select name,_ogr_geometry_ ! buffer 1 ! materialize ! write selected.geojson", {source:input});
  assert.deepEqual(result.outputNames, ["selected.geojson"]);
  assert.equal(result.dataset.toGeoJSON().features.length, 1);
  assert.deepEqual(input.toGeoJSON(),before);
  const bytes = result.outputBytes()["selected.geojson"];
  assert.ok(bytes instanceof Uint8Array);
  assert.equal(JSON.parse(new TextDecoder().decode(bytes)).features.length,1);
  const table = terrio.pipeline("read source ! select name",{source:input});
  assert.ok(table.dataset.toGeoJSON().features.every(f=>f.geometry===null));
});

test("pipeline preserves exact UInt64 pixels through uploaded bytes", () => {
  const pixels = new BigUint64Array([9007199254740993n,9007199254740995n,18446744073709551614n,1n]);
  const source = terrio.rasterFromArray(pixels,2,2,[0,1,0,2,0,-1],"EPSG:4326");
  const result = terrio.pipeline("read image ! select 1 ! materialize ! write copy.tif",{image:{bytes:source.toBytes("input.tif"),filename:"input.tif"}});
  assert.deepEqual(result.dataset.readBand(1), pixels);
  const exported = terrio.open(result.outputBytes()["copy.tif"],"copy.tif");
  assert.deepEqual(exported.readBand(1),pixels);
  assert.deepEqual(source.readBand(1),pixels);
});

test("pipeline saved definitions round-trip aliases without evaluating on save", () => {
  const saved = terrio.pipeline("read image ! select 1 ! write definition.gdalg.json");
  assert.equal(saved.dataset,undefined);
  const text = new TextDecoder().decode(saved.outputBytes()["definition.gdalg.json"]);
  assert.equal(JSON.parse(text).type,"gdal_streamed_alg");
  const source = terrio.createRaster(null,{size:[2,2],burn:[7],crs:"EPSG:4326",bbox:[0,0,2,2]});
  const result = terrio.pipeline(text,{image:source});
  assert.deepEqual([...result.dataset.readBand(1)],[7,7,7,7]);
  assert.throws(()=>terrio.pipeline("read missing"),/missing pipeline input alias/);
  assert.throws(()=>terrio.pipeline("read image ! external sh",{image:source}),/unsupported/);
  assert.throws(()=>terrio.pipeline("read image",{image:source},{typo:true}),/unknown field/);
});

test("pipeline loaded definitions discard saved outputs unless explicitly trusted", () => {
  const source = terrio.fromGeoJSON({type:"FeatureCollection",features:[{type:"Feature",properties:{id:1},geometry:{type:"Point",coordinates:[1,2]}}]});
  const definition = JSON.stringify({type:"gdal_streamed_alg",command_line:"read source ! materialize --output checkpoint.geojson --overwrite ! write embedded.geojson --overwrite"});
  const result = terrio.pipeline(definition,{source});
  assert.deepEqual(result.outputNames,[]);
  assert.equal(result.dataset.toGeoJSON().features.length,1);
  assert.deepEqual(Object.keys(result.outputBytes()),[]);
  const trusted = terrio.pipeline(definition,{source},{allowSavedOutputs:true});
  assert.deepEqual(trusted.outputNames,["checkpoint.geojson","embedded.geojson"]);
  assert.deepEqual(Object.keys(trusted.outputBytes()),trusted.outputNames);
  assert.throws(()=>terrio.pipeline("read source",{source},{allowSavedOutputs:true}),/requires GDALG JSON/);
});

test("pipeline crop views read the matching source overview", () => {
  const values = Uint16Array.from({length:64*64},(_,i)=>i);
  const original = terrio.rasterFromArray(values,64,64,[0,1,0,64,0,-1],"EPSG:3857");
  const bytes = original.toBytes("pyramid.tif",{overviews:[2,4],overviewResampling:"nearest"});
  const source = terrio.open(bytes,"pyramid.tif");
  const result = terrio.pipeline("read image ! clip --bbox 8,8,40,48 ! select 1",{image:source});
  assert.deepEqual(result.dataset.overviews,[[16,20],[8,10]]);
  assert.deepEqual(result.dataset.readBand(1,[0,0,3,3],0),source.readBand(1,[4,8,3,3],0));
  assert.deepEqual(result.dataset.readBand(1,[0,0,3,3],1),source.readBand(1,[2,4,3,3],1));
});

test("pipeline dissolve unions components within each feature", () => {
  const geometries = [
    {type:"MultiLineString",coordinates:[[[0,0],[4,0]],[[2,0],[6,0]]]},
    {type:"MultiLineString",coordinates:[[[0,0],[4,4]],[[0,4],[4,0]]]},
    {type:"MultiPoint",coordinates:[[1,1],[1,1],[2,2]]},
    {type:"MultiPolygon",coordinates:[[[[0,0],[2,0],[2,2],[0,2],[0,0]]],[[[1,0],[3,0],[3,2],[1,2],[1,0]]]]},
    {type:"MultiPoint",coordinates:[]},null,
  ];
  const source = terrio.fromGeoJSON({type:"FeatureCollection",features:geometries.map((geometry,id)=>({type:"Feature",properties:{id},geometry}))});
  const before = source.toGeoJSON();
  const result = terrio.pipeline("read source ! dissolve",{source});
  const features = result.dataset.toGeoJSON().features;
  assert.deepEqual(features.map(f=>f.properties),geometries.map((_,id)=>({id})));
  assert.equal(features[0].geometry.type,"LineString");
  assert.equal(features[0].geometry.coordinates.length,4);
  assert.equal(features[1].geometry.type,"MultiLineString");
  assert.equal(features[1].geometry.coordinates.length,4);
  assert.equal(features[2].geometry.coordinates.length,2);
  assert.equal(features[3].geometry.type,"Polygon");
  assert.deepEqual(features[4].geometry,{type:"GeometryCollection",geometries:[]});
  assert.equal(features[5].geometry,null);
  assert.deepEqual(source.toGeoJSON(),before);
});

test("pipeline inputKind overrides prefixes and controls uploaded inputs", () => {
  const source = terrio.fromGeoJSON({type:"FeatureCollection",features:[{type:"Feature",properties:{id:1},geometry:{type:"Point",coordinates:[1,2]}}]});
  const bytes = source.toBytes("source.gpkg");
  const result = terrio.pipeline("raster read source",{source:{bytes,filename:"source.gpkg"}},{inputKind:"vector"});
  assert.equal(result.dataset.toGeoJSON().features.length,1);
  assert.throws(()=>terrio.pipeline("read source",{source},{inputKind:"raster"}),/input kind/);
  assert.throws(()=>terrio.pipeline("read missing",{}, {inputKind:"invalid"}),/input kind/);
});

test("cleanCoverage repairs overlaps with feature correspondence", () => {
  const rectangle = (x,y,w,h) => ({type:"Polygon", coordinates:[[[x,y],[x+w,y],[x+w,y+h],[x,y+h],[x,y]]]});
  const src = {type:"FeatureCollection",features:[rectangle(0,0,4,4),rectangle(1,1,1,1)].map((geometry,i)=>({type:"Feature",geometry,properties:{source_id:i}}))};
  for (const mergeStrategy of ["longest-border","max-area","min-area","min-index"]) {
    const result = terrio.cleanCoverage(src,{mergeStrategy});
    assert.equal(result.toGeoJSON().features.length,2);
    assert.equal(terrio.checkCoverage(result).toGeoJSON().features.length,0);
    assert.deepEqual(result.toGeoJSON().features.map(f=>f.properties.source_id),[0,1]);
  }
  assert.throws(()=>terrio.cleanCoverage(src,{mergeStrategy:"unknown"}),/merge_strategy/);
  assert.throws(()=>terrio.cleanCoverage(src,{maximumGapWidth:-1}),/gap width/);
  assert.throws(()=>terrio.cleanCoverage(src,{activeLayer:"missing"}),/not found/);
});


test("cleanCoverage selects layers and copies inactive elevated points", () => {
  const polygon=terrio.fromGeoJSON({type:"FeatureCollection",features:[{type:"Feature",properties:{},geometry:{type:"Polygon",coordinates:[[[0,0],[2,0],[2,2],[0,2],[0,0]]]}}]},"coverage");
  const point=terrio.fromGeoJSON({type:"FeatureCollection",features:[{type:"Feature",properties:{},geometry:{type:"Point",coordinates:[1,2,3]}}]},"point");
  const source=terrio.concat([polygon,point],{mode:"stack"});
  const names=source.layerNames();
  const selected=terrio.cleanCoverage(source,{layer:names[0]});
  assert.deepEqual(selected.layerNames(),[names[0]]);
  const copied=terrio.cleanCoverage(source,{activeLayer:names[0]});
  assert.deepEqual(copied.layerNames(),names);
  assert.deepEqual(copied.toGeoJSON(names[1]).features[0].geometry.coordinates,[1,2,3]);
  assert.throws(()=>terrio.cleanCoverage(source,{layer:names[0],activeLayer:names[0]}),/mutually exclusive/);
});


test("cleanCoverage rejects null and non-polygonal active features", () => {
  for(const geometry of [null,{type:"Point",coordinates:[1,2]}]) {
    assert.throws(()=>terrio.cleanCoverage({type:"FeatureCollection",features:[{type:"Feature",properties:{},geometry}]}),/polygonal geometry/);
  }
});


test("pipeline definition saves and unused aliases do not decode inputs", () => {
  const invalid = {bytes:new Uint8Array([1,2,3]),filename:"invalid.tif"};
  const saved = terrio.pipeline("read unused ! write saved.gdalg.json",{unused:invalid});
  assert.equal(saved.dataset,undefined);
  assert.equal(JSON.parse(new TextDecoder().decode(saved.outputBytes()["saved.gdalg.json"])).type,"gdal_streamed_alg");
  const source = terrio.createRaster(null,{size:[2,2],burn:[7],crs:"EPSG:4326",bbox:[0,0,2,2]});
  const result = terrio.pipeline("read image ! write __proto__ --format GTiff",{image:source,unused:invalid});
  const outputs = result.outputBytes();
  assert.ok(Object.hasOwn(outputs,"__proto__"));
  assert.deepEqual(Object.keys(outputs),["__proto__"]);
  assert.ok(outputs["__proto__"] instanceof Uint8Array);
  assert.equal(Object.getPrototypeOf(outputs),Object.prototype);
  assert.throws(()=>terrio.pipeline("read unused",{unused:invalid}),/invalid|supported|recogniz|format/i);
});

test("non-finite nodata options are kept, as numbers or strings, by every operation", () => {
  const gt = [0, 1, 0, 2, 0, -1];
  const src = terrio.rasterFromArray(new Float32Array([1, 2, 3, 4]), 2, 2, gt, "EPSG:4326");
  const index = { type: "FeatureCollection", features: [{ type: "Feature", properties: { location: "a" },
    geometry: { type: "Polygon", coordinates: [[[0, 0], [2, 0], [2, 2], [0, 2], [0, 0]]] } }] };
  const pan = terrio.rasterFromArray(new Float32Array(16).fill(80), 4, 4, [0, 1, 0, 4, 0, -1], "EPSG:32611");
  const spectral = terrio.rasterFromArray(new Float32Array(4).fill(20), 2, 2, [0, 2, 0, 4, 0, -2], "EPSG:32611");
  const bytes = src.toBytes("src.tif");
  const target = terrio.rasterFromArray(new Float32Array([1, 0, 0, 0]), 2, 2, gt, "EPSG:4326");
  const ops = {
    warp: (nodata) => terrio.warp(src, { dstNodata: nodata }),
    warpList: (nodata) => terrio.warp(src, { dstNodata: [nodata] }),
    translate: (nodata) => terrio.translate(src, { aNodata: nodata }),
    rasterize: (nodata) => terrio.rasterize(SQUARES, { burn: 7, tr: [1, 1], te: [0, 0, 30, 10], ot: "Float32", nodata }),
    calc: (nodata) => terrio.calc("A", { A: src }, { type: "Float32", nodata }),
    // Proximity writes nodata beyond maxdist without declaring it: read it from that pixel.
    proximity: (nodata) => ({ nodata: terrio.proximity(target, { nodata, maxdist: 1 }).readBand(1)[3] }),
    mosaic: (nodata) => terrio.mosaic([src], { dstNodata: nodata }),
    createRaster: (nodata) => terrio.createRaster(null, { size: [2, 2], ot: "Float32", crs: "EPSG:4326", bbox: [0, 0, 2, 2], nodata }),
    editRaster: (nodata) => terrio.open(terrio.editRaster(bytes, { nodata }), "edited.tif"),
    openCatalog: (nodata) => terrio.openCatalog(index, { a: src }, { tr: [1, 1], te: [0, 0, 2, 2], nodata }),
    pansharpen: (nodata) => terrio.pansharpen(pan, spectral, { ot: "Float32", nodata }),
  };
  const same = (a, b) => Object.is(a, b) || (Number.isNaN(a) && Number.isNaN(b));
  for (const [name, op] of Object.entries(ops)) {
    for (const [nodata, expected] of [[NaN, NaN], ["nan", NaN], [Infinity, Infinity], ["inf", Infinity], [-Infinity, -Infinity], ["-INF", -Infinity]]) {
      if (name === "pansharpen") {
        // The value reaches pansharpening, which refuses it instead of reading it as unset.
        assert.throws(() => op(nodata), /must be finite/, `${name} ${String(nodata)}`);
        continue;
      }
      const out = op(nodata);
      assert.ok(same(out.nodata, expected), `${name} ${String(nodata)}: ${out.nodata}`);
    }
    // A list's bad entry surfaces through the untagged enum that reads warp's option.
    assert.throws(() => op("abc"), name === "warpList" ? /untagged enum NumberOrList/ : /nodata (must be|is) a number|invalid nodata value/i, name);
  }
  // Uncovered pixels take the NaN nodata.
  assert.ok(Number.isNaN(ops.rasterize(NaN).readBand(1)[15]));
  // A non-finite value of a field that is not nodata is refused, not read as unset.
  assert.throws(() => terrio.proximity(src, { maxdist: NaN }), /non-finite number .* only by nodata options/);
  assert.throws(() => terrio.translate(src, { tr: [Infinity, 1] }), /non-finite number .* only by nodata options/);
  // Burn values take non-finite numbers like nodata.
  for (const burn of [NaN, "nan", [NaN]]) {
    assert.ok(Number.isNaN(terrio.rasterize(SQUARES, { burn, tr: [1, 1], te: [0, 0, 30, 10], ot: "Float32", init: 0 }).readBand(1)[0]));
  }
  assert.ok(Number.isNaN(terrio.createRaster(null, { size: [1, 1], ot: "Float32", crs: "EPSG:4326", bbox: [0, 0, 1, 1], burn: [NaN] }).readBand(1)[0]));
  // "none" is trimmed in every word form.
  assert.equal(terrio.pansharpen(pan, spectral, { ot: "Float32", nodata: " none " }).count, 1);
  // vectorGrid, xyz and point-cloud gridding.
  const points = { type: "FeatureCollection", features: [{ type: "Feature", properties: { v: 1 }, geometry: { type: "Point", coordinates: [0.5, 0.5] } }] };
  for (const nodata of [NaN, "nan"]) {
    const grid = terrio.vectorGrid(points, { algorithm: "average:radius1=0.1:radius2=0.1", zfield: "v", extent: [0, 0, 2, 2], size: [2, 2], nodata });
    assert.ok(Number.isNaN(grid.nodata), String(nodata));
    assert.equal(grid.readBand(1).filter(Number.isNaN).length, 3);
  }
  const holes = terrio.rasterFromArray(new Float32Array([NaN, 2]), 2, 1, [0, 1, 0, 1, 0, -1], "EPSG:4326");
  assert.equal(terrio.xyz(holes, { skipNodata: true }).trim().split("\n").length, 2);
  for (const srcNodata of [NaN, "nan", [NaN]]) {
    assert.equal(terrio.xyz(holes, { skipNodata: true, srcNodata }).trim().split("\n").length, 1, String(srcNodata));
  }
  if (!needs("pointcloud")) {
    const pc = terrio.pointsFromArrays({ x: new Float64Array([0.5, 3.5]), y: new Float64Array([0.5, 3.5]), z: new Float64Array([1, 2]) }, "EPSG:32610");
    for (const nodata of [NaN, "nan", -Infinity, "-inf"]) {
      const dem = pc.grid(1, { nodata });
      assert.ok(same(dem.nodata, Number(nodata === "nan" ? NaN : nodata === "-inf" ? -Infinity : nodata)), String(nodata));
    }
    for (const key of ["resolution", "maxPoints", "maxLevel"]) {
      assert.throws(() => terrio.readPoints(pc.toBytes("a.laz"), "a.laz", { [key]: NaN }), /only by nodata options/, key);
    }
  }
});

test("contour exposes band selection, elevation fields and 3D vertices", () => {
  const source=terrio.rasterFromArray(new Float32Array([0,10,0,10,0,20,0,20]),2,2,[0,1,0,2,0,-1],"EPSG:4326");
  const result=terrio.contour(source,{band:2,levels:[10],withZ:true,fieldName:"height",layerName:"lines"}).toGeoJSON();
  assert.equal(result.features.length,1);
  const line=result.features[0];assert.equal(line.properties.height,10);
  assert.ok(line.geometry.coordinates.every(p=>Math.abs(p[0]-1)<1e-6 && p[2]===10));
  assert.deepEqual([Math.min(...line.geometry.coordinates.map(p=>p[1])),Math.max(...line.geometry.coordinates.map(p=>p[1]))],[0,2]);
  assert.throws(()=>terrio.contour(source,{}),/interval or/);
  assert.throws(()=>terrio.contour(source,{interval:10,nodata:-9999,ignoreNodata:true}),/cannot be used together/);
  assert.throws(()=>terrio.contour(source,{levels:[10],nodata:null}),/cannot be null/);
  for (const nodata of ["nan","inf","-inf",NaN,Infinity,-Infinity]) {
    assert.equal(terrio.contour(source,{levels:[10],nodata}).toGeoJSON().features.length,1);
    assert.throws(()=>terrio.contour(source,{levels:[10],nodata,ignoreNodata:true}),/cannot be used together/);
  }
  assert.throws(()=>terrio.contour(source,{levels:[10],interval:NaN}),/non-finite number/);

});

test("contour writes gdal_contour -p polygons between levels", () => {
  const source=terrio.rasterFromArray(new Float64Array([0,0,0,0,10,0,0,0,0]),3,3,[0,1,0,3,0,-1],"EPSG:4326");
  const bands=terrio.contour(source,{levels:["min",5,"MAX"],polygons:true,withZ:true,minFieldName:"lo",maxFieldName:"hi"}).toGeoJSON().features;
  assert.deepEqual(bands.map(f=>[f.properties.ID,f.properties.lo,f.properties.hi]),[[0,0,5],[1,5,10]]);
  for (const f of bands) {
    assert.equal(f.geometry.type,"MultiPolygon");
    assert.ok(f.geometry.coordinates.flat(2).every(p=>p[2]===f.properties.hi));
  }
  const upper=terrio.contour(source,{expBase:2,polygons:true}).toGeoJSON().features.map(f=>f.properties.ELEV_MAX);
  assert.deepEqual(upper,[1,2,4,8,10]);
  assert.throws(()=>terrio.contour(source,{levels:["lowest"],polygons:true}),/invalid contour level/);
  assert.throws(()=>terrio.contour(source,{interval:2,expBase:2}),/exponential base/);
  assert.throws(()=>terrio.contour(source,{expBase:null}),/cannot be null/);
});

test("footprint exposes mask, band combination and explicit attributes", () => {
  const source=terrio.rasterFromArray(new Uint8Array([1,0,0,0,0,1,0,0]),2,2,[0,1,0,2,0,-1],"EPSG:4326",0);
  const geo=result=>result.toGeoJSON();
  const both=geo(terrio.footprint(source,{singlepart:true,attributes:{source:"test"}}));
  assert.equal(both.features.length,1);assert.deepEqual(both.features[0].properties,{source:"test"});
  assert.equal(geo(terrio.footprint(source,{intersection:true})).features.length,0);
  const mask=terrio.rasterFromArray(new Uint8Array([1,0,0,0]),2,2,[0,1,0,2,0,-1],"EPSG:4326");
  const selected=geo(terrio.footprint(source,{mask,bands:[1]}));
  const points=selected.features[0].geometry.coordinates[0][0].map(p=>p.join(","));
  assert.deepEqual(new Set(points),new Set(["0,1","1,1","1,2","0,2"]));

  // Per-band nodata on band 2 via VRT is honored independently of band 1's nodata.
  const b1=terrio.rasterFromArray(new Float64Array([0,1,0,0]),2,2,[0,1,0,2,0,-1],"EPSG:4326",0);
  const b2=terrio.rasterFromArray(new Float64Array([-1,-1,5,-1]),2,2,[0,1,0,2,0,-1],"EPSG:4326",-1);
  const vrtXml='<VRTDataset rasterXSize="2" rasterYSize="2"><GeoTransform>0,1,0,2,0,-1</GeoTransform>'
    +'<VRTRasterBand dataType="Float64" band="1"><NoDataValue>0</NoDataValue><SimpleSource><SourceFilename>b1.tif</SourceFilename><SourceBand>1</SourceBand></SimpleSource></VRTRasterBand>'
    +'<VRTRasterBand dataType="Float64" band="2"><NoDataValue>-1</NoDataValue><SimpleSource><SourceFilename>b2.tif</SourceFilename><SourceBand>1</SourceBand></SimpleSource></VRTRasterBand>'
    +'</VRTDataset>';
  const vrt=terrio.openVrt(vrtXml,{"b1.tif":b1.toBytes("b1.tif"),"b2.tif":b2.toBytes("b2.tif")});
  const onlyB2=geo(terrio.footprint(vrt,{bands:[2]}));
  assert.equal(onlyB2.features.length,1);
  const b2Pts=onlyB2.features[0].geometry.coordinates[0][0].map(p=>p.join(","));
  assert.deepEqual(new Set(b2Pts),new Set(["0,0","1,0","1,1","0,1"]));
  assert.equal(geo(terrio.footprint(vrt,{intersection:true})).features.length,0);
  vrt.free();b1.free();b2.free();
});

test("geometry checks, repairs, buffer and grouped dissolve use the shared engines", () => {
  const geo=result=>result.toGeoJSON();
  const source={type:"FeatureCollection",features:[{type:"Feature",properties:{group:"a"},geometry:{type:"Polygon",coordinates:[[[0,0],[2,2],[0,2],[2,0],[0,0]]]}}]};
  const before=geo(terrio.checkGeometry(source)).features[0];
  assert.equal(before.properties.is_valid,false);assert.notEqual(before.properties.valid_reason,"Valid Geometry");
  const after=geo(terrio.checkGeometry(terrio.makeValid(source))).features[0];
  assert.equal(after.properties.is_valid,true);assert.equal(after.properties.group,"a");
  assert.deepEqual(before.geometry,source.features[0].geometry);
  const points={type:"FeatureCollection",features:[[0,"a"],[1,"a"],[5,"b"]].map(([x,group])=>({type:"Feature",properties:{group},geometry:{type:"Point",coordinates:[x,0]}}))};
  const buffered=terrio.buffer(points,1,{quadrantSegments:4});assert.equal(geo(buffered).features.length,3);
  assert.equal(geo(terrio.dissolve(buffered,{fields:["group"]})).features.length,2);
  assert.ok(geo(terrio.checkGeometry(buffered)).features.every(f=>f.properties.is_valid));
  assert.throws(()=>terrio.buffer(points,1,{quadrantSegments:0}));
});


test("retile callbacks and parent read-back agree after bounded cache eviction", () => {
  const source = terrio.rasterFromArray(Uint8Array.from({length:1056*1056},(_,i)=>i%251),1056,1056,[0,1,0,1056,0,-1],"EPSG:3857");
  const options = {tileSize:[64,64],levels:1,resampling:"bilinear",csv:"tiles.csv"};
  const first=new Map(); const second=new Map(); let reads=0;
  const a=terrio.retile(source,options,(name,bytes)=>first.set(name,bytes));
  const b=terrio.retile(source,options,(name,bytes)=>second.set(name,bytes),name=>{reads++;return second.get(name)||null;});
  assert.equal(a.written,370);assert.equal(b.written,a.written);assert.ok(reads>0);
  const foreign=new Map();
  const c=terrio.retile(source,options,(name,bytes)=>foreign.set(name,bytes),name=>{const bytes=foreign.get(name);return bytes?runInNewContext("Object.defineProperty(new Uint8Array(bytes), Symbol.toStringTag, {value: 'custom'})",{bytes}):null;});
  assert.equal(c.written,a.written);
  for(const [name,bytes] of first)assert.deepEqual(foreign.get(name),bytes,name);
  assert.deepEqual([...first.keys()],[...second.keys()]);
  for(const [name,bytes] of first)assert.deepEqual(second.get(name),bytes,name);
  const exception={message:"read-back sentinel"};
  assert.throws(()=>terrio.retile(source,options,()=>{},()=>{throw exception;}),error=>error===exception);
});

test("retile plans recursive levels and preserves callback exceptions", () => {
  const source=terrio.rasterFromArray(Uint16Array.from({length:64},(_,i)=>i+1),8,8,[0,1,0,8,0,-1],"EPSG:4326");
  const options={tileSize:[4,4],levels:2,prefix:"sample"};
  assert.equal(terrio.planRetile(source,options).planned,6);
  const files=new Map();
  const report=terrio.retile(source,options,(name,bytes)=>files.set(name,bytes));
  assert.equal(report.written,6);
  const top=terrio.open(files.get("2/sample_1_1.tif"),"tile.tif");
  assert.deepEqual([...top.readBand(1)],[28,32,60,64]);
  const exception={message:"write sentinel"};
  assert.throws(()=>terrio.retile(source,options,()=>{throw exception;}),error=>error===exception);
});

test("rasterTiles emits publication companions with uniform STACTA bands", () => {
  const source=terrio.rasterFromArray(new Uint8Array(128*64).fill(100),128,64,[-180,2.8125,0,90,0,-2.8125],"EPSG:4326");
  const files=new Map();
  const report=terrio.rasterTiles(source,{
    tilingScheme:"WorldCRS84Quad",grid:{tileSize:64,minZoom:0,maxZoom:0},resampling:"nearest",
    publication:{viewers:["all"],kml:true,title:"${URL} & map",mapmlTemplate:"<title>${TITLE}</title>"},
  },(name,bytes)=>files.set(name,bytes));
  assert.equal(report.written,2);
  for(const name of ["leaflet.html","openlayers.html","mapml.mapml","doc.kml","stacta.json","0/0/0.kml"])assert.ok(files.has(name),name);
  const text=name=>new TextDecoder().decode(files.get(name));
  assert.equal(text("mapml.mapml"),"<title>${URL} &amp; map</title>");
  assert.equal(JSON.parse(text("stacta.json")).asset_templates.bands.bands.length,2);
  assert.deepEqual([...files.get("0/0/0.png").slice(0,8)],[137,80,78,71,13,10,26,10]);
  assert.equal(files.get("0/0/0.png")[25],4); // PNG gray + alpha color type.
});

test("rpftocCreate indexes bounded frame metadata and rejects inconsistent options", () => {
  const parts = [], encoder = new TextEncoder();
  const text = value => parts.push(encoder.encode(value));
  const number = (value, width, setter) => { const b = new Uint8Array(width); new DataView(b.buffer)[setter](0, value, false); parts.push(b); };
  const u16 = value => number(value, 2, "setUint16"), u32 = value => number(value, 4, "setUint32");
  const f64 = value => number(value, 8, "setFloat64");
  const prefix = new Uint8Array(360).fill(32); prefix.set(encoder.encode("NITF02.00")); prefix[119]=85; parts.push(prefix);
  text("0010000000000000000000000000000000"); text("00062000RPFHDR00048");
  const location = parts.reduce((n, p) => n + p.length, 0) + 48 + 5;
  parts.push(new Uint8Array([0])); u16(48); text("000C9010.ON2"); parts.push(new Uint8Array([0]));
  text("MIL-C-89038    19941006U    "); u32(location); text("00000");
  u16(34); u32(14); u16(2); u16(10); u32(116);
  u16(130); u32(96); u32(location + 34); u16(136); u32(20); u32(location + 130);
  const sx = 360 / 201728, sy = 90 / 66816, west = -180 + 21 * sx * 1536;
  const south = Math.floor(32 / (sy * 1536)) * (sy * 1536) + 3 * sy * 1536;
  const east = west + sx * 1536, north = south + sy * 1536;
  [north,west,south,west,north,east,south,east,99.9*400384/(4*66816),99.9*302592/201728,sy,sx].forEach(f64);
  parts.push(new Uint8Array([0,1,0,36,0,1,0,1,0,6,0,6])); u32(256); u32(256);
  const bytes = new Uint8Array(parts.reduce((n, p) => n + p.length, 0));
  let offset = 0; for (const p of parts) { bytes.set(p, offset); offset += p.length; }
  bytes.set(encoder.encode(String(location).padStart(6,"0")),354);
  bytes.set(encoder.encode(String(bytes.length).padStart(12,"0")),342);
  const frames = [{filename:"zone/000C9010.ON2",bytes}];
  assert.throws(()=>terrio.rpftocCreate([{filename:"CON/000C9010.ON2",bytes}],{}),/relative/);
  assert.throws(()=>terrio.rpftocCreate([{filename:"zone/000C9010.ON2",bytes:bytes.subarray(0,bytes.length-1)}],{}),/file length/);
  const output = terrio.rpftocCreate(frames, {countryCode:"US"});
  assert.notDeepStrictEqual(output,terrio.rpftocCreate(frames,{}));
  const ascii = data => new TextDecoder().decode(data);
  assert.equal(ascii(output.subarray(0,9)),"NITF02.00");
  assert.equal(Number(ascii(output.subarray(342,354))), output.length);
  assert.ok(ascii(output).includes("./zone/"));
  assert.throws(()=>terrio.rpftocCreate(frames,{scale:500000}),/scale|aligned/);
  assert.throws(()=>terrio.rpftocCreate(frames,{scale:NaN}),/finite/);
  assert.throws(()=>terrio.rpftocCreate([{filename:"../000C9010.ON2",bytes}],{}),/relative/);
  assert.throws(()=>terrio.rpftocCreate(frames.concat(frames),{}),/duplicate/);
  assert.throws(()=>terrio.rpftocCreate([{filename:"000C9010.ON2",bytes:[]}],{}),/Uint8Array/);
  bytes[119]=83;
  assert.throws(()=>terrio.rpftocCreate(frames,{}),/highest frame/);
  assert.equal(terrio.rpftocCreate(frames,{classification:"S"})[119],83);

});

test("multi-layer analysis output cannot silently drop layers in single-layer formats", () => {
  const point = marker => ({type:"FeatureCollection", features:[{type:"Feature",properties:{marker},geometry:{type:"Point",coordinates:[0,0]}}]});
  const a=terrio.fromGeoJSON(point("a"),"a"), b=terrio.fromGeoJSON(point("b"),"b");
  const source=terrio.concat([a,b],{mode:"stack"});
  const result=terrio.buffer(source,1);
  const names=result.layerNames();assert.equal(names.length,2);
  for (const filename of ["all.geojson","all.geojsonl","all.csv","all.gml"]) {
    assert.throws(()=>result.toBytes(filename),/one layer/);
  }
  const selected=JSON.parse(new TextDecoder().decode(result.toBytes("selected.geojson",{layers:[names[1]]})));
  assert.equal(selected.features.length,1);assert.equal(selected.features[0].properties.marker,"b");
  const restored=terrio.open(result.toBytes("all.topojson"),"all.topojson");
  assert.equal(restored.layerNames().length,2);
});

test("zonalStats exposes multiple rasters, bands, nodata and membership controls", () => {
  const raster=terrio.rasterFromArray(new Float32Array([1,2,3,-99,10,20,30,-99]),2,2,[0,1,0,2,0,-1],"EPSG:4326",-99);
  const zones={type:"FeatureCollection",features:[{type:"Feature",id:7,properties:{zone:"full"},geometry:{type:"Polygon",coordinates:[[[0,0],[2,0],[2,2],[0,2],[0,0]]]}},{type:"Feature",id:8,properties:{zone:"empty"},geometry:null}]};
  const out=terrio.zonalStats(zones,[raster,raster],{bands:[2,1],prefixes:["a","b"],stats:["count","mean","stddev","median"],decimalPlaces:2,tSrs:"EPSG:3857"});
  const [a,b]=out.toGeoJSON().features;
  assert.equal(out.crs,"EPSG:3857");
  assert.equal(a.properties.a_b2_count,3);assert.equal(a.properties.a_b2_mean,20);
  assert.equal(a.properties.a_b1_stddev,0.82);assert.equal(a.properties.b_b2_stddev,8.16);
  assert.equal(b.properties.a_b1_count,0);assert.equal(b.properties.a_b1_mean,null);
  const small={type:"Polygon",coordinates:[[[0.9,0.9],[1.1,0.9],[1.1,1.1],[0.9,1.1],[0.9,0.9]]]};
  assert.equal(terrio.zonalStats(small,[raster],{}).toGeoJSON().features[0].properties.raster1_b1_count,0);
  assert.equal(terrio.zonalStats(small,[raster],{allTouched:true}).toGeoJSON().features[0].properties.raster1_b1_count,3);
  for(const options of [{prefixes:[]},{prefixes:[" "]},{bands:[]},{bands:[3]},{stats:[]},{stats:["mean","mean"]},{stats:["bad"]},{decimalPlaces:16},{decimalPlaces:NaN}])assert.throws(()=>terrio.zonalStats(zones,[raster],options));
  assert.throws(()=>terrio.zonalStats(zones,[],{}),/no input rasters/);
  assert.throws(()=>terrio.zonalStats(zones,new Uint8Array([0]),{stats:["bad"]}),/unknown zonal/);
  assert.throws(()=>terrio.zonalStats(zones,new Uint8Array([0]),{prefixes:[""]}),/cannot be empty/);
});


test("zonalStats labels inputs with time and band, and adds quantiles and mode", () => {
  const raster=terrio.rasterFromArray(new Float32Array([1,2,3,-99,10,20,20,-99]),2,2,[0,1,0,2,0,-1],"EPSG:4326",-99);
  const zones={type:"Polygon",coordinates:[[[0,0],[2,0],[2,2],[0,2],[0,0]]]};
  const rows=[{raster,time:"2024-07-01",label:"B04"},{raster,time:"2024-07-11",label:"B04",band:2}];
  const p=terrio.zonalStats(zones,rows,{bands:[1],stats:["mean","quantile_50","mode","variety"]}).toGeoJSON().features[0].properties;
  assert.equal(p["2024_07_01_B04_mean"],2);assert.equal(p["2024_07_01_B04_quantile_50"],2);
  assert.equal(p["2024_07_11_B04_mode"],20);assert.equal(p["2024_07_11_B04_variety"],2);
  assert.throws(()=>terrio.zonalStats(zones,rows,{prefixes:["a","b"]}),/prefixes/);
  assert.throws(()=>terrio.zonalStats(zones,[{time:"2024-07-01"}],{}),/raster/);
});

test("zonalStats summarizes every band by default, as GDAL does", () => {
  const raster=terrio.rasterFromArray(new Float32Array([1,2,3,-99,10,20,30,-99]),2,2,[0,1,0,2,0,-1],"EPSG:4326",-99);
  const one=terrio.rasterFromArray(new Float32Array([1,2,3,-99]),2,2,[0,1,0,2,0,-1],"EPSG:4326",-99);
  const zones={type:"Polygon",coordinates:[[[0,0],[2,0],[2,2],[0,2],[0,0]]]};
  const stats=(rasters,options={})=>terrio.zonalStats(zones,rasters,{stats:["mean"],...options}).toGeoJSON().features[0].properties;
  const every={raster1_b1_mean:2,raster1_b2_mean:20,raster2_b1_mean:2};
  assert.deepEqual(stats([raster,one]),every);
  assert.deepEqual(stats([raster.toBytes("two.tif"),one.toBytes("one.tif")]),every);
  assert.deepEqual(stats([raster,one],{bands:null}),every);
  assert.deepEqual(stats([raster,one],{bands:[1]}),{raster1_b1_mean:2,raster2_b1_mean:2});
  const rows=[{raster,label:"all"},{raster,label:"second",band:2},{raster:one,label:"single"}];
  assert.deepEqual(stats(rows),{all_b1_mean:2,all_b2_mean:20,second_mean:20,single_mean:2});
});

test("zonalStats names numeric and Date times, and each band of a label", () => {
  const raster=terrio.rasterFromArray(new Float32Array([1,2,3,-99,10,20,20,-99]),2,2,[0,1,0,2,0,-1],"EPSG:4326",-99);
  const zones={type:"Polygon",coordinates:[[[0,0],[2,0],[2,2],[0,2],[0,0]]]};
  const rows=[{raster,time:2024,label:"B04"},{raster,time:new Date(Date.UTC(2024,6,1)),label:"B08",band:2}];
  const p=terrio.zonalStats(zones,rows,{bands:[1],stats:["count"]}).toGeoJSON().features[0].properties;
  assert.equal(p["2024_B04_count"],3);assert.equal(p["2024_07_01_B08_count"],3);
  const q=terrio.zonalStats(zones,[{raster,label:"B04"}],{bands:[1,2],stats:["mean"]}).toGeoJSON().features[0].properties;
  assert.equal(q.B04_b1_mean,2);assert.ok(Math.abs(q.B04_b2_mean-50/3)<1e-9);
  assert.throws(()=>terrio.zonalStats(zones,[{raster,time:{}}],{}),/'time' must be a string/);
  assert.throws(()=>terrio.zonalStats(zones,[{raster,time:new Date(NaN)}],{}),/invalid Date/);
  assert.throws(()=>terrio.zonalStats(zones,[{raster,bands:[2]}],{}),/unknown input key 'bands'/);
});


test("zonalStats retains every named layer and its statistics", () => {
  const raster=terrio.rasterFromArray(new Float32Array([1,2,3,-99]),2,2,[0,1,0,2,0,-1],"EPSG:4326",-99);
  const zones=(name,ring)=>terrio.fromGeoJSON({type:"FeatureCollection",features:[{type:"Feature",properties:{name},geometry:{type:"Polygon",coordinates:[ring]}}]},name);
  const source=terrio.concat([zones("a",[[0,0],[2,0],[2,2],[0,2],[0,0]]),zones("b",[[0,0],[1,0],[1,1],[0,1],[0,0]])],{mode:"stack"});
  const result=terrio.zonalStats(source,[raster],{stats:["count","mean"]});
  const expected=[{count:3,mean:2},{count:1,mean:3}];
  assert.deepEqual(result.layerNames(),source.layerNames());
  for (const [index,name] of result.layerNames().entries()) {
    const features=result.toGeoJSON(name).features;
    assert.equal(features.length,1);
    assert.equal(features[0].properties.name,["a","b"][index]);
    assert.equal(features[0].properties.raster1_b1_count,expected[index].count);
    assert.equal(features[0].properties.raster1_b1_mean,expected[index].mean);
  }
});


test("singlepart recursively splits collections, retaining XYZ, attributes and nulls", () => {
 const source={type:"FeatureCollection",features:[{type:"Feature",properties:{name:"parts"},geometry:{type:"GeometryCollection",geometries:[{type:"MultiPoint",coordinates:[[1,2,3],[4,5,6]]},{type:"MultiLineString",coordinates:[[[0,0,7],[1,1,8]]]}]}},{type:"Feature",properties:{name:"null"},geometry:null},{type:"Feature",properties:{name:"empty"},geometry:{type:"MultiPoint",coordinates:[]}}]};
 const result=terrio.singlepart(source).toGeoJSON().features;
 assert.equal(result.length,4);
 assert.deepEqual(result[0].geometry.coordinates,[1,2,3]);
 assert.deepEqual(result[2].geometry.coordinates,[[0,0,7],[1,1,8]]);
 assert.deepEqual(result[2].properties,{name:"parts"});assert.equal(result[3].geometry,null);
});

test("centroid, vertices, clean, overlay and sample work across JS bindings", () => {
  const square = {
    type: "FeatureCollection",
    features: [
      {
        type: "Feature",
        properties: { name: "box" },
        geometry: { type: "Polygon", coordinates: [[[0, 0], [4, 0], [4, 2], [0, 2], [0, 0]]] },
      },
    ],
  };
  const c = terrio.centroid(square);
  assert.deepEqual(c.toGeoJSON().features[0].geometry, { type: "Point", coordinates: [2, 1] });
  assert.equal(c.toGeoJSON().features[0].properties.name, "box");
  c.free();

  const v = terrio.vertices(square);
  assert.equal(v.toGeoJSON().features.length, 5);
  assert.equal(v.toGeoJSON().features[0].properties.vertex_index, 0);
  v.free();

  const dirty = {
    type: "FeatureCollection",
    features: [
      { type: "Feature", properties: { id: 1 }, geometry: { type: "LineString", coordinates: [[0.01, 0], [0.02, 0], [1, 0]] } },
    ],
  };
  const cl = terrio.clean(dirty, { snapGrid: 0.1 });
  assert.deepEqual(cl.toGeoJSON().features[0].geometry.coordinates, [[0, 0], [1, 0]]);
  cl.free();
  assert.throws(() => terrio.clean(dirty, { snapGrid: -1 }), /nonnegative/);

  const a = {
    type: "FeatureCollection",
    features: [
      { type: "Feature", properties: { name: "left" }, geometry: { type: "Polygon", coordinates: [[[0, 0], [2, 0], [2, 2], [0, 2], [0, 0]]] } },
    ],
  };
  const b = {
    type: "FeatureCollection",
    features: [
      { type: "Feature", properties: { zone: "right" }, geometry: { type: "Polygon", coordinates: [[[1, 0], [3, 0], [3, 2], [1, 2], [1, 0]]] } },
    ],
  };
  const inter = terrio.overlay(a, b);
  assert.equal(inter.toGeoJSON().features.length, 1);
  assert.equal(inter.toGeoJSON().features[0].properties.a_name, "left");
  assert.equal(inter.toGeoJSON().features[0].properties.b_zone, "right");
  inter.free();
  const sym = terrio.overlay(a, b, { operation: "xor" });
  assert.equal(sym.toGeoJSON().features.length, 2);
  sym.free();
  const diff = terrio.overlay(a, b, { operation: "difference" });
  assert.equal(diff.toGeoJSON().features.length, 1);
  assert.equal(diff.toGeoJSON().features[0].properties.b_zone, null);
  diff.free();
  const uni = terrio.overlay(a, b, { operation: "union" });
  assert.equal(uni.toGeoJSON().features.length, 3);
  uni.free();
  // Filename-stem alias works when selecting overlay layers from file bytes.
  const aBytes = { bytes: new TextEncoder().encode(JSON.stringify({ ...a, name: "roads" })), filename: "map.geojson" };
  const byStem = terrio.overlay(aBytes, b, { layer: "map" });
  assert.equal(byStem.toGeoJSON().features.length, 1);
  byStem.free();
  assert.throws(() => terrio.overlay(a, b, { operation: "bogus" }), /unknown overlay operation/);

  const arr = new Float32Array([10.125, 20.5, 30.75, 40.0, 100.0, 200.0, 300.0, 400.0]);
  const raster = terrio.rasterFromArray(arr, 2, 2, [0, 1, 0, 2, 0, -1], "EPSG:4326");
  const pts = {
    type: "FeatureCollection",
    features: [
      { type: "Feature", properties: { site: "nw" }, geometry: { type: "Point", coordinates: [0.5, 1.5] } },
      { type: "Feature", properties: { site: "se" }, geometry: { type: "Point", coordinates: [1.5, 0.5] } },
    ],
  };
  const sampledDefault = terrio.sample(pts, raster);
  assert.equal(sampledDefault.toGeoJSON().features[0].properties.raster1_b1, 10.125);
  assert.equal(sampledDefault.toGeoJSON().features[0].properties.raster1_b2, undefined);
  sampledDefault.free();
  const sampled = terrio.sample(pts, [raster], { bands: [1, 2], prefixes: ["dem"], dstSrs: "EPSG:3857", decimalPlaces: 1 });
  assert.ok(sampled.crs.includes("3857"));
  assert.equal(sampled.toGeoJSON().features[0].properties.dem_b1, 10.1);
  assert.equal(sampled.toGeoJSON().features[0].properties.dem_b2, 100);
  assert.equal(sampled.toGeoJSON().features[1].properties.dem_b1, 40);
  sampled.free();
  assert.throws(() => terrio.sample(pts, []), /no input rasters/);
  assert.throws(() => terrio.sample(pts, raster, { prefixes: ["a", "b"] }), /one prefix/);
  raster.free();
});


test("singlepart preserves measured ZM coordinates through GeoPackage", async (context) => {
  let DatabaseSync;
  try {
    ({ DatabaseSync } = await import("node:sqlite"));
  } catch {
    context.skip("node:sqlite is unavailable");
    return;
  }
  const { mkdtempSync, writeFileSync, rmSync } = await import("node:fs");
  const { tmpdir } = await import("node:os");
  const directory = mkdtempSync(join(tmpdir(), "terrio-singlepart-"));
  let database;
  try {
    const source = terrio.open(new TextEncoder().encode(
      'WKT,name\n"MULTIPOINT ZM ((1 2 3 4),(5 6 7 8))",parts\n'
    ), "measured.csv");
    const filename = join(directory, "parts.gpkg");
    writeFileSync(filename, terrio.singlepart(source).toBytes("parts.gpkg"));
    database = new DatabaseSync(filename, { readOnly: true });
    const metadata = database.prepare("SELECT table_name, column_name FROM gpkg_geometry_columns").get();
    const quote = (identifier) => '"' + identifier.replaceAll('"', '""') + '"';
    const rows = database.prepare(
      `SELECT ${quote(metadata.column_name)} AS geometry FROM ${quote(metadata.table_name)} ORDER BY fid`
    ).all();
    const coordinates = rows.map(({ geometry }) => {
      const bytes = Buffer.from(geometry);
      // GeoPackage header plus its optional envelope precedes ISO WKB.
      const offset = 8 + [0, 4, 6, 6, 8][(bytes[3] >> 1) & 7] * 8;
      const littleEndian = bytes[offset] === 1;
      assert.equal(littleEndian ? bytes.readUInt32LE(offset + 1) : bytes.readUInt32BE(offset + 1), 3001);
      return Array.from({ length: 4 }, (_, index) => littleEndian
        ? bytes.readDoubleLE(offset + 5 + index * 8)
        : bytes.readDoubleBE(offset + 5 + index * 8));
    });
    assert.deepEqual(coordinates, [[1, 2, 3, 4], [5, 6, 7, 8]]);
  } finally {
    database?.close();
    rmSync(directory, { recursive: true, force: true });
  }
});

test("CityGML UTF-16 positions infer two dimensions from their CRS", () => {
  const xml = `<c:CityModel xmlns:c="http://www.opengis.net/citygml/3.0" xmlns:g="http://www.opengis.net/gml/3.2" xmlns:b="http://www.opengis.net/citygml/building/3.0"><c:cityObjectMember><b:Building g:id="house"><g:name>Montréal</g:name><b:lod1Geometry><g:Point><g:pos srsName="EPSG:32632">10 20</g:pos></g:Point></b:lod1Geometry></b:Building></c:cityObjectMember></c:CityModel>`;
  const ds = terrio.open(Buffer.concat([Buffer.from([0xff, 0xfe]), Buffer.from(xml, "utf16le")]), "model.gml");
  const feature = ds.toGeoJSON().features[0];
  assert.deepEqual(feature.geometry.coordinates, [10, 20]);
  assert.equal(JSON.parse(feature.properties.attributes).name, "Montréal");
  ds.free();
});

test("CityGML declared Windows-1252 preserves currency symbols", () => {
  const xml = `<?xml version="1.0" encoding="windows-1252"?><c:CityModel xmlns:c="http://www.opengis.net/citygml/3.0" xmlns:g="http://www.opengis.net/gml/3.2" xmlns:b="http://www.opengis.net/citygml/building/3.0"><c:cityObjectMember><b:Building g:id="house"><g:name>\x80</g:name></b:Building></c:cityObjectMember></c:CityModel>`;
  const ds = terrio.open(Buffer.from(xml, "latin1"), "model.gml");
  assert.equal(JSON.parse(ds.toGeoJSON().features[0].properties.attributes).name, "€");
  ds.free();
});

test("CityGML 2.0 building LoD 0 requires and preserves its native surface choice", () => {
  const doc = {type:"CityJSON", version:"2.0", transform:{scale:[1,1,1],translate:[0,0,0]},
    vertices:[[0,0,2],[1,0,2],[0,1,2]], CityObjects:{house:{type:"Building",
      geometry:[{type:"MultiSurface",lod:"0",boundaries:[[[0,1,2]]]}]}}};
  const source = terrio.open(new TextEncoder().encode(JSON.stringify(doc)), "source.city.json");
  try {
    assert.throws(() => source.toBytes("out.citygml", {citygmlVersion:"2.0"}), /ambiguous building LoD 0/);
    for (const [choice, native] of [["footprint","lod0FootPrint"],["roof-edge","lod0RoofEdge"]]) {
      const bytes = source.toBytes("out.citygml", {citygmlVersion:"2.0",citygmlLod0Surface:choice});
      assert.ok(new TextDecoder().decode(bytes).includes(`<bldg:${native}>`));
      const restored = terrio.open(bytes, "native.citygml");
      try {
        assert.ok(new TextDecoder().decode(restored.toBytes("again.citygml", {citygmlVersion:"2.0"})).includes(`<bldg:${native}>`));
      } finally { restored.free(); }
      assert.throws(() => source.toBytes("wrong.geojson", {citygmlLod0Surface:choice}), /applies to CityGML/);
    }
  } finally { source.free(); }
});

test("ESRIPBF is recognized by content", () => {
  const message = (field, bytes) => [(field << 3) | 2, bytes.length, ...bytes];
  const text = (s) => [...new TextEncoder().encode(s)];
  const field = message(13, [...message(1, text("NAME")), 2 << 3, 4]);
  const feature = message(15, [...message(1, message(1, text("Lake"))), ...message(2, message(3, [2, 4]))]);
  const one = [...new Uint8Array(new Float64Array([1]).buffer)];
  const transform = message(12, message(2, [(1 << 3) | 1, ...one, (2 << 3) | 1, ...one]));
  const ds = terrio.open(new Uint8Array(message(2, message(1, [...field, ...transform, ...feature]))), "lakes.pbf");
  const fc = ds.toGeoJSON();
  assert.equal(fc.features.length, 1);
  assert.equal(fc.features[0].properties.NAME, "Lake");
  assert.deepEqual(fc.features[0].geometry.coordinates, [1, -2]);
  ds.free();
});

test("ESRIJSON is recognized by content and keeps its holes and CRS", () => {
  const page = {
    geometryType: "esriGeometryPolygon",
    spatialReference: { wkid: 4326 },
    fields: [
      { name: "OBJECTID", type: "esriFieldTypeOID" },
      { name: "NAME", type: "esriFieldTypeString" },
    ],
    features: [{
      attributes: { OBJECTID: 7, NAME: "Lake" },
      geometry: { rings: [[[0, 0], [0, 4], [4, 4], [4, 0], [0, 0]], [[1, 1], [2, 1], [2, 2], [1, 2], [1, 1]]] },
    }],
  };
  const ds = terrio.open(new TextEncoder().encode(JSON.stringify(page)), "lakes.json");
  const fc = ds.toGeoJSON();
  assert.equal(fc.features.length, 1);
  assert.equal(fc.features[0].properties.NAME, "Lake");
  assert.equal(fc.features[0].geometry.type, "Polygon");
  assert.equal(fc.features[0].geometry.coordinates.length, 2);
  assert.equal(ds.crs, "EPSG:4326");
  ds.free();
});

test("two-point oblique Mercator matches PROJ", () => {
  const reference = JSON.parse(readFileSync(new URL("../../crates/terrio-crs/tests/data/omerc_two_point_reference.json", import.meta.url), "utf8"));
  for (const c of reference.cases) {
    const defined = c.samples.filter(s => s[2] !== null);
    for (const target of [c.target, c.wkt2, c.wkt1, c.wkt1_esri]) {
      const result = terrio.transformPoints(defined.map(s => s[0]), defined.map(s => s[1]), c.source, target);
      for (let i = 0; i < defined.length; i++) for (let j = 0; j < 2; j++) {
        assert.ok(Math.abs(result[j][i] - defined[i][2][j]) * c.metres_per_unit <= 0.001, `${c.name} forward ${i}/${j}`);
      }
    }
    const reversible = defined.filter(s => s[3] !== null);
    const inverse = terrio.transformPoints(reversible.map(s => s[2][0]), reversible.map(s => s[2][1]), c.target, c.source);
    for (let i = 0; i < reversible.length; i++) {
      const [lon, lat] = reversible[i][3];
      const dlon = ((inverse[0][i] - lon + 540) % 360 - 180) * Math.cos(lat * Math.PI / 180);
      assert.ok(Math.abs(dlon) <= 1e-8 && Math.abs(inverse[1][i] - lat) <= 1e-8, `${c.name} inverse ${i}`);
    }
    for (const [point, expected] of c.inverse_samples) if (expected === null) {
      assert.throws(() => terrio.transformPoints([point[0]], [point[1]], c.target, c.source));
    } else {
      const [lon, lat] = terrio.transformPoints([point[0]], [point[1]], c.target, c.source);
      const dlon = ((lon[0] - expected[0] + 540) % 360 - 180) * Math.cos(expected[1] * Math.PI / 180);
      assert.ok(Math.abs(dlon) <= 1e-8 && Math.abs(lat[0] - expected[1]) <= 1e-8, `${c.name} inverse domain`);
    }
  }
  for (const {definition} of reference.invalid) {
    assert.throws(() => terrio.transformPoints([0], [0], "+proj=longlat +datum=WGS84", `${definition} +datum=WGS84`));
  }
});

test("a KML style table is read and written back", () => {
  const kml = `<kml><Document>
    <Style id="base"><LineStyle><color>ff0000ff</color><width>2</width></LineStyle></Style>
    <Placemark><styleUrl>#base</styleUrl><Point><coordinates>30,-2</coordinates></Point></Placemark>
  </Document></kml>`;
  const style = "PEN(c:#FF0000FF,w:2.000000px)";
  const ds = terrio.open(new TextEncoder().encode(kml), "a.kml");
  assert.deepEqual({ ...ds.styleTable }, { base: style });
  for (const name of ["o.kml", "o.kmz"]) {
    const back = terrio.open(ds.toBytes(name), name);
    assert.deepEqual({ ...back.styleTable }, { base: style });
  }
  const geojson = JSON.parse(new TextDecoder().decode(ds.toBytes("o.geojson")));
  assert.equal(geojson.features[0].properties.OGR_STYLE, style);
  assert.equal(ds.toGeoJSON().features[0].properties.OGR_STYLE, style);
  // An id any object inherits a setter for is an entry like the others.
  const odd = kml.replaceAll("base", "__proto__");
  assert.equal(Object.getOwnPropertyDescriptor(terrio.open(new TextEncoder().encode(odd), "a.kml").styleTable, "__proto__").value, style);
});

test("list fields keep their OGR list types", () => {
  const big = "9007199254740993";
  const text = `{"type":"FeatureCollection","features":[
    {"type":"Feature","geometry":{"type":"Point","coordinates":[0,0]},
     "properties":{"ints":[1,2],"reals":[1.25],"texts":["a"],"empty":[],"big":[${big}],"flags":[true,false],"obj":{"a":1}}},
    {"type":"Feature","geometry":null,"properties":{"ints":null,"big":[-${big}]}}]}`;
  const ds = terrio.open(new TextEncoder().encode(text), "lists.geojson");
  const want = { ints: "IntegerList", reals: "RealList", texts: "StringList", big: "Integer64List", flags: "IntegerList(Boolean)" };
  assert.deepEqual({ ...ds.listTypes }, { lists: want });
  // The values are JSON arrays of that type, integers beyond 2^53 exact.
  const back = new TextDecoder().decode(ds.toBytes("o.geojson"));
  assert.ok(back.includes(`[${big}]`) && back.includes(`[-${big}]`), back);
  // GeoParquet holds them as list columns, which read back as such.
  if (!needs("parquet")) {
    assert.deepEqual({ ...terrio.open(ds.toBytes("lists.parquet"), "lists.parquet").listTypes }, { lists: want });
  }
  // Layers without lists, and rasters, have none.
  const plain = terrio.open(new TextEncoder().encode(`{"type":"Feature","geometry":null,"properties":{"n":1}}`), "p.geojson");
  assert.deepEqual({ ...plain.listTypes }, {});
});

test("fractional zonalStats combines coverage and a weighting raster", () => {
  const values = terrio.rasterFromArray(new Float64Array([10, 30]), 2, 1, [0, 1, 0, 1, 0, -1], "EPSG:4326");
  const weights = terrio.rasterFromArray(new Float64Array([2, 4]), 2, 1, [0, 1, 0, 1, 0, -1], "EPSG:4326");
  const zones = {type: "Polygon", coordinates: [[[0.5, 0], [2, 0], [2, 1], [0.5, 1], [0.5, 0]]]};
  const stats = ["count", "sum", "median", "weighted_mean", "weighted_sum", "weighted_stddev"];
  for (const source of [weights, weights.toBytes("weights.tif")]) {
    const result = terrio.zonalStats(zones, values, {fractional: true, weights: source, stats}).toGeoJSON().features[0].properties;
    const expected = [1.5, 35, 20, 26, 130, 8];
    stats.forEach((name, i) => assert.ok(Math.abs(result[`raster1_b1_${name}`] - expected[i]) < 1e-10));
  }
  // The existing binary rasterizer excludes the centre on this polygon's left boundary.
  assert.equal(terrio.zonalStats(zones, values, {stats: ["count"], weights: new Uint8Array([0])}).toGeoJSON().features[0].properties.raster1_b1_count, 1);
  assert.throws(() => terrio.zonalStats(zones, values, {fractional: true, allTouched: true}), /mutually exclusive/);
  assert.throws(() => terrio.zonalStats(zones, values, {stats: ["weighted_mean"]}), /require a weighting raster/);
});

test("render draws rasters and vector layers as RGBA and PNG", () => {
  const grid = new TextEncoder().encode("ncols 4\nnrows 2\nxllcorner 0\nyllcorner 0\ncellsize 1\nNODATA_value -9\n1 2 3 4\n5 6 7 -9\n");
  const raster = terrio.open(grid, "grid.asc");
  const image = terrio.render(raster, { colormap: "viridis", stretch: "minmax" });
  assert.equal(image.width, 4);
  assert.equal(image.height, 2);
  assert.ok(image.data instanceof Uint8ClampedArray);
  assert.deepEqual([...image.data.slice(0, 4)], [0x44, 0x01, 0x54, 255]);
  assert.equal(image.data[7 * 4 + 3], 0);
  assert.equal(terrio.render({ bytes: grid, filename: "grid.asc" }, { width: 8 }).width, 8);
  const png = terrio.renderPng(raster, { maxSize: 2 });
  assert.deepEqual([...png.slice(0, 4)], [0x89, 0x50, 0x4e, 0x47]);
  assert.throws(() => terrio.render(raster, { colormap: "nope" }), /colormap/);
  assert.throws(() => terrio.render(raster, { unknown: 1 }), /unknown/);
  assert.throws(() => terrio.render(raster, { attribute: "v" }), /vector datasets/);

  const squares = terrio.fromGeoJSON(SQUARES, "squares");
  const drawn = terrio.render(squares, { maxSize: 40 });
  assert.ok(Math.max(drawn.width, drawn.height) === 40);
  assert.ok(drawn.data.some((value, i) => i % 4 === 3 && value === 255));
});

test("single named layer accepts the file stem across readers and operations", () => {
  const bytes = new TextEncoder().encode(JSON.stringify({
    type: "FeatureCollection", name: "roads",
    features: [{ type: "Feature", properties: {v: 7}, geometry: {type: "Point", coordinates: [1, 2]} }],
  }));
  const file = {bytes, filename: "map.geojson"};
  const materialized = terrio.openVector(bytes, file.filename, {});
  assert.ok(terrio.render(materialized, {layers: ["roads"]}).data.length > 0);
  assert.throws(() => terrio.render(materialized, {layers: ["map"]}), /no layer named map \(layers: roads\)/);
  assert.throws(() => terrio.vectorGrid(materialized, {layers: ["map"]}), /no layer named map \(layers: roads\)/);
  materialized.free();
  for (const layers of [[], ["map"], ["roads"], ["roads", "map", "map"]]) {
    const ds = terrio.openVector(bytes, file.filename, {layers});
    assert.deepEqual(ds.layerNames(), ["roads"]);
    assert.equal(ds.toGeoJSON().features.length, 1);
    ds.free();
    assert.ok(terrio.render(file, {layers}).data.length > 0);
    const grid = terrio.vectorGrid(file, {layers, algorithm: "nearest", zfield: "v", extent: [0, 0, 3, 3], size: [1, 1]});
    grid.free();
    const burned = terrio.rasterize(file, {layers, burn: 1, ts: [1, 1], te: [0, 0, 3, 3]});
    burned.free();
    const clipped = terrio.clipVector(file, {layers, bbox: [0, 0, 3, 3]});
    assert.deepEqual(clipped.layerNames(), ["roads"]);
    clipped.free();
  }
  for (const call of [
    () => terrio.openVector(bytes, file.filename, {layers: ["map", "missing"]}),
    () => terrio.render(file, {layers: ["roads", "missing"]}),
    () => terrio.vectorGrid(file, {layers: ["roads", "missing"]}),
  ]) assert.throws(call, /no layer named missing \(layers: roads\)/);
});

test("vector byte ranges apply once and service options are refused", () => {
  const source = terrio.fromGeoJSON({type: "FeatureCollection", features: Array.from({length: 5}, (_, i) => ({
    type: "Feature", properties: {sequence: i}, geometry: {type: "Point", coordinates: [10 + i, 46]},
  }))});
  const filenames = ["points.geojson", "points.gml", "points.kml", "points.kmz", "points.csv", "points.shp.zip"];
  for (const [feature, filename] of [["flatgeobuf", "points.fgb"], ["parquet", "points.parquet"], ["sqlite", "points.gpkg"]]) {
    if (!needs(feature)) filenames.push(filename);
  }
  for (const filename of filenames) {
    const bytes = source.toBytes(filename);
    const full = terrio.openVector(bytes, filename, {});
    const expected = full.toGeoJSON().features.map(feature => feature.properties.sequence);
    full.free();
    for (const [skipFeatures, maxFeatures] of [[0, 0], [1, 2], [4, undefined], [99, 1]]) {
      const dataset = terrio.openVector(bytes, filename, {skipFeatures, maxFeatures});
      assert.deepEqual(dataset.toGeoJSON().features.map(feature => feature.properties.sequence),
        expected.slice(skipFeatures, maxFeatures === undefined ? undefined : skipFeatures + maxFeatures), filename);
      dataset.free();
    }
    assert.throws(() => terrio.openVector(bytes, filename, {openOptions: {DATETIME: "2024-01-01"}}), /OAPIF/);
    assert.throws(() => terrio.openVector(bytes, "OAPIF:https://example.invalid/points", {openOptions: {DATETIME: "2024-01-01"}}), /OAPIF/);
  }
  source.free();
});

test("MVT byte ranges preserve each selected layer", () => {
  // Native Terrio fixture: five points and three points in one gzipped z=0 tile.
  const bytes = new Uint8Array(Buffer.from(
    "H4sIAAAAAAAA/5MqqWDiYknLLEsV4hViYmCQYFRi5Xyi+EgMzGUEc3/BuExg7iQlKJcZzF0B47KAufuUHolJcRSnFpam5iWnKjFpMCgxaTAqMWkwKTFpMCsxabBoNChI+VcwcbGWZBSlkmYtdoM1GhQAccdRN8cAAAA=",
    "base64",
  ));
  for (const layer of ["five", "three"]) {
    for (const [skipFeatures, maxFeatures, expected] of [[1, 1, [1]], [0, 0, []], [99, 1, []]]) {
      const dataset = terrio.openVector(bytes, "0/0/0.pbf", {layers: [layer], skipFeatures, maxFeatures});
      assert.deepEqual(dataset.layerNames(), [layer]);
      assert.deepEqual(dataset.toGeoJSON().features.map(feature => feature.properties.sequence), expected);
      dataset.free();
    }
  }
});

test("FlatGeobuf duplicate declarations preserve column values", { skip: needs("flatgeobuf") }, () => {
  const source = terrio.fromGeoJSON({type: "Feature", properties: {count: 1, counX: 2, count_2: 3, total: 4},
    geometry: {type: "Point", coordinates: [10, 46]}});
  const bytes = source.toBytes("duplicate.fgb");
  const before = new TextEncoder().encode("counX");
  const after = new TextEncoder().encode("count");
  let edits = 0;
  for (let i = 0; i <= bytes.length - before.length; i++) {
    if (before.every((value, offset) => bytes[i + offset] === value)) {
      bytes.set(after, i);
      edits++;
    }
  }
  assert.equal(edits, 1);
  for (const options of [{}, {skipFeatures: 0, maxFeatures: 1}]) {
    const restored = terrio.openVector(bytes, "duplicate.fgb", options);
    assert.deepEqual(restored.toGeoJSON().features[0].properties, {count: 1, count_3: 2, count_2: 3, total: 4});
    restored.free();
  }
  source.free();
});

test("MapInfo MIF archives read in WebAssembly", () => {
  // Native Terrio fixture: points.mif and points.mid, one EPSG:4326 point with label=site.
  const bytes = new Uint8Array(Buffer.from(
    "UEsDBBQAAAAIAAAAIQCmDPwxCQAAAAcAAAAKAAAAcG9pbnRzLm1pZFMqzixJVeICAFBLAwQUAAAACAAAACEAVyyj2nAAAAB5AAAACgAAAHBvaW50cy5taWYVzE0KwjAQBtD9nOIjK4UKiVZxn+q64M8+6kBT0gxMxoW3lx7gvSdry1Jx8J7ilLSxwT3u193Z0cAlL9lY4TpHUUQ/t1/DJalNGFVmfttqQ4fge4pSvkttCASU9OKCNdzsj/2WhmSJaJRcDcGjP9EfUEsBAhQDFAAAAAgAAAAhAKYM/DEJAAAABwAAAAoAAAAAAAAAAAAAAKSBAAAAAHBvaW50cy5taWRQSwECFAMUAAAACAAAACEAVyyj2nAAAAB5AAAACgAAAAAAAAAAAAAApIExAAAAcG9pbnRzLm1pZlBLBQYAAAAAAgACAHAAAADJAAAAAAA=",
    "base64",
  ));
  const dataset = terrio.openVector(bytes, "points.mif.zip", {});
  assert.deepEqual(dataset.layerNames(), ["points"]);
  const features = dataset.toGeoJSON().features;
  assert.equal(features.length, 1);
  assert.equal(features[0].properties.label, "site");
  assert.deepEqual(features[0].geometry.coordinates, [10, 46]);
  dataset.free();
});

test("MIF requires a header and retains valid empty layers", () => {
  const encode = (text) => new TextEncoder().encode(text);
  for (const text of ["", "hello\n", JSON.stringify({type: "FeatureCollection", features: [{type: "Feature", properties: {}, geometry: {type: "Point", coordinates: [10, 46]}}]}),
    "Data\n", "Version 300\nData\n", "Columns 0\nData\n", "Version 300\nColumns 0\n"]) {
    for (const open of [terrio.open, terrio.openVector]) {
      assert.throws(() => open(encode(text), "x.mif", {}), /MIF:/);
    }
  }
  for (const text of ['Version 300\nColumns 1\nN Integer\nData\n',
    '\ufeffvErSiOn 300\r\ncOlUmNs 1\r\nN Integer\r\ndAtA\r\n']) {
    const dataset = terrio.open(encode(text), "x.mif");
    try {
      assert.deepEqual(dataset.toGeoJSON().features, []);
      assert.equal(dataset.info().layers[0].fields[0].name, "N");
    } finally { dataset.free(); }
  }
});

test("ZIP layer selection uses the member name rather than the archive name", () => {
  const source = terrio.fromGeoJSON({type: "FeatureCollection", features: [{
    type: "Feature", properties: {}, geometry: {type: "Point", coordinates: [1, 2]},
  }]});
  const bytes = source.toBytes("member.shp.zip");
  const selected = terrio.openVector(bytes, "archive.zip", {layers: ["member"]});
  assert.deepEqual(selected.layerNames(), ["member"]);
  assert.throws(() => terrio.openVector(bytes, "archive.zip", {layers: ["archive"]}), /no layer named archive \(layers: member\)/);
  selected.free();
  source.free();
});

test("ZonalReducer gives zonalStats' results for arrays supplied window by window", () => {
  const [width, height, transform] = [300, 200, [0, 0.01, 0, 2, 0, -0.01]];
  const stats = ["count", "mean", "stddev", "median", "quantile_25", "variety"];
  const polygon = (ring) => ({type: "Feature", properties: {}, geometry: {type: "Polygon", coordinates: [ring]}});
  // Inside the grid, a triangle, outside it, partly off it, and no geometry.
  const zones = {type: "FeatureCollection", features: [
    polygon([[0.5, 0.5], [1.5, 0.5], [1.5, 1.5], [0.5, 1.5], [0.5, 0.5]]),
    polygon([[0.2, 0.2], [2.8, 0.4], [1.1, 1.9], [0.2, 0.2]]),
    polygon([[10, 0], [11, 0], [11, 1], [10, 1], [10, 0]]),
    polygon([[2.5, 0.5], [3.5, 0.5], [3.5, 1.5], [2.5, 1.5], [2.5, 0.5]]),
    {type: "Feature", properties: {}, geometry: null},
  ]};
  let seed = 7;
  const next = () => (seed = (seed * 1103515245 + 12345) % 2147483648) / 2147483648;
  const values = Array.from({length: width * height}, () => (next() < 0.1 ? null : Math.floor(next() * 40)));
  // 8-bit zones of 256 pixels or more are counted in histograms.
  const types = [[Uint8Array, 0], [Int8Array, 0], [Uint16Array, 0], [Uint16Array, undefined], [Int16Array, 0], [Float32Array, NaN], [Float64Array, NaN]];
  for (const [Type, nodata] of types) {
    const data = Type.from(values, (v) => (v === null ? (Number.isNaN(nodata) ? NaN : 0) : v));
    const raster = terrio.rasterFromArray(data, width, height, transform, "EPSG:4326", nodata);
    for (const mode of [{}, {allTouched: true}, {fractional: true}]) {
      const label = `${Type.name} nodata=${nodata} ${JSON.stringify(mode)}`;
      const expected = terrio.zonalStats(zones, [raster], {stats, ...mode}).toGeoJSON().features;
      const reducer = new terrio.ZonalReducer(zones, width, height, transform, "EPSG:4326", {stats, ...mode, stripRows: 37});
      assert.equal(reducer.featureCount, 5);
      assert.deepEqual(reducer.stats, stats);
      const stream = reducer.stream(nodata);
      const windows = reducer.windows();
      assert.ok(windows.length > 1, label);
      windows.forEach(([x, y, w, h], i) => {
        const strip = new Type(w * h);
        for (let r = 0; r < h; r++) strip.set(data.subarray((y + r) * width + x, (y + r) * width + x + w), r * w);
        stream.add(i, strip);
      });
      const got = stream.finish();
      assert.deepEqual(Object.keys(got), stats, label);
      for (const stat of stats) {
        const want = expected.map((f) => f.properties[`raster1_b1_${stat}`] ?? NaN);
        assert.deepEqual(Array.from(got[stat]), want, `${label} ${stat}`);
      }
      assert.ok(got.count[0] > 0 && got.count[2] === 0 && Number.isNaN(got.mean[2]), label);
      reducer.free();
      stream.free();
    }
    raster.free();
  }
});

test("ZonalReducer and ZonalStream reject bad input", () => {
  const transform = [0, 0.01, 0, 2, 0, -0.01];
  const zone = {type: "Polygon", coordinates: [[[0.5, 0.5], [1.5, 0.5], [1.5, 1.5], [0.5, 1.5], [0.5, 0.5]]]};
  const reducer = new terrio.ZonalReducer(zone, 300, 200, transform, "EPSG:4326", {stats: ["count"], stripRows: 37});
  assert.deepEqual(new terrio.ZonalReducer(zone, 300, 200, transform, "EPSG:4326", {stats: ["STD", "majority"]}).stats, ["stddev", "mode"]);
  const [[, , w, h], [, , w1, h1]] = reducer.windows();
  const stream = reducer.stream();
  assert.throws(() => stream.add(0, new Float64Array(w * h + 1)), /pixels, expected/);
  assert.throws(() => stream.add(1, new Float64Array(w1 * h1)), /expected window 0/);
  stream.add(0, new Float64Array(w * h));
  assert.throws(() => reducer.stream().finish(), /windows/);
  // A finish with windows missing keeps the stream: add them, then finish.
  const early = reducer.stream();
  const all = reducer.windows();
  early.add(0, new Float64Array(w * h).fill(1));
  assert.throws(() => early.finish(), new RegExp(`missing windows, 1 of ${all.length} added`));
  for (const [i, [, , ww, hh]] of all.entries()) if (i > 0) early.add(i, new Float64Array(ww * hh).fill(1));
  assert.ok(early.finish().count[0] > 0);
  // Weighted statistics take each window's weights: 1 everywhere gives the mean, and weights
  // of another length are refused.
  const weighted = new terrio.ZonalReducer(zone, 300, 200, transform, "EPSG:4326", {stats: ["weighted_mean", "mean"]});
  const ws = weighted.stream();
  assert.throws(() => ws.add(0, new Float64Array(w * h)), /need the window's weights/);
  assert.throws(() => ws.addWeighted(0, new Float64Array(w * h), new Float64Array(3)), /weights for/);
  for (const [i, [, , ww, hh]] of weighted.windows().entries()) ws.addWeighted(i, new Float64Array(ww * hh).map((_, k) => k % 7), new Float32Array(ww * hh).fill(1));
  const means = ws.finish();
  assert.ok(Math.abs(means.weighted_mean[0] - means.mean[0]) < 1e-12 && means.mean[0] > 0);
  for (const [options, message] of [[{stats: ["nope"]}, /unknown zonal statistic/], [{stats: []}, /at least one/], [{nope: 1}, /unknown field/]]) {
    assert.throws(() => new terrio.ZonalReducer(zone, 300, 200, transform, "EPSG:4326", options), message);
  }
  assert.throws(() => new terrio.ZonalReducer(zone, 0, 200, transform, "EPSG:4326"), /must have pixels/);
  for (const [width, height] of [[-1, 200], [300.5, 200], [300, 2 ** 32]]) {
    assert.throws(() => new terrio.ZonalReducer(zone, width, height, transform, "EPSG:4326"), /must be a whole number/);
  }
  for (const window of [-1, 0.5]) assert.throws(() => stream.add(window, new Float64Array(w * h)), /window must be a whole number/);
  assert.throws(() => new terrio.ZonalReducer(zone, 300, 200, [0, 0.01, 0], "EPSG:4326"), /6 numbers/);
  const done = reducer.stream();
  for (const [i, [, , ww, hh]] of reducer.windows().entries()) done.add(i, new Uint8Array(ww * hh));
  done.finish();
  assert.throws(() => done.finish(), /the stream is finished/);
  assert.throws(() => done.add(0, new Uint8Array(w * h)), /the stream is finished/);
  reducer.free();
  // A dataset of two layers needs the layer option.
  const a = terrio.fromGeoJSON({type: "FeatureCollection", features: [{type: "Feature", properties: {}, geometry: zone}]}, "a", "EPSG:4326");
  const b = terrio.fromGeoJSON({type: "FeatureCollection", features: [{type: "Feature", properties: {}, geometry: zone}, {type: "Feature", properties: {}, geometry: zone}]}, "b", "EPSG:4326");
  const both = terrio.concat([a, b], {mode: "stack"});
  const names = both.layerNames();
  assert.equal(names.length, 2);
  assert.throws(() => new terrio.ZonalReducer(both, 300, 200, transform, "EPSG:4326"), /must have one layer, or name one with the layer option \(they have 2\)/);
  assert.equal(new terrio.ZonalReducer(both, 300, 200, transform, "EPSG:4326", {layer: names[1]}).featureCount, 2);
  assert.throws(() => new terrio.ZonalReducer(both, 300, 200, transform, "EPSG:4326", {layer: "missing"}), /no layer named missing \(layers: /);
  // A file of one layer also answers to its file name, as readers have it.
  const named = new TextEncoder().encode(JSON.stringify({type: "FeatureCollection", name: "fields", features: [{type: "Feature", properties: {}, geometry: zone}]}));
  for (const layer of ["fields", "map"]) {
    assert.equal(new terrio.ZonalReducer({bytes: named, filename: "map.geojson"}, 300, 200, transform, "EPSG:4326", {layer}).featureCount, 1);
  }
  // The zones have a CRS and the grid has none.
  assert.throws(() => new terrio.ZonalReducer(a, 300, 200, transform, undefined), /both declare a CRS/);
});


test("vsi: listUrl refuses invalid depth before fetching", async () => {
  for (const depth of ["2", Infinity, NaN, -1, 0.5]) {
    let fetched = false;
    await assert.rejects(terrio.listUrl("s3://bucket/dir", {
      depth,
      fetch: async () => { fetched = true; throw new Error("unexpected fetch"); },
    }), /depth must be a non-negative integer/);
    assert.equal(fetched, false);
  }
});

test("JP2 bytes retain BGR definitions and stored component order", { skip: needs("jp2") }, () => {
  const width = 64, height = 48, count = width * height;
  const values = Uint8Array.from({ length: count * 3 }, (_, i) => 11 + 31 * Math.floor(i / count) + i % 7);
  const seed = terrio.rasterFromArray(values, width, height, [0, 1, 0, height, 0, -1]);
  const bytes = Buffer.from(seed.toBytes("seed.jp2"));
  seed.free();
  const boxes = (buffer) => {
    const result = [];
    for (let pos = 0; pos < buffer.length;) {
      const size = buffer.readUInt32BE(pos);
      assert.ok(size >= 8 && pos + size <= buffer.length);
      result.push([buffer.toString("ascii", pos + 4, pos + 8), buffer.subarray(pos + 8, pos + size)]);
      pos += size;
    }
    return result;
  };
  const box = (type, payload) => {
    const header = Buffer.alloc(8);
    header.writeUInt32BE(payload.length + 8);
    header.write(type, 4);
    return Buffer.concat([header, payload]);
  };
  const definitions = Buffer.alloc(20);
  definitions.writeUInt16BE(3);
  for (let i = 0; i < 3; i++) {
    definitions.writeUInt16BE(i, 2 + i * 6);
    definitions.writeUInt16BE(0, 4 + i * 6);
    definitions.writeUInt16BE(3 - i, 6 + i * 6);
  }
  const encoded = Buffer.concat(boxes(bytes).map(([type, payload]) => box(type,
    type === "jp2h"
      ? Buffer.concat([...boxes(payload).filter(([t]) => t !== "cdef").map(([t, p]) => box(t, p)), box("cdef", definitions)])
      : payload)));
  const source = terrio.open(encoded, "BGR.jp2");
  for (let band = 1; band <= 3; band++) {
    assert.deepEqual([...source.readBand(band)], [...values.subarray((band - 1) * count, band * count)]);
  }
  const output = Buffer.from(source.toBytes("BGR.jp2"));
  const header = boxes(output).find(([type]) => type === "jp2h")[1];
  assert.deepEqual(boxes(header).find(([type]) => type === "cdef")[1], definitions);
  const again = terrio.open(output, "BGR.jp2");
  for (let band = 1; band <= 3; band++) {
    assert.deepEqual([...again.readBand(band)], [...values.subarray((band - 1) * count, band * count)]);
  }
  again.free();
  source.free();
});

test("warp aligned tiles retain whole-grid values with either kernel version", () => {
  const values = Float64Array.from({ length: 256 * 256 }, (_, i) => {
    const x = i % 256, y = Math.floor(i / 256);
    return x > 70 && x < 130 && y > 40 && y < 180
      ? NaN : 500 + 300 * Math.sin(x / 37) * Math.cos(y / 53);
  });
  const source = terrio.rasterFromArray(values, 256, 256,
    [447000, 10, 0, 6022000, 0, -10], "EPSG:32633", NaN);
  for (const kernelVersion of ["3.12", "3.13"]) {
    for (const et of [0, 0.125]) {
      for (const resampling of ["near", "bilinear", "cubic", "cubicspline", "lanczos",
        "average", "rms", "mode", "min", "max", "med", "q1", "q3", "sum"]) {
        const options = { tSrs: "EPSG:3857", tr: [38, 38], ot: "Float64",
          dstNodata: NaN, resampling, kernelVersion, et };
        const whole = terrio.warp(source, options);
        const expected = whole.readBand(1), gt = whole.transform;
        const xs = [0, Math.floor(whole.width / 3), whole.width];
        const ys = [0, Math.floor(whole.height / 3), whole.height];
        for (let yi = 0; yi < 2; yi++) for (let xi = 0; xi < 2; xi++) {
          const [x0, x1] = xs.slice(xi, xi + 2), [y0, y1] = ys.slice(yi, yi + 2);
          const tile = terrio.warp(source, { ...options, te: [gt[0] + x0 * gt[1],
            gt[3] + y1 * gt[5], gt[0] + x1 * gt[1], gt[3] + y0 * gt[5]] });
          assert.deepEqual([tile.width, tile.height], [x1 - x0, y1 - y0]);
          const actual = tile.readBand(1);
          for (let y = y0; y < y1; y++) for (let x = x0; x < x1; x++) {
            const a = actual[(y-y0) * tile.width + x-x0], b = expected[y * whole.width + x];
            assert.equal(Number.isNaN(a), Number.isNaN(b));
            if (!Number.isNaN(b)) assert.ok(Math.abs(a-b) <= 1e-7,
              `${kernelVersion} ${resampling} et=${et} at ${x},${y}: ${a} != ${b}`);
          }
          tile.free();
        }
        const explicit = terrio.warp(source, { ...options, gridInvariant: true });
        assert.deepEqual(explicit.readBand(1), expected);
        explicit.free();
        whole.free();
      }
    }
  }
  source.free();
});


test("coarse geographic warp footprints survive exact and approximate transforms", () => {
  const values = Float64Array.from({ length: 360 * 4 }, (_, i) => i % 360 < 60 || i % 360 >= 300 ? 1000 : 0);
  for (const crs of ["EPSG:4326", "EPSG:4269"]) {
    const source = terrio.rasterFromArray(values, 360, 4, [-180, 1, 0, 2, 0, -1], crs);
    for (const kernelVersion of ["3.12", "3.13"]) for (const et of [0, 0.125]) {
      for (const right of [120, 180]) {
        const width = right + 180;
        let total = 0, weight = 0;
        for (let x = 0; x < 360; x++) {
          const w = [-360, 0, 360].reduce((sum, shift) =>
            sum + Math.max(0, 1 - Math.abs(x + 0.5 + shift - width / 2) / width), 0);
          total += values[x] * w; weight += w;
        }
        const result = terrio.warp(source, { tSrs: "EPSG:4326", te: [-180, -2, right, 2], ts: [1, 2],
          resampling: "bilinear", ot: "Float64", kernelVersion, et, gridInvariant: true });
        for (const v of result.readBand(1)) assert.ok(Math.abs(v - total / weight) < 1e-9, `${crs} ${kernelVersion} et=${et}: ${v}`);
        result.free();
      }
      const projected = terrio.warp(source, { tSrs: "EPSG:3857", te: [-20037508.342789244, -200000, 20037508.342789244, 200000],
        ts: [1, 2], resampling: "bilinear", ot: "Float64", kernelVersion, et, gridInvariant: true });
      for (const v of projected.readBand(1)) assert.ok(Math.abs(v - 1000 / 3) < 1e-9, `${crs} projected et=${et}: ${v}`);
      projected.free();
    }
    source.free();
  }
});

test("default Deflate retains long matches across categorical runs", () => {
  for (const [columns, rows] of [[64, 64], [37, 53], [37, 512]]) {
    const values = new Uint8Array(512 * 512).map((_, i) =>
      (Math.floor((i % 512) / columns) + Math.floor(Math.floor(i / 512) / rows)) % 10);
    const src = terrio.rasterFromArray(values, 512, 512, [500000, 10, 0, 5800000, 0, -10], "EPSG:32633");
    const bytes = src.toBytes("classes.tif", { compress: "DEFLATE", tileSize: 512 });
    assert.ok(bytes.length <= 3000, `${columns}x${rows}: ${bytes.length} bytes`);
    const back = terrio.open(bytes, "classes.tif");
    assert.deepEqual(back.readBand(1), src.readBand(1));
    assert.deepEqual([...back.transform], [...src.transform]);
    assert.equal(back.crs, src.crs);
  }
});


test("JP2 byte copies preserve either grayscale Y component", { skip: needs("jp2") }, () => {
  const boxes = (raw) => {
    const found = [];
    for (let p = 0; p < raw.length;) {
      const n = raw.readUInt32BE(p);
      assert.ok(n >= 8 && p + n <= raw.length);
      found.push([raw.toString("ascii", p + 4, p + 8), raw.subarray(p + 8, p + n)]);
      p += n;
    }
    return found;
  };
  const box = (kind, payload) => {
    const header = Buffer.alloc(8);
    header.writeUInt32BE(8 + payload.length);
    header.write(kind, 4);
    return Buffer.concat([header, payload]);
  };
  const values = Uint8Array.from({ length: 32 * 24 * 2 }, (_, i) => 11 + 31 * Math.floor(i / (32 * 24)) + i % 7);
  const seed = terrio.rasterFromArray(values, 32, 24, [0, 1, 0, 24, 0, -1]);
  const original = Buffer.from(seed.toBytes("seed.jp2"));
  seed.free();
  for (const yBand of [0, 1]) {
    const definitions = Buffer.alloc(14);
    definitions.writeUInt16BE(2);
    for (let band = 0; band < 2; band++) {
      definitions.writeUInt16BE(band, 2 + 6 * band);
      definitions.writeUInt16BE(band === yBand ? 0 : 65535, 4 + 6 * band);
      definitions.writeUInt16BE(band === yBand ? 1 : 65535, 6 + 6 * band);
    }
    const raw = Buffer.concat(boxes(original).map(([kind, data]) => box(kind,
      kind === "jp2h"
        ? Buffer.concat([...boxes(data).filter(([k]) => k !== "cdef").map(([k, p]) => box(k, p)), box("cdef", definitions)])
        : data)));
    const source = terrio.open(raw, "gray.jp2");
    const bytes = Buffer.from(source.toBytes("copy.jp2"));
    const header = boxes(bytes).find(([k]) => k === "jp2h")[1];
    assert.deepEqual(boxes(header).find(([k]) => k === "cdef")[1], definitions);
    const copy = terrio.open(bytes, "copy.jp2");
    for (let band = 1; band <= 2; band++) {
      assert.deepEqual([...copy.readBand(band)], [...values.subarray((band - 1) * 32 * 24, band * 32 * 24)]);
    }
    copy.free();
    source.free();
  }
});


test("JPEG 2000 byte exports preserve rotated and south-up affine grids", { skip: needs("jp2") }, () => {
  // Reference: GDAL 3.13.3 accepts the full affine transform in a GeoJP2 TIFF matrix.
  const values = Uint16Array.from({ length: 64 * 48 }, (_, i) => i % 3011);
  for (const transform of [[500000, 10, 2, 4600000, 1, -10], [500000, 10, 0, 4600000, 0, 10]]) {
    const seed = terrio.rasterFromArray(values, 64, 48, [500000, 10, 0, 4600000, 0, -10], "EPSG:32633");
    const tiff = seed.toBytes("source.tif");
    seed.free();
    // Repoint the TIFF to an appended IFD with a ModelTransformation matrix. Existing
    // pixel and CRS offsets remain valid; this supplies an affine source through open().
    const original = new DataView(tiff.buffer, tiff.byteOffset, tiff.byteLength);
    assert.equal(original.getUint32(0, true), 0x002A4949);
    const ifd = original.getUint32(4, true), count = original.getUint16(ifd, true);
    const entries = [];
    for (let i = 0; i < count; i++) {
      const offset = ifd + 2 + 12 * i, tag = original.getUint16(offset, true);
      if (![33550, 33922, 34264].includes(tag)) entries.push(tiff.slice(offset, offset + 12));
    }
    const nextIfd = Math.ceil(tiff.length / 8) * 8;
    const matrixOffset = Math.ceil((nextIfd + 2 + 12 * (entries.length + 1) + 4) / 8) * 8;
    const encoded = new Uint8Array(matrixOffset + 128);
    encoded.set(tiff);
    const view = new DataView(encoded.buffer), entry = new Uint8Array(12), tag = new DataView(entry.buffer);
    tag.setUint16(0, 34264, true); tag.setUint16(2, 12, true);
    tag.setUint32(4, 16, true); tag.setUint32(8, matrixOffset, true);
    entries.push(entry);
    entries.sort((a, b) => new DataView(a.buffer).getUint16(0, true) - new DataView(b.buffer).getUint16(0, true));
    view.setUint32(4, nextIfd, true); view.setUint16(nextIfd, entries.length, true);
    entries.forEach((entry, i) => encoded.set(entry, nextIfd + 2 + 12 * i));
    [transform[1], transform[2], 0, transform[0], transform[4], transform[5], 0, transform[3],
      0, 0, 0, 0, 0, 0, 0, 1].forEach((value, i) => view.setFloat64(matrixOffset + 8 * i, value, true));
    const source = terrio.open(encoded, "affine.tif");
    assert.deepEqual([...source.transform], transform);
    const output = terrio.open(source.toBytes("affine.jp2"), "affine.jp2");
    assert.deepEqual([...output.transform], transform);
    assert.equal(output.crs, "EPSG:32633");
    assert.deepEqual([...output.readBand(1)], [...values]);
    output.free();
    source.free();
  }
});

test("packed cubic translations and memory reads retain the GDAL sample domain", () => {
  // GDAL 3.13.3: a four-bit 8x4 bright stripe, read as 32x4 with CUBIC.
  const row = [0, 0, 0, 15, 15, 0, 0, 0];
  const expectedRow = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 5, 10, 14, 15, 15,
    15, 15, 14, 10, 5, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
  const source = terrio.rasterFromArray(Uint8Array.from(Array(4).fill(row).flat()), 8, 4, [0, 1, 0, 4, 0, -1]);
  const bytes = source.toBytes("packed.tif", { creationOptions: { NBITS: "4" } });
  const opened = terrio.open(bytes, "packed.tif");
  const expected = Array(4).fill(expectedRow).flat();
  assert.deepEqual([...opened.readResampled({ size: [32, 4], resampling: "cubic" })], expected);
  for (const input of [opened, { bytes, filename: "packed.tif" }]) {
    const translated = terrio.translate(input, { outsize: [32, 4], resampling: "cubic" });
    assert.deepEqual([...translated.readBand(1)], expected);
    translated.free();
  }
  opened.free();
  source.free();
});

test("engineering and long vertical WKT roots keep their CRS identity", () => {
  // Independent metadata reference: GDAL 3.13.3; the code PROJ 9.9.0 identifies (`proj_epsg`)
  // where GDAL's root authority has none.
  const reference = JSON.parse(readFileSync(new URL("../../crates/terrio-crs/tests/data/wkt_keywords_reference.json", import.meta.url)));
  for (const c of reference.cases) {
    const epsg = c.proj_epsg ?? c.epsg;
    const actual = terrio.describeCrs(c.wkt);
    assert.equal(actual.epsg, epsg, c.name);
    assert.equal(actual.geocentric, false, c.name);
    assert.equal(actual.wkt, c.wkt, c.name);
    const values = new Uint8Array([1, 2, 3, 4]);
    const raster = terrio.rasterFromArray(values, 2, 2, [0, 1, 0, 2, 0, -1], c.wkt);
    assert.deepEqual(Array.from(raster.readBand(1)), Array.from(values), c.name);
    assert.equal(terrio.describeCrs(raster.crs).epsg, epsg, c.name);
    raster.free();
  }
});

test("FlatGeobuf stored CRS validation discards prose and retains definition forms", () => {
  const custom = "PROJCS[\"custom\",GEOGCS[\"WGS 84\",DATUM[\"WGS_1984\",SPHEROID[\"WGS 84\",6378137,298.257223563]],PRIMEM[\"Greenwich\",0],UNIT[\"degree\",0.0174532925199433]],PROJECTION[\"Transverse_Mercator\"],PARAMETER[\"central_meridian\",15.5],PARAMETER[\"scale_factor\",0.9996],PARAMETER[\"false_easting\",500000],UNIT[\"metre\",1]]";
  const source = terrio.fromGeoJSON({type:"FeatureCollection", features:[{type:"Feature", properties:{id:1}, geometry:{type:"Point",coordinates:[10,46]}}]}, "points", custom);
  try {
    const template = Buffer.from(source.toBytes("points.fgb"));
    const start = template.indexOf(Buffer.from('PROJCS["custom"'));
    assert.ok(start > 4);
    for (const text of ["not a coordinate reference system", 'PROJCS["x"]', 'LOCAL_CS["site grid",UNIT["metre",1]]']) {
      const bytes = Buffer.from(template);
      const replacement = Buffer.from(text);
      assert.ok(replacement.length < bytes.readUInt32LE(start - 4));
      bytes.writeUInt32LE(replacement.length, start - 4);
      replacement.copy(bytes, start);
      bytes[start + replacement.length] = 0;
      terrio.takeWarnings();
      const result = terrio.open(bytes, "points.fgb");
      try {
        const warnings = Array.from(terrio.takeWarnings());
        if (text.startsWith("not ")) {
          assert.ok(result.crs == null);
          assert.equal(warnings.length, 1);
          assert.match(warnings[0], /no CRS definition.*not a coordinate/);
        } else {
          assert.equal(result.crs, text);
          assert.equal(warnings.length, 0);
        }
        assert.deepEqual(result.toGeoJSON().features[0].geometry.coordinates, [10,46]);
      } finally { result.free(); }
    }
  } finally { source.free(); }
});
test("GeoJSON byte exports name ESRI CRSs and refuse unnamed CRS loss", () => {
  for (const definition of ["EPSG:32615", "ESRI:102003", "ESRI:102100", "IAU_2015:49900"]) {
    const source = terrio.fromGeoJSON(SQUARES, "squares", definition);
    try {
      const bytes = source.toBytes("squares.geojson");
      const document = JSON.parse(new TextDecoder().decode(bytes));
      const [authority, code] = definition.split(":");
      assert.equal(document.crs.properties.name, `urn:ogc:def:crs:${authority}::${code}`);
      const back = terrio.open(bytes, "squares.geojson");
      try {
        assert.equal(back.crs, definition);
        assert.deepEqual(back.toGeoJSON().features, source.toGeoJSON().features);
      } finally { back.free(); }
    } finally { source.free(); }
  }
  for (const definition of ['LOCAL_CS["site grid",UNIT["metre",1]]', "+proj=tmerc +datum=WGS84 +lon_0=-93.5 +k=1 +units=m"]) {
    const source = terrio.fromGeoJSON(SQUARES, "squares", definition);
    try {
      assert.throws(() => source.toBytes("squares.geojson"), /GeoJSON cannot name.*RFC7946=YES/);
    } finally { source.free(); }
  }
});
test("chunk windows retain polar meridian edge pixels", () => {
  const values = Uint8Array.from({length: 3600 * 200}, (_, i) => (Math.floor(i / 3600) * 7 + i % 3600) % 250 + 1);
  const source = terrio.rasterFromArray(values, 3600, 200, [-180, 0.1, 0, 90, 0, -0.1], "EPSG:4326");
  try {
    for (const kernelVersion of ["3.12", "3.13"]) {
      for (const resampling of ["near", "average"]) {
        const output = terrio.warp(source, {
          tSrs: "EPSG:3413", te: [-800000, -775000, 0, 25000], ts: [32, 32],
          resampling, gridInvariant: false, kernelVersion, dstNodata: 0,
        });
        try { assert.ok([...output.readBand(1)].every(value => value !== 0)); }
        finally { output.free(); }
      }
    }
  } finally { source.free(); }
});

test("curved coarse footprints retain their centers", () => {
  const values = Float64Array.from({length: 360 * 180}, (_, i) => i % 360 + 0.5 - 180);
  const source = terrio.rasterFromArray(values, 360, 180, [-180, 1, 0, 90, 0, -1], "EPSG:4326");
  const degree = 6371000 * Math.PI / 180;
  try {
    for (const kernelVersion of ["3.12", "3.13"]) for (const gridInvariant of [true, false]) {
      for (const [resampling, expected] of [["min", -171.5], ["max", 15.5]]) {
        const output = terrio.warp(source, {
          tSrs: "+proj=sinu +lon_0=0 +R=6371000 +units=m +no_defs", te: [-3 * degree, 0, 16 * degree, 89 * degree],
          ts: [1, 1], resampling, gridInvariant, kernelVersion, ot: "Float64",
        });
        try { assert.equal(output.readBand(1)[0], expected); }
        finally { output.free(); }
      }
    }
  } finally { source.free(); }
});

test("polar meridian corners keep kernels and sums local", () => {
  const wave = new Float64Array(180 * 360).map((_, i) => 100 * Math.cos((-179.5 + i % 360) * Math.PI / 180));
  const ones = new Float64Array(180 * 360).fill(1);
  const grid = [-180, 1, 0, 90, 0, -1];
  const field = terrio.rasterFromArray(wave, 360, 180, grid, "EPSG:4326");
  const constant = terrio.rasterFromArray(ones, 360, 180, grid, "EPSG:4326");
  try {
    for (const kernelVersion of ["3.12", "3.13"]) {
      for (const gridInvariant of [true, false]) {
        for (const resampling of ["bilinear", "cubic", "sum"]) {
          const output = terrio.warp(resampling === "sum" ? constant : field, {
            tSrs: "EPSG:3413", te: [-1375000, 1325000, -1300000, 1350000], ts: [3, 1],
            resampling, ot: "Float64", dstNodata: -999, et: 0, gridInvariant, kernelVersion,
          });
          try {
            for (const value of output.readBand(1)) {
              assert.ok(resampling === "sum" ? value > 0.1 && value < 0.2 : value < -99.9 && value >= -100.1,
                `${kernelVersion}/${gridInvariant}/${resampling}: ${value}`);
            }
          } finally { output.free(); }
        }
      }
    }
  } finally { field.free(); constant.free(); }
});

test("engineering GeoTIFF and COG bytes retain local CRS definitions", () => {
  const local = 'LOCAL_CS["site grid",LOCAL_DATUM["site",32767],UNIT["metre",1],AXIS["Easting",EAST],AXIS["Northing",NORTH]]';
  const engineering = 'ENGINEERINGCRS["Astra Minas Grid",ENGINEERINGDATUM["Astra Minas"],CS[Cartesian,2],AXIS["northing (X)",north,ORDER[1]],AXIS["westing (Y)",west,ORDER[2]],LENGTHUNIT["metre",1],ID["EPSG",5800]]';
  const values = new Float32Array([1, 2, 3, 4]);
  const transform = [1000, 10, 0, 2000, 0, -10];
  for (const definition of [local, engineering]) {
    const source = terrio.rasterFromArray(values, 2, 2, transform, definition);
    try {
      for (const format of ["GTiff", "COG"]) {
        const back = terrio.open(source.toBytes("site.tif", {format}), "site.tif");
        try {
          assert.equal(back.info().crs?.wkt, definition);
          assert.deepEqual([...back.transform], transform);
          assert.deepEqual([...back.readBand(1)], [...values]);
          assert.throws(() => back.toBytes("warped.tif", {tSrs: "EPSG:4326"}), /coordinate reference system/);
          assert.deepEqual([...back.readBand(1)], [...values]);
        } finally { back.free(); }
      }
    } finally { source.free(); }
  }
});
for (const [extension, feature] of [["jp2", "jp2"], ["gpkg", "sqlite"]]) {
  test(`${extension} bytes retain engineering WKT with an unknown EPSG identifier`, { skip: needs(feature) }, () => {
    const definition = 'ENGINEERINGCRS["site",ENGINEERINGDATUM["site"],CS[Cartesian,2],AXIS["northing",north,ORDER[1]],AXIS["westing",west,ORDER[2]],LENGTHUNIT["metre",1],ID["EPSG",5800]]';
    const values = new Uint8Array([1, 2, 3, 4]);
    const transform = [1000, 10, 0, 2000, 0, -10];
    const source = terrio.rasterFromArray(values, 2, 2, transform, definition);
    try {
      const back = terrio.open(source.toBytes(`site.${extension}`), `site.${extension}`);
      try {
        assert.equal(back.info().crs?.wkt, definition);
        assert.deepEqual([...back.transform], transform);
        assert.deepEqual([...back.readBand(1)], [...values]);
        assert.throws(() => back.toBytes("warped.tif", {tSrs: "EPSG:4326"}), /coordinate reference system/);
      } finally { back.free(); }
    } finally { source.free(); }
  });
}

test("TSV byte output uses tabs and preserves polygon commas", () => {
  const source = terrio.fromGeoJSON(SQUARES, "squares", "EPSG:4326");
  try {
    for (const extension of ["csv", "tsv", "TSV"]) {
      const filename = `squares.${extension}`;
      const bytes = source.toBytes(filename);
      const separator = extension === "csv" ? "," : "\t";
      assert.ok(new TextDecoder().decode(bytes).startsWith(`WKT${separator}name${separator}value\n`));
      const back = terrio.open(bytes, filename);
      try {
        const features = back.toGeoJSON().features;
        assert.equal(features.length, SQUARES.features.length);
        features.forEach((feature, i) => {
          assert.deepEqual(feature.geometry, SQUARES.features[i].geometry);
          assert.equal(feature.properties.name, SQUARES.features[i].properties.name);
          assert.equal(feature.properties.value, SQUARES.features[i].properties.value);
        });
      } finally { back.free(); }
    }
  } finally { source.free(); }
});

test("CSV EWKT with one SRID reads with that EPSG CRS", () => {
  // As terrio's GEOMETRY=AS_EWKT writes it; different SRIDs leave the CRS unset.
  const read = (text) => terrio.open(new TextEncoder().encode(text), "parcels.csv");
  const one = read('WKT,id\n"SRID=2180;POLYGON ((500000 300000,500100 300000,500100 300100,500000 300000))",1\n,2\n');
  try {
    assert.equal(one.crs, "EPSG:2180");
    const features = one.toGeoJSON().features;
    assert.equal(features.length, 2);
    assert.equal(features[0].geometry.type, "Polygon");
    assert.equal(features[1].geometry, null);
  } finally { one.free(); }
  const mixed = read("WKT,id\nSRID=2180;POINT (19 52),1\nSRID=4326;POINT (19 52),2\n");
  try {
    assert.ok(!mixed.crs, mixed.crs);
  } finally { mixed.free(); }
});

test("CSV WKT geometry precedes coordinate-named attributes", () => {
  const geometries = [
    {type: "Point", coordinates: [10, 46]},
    {type: "LineString", coordinates: [[10, 46], [11, 47]]},
    {type: "Polygon", coordinates: [[[0, 0], [2, 0], [2, 2], [0, 2], [0, 0]]]},
  ];
  const source = terrio.fromGeoJSON({type: "FeatureCollection", features: geometries.map(geometry => ({
    type: "Feature", properties: {lon: 650000.5, lat: 5100000.25, __terrio_wkt: "attribute"}, geometry,
  }))});
  try {
    for (const extension of ["csv", "tsv"]) {
      const bytes = source.toBytes(`features.${extension}`);
      const restored = terrio.open(bytes, `features.${extension}`);
      try {
        const features = restored.toGeoJSON().features;
        assert.deepEqual(features.map(feature => feature.geometry), geometries);
        for (const feature of features) {
          assert.equal(feature.properties.lon, 650000.5);
          assert.equal(feature.properties.lat, 5100000.25);
          assert.equal(feature.properties.__terrio_wkt, "attribute");
        }
      } finally { restored.free(); }
    }
  } finally { source.free(); }
});

test("CSV explicit WKT selection overrides inferred coordinate pairs", () => {
  const bytes = new TextEncoder().encode('shape,lon,lat\n"LINESTRING (10 46,11 47)",650000.5,5100000.25\n');
  const source = terrio.openVector(bytes, "selected.csv", {openOptions: {GEOM_POSSIBLE_NAMES: "shape"}});
  try {
    assert.deepEqual(source.toGeoJSON().features[0].geometry, {type: "LineString", coordinates: [[10, 46], [11, 47]]});
  } finally { source.free(); }
});

test("CSV column collisions preserve attributes and geometry", () => {
  for (const [text, coordinates] of [
    ["X_2,Y_2\n10,46\n", null],
    ["x_2,y_2,x,y\n80,81,10,46\n", [10, 46]],
    ["X,Y,Z_2\n10,46,99\n", [10, 46]],
    ["WKT,X_2,Y_2\nPOINT (10 46),tag,other\n", [10, 46]],
  ]) {
    const input = terrio.open(new TextEncoder().encode(text), "measurements.csv");
    try {
      const geometry = input.toGeoJSON().features[0].geometry;
      assert.deepEqual(geometry?.coordinates ?? null, coordinates);
    } finally { input.free(); }
  }
  for (const [extension, separator] of [["csv", ","], ["tsv", "\t"]]) {
    const bytes = new TextEncoder().encode(`a${separator}a${separator}b\n1${separator}2${separator}3\n`);
    const input = terrio.open(bytes, `repeated.${extension}`);
    assert.deepEqual(input.toGeoJSON().features[0].properties, {a: 1, a_2: 2, b: 3});
    input.free();
    const source = terrio.fromGeoJSON({type: "FeatureCollection", features: [{
      type: "Feature", properties: {WKT: "attribute", WKT_2: "reserved", id: 7},
      geometry: {type: "Point", coordinates: [10, 46]},
    }]});
    const output = source.toBytes(`points.${extension}`);
    const header = new TextDecoder().decode(output).split("\n")[0].split(separator);
    assert.equal(new Set(header).size, header.length);
    assert.equal(header[0], "__terrio_wkt");
    const restored = terrio.open(output, `points.${extension}`);
    const feature = restored.toGeoJSON().features[0];
    assert.equal(feature.properties.WKT, "attribute");
    assert.equal(feature.properties.WKT_2, "reserved");
    assert.equal(feature.properties.id, 7);
    assert.deepEqual(feature.geometry.coordinates, [10, 46]);
    restored.free(); source.free();
  }
});

test("unresolvable vector CRS names refuse JSON writes and warn for GML", () => {
  const definition = 'LOCAL_CS["Astra Minas Grid",LOCAL_DATUM["Astra Minas",32767],UNIT["metre",1],AXIS["X",NORTH],AXIS["Y",WEST],AUTHORITY["EPSG","5800"]]';
  const source = terrio.fromGeoJSON(SQUARES, "squares", definition);
  try {
    for (const extension of ["geojson", "topojson"]) {
      assert.throws(() => source.toBytes(`squares.${extension}`), /cannot name this layer's CRS/);
    }
    terrio.takeWarnings();
    const bytes = source.toBytes("squares.gml");
    assert.ok(Array.from(terrio.takeWarnings()).some(w => w.includes("writes unresolved srsName 'EPSG:5800'")));
    const back = terrio.open(bytes, "squares.gml");
    try {
      assert.equal(back.crs, undefined);
      assert.deepEqual(back.toGeoJSON().features.map(f => f.geometry), source.toGeoJSON().features.map(f => f.geometry));
      assert.ok(Array.from(terrio.takeWarnings()).some(w => w.includes("cannot be resolved")));
    } finally { back.free(); }
  } finally { source.free(); }
});

test("TopoJSON CRS names and JSON reader defaults preserve coordinate meaning", () => {
  for (const definition of ["EPSG:32615", "ESRI:102003", "IAU_2015:49900"]) {
    const source = terrio.fromGeoJSON(SQUARES, "squares", definition);
    try {
      const bytes = source.toBytes("squares.topojson");
      const [authority, code] = definition.split(":");
      assert.equal(JSON.parse(new TextDecoder().decode(bytes)).crs.properties.name, `urn:ogc:def:crs:${authority}::${code}`);
      const back = terrio.open(bytes, "squares.topojson");
      try {
        assert.equal(back.crs, definition);
        assert.deepEqual(back.toGeoJSON().features.map(f => f.geometry), source.toGeoJSON().features.map(f => f.geometry));
      } finally { back.free(); }
    } finally { source.free(); }
  }
  const source = terrio.fromGeoJSON(SQUARES, "squares", 'LOCAL_CS["site grid",UNIT["metre",1]]');
  try { assert.throws(() => source.toBytes("squares.topojson"), /TopoJSON cannot name/); }
  finally { source.free(); }
  const topology = {type: "Topology", arcs: [], objects: {points: {type: "Point", coordinates: [5000, 5000]}}};
  const encode = document => new TextEncoder().encode(JSON.stringify(document));
  const unknown = terrio.open(encode(topology), "points.topojson");
  try { assert.equal(unknown.crs, undefined); }
  finally { unknown.free(); }
  for (const [extension, document] of [["topojson", topology], ["geojson", SQUARES]]) {
    for (const name of ["urn:ogc:def:crs:EPSG::5800", "urn:ogc:def:crs:FOO::1", "not a crs"]) {
      assert.throws(() => terrio.open(encode({...document, crs: {type: "name", properties: {name}}}), `points.${extension}`), /cannot resolve crs member/);
    }
  }
});

test("hyperspectral SpectralCube opens, selects wavelengths, extracts profiles, and exports", (t) => {
  const tif = terrio.rasterFromArray(
    Float32Array.from({ length: 23 * 2 * 2 }, (_, i) => i + 1),
    2,
    2,
    [500000, 5, 0, 4100000, 0, -5],
    "EPSG:32610",
  ).toBytes("wyvern_dragonette-001_scene.tif");
  if (needs("hyperspectral")) {
    assert.throws(
      () => terrio.openHyperspectral(tif, "wyvern_dragonette-001_scene.tif"),
      /without the `hyperspectral` feature/,
    );
    return;
  }
  const cube = terrio.openHyperspectral(tif, "wyvern_dragonette-001_scene.tif");
  try {
    assert.equal(cube.sensor, "wyvern");
    assert.ok(cube.shape instanceof Uint32Array);
    assert.deepEqual([...cube.shape], [23, 2, 2]);
    assert.equal(cube.wavelengthsNm.length, 23);
    const picked = cube.selectBandIndices([0, 2]);
    try {
      assert.deepEqual([...picked.shape], [2, 2, 2]);
      assert.deepEqual([...picked.wavelengthsNm], [cube.wavelengthsNm[0], cube.wavelengthsNm[2]]);
    } finally {
      picked.free();
    }
    const sub = cube.selectWavelengths([500, 650], "nearest");
    try {
      assert.deepEqual([...sub.shape], [2, 2, 2]);
      const data = sub.read();
      assert.ok(data instanceof Float32Array);
      assert.equal(data.length, 8);
      const prof = sub.extractPixel(0, 0);
      assert.equal(prof.values.length, 2);
      const ncBytes = sub.toNetcdfBytes();
      assert.ok(ncBytes.length > 0);
      const tifBytes = sub.toGeotiffBytes();
      assert.ok(tifBytes.length > 0);
    } finally {
      sub.free();
    }
  } finally {
    cube.free();
  }
});

test("repeated closing vertices survive GeoJSON, FlatGeobuf, and GeoPackage writes", () => {
  const a = [0, 0, 0], b = [1, 0, 0], c = [1, 1, 0];
  const rings = [[a, b, c, a, a], [a, b, a, a], [a, a, a], [a, b, c, c, a]];
  const source = terrio.fromGeoJSON({
    type: "FeatureCollection",
    features: rings.map((ring, id) => ({
      type: "Feature", properties: {id}, geometry: {type: "Polygon", coordinates: [ring]},
    })),
  }, "duplicates", "EPSG:3011");
  try {
    for (const ext of ["geojson", "fgb", "gpkg"]) {
      const reopened = terrio.open(source.toBytes(`duplicates.${ext}`), `duplicates.${ext}`);
      try {
        for (const feature of reopened.toGeoJSON().features) {
          assert.deepEqual(feature.geometry.coordinates[0], rings[feature.properties.id]);
        }
      } finally {
        reopened.free();
      }
    }
  } finally {
    source.free();
  }
});

test("3D rings with a vertical closing edge stay closed across GeoJSON, FlatGeobuf, and GeoPackage", () => {
  const ring = [[0, 0, 1], [1, 1, 1], [0, 0, 0], [0, 0, 1]];
  const source = terrio.fromGeoJSON({
    type: "FeatureCollection",
    features: [{
      type: "Feature",
      properties: {id: 1},
      geometry: {type: "Polygon", coordinates: [ring]},
    }],
  }, "vertical", "EPSG:3011");
  try {
    assert.deepEqual(source.toGeoJSON().features[0].geometry.coordinates[0], ring);
    for (const ext of ["geojson", "fgb", "gpkg"]) {
      const bytes = source.toBytes(`vertical.${ext}`);
      if (ext === "geojson") {
        const raw = JSON.parse(new TextDecoder().decode(bytes));
        assert.deepEqual(raw.features[0].geometry.coordinates[0], ring);
      }
      const reopened = terrio.open(bytes, `vertical.${ext}`);
      try {
        assert.deepEqual(reopened.toGeoJSON().features[0].geometry.coordinates[0], ring);
      } finally {
        reopened.free();
      }
    }
  } finally {
    source.free();
  }
});

test("importInterlisGpkg keeps relations", { skip: needs("sqlite") }, () => {
  const xtf = new TextEncoder().encode(
    '<TRANSFER xmlns="http://www.interlis.ch/INTERLIS2.3"><DATASECTION><M.T BID="b">' +
      '<M.T.Person TID="p"/><M.T.Parcel TID="a"><Owner REF="p"/></M.T.Parcel>' +
      "</M.T></DATASECTION></TRANSFER>",
  );
  const { data, report } = terrio.importInterlisGpkg(xtf);
  assert.equal(report.relations, 1);
  assert.ok(terrio.validateGpkg(data).valid);
});

test("importInterlisGpkg types the columns with models", { skip: needs("sqlite") }, () => {
  const enc = (t) => new TextEncoder().encode(t);
  const xtf = enc(
    '<TRANSFER xmlns="http://www.interlis.ch/INTERLIS2.3"><DATASECTION><M.T BID="b">' +
      '<M.T.A TID="1"><N>7</N></M.T.A><M.T.A TID="2"><N>x</N></M.T.A>' +
      "</M.T></DATASECTION></TRANSFER>",
  );
  const model = enc(
    'INTERLIS 2.3;\nMODEL M (en) AT "u" VERSION "1" =\n TOPIC T = CLASS A = N : 0 .. 99; END A; END T;\nEND M.\n',
  );
  const { report } = terrio.importInterlisGpkg(xtf, undefined, { "m.ili": model });
  assert.equal(report.text_columns[0].column, "N");
  assert.equal(report.text_columns[0].example, "x");
});

test("importInterlisGpkg writes the layout of ili2gpkg", { skip: needs("sqlite") }, () => {
  const enc = (t) => new TextEncoder().encode(t);
  const xtf = enc(
    '<TRANSFER xmlns="http://www.interlis.ch/INTERLIS2.3"><HEADERSECTION VERSION="2.3" SENDER="s">' +
      '<MODELS><MODEL NAME="M" VERSION="1" URI="u"/></MODELS></HEADERSECTION>' +
      '<DATASECTION><M.T BID="b"/></DATASECTION></TRANSFER>',
  );
  const model = enc(
    'INTERLIS 2.3;\nMODEL M (en) AT "u" VERSION "1" =\n TOPIC T =\n /** Las cajas */\n !!@ ili2db.dispName="Caja"\n CLASS C = Nota : TEXT*20; Calc (TRANSIENT) : TEXT := Nota; UNIQUE Nota; END C; END T;\nEND M.\n',
  );
  const { data, report } = terrio.importInterlisGpkg(xtf, undefined, { "m.ili": model }, true);
  assert.equal(report.tables, 1);
  // Not checked with validateGpkg: the files of ili2gpkg do not pass it either.
  const rows = (name) => {
    const ds = terrio.openVector(data, "a.gpkg", { layers: [name] });
    const found = ds.toGeoJSON().features.map((f) => f.properties);
    ds.free();
    return found;
  };
  assert.deepEqual(rows("T_ILI2DB_CLASSNAME"), [{ IliName: "M.T.C", SqlName: "t_c" }]);
  assert.ok(rows("T_ILI2DB_TABLE_PROP").some((r) => r.setting === "Caja"));
  // The comment is in the text of the model and, as the description of the table, in gpkg_contents.
  assert.equal(new TextDecoder().decode(data).split("Las cajas").length - 1, 2);
  assert.equal(rows("T_ILI2DB_MODEL")[0].content, new TextDecoder().decode(model));
});

test("Geometry parses, formats, converts, and reprojects GML, JSON-FG, and EWKB", () => {
  const handles = [];
  const track = (g) => {
    handles.push(g);
    return g;
  };
  try {
    const circle = track(terrio.Geometry.fromWkt("CIRCULARSTRING (0 0, 2 0, 0 0)"));
    assert.equal(circle.geometryType, "CircularString");
    assert.equal(circle.isCurved, true);
    assert.equal(circle.hasArcs, true);
    assert.equal(circle.isEmpty, false);
    assert.equal(circle.hasZ, false);
    assert.equal(circle.hasM, false);
    assert.equal(circle.bounds.length, 4);
    assert.ok(Math.abs(circle.bounds[1] - -1) < 1e-9);
    assert.ok(Math.abs(circle.bounds[3] - 1) < 1e-9);

    const circleXml = circle.toGml({ gmlId: "c1" });
    assert.equal(
      circleXml,
      '<gml:Curve gml:id="c1"><gml:segments><gml:Circle><gml:posList>0 0 1 1 2 0</gml:posList></gml:Circle></gml:segments></gml:Curve>',
    );
    const fromGml = track(terrio.Geometry.fromGml(circleXml));
    assert.equal(fromGml.geometryType, "CircularString");

    const jsonfg = circle.toJsonfg();
    assert.equal(JSON.parse(jsonfg).type, "CircularString");
    const fromJsonfg = track(terrio.Geometry.fromGeojson(jsonfg));
    assert.equal(fromJsonfg.geometryType, "CircularString");
    const linearJson = JSON.parse(circle.toGeojson({ allowCurve: false }));
    assert.equal(linearJson.type, "LineString");
    assert.ok(linearJson.coordinates.length > 4);

    const ewkb = circle.toEwkb(25832);
    assert.equal(terrio.Geometry.ewkbSrid(ewkb), 25832);
    assert.equal(terrio.Geometry.ewkbSrid(circle.toWkb()), undefined);
    const fromEwkb = track(terrio.Geometry.fromWkb(ewkb));
    assert.equal(fromEwkb.toWkt(), circle.toWkt());

    const multi = track(circle.toMulti());
    assert.equal(multi.geometryType, "MultiCurve");
    const single = track(multi.toSingle());
    assert.equal(single.geometryType, "CircularString");
    const linear = track(circle.toLinear(15));
    assert.equal(linear.geometryType, "LineString");
    assert.equal(linear.isCurved, false);
    assert.equal(linear.hasArcs, false);
    const recurved = track(linear.toCurve());
    assert.equal(recurved.geometryType, "CompoundCurve");
    assert.equal(recurved.isCurved, true);
    assert.equal(recurved.hasArcs, false);

    const unclosedCp = track(
      terrio.Geometry.fromWkt("CURVEPOLYGON (COMPOUNDCURVE ((0 0, 1 0, 1 1, 0 1)))"),
    );
    assert.equal(unclosedCp.isCurved, true);
    assert.equal(unclosedCp.hasArcs, false);
    const forcedUnclosed = track(unclosedCp.forceTo("Polygon"));
    assert.equal(forcedUnclosed.geometryType, "CurvePolygon");

    const pt = track(terrio.Geometry.fromWkt("POINT M (1 2 9)"));
    assert.equal(pt.hasM, true);
    const mpz = track(pt.forceTo("MultiPointZ"));
    assert.equal(mpz.geometryType, "MultiPoint");
    assert.equal(mpz.hasZ, true);

    const utm = track(terrio.Geometry.fromWkt("POINT (500000 5700000)"));
    const wgs = track(utm.reproject("EPSG:32632", "EPSG:4326"));
    const back = track(wgs.reproject("EPSG:4326", "EPSG:32632"));
    assert.ok(Math.abs(back.bounds[0] - 500000) < 1e-6);
    assert.ok(Math.abs(back.bounds[1] - 5700000) < 1e-6);

    const unclosed =
      '<gml:Polygon xmlns:gml="http://www.opengis.net/gml/3.2">' +
      "<gml:exterior><gml:LinearRing><gml:posList>0 0 1 0 1 1 0 1</gml:posList></gml:LinearRing></gml:exterior>" +
      "</gml:Polygon>";
    assert.throws(
      () => terrio.Geometry.fromGml(unclosed, { acceptUnclosedRing: false }),
      /non-closed ring/,
    );
    assert.throws(() => circle.toLinear(0), /positive finite/);
  } finally {
    for (const g of handles) {
      g.free();
    }
  }
});
