// Tests of the npm package `terrio-crs` as `node js/crs/build.mjs` builds it (js/pkg-crs, the
// `web` target): it has the crate's name and version, ships its module, its catalog (`crs.json`)
// and license files, and loads from its bytes. Run with `node --test js/tests/crs-package.test.mjs`
// (TERRIO_CRS_PKG_DIR: another package directory).

import assert from "node:assert/strict";
import { existsSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { test } from "node:test";
import { fileURLToPath, pathToFileURL } from "node:url";

const dir = process.env.TERRIO_CRS_PKG_DIR ?? fileURLToPath(new URL("../pkg-crs", import.meta.url));
const pkg = JSON.parse(readFileSync(join(dir, "package.json"), "utf8"));
const crate = readFileSync(fileURLToPath(new URL("../../crates/terrio-crs/Cargo.toml", import.meta.url)), "utf8");

test("the package is terrio-crs, at the crate's version, with its files", () => {
  assert.equal(pkg.name, "terrio-crs");
  assert.equal(pkg.version, /^version = "([^"]+)"/m.exec(crate)[1]);
  assert.equal(pkg.license, "MIT");
  assert.deepEqual(pkg.exports["."], { types: "./terrio_crs.d.ts", default: "./terrio_crs.js" });
  assert.equal(pkg.exports["./crs.json"], "./crs.json");
  for (const f of ["terrio_crs_bg.wasm", "terrio_crs_bg.wasm.d.ts", "terrio_crs.js", "terrio_crs.d.ts", "crs.json", "LICENSE", "NOTICE", "LICENSE-THIRD-PARTY.md"]) {
    assert.ok(pkg.files.includes(f), f);
    assert.ok(existsSync(join(dir, f)), f);
  }
  assert.ok(existsSync(join(dir, "README.md")));
  // The module has no JavaScript of its own to ship (wasm-bindgen snippets).
  assert.ok(!existsSync(join(dir, "snippets")));
});

test("the module loads from its bytes and transforms", async () => {
  const crs = await import(pathToFileURL(join(dir, "terrio_crs.js")).href);
  await crs.default({ module_or_path: readFileSync(join(dir, "terrio_crs_bg.wasm")) });
  assert.equal(crs.version(), pkg.version);
  const [xs, ys] = crs.transformPoints([-105], [40], "EPSG:4326", "EPSG:32613");
  assert.ok(Math.abs(xs[0] - 500000) < 1e-6 && Math.abs(ys[0] - 4427757.218738) < 1e-3);
  assert.equal(crs.describeCrs("EPSG:32613").name, "WGS 84 / UTM zone 13N");
});

// `crs.json` is read without the module: plain JSON, of the CRSs the module lists.
test("crs.json is the module's catalog", async () => {
  const catalog = JSON.parse(readFileSync(join(dir, "crs.json"), "utf8"));
  const crs = await import(pathToFileURL(join(dir, "terrio_crs.js")).href);
  await crs.default({ module_or_path: readFileSync(join(dir, "terrio_crs_bg.wasm")) });
  assert.deepEqual(catalog, crs.listCrs(undefined, { includeDeprecated: true }));
  for (const authority of ["EPSG", "ESRI", "IAU_2015"]) assert.ok(catalog.some((e) => e.authority === authority), authority);
  const albers = catalog.find((e) => e.authority === "EPSG" && e.code === 3577);
  assert.deepEqual(Object.keys(albers), ["authority", "code", "name", "kind", "deprecated", "replaced_by", "area_name", "bounds", "projection_method", "celestial_body"]);
  assert.equal(albers.name, "GDA94 / Australian Albers");
  const zone4n = catalog.find((e) => e.authority === "ESRI" && e.code === 102404);
  assert.equal(zone4n.name, "NAD_1983_CORS96_UTM_Zone_4N");
  assert.equal(zone4n.area_name, "United States (USA) - between 162°W and 156°W - Alaska and offshore continental shelf (OCS).");
  assert.deepEqual(zone4n.bounds, [-162, 50.98, -155.99, 74.71]);
  assert.ok(catalog.some((e) => e.deprecated) && catalog.some((e) => !e.deprecated));
});

// 5.11 MB when the package was added (terrio-crs 0.3.2, with the fallback projection engine): the
// bound catches a dependency that grows the module, such as one of terrio's format drivers.
test("the module stays small", () => {
  const size = readFileSync(join(dir, "terrio_crs_bg.wasm")).length;
  assert.ok(size < 6.5e6, `${(size / 1e6).toFixed(2)} MB`);
});
