// Tests of terrio-js/zarr, the Zarr-only module (js/zarr): build it with
// `wasm-pack build js/zarr --target nodejs --out-dir ../pkg-node/zarr --out-name terrio --no-pack`,
// then run `node --test js/tests/zarr.test.mjs` (TERRIO_JS_ZARR_PKG names another build).
import assert from "node:assert/strict";
import { createServer } from "node:http";
import { cpSync, mkdtempSync, mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { createRequire } from "node:module";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";

const require = createRequire(import.meta.url);
const pkg = require.resolve(process.env.TERRIO_JS_ZARR_PKG ?? "../pkg-node/zarr/terrio.js");
const zarr = require(pkg);

test("terrio-js/zarr leaves the CRS engine out", () => {
  // A name of the EPSG database, 5 MB that one call of the engine links into the module.
  assert.ok(!readFileSync(pkg.replace(/\.js$/, "_bg.wasm")).includes("Kertau"));
});

/// A Zarr v3 store of one array `a`, 2 x 64 x 64 uint16 in chunks of 1 x 32 x 32, value
/// `b * 10000 + row * 100 + col`, with a CRS code and a transform.
function writeStore(dir) {
  const store = join(dir, "s.zarr");
  mkdirSync(join(store, "a"), { recursive: true });
  writeFileSync(join(store, "zarr.json"), JSON.stringify({ zarr_format: 3, node_type: "group", attributes: {} }));
  writeFileSync(join(store, "a", "zarr.json"), JSON.stringify({
    zarr_format: 3, node_type: "array", shape: [2, 64, 64], data_type: "uint16",
    chunk_grid: { name: "regular", configuration: { chunk_shape: [1, 32, 32] } },
    chunk_key_encoding: { name: "default", configuration: { separator: "/" } },
    fill_value: 0, dimension_names: ["band", "y", "x"],
    attributes: { "spatial:transform": [10, 0, 500000, 0, -10, 4600000], "proj:code": "EPSG:32630" },
    codecs: [{ name: "bytes", configuration: { endian: "little" } }],
  }));
  for (let b = 0; b < 2; b++) {
    for (let cy = 0; cy < 2; cy++) {
      for (let cx = 0; cx < 2; cx++) {
        const chunk = new Uint16Array(32 * 32);
        for (let r = 0; r < 32; r++) for (let c = 0; c < 32; c++) chunk[r * 32 + c] = value(b, cy * 32 + r, cx * 32 + c);
        mkdirSync(join(store, "a", "c", `${b}`, `${cy}`), { recursive: true });
        writeFileSync(join(store, "a", "c", `${b}`, `${cy}`, `${cx}`), new Uint8Array(chunk.buffer));
      }
    }
  }
}

const value = (b, r, c) => b * 10000 + r * 100 + c;

/// Serves `dir` over HTTP (whole files and byte ranges), counting requests.
async function serve(dir) {
  const stats = { requests: 0 };
  const server = createServer((req, res) => {
    stats.requests++;
    let data;
    try {
      data = readFileSync(join(dir, decodeURIComponent(req.url.split("?")[0])));
    } catch {
      res.writeHead(404);
      return res.end();
    }
    const m = /bytes=(\d*)-(\d*)/.exec(req.headers.range ?? "");
    if (!m) {
      res.writeHead(200, { "Content-Length": data.length });
      return res.end(data);
    }
    const a = m[1] === "" ? Math.max(0, data.length - +m[2]) : +m[1];
    const b = m[1] === "" || m[2] === "" ? data.length - 1 : Math.min(+m[2], data.length - 1);
    res.writeHead(206, { "Content-Range": `bytes ${a}-${b}/${data.length}`, "Content-Length": b - a + 1 });
    res.end(data.subarray(a, b + 1));
  });
  await new Promise((r) => server.listen(0, "127.0.0.1", r));
  return { url: `http://127.0.0.1:${server.address().port}/`, stats, close: () => server.close() };
}

test("terrio-js/zarr opens an array and reads windows of bands", async () => {
  const dir = mkdtempSync(join(tmpdir(), "terrio-zarr-"));
  writeStore(dir);
  const server = await serve(dir);
  try {
    const a = await zarr.openZarr(server.url + "s.zarr", { array: "a" });
    assert.deepEqual([a.width, a.height, a.count, a.dtype, a.epsg], [64, 64, 2, "uint16", 32630]);
    assert.deepEqual(Array.from(a.transform), [500000, 10, 0, 4600000, 0, -10]);
    assert.equal(a.attributes()["proj:code"], "EPSG:32630");
    // Bands reordered, a window across the four chunks.
    const [b2, b1] = await a.read({ window: [28, 10, 8, 30], bands: [2, 1] });
    assert.ok(b2 instanceof Uint16Array);
    assert.equal(b2.length, 8 * 30);
    assert.equal(b2[0], value(1, 10, 28));
    assert.equal(b1[29 * 8 + 7], value(0, 39, 35));
    // The whole array, every band.
    const all = await a.read({});
    assert.equal(all.length, 2);
    assert.equal(all[1][63 * 64 + 63], value(1, 63, 63));
    assert.equal((await a.read({ bands: [] })).length, 2);
    // Chunks read once are kept: the same window again sends no request.
    const before = server.stats.requests;
    await a.read({ window: [28, 10, 8, 30], bands: [2, 1] });
    assert.equal(server.stats.requests, before);
    assert.ok(a.stats().requests > 0);
    await assert.rejects(a.read({ window: [0, 0, 8] }), /window/);
    // Bad reads are errors, not coerced: a band the array lacks (two bands), band 0, a negative or
    // fractional coordinate, bands that are not an array, a window past the array's edge.
    await assert.rejects(a.read({ bands: [3] }), /no band 3/);
    await assert.rejects(a.read({ bands: [0] }), /no band 0/);
    await assert.rejects(a.read({ window: [-1, 0, 8, 8] }), /non-negative integers/);
    await assert.rejects(a.read({ window: [0, 0, 8.5, 8] }), /non-negative integers/);
    await assert.rejects(a.read({ bands: 1 }), /non-negative integers/);
    await assert.rejects(a.read({ windwo: [0, 0, 8, 8] }), /unknown option `windwo`/);
    await assert.rejects(a.read("x"), /must be an object/);
    await assert.rejects(a.read({ window: [60, 60, 8, 8] }));
  } finally {
    server.close();
    rmSync(dir, { recursive: true });
  }
});

test("terrio-js/zarr gives the dimensions and their coordinates", async () => {
  const dir = mkdtempSync(join(tmpdir(), "terrio-zarr-"));
  writeStore(dir);
  // The dates of the bands, in the group of the array.
  const attributes = { units: "seconds since 1970-01-01", calendar: "proleptic_gregorian" };
  const times = [1766707200n, 1766728800n];
  mkdirSync(join(dir, "s.zarr", "band", "c"), { recursive: true });
  writeFileSync(join(dir, "s.zarr", "band", "zarr.json"), JSON.stringify({
    zarr_format: 3, node_type: "array", shape: [2], data_type: "int64", fill_value: 0, attributes,
    chunk_grid: { name: "regular", configuration: { chunk_shape: [2] } }, chunk_key_encoding: { name: "default" },
    dimension_names: ["band"], codecs: [{ name: "bytes", configuration: { endian: "little" } }],
  }));
  writeFileSync(join(dir, "s.zarr", "band", "c", "0"), new Uint8Array(new BigInt64Array(times).buffer));
  const server = await serve(dir);
  try {
    for (const array of ["a", "a:1"]) {
      const a = await zarr.openZarr(server.url + "s.zarr", { array });
      assert.deepEqual(a.dimensions, [{ name: "band", size: 2 }, { name: "y", size: 64 }, { name: "x", size: 64 }]);
      const dates = await a.coordinates("band");
      assert.ok(dates.values instanceof Float64Array);
      assert.deepEqual([...dates.values], times.map(Number));
      assert.deepEqual(dates.attributes, attributes);
      assert.equal(new Date(dates.values[1] * 1000).toISOString(), "2025-12-26T06:00:00.000Z");
      // Kept once read, and none for a dimension without such an array.
      const before = server.stats.requests;
      assert.deepEqual([...(await a.coordinates("band")).values], times.map(Number));
      assert.equal(server.stats.requests, before);
      assert.equal(await a.coordinates("y"), undefined);
      await assert.rejects(a.coordinates("time"), /no dimension 'time'/);
    }
  } finally {
    server.close();
    rmSync(dir, { recursive: true });
  }
});

test("terrio-js/zarr reads the levels of a multiscales layout", async () => {
  const dir = mkdtempSync(join(tmpdir(), "terrio-zarr-"));
  writeStore(dir);
  const store = join(dir, "s.zarr");
  const metadata = JSON.parse(readFileSync(join(store, "a", "zarr.json")));
  // Two levels, the values of the first pixel of each block of 2 x 2 and 4 x 4.
  for (const [name, n] of [["half", 32], ["quarter", 16]]) {
    const step = 64 / n;
    const level = { ...metadata, shape: [2, n, n], chunk_grid: { name: "regular", configuration: { chunk_shape: [1, n, n] } } };
    level.attributes = { "spatial:transform": [10 * step, 0, 500000, 0, -10 * step, 4600000] };
    for (let b = 0; b < 2; b++) {
      mkdirSync(join(store, name, "c", `${b}`, "0"), { recursive: true });
      const pixels = Uint16Array.from({ length: n * n }, (_, i) => value(b, Math.floor(i / n) * step, (i % n) * step));
      writeFileSync(join(store, name, "c", `${b}`, "0", "0"), new Uint8Array(pixels.buffer));
    }
    writeFileSync(join(store, name, "zarr.json"), JSON.stringify(level));
  }
  const layout = ["a", "quarter", "half"].map((asset) => ({ asset }));
  writeFileSync(join(store, "zarr.json"), JSON.stringify({ zarr_format: 3, node_type: "group", attributes: { multiscales: { layout } } }));
  const server = await serve(dir);
  try {
    for (const array of ["a", "a:1", undefined]) {
      const a = await zarr.openZarr(server.url + "s.zarr", { array });
      const first = array === "a:1" ? 1 : 0;
      assert.deepEqual([a.width, a.height, a.overviews], [64, 64, [[32, 32], [16, 16]]]);
      const before = server.stats.requests;
      const all = await a.read({ overview: 1 });
      assert.equal(all.length, a.count);
      assert.ok(all.every((band) => band.length === 16 * 16));
      all.forEach((band, b) => assert.ok(band.every((v, i) => v === value(first + b, Math.floor(i / 16) * 4, (i % 16) * 4))));
      assert.equal(server.stats.requests - before, a.count); // a chunk per band
      const [w] = await a.read({ window: [30, 3, 2, 1], bands: [1], overview: 0 });
      assert.deepEqual(Array.from(w), [value(first, 6, 60), value(first, 6, 62)]);
      const [full] = await a.read({ window: [63, 63, 1, 1], bands: [1] });
      assert.deepEqual(Array.from(full), [value(first, 63, 63)]);
      await assert.rejects(a.read({ overview: 2 }), /no overview 2/);
      await assert.rejects(a.read({ overview: -1 }), /`overview` must be a non-negative integer/);
      await assert.rejects(a.read({ window: [0, 0, 17, 1], overview: 1 }));
    }
  } finally {
    server.close();
    rmSync(dir, { recursive: true });
  }
});

test("terrio-js/zarr reads an Icechunk repository", async () => {
  const dir = mkdtempSync(join(tmpdir(), "terrio-zarr-"));
  const data = new URL("../../crates/terrio/tests/data/icechunk/", import.meta.url);
  for (const version of ["v1", "v2"]) {
    cpSync(new URL(version, data), join(dir, `${version}.icechunk`), { recursive: true });
    cpSync(new URL(version, data), join(dir, version), { recursive: true });
  }
  cpSync(new URL("virtual", data), join(dir, "virtual.icechunk"), { recursive: true });
  const server = await serve(dir);
  try {
    // The pixels of the last commit: the chunk (1, 1) is missing, and has the fill value.
    const pixel = (r, c) => (r >> 5 === 1 && c >> 5 === 1 ? 7 : (r * 7919 + c * c * 31) % 65521);
    for (const store of ["v1.icechunk", "v2.icechunk", "v1", "v2"]) {
      const a = await zarr.openZarr(server.url + store, { array: "dem" });
      assert.deepEqual([a.width, a.height, a.count], [70, 80, 1], store);
      const [all] = await a.read();
      assert.ok(all.every((v, i) => v === pixel(Math.floor(i / 70), i % 70)), store);
      const before = server.stats.requests;
      const b = await zarr.openZarr(server.url + store, { array: "dem" });
      const opened = server.stats.requests;
      const [w] = await b.read({ window: [2, 3, 4, 2] });
      assert.deepEqual(Array.from(w), [3, 4].flatMap((r) => [2, 3, 4, 5].map((c) => pixel(r, c))));
      // The chunk and the manifest that lists it.
      assert.ok(server.stats.requests - opened <= 2, `${store}: ${opened - before} and ${server.stats.requests - opened} requests`);
      await assert.rejects(zarr.openZarr(server.url + store, { array: "absent" }));
    }
    for (const revision of ["branch=old", "tag=v1", "snapshot=1CECHNKREP0F1RSTCMT0", "token=a&tag=v1", "%74ag=v1", "token=a&%62ranch=old"]) {
      await assert.rejects(zarr.openZarr(`${server.url}v2.icechunk?${revision}`, { array: "dem" }), /last commit of its branch 'main'/);
    }
    await assert.rejects(zarr.openZarr(server.url + "none.icechunk", { array: "dem" }), /no Zarr metadata/);
    // Chunks that are parts of files outside the repository.
    const web = await zarr.openZarr(server.url + "virtual.icechunk", { array: "web" });
    await assert.rejects(web.read(), /a chunk is in '[^']+', outside the repository, which this build does not read/);
  } finally {
    server.close();
    rmSync(dir, { recursive: true });
  }
});

/// One shard of 768 x 768 uint16 in inner chunks of 256 x 256 (128 KiB), value `row * 7 + col`:
/// the chunks, then the shard's index (16 bytes an inner chunk, without a checksum).
function writeShard(dir) {
  const store = join(dir, "sh.zarr");
  mkdirSync(join(store, "c", "0"), { recursive: true });
  writeFileSync(join(store, "zarr.json"), JSON.stringify({
    zarr_format: 3, node_type: "array", shape: [768, 768], data_type: "uint16",
    chunk_grid: { name: "regular", configuration: { chunk_shape: [768, 768] } },
    chunk_key_encoding: { name: "default", configuration: { separator: "/" } },
    fill_value: 0,
    codecs: [{ name: "sharding_indexed", configuration: {
      chunk_shape: [256, 256], codecs: [{ name: "bytes", configuration: { endian: "little" } }],
      index_codecs: [{ name: "bytes", configuration: { endian: "little" } }], index_location: "end" } }],
  }));
  const chunks = [];
  const index = new BigUint64Array(9 * 2);
  for (let j = 0; j < 9; j++) {
    const chunk = new Uint16Array(256 * 256);
    for (let r = 0; r < 256; r++) for (let c = 0; c < 256; c++) chunk[r * 256 + c] = ((Math.floor(j / 3) * 256 + r) * 7 + (j % 3) * 256 + c) % 65536;
    index.set([BigInt(j * chunk.byteLength), BigInt(chunk.byteLength)], 2 * j);
    chunks.push(new Uint8Array(chunk.buffer));
  }
  writeFileSync(join(store, "c", "0", "0"), Buffer.concat([...chunks, new Uint8Array(index.buffer)]));
}

test("terrio-js/zarr reads the inner chunks of a shard in the runs the native reader sends", async () => {
  const dir = mkdtempSync(join(tmpdir(), "terrio-zarr-"));
  writeShard(dir);
  const server = await serve(dir);
  try {
    const a = await zarr.openZarr(server.url + "sh.zarr");
    const opened = a.stats().requests;
    // Four inner chunks, two rows of two: the shard's index, then a request for each row's pair
    // (not one for each chunk, to fill the requests in flight).
    const [w] = await a.read({ window: [100, 37, 300, 300] });
    assert.ok(w.every((v, i) => v === ((37 + Math.floor(i / 300)) * 7 + 100 + (i % 300)) % 65536));
    assert.equal(a.stats().requests - opened, 3);
    // The whole array, less those four chunks, which the window kept: the third chunk, and the
    // four after the fifth (next to each other), in two requests.
    const before = a.stats();
    const [all] = await a.read({});
    assert.ok(all.every((v, i) => v === (Math.floor(i / 768) * 7 + (i % 768)) % 65536));
    assert.equal(a.stats().requests - before.requests, 2);
  } finally {
    server.close();
    rmSync(dir, { recursive: true });
  }
});

test("terrio-js/zarr refuses unknown options and options of the wrong type", async () => {
  for (const options of ["x", 5, true]) {
    await assert.rejects(zarr.openZarr("http://127.0.0.1:9/s.zarr", options), /options must be an object/);
  }
  await assert.rejects(zarr.openZarr("http://127.0.0.1:9/s.zarr", { arary: "a" }), /unknown option `arary`/);
  await assert.rejects(zarr.openZarr("http://127.0.0.1:9/s.zarr", { array: 5 }), /`array` must be a string/);
  await assert.rejects(zarr.openZarr("http://127.0.0.1:9/s.zarr", { cacheSize: -1 }), /`cacheSize` must be/);
});

test("terrio-js/zarr fails on a store that is not there", async () => {
  const dir = mkdtempSync(join(tmpdir(), "terrio-zarr-"));
  const server = await serve(dir);
  try {
    await assert.rejects(zarr.openZarr(server.url + "missing.zarr", { array: "a" }));
  } finally {
    server.close();
    rmSync(dir, { recursive: true });
  }
});
