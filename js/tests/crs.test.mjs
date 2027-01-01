// Tests of the npm package `terrio-crs` (js/crs) in Node.js. Build it with
// `wasm-pack build js/crs --target nodejs --out-dir ../pkg-crs-node --out-name terrio_crs`, then
// run `node --test js/tests/crs.test.mjs`. TERRIO_CRS_PKG names another build of the module,
// TERRIO_JS_PKG a build of terrio-js to compare results with (skipped when it is not built), both
// relative to this directory (js/tests), and TERRIO_TEST_DATA the directory filled by
// scripts/fetch_test_data.sh, for the datum grid; with TERRIO_CRS_REQUIRE_GRID=1 (CI), a missing
// grid fails rather than skips its test.

import assert from "node:assert/strict";
import { existsSync, readFileSync } from "node:fs";
import { createRequire } from "node:module";
import { join } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

const require = createRequire(import.meta.url);
const crs = require(process.env.TERRIO_CRS_PKG ?? "../pkg-crs-node/terrio_crs.js");
const root = (path) => fileURLToPath(new URL(`../../${path}`, import.meta.url));
const version = (path) => /^version = "([^"]+)"/m.exec(readFileSync(root(path), "utf8"))[1];

test("the package has the version of the terrio-crs crate", () => {
  assert.equal(version("js/crs/Cargo.toml"), version("crates/terrio-crs/Cargo.toml"));
  assert.equal(crs.version(), version("crates/terrio-crs/Cargo.toml"));
  assert.match(crs.epsgVersion(), /^v\d+\.\d+$/);
});

test("transformPoints transforms 2D and 3D coordinates", () => {
  const [xs, ys] = crs.transformPoints([0, 180], [0, 0], "EPSG:4326", "EPSG:3857");
  assert.ok(xs instanceof Float64Array && ys instanceof Float64Array);
  assert.ok(Math.abs(xs[0]) < 1e-9 && Math.abs(ys[0]) < 1e-9);
  assert.ok(Math.abs(xs[1] - 20037508.342789244) < 1e-6);
  // WGS 84 / UTM zone 13N, as PROJ 9.9.0 gives it (cs2cs EPSG:4326 EPSG:32613, -105 40).
  const [e, n] = crs.transformPoints([-105], [40], "EPSG:4326", "EPSG:32613");
  assert.ok(Math.abs(e[0] - 500000) < 1e-6 && Math.abs(n[0] - 4427757.218738958) < 1e-3, `${e[0]} ${n[0]}`);
  // Geocentric: all three ordinates.
  const out = crs.transformPoints([0], [0], "EPSG:4979", "EPSG:4978", [0]);
  assert.equal(out.length, 3);
  assert.ok(Math.abs(out[0][0] - 6378137) < 1e-6 && Math.abs(out[1][0]) < 1e-6 && Math.abs(out[2][0]) < 1e-6);
  assert.throws(() => crs.transformPoints([0, 1], [0], "EPSG:4326", "EPSG:3857"), /differ in length/);
  assert.throws(() => crs.transformPoints([0], [0], "EPSG:999999", "EPSG:3857"));
});

test("transformPoints reads its options", () => {
  // ITRF2014 at epoch 2010.0 to GDA2020: a time-dependent transformation moves the point.
  const still = crs.transformPoints([135], [-25], "EPSG:7912", "EPSG:7843", [0]);
  const moved = crs.transformPoints([135], [-25], "EPSG:7912", "EPSG:7843", [0], { sCoordEpoch: 2010.0 });
  assert.notEqual(moved[0][0], still[0][0]);
  assert.ok(Math.abs(moved[0][0] - 135) < 1e-4 && Math.abs(moved[1][0] + 25) < 1e-4);
  assert.throws(() => crs.transformPoints([0], [0], "EPSG:4326", "EPSG:3857", undefined, { sCoordEpoc: 2010 }), /unknown field/);
  assert.throws(() => crs.transformPoints([0], [0], "EPSG:4326", "EPSG:3857", undefined, { sCoordEpoch: NaN }), /sCoordEpoch is not a finite number/);
  assert.throws(() => crs.transformPoints([0], [0], "EPSG:4326", "EPSG:3857", undefined, { onlyBest: "yes" }), /invalid type/);
});

test("a missing datum grid is reported", () => {
  crs.takeWarnings();
  // NAD27 to NAD83 in the conterminous US uses NADCON's grid, which the module does not carry.
  crs.transformPoints([-100], [40], "EPSG:4267", "EPSG:4269");
  const warnings = crs.takeWarnings();
  assert.ok(warnings.some((w) => /grid/i.test(w)), JSON.stringify(warnings));
  assert.deepEqual(crs.takeWarnings(), []);
  assert.throws(() => crs.transformPoints([-100], [40], "EPSG:4267", "EPSG:4269", undefined, { onlyBest: true }));
});

test("operationAt and bestOperationGridsAt inspect operations and required grids", () => {
  crs.takeWarnings();
  const op = crs.operationAt(530000, 180000, "EPSG:27700", "EPSG:4326");
  assert.deepStrictEqual(op, {
    name: "OSGB36 to WGS 84 (6)",
    accuracy: 2,
    grids: [],
    ballpark: false,
  });
  assert.ok(crs.takeWarnings().some((w) => /uk_os_OSTN15_NTv2_OSGBtoETRS\.tif/.test(w)));

  assert.strictEqual(crs.operationAt(10, 45, "EPSG:4326", "EPSG:3857"), undefined);
  assert.deepStrictEqual(crs.operationAt(110, 35, "EPSG:4610", "EPSG:4326"), {
    name: "Ballpark geographic offset from Xian 1980 to WGS 84",
    accuracy: null,
    grids: [],
    ballpark: true,
  });
  assert.ok(crs.takeWarnings().some((w) => /ballpark/i.test(w)));
  assert.throws(() => crs.operationAt(0, 95, "EPSG:4326", "EPSG:3857"));
  assert.throws(
    () => crs.operationAt(153, -27, "EPSG:4326+5773", "EPSG:4979", 0, { onlyBest: true }),
    /ONLY_BEST=YES/
  );
  assert.deepStrictEqual(crs.takeWarnings(), []);

  // WebAssembly has no filesystem grid search paths; grids stay unavailable until registerGrid.
  assert.deepStrictEqual(crs.bestOperationGridsAt(-100, 40, "EPSG:4267", "EPSG:4326"), [
    {
      name: "us_noaa_conus.tif",
      url: "https://cdn.proj.org/us_noaa_conus.tif",
      direct_download: true,
      open_license: true,
      available: false,
      optional: false,
    },
    {
      name: "us_noaa_kshpgn.tif",
      url: "https://cdn.proj.org/us_noaa_kshpgn.tif",
      direct_download: true,
      open_license: true,
      available: false,
      optional: false,
    },
  ]);
  assert.strictEqual(
    crs.bestOperationGridsAt(-100, 40, "+proj=longlat +ellps=clrk66 +nadgrids=conus", "EPSG:4326")[0].name,
    "us_noaa_conus.tif"
  );
  assert.deepStrictEqual(crs.bestOperationGridsAt(10, 50, "EPSG:4979", "EPSG:4326+5773", 100), []);
  assert.deepStrictEqual(crs.bestOperationGrids3dAt(10, 50, "EPSG:4979", "EPSG:4326+5773", 100), [
    {
      name: "us_nga_egm96_15.tif",
      url: "https://cdn.proj.org/us_nga_egm96_15.tif",
      direct_download: true,
      open_license: true,
      available: false,
      optional: false,
    },
  ]);
  // Strict refusal options on the caller's options object must not block grid discovery.
  assert.deepStrictEqual(
    crs.bestOperationGrids3dAt(10, 50, "EPSG:4979", "EPSG:4326+5773", 100, {
      allowBallpark: false,
      onlyBest: true,
    }),
    crs.bestOperationGrids3dAt(10, 50, "EPSG:4979", "EPSG:4326+5773", 100)
  );

  // Registering an in-memory GTX geoid marks it available in bestOperationGrids3dAt.
  const gtx = Buffer.alloc(4 * 8 + 2 * 4 + 4 * 4);
  [0.0, 0.0, 1.0, 1.0].forEach((v, i) => gtx.writeDoubleBE(v, i * 8));
  gtx.writeInt32BE(2, 32);
  gtx.writeInt32BE(2, 36);
  [10.0, 20.0, 30.0, 40.0].forEach((v, i) => gtx.writeFloatBE(v, 40 + i * 4));
  const customSrc = "+proj=longlat +datum=WGS84 +geoidgrids=crs_test_tiny.gtx +vunits=m";
  assert.equal(crs.bestOperationGrids3dAt(0.25, 0.5, customSrc, "EPSG:4979", 100)[0].available, false);
  crs.registerGrid("crs_test_tiny.gtx", gtx);
  assert.equal(crs.bestOperationGrids3dAt(0.25, 0.5, customSrc, "EPSG:4979", 100)[0].available, true);
});

// NAD27 to NAD83 with NADCON5, as PROJ 9.9.0 computes it (cs2cs EPSG:4267 EPSG:4269 with the grid).
const DATA = process.env.TERRIO_TEST_DATA;
const GRID = "us_noaa_nadcon5_nad27_nad83_1986_conus.tif";
const gridPath = DATA && join(DATA, "grids", GRID);
const hasGrid = Boolean(gridPath && existsSync(gridPath));
if (process.env.TERRIO_CRS_REQUIRE_GRID === "1" && !hasGrid) throw new Error(`TERRIO_CRS_REQUIRE_GRID: no ${GRID} in TERRIO_TEST_DATA`);
test("a registered datum grid is used", { skip: !hasGrid && "TERRIO_TEST_DATA has no grid" }, () => {
  crs.registerGrid(GRID, readFileSync(gridPath));
  crs.takeWarnings();
  const [lon, lat] = crs.transformPoints([-100], [40], "EPSG:4267", "EPSG:4269");
  assert.ok(Math.abs(lon[0] - -100.000405598) < 1e-9, `${lon[0]}`);
  assert.ok(Math.abs(lat[0] - 40.000005802) < 1e-9, `${lat[0]}`);
  assert.deepEqual(crs.takeWarnings(), []);
});

test("describeCrs and the CRS writers", () => {
  const utm = crs.describeCrs("EPSG:32633");
  assert.equal(utm.epsg, 32633);
  assert.deepEqual(utm.authority, ["EPSG", 32633]);
  assert.equal(utm.name, "WGS 84 / UTM zone 33N");
  assert.equal(utm.geographic, false);
  assert.match(utm.wkt, /^PROJCS\["WGS 84 \/ UTM zone 33N"/);
  assert.equal(crs.describeCrs("ESRI:54009").esri, 54009);
  assert.equal(crs.describeCrs("EPSG:4978").geocentric, true);
  assert.equal(crs.describeCrs("+proj=longlat +datum=WGS84 +no_defs").geographic, true);
  assert.throws(() => crs.describeCrs("not a crs"));
  assert.equal(JSON.parse(crs.crsToProjjson("EPSG:32633")).conversion.name, "UTM zone 33N");
  assert.equal(crs.describeCrs(crs.crsToProjjson("EPSG:32633")).epsg, 32633);
  assert.equal(crs.crsToProj4("EPSG:32633"), "+proj=utm +zone=33 +datum=WGS84 +units=m +no_defs +type=crs");
  assert.match(crs.crsToProj4Gdal("EPSG:31467"), /\+towgs84=598\.1,73\.7,418\.2/);
  assert.match(crs.crsToWkt1Strict("EPSG:32633"), /^PROJCS\["WGS 84 \/ UTM zone 33N",.*AUTHORITY\["EPSG","32633"\]\]$/);
  assert.equal(crs.crsToWkt1Strict("EPSG:4979"), undefined);
  const wgs84LonLat = 'GEOGCRS["WGS 84 (lon/lat)",DATUM["World Geodetic System 1984",ELLIPSOID["WGS 84",6378137,298.257223563]],CS[ellipsoidal,2],AXIS["longitude",east,ORDER[1],ANGLEUNIT["degree",0.0174532925199433]],AXIS["latitude",north,ORDER[2],ANGLEUNIT["degree",0.0174532925199433]]]';
  assert.equal(crs.crsEquals("EPSG:4326", crs.crsToProjjson("EPSG:4326")), true);
  assert.equal(crs.crsEquals("EPSG:4326", "EPSG:3857"), false);
  assert.equal(crs.crsEquals("EPSG:4326", wgs84LonLat), false);
  assert.equal(crs.crsEquals("EPSG:4326", wgs84LonLat, true), true);
  assert.throws(() => crs.crsEquals("not a crs", "EPSG:4326"));
});

test("listCrs lists the registry CRSs", () => {
  assert.equal(crs.listCrs("australian albers")[0].code, 3577); // the README's example
  const [albers] = crs.listCrs("EPSG:3577");
  assert.equal(albers.name, "GDA94 / Australian Albers");
  assert.equal(albers.kind, "projected");
  assert.equal(albers.bounds.length, 4);
  const [zone4n] = crs.listCrs("ESRI:102404");
  assert.equal(zone4n.name, "NAD_1983_CORS96_UTM_Zone_4N");
  assert.equal(zone4n.area_name, "United States (USA) - between 162°W and 156°W - Alaska and offshore continental shelf (OCS).");
  assert.deepEqual(zone4n.bounds, [-162, 50.98, -155.99, 74.71]);
  assert.ok(crs.listCrs(undefined, { authority: "EPSG", kind: ["geographic_2d"] }).every((e) => e.kind === "geographic_2d"));
  assert.deepEqual(crs.listCrs("EPSG:3785"), []);
  assert.equal(crs.listCrs("EPSG:3785", { includeDeprecated: true })[0].deprecated, true);
  assert.ok(crs.listCrs(undefined, { authority: "IAU_2015" }).every((e) => e.authority === "IAU_2015"));
  assert.throws(() => crs.listCrs(undefined, { authority: "OGC" }), /unknown CRS authority/);
  assert.throws(() => crs.listCrs(undefined, { kind: "geographic" }), /unknown CRS kind/);
  assert.throws(() => crs.listCrs(undefined, { authorty: "EPSG" }), /unknown field/);
});

// A projection of the fallback engine (the `wbprojection-fallback` feature), which the package
// is built with so that it transforms what terrio-js does.
test("the fallback projection engine is linked", () => {
  const [xs, ys] = crs.transformPoints([10], [40], "EPSG:4326", "+proj=hammer +R=6371000");
  assert.ok(Number.isFinite(xs[0]) && Number.isFinite(ys[0]) && xs[0] > 0 && ys[0] > 0);
});

const full = process.env.TERRIO_JS_PKG ?? "../pkg-node/terrio.js";
const fullPath = fileURLToPath(new URL(full, import.meta.url));
test("the results are terrio-js's", { skip: !existsSync(fullPath) && `${full} is not built` }, () => {
  const terrio = require(fullPath);
  for (const name of ["EPSG:4326", "EPSG:27700", "EPSG:2056", "EPSG:4326+5773", "ESRI:54030", "IAU_2015:49900", "+proj=eck6 +R=6371000"]) {
    assert.deepEqual(crs.describeCrs(name), terrio.describeCrs(name), name);
    assert.equal(crs.crsToProj4(name), terrio.crsToProj4(name), name);
    assert.equal(crs.crsToProj4Gdal(name), terrio.crsToProj4Gdal(name), name);
    assert.equal(crs.crsToWkt1Strict(name), terrio.crsToWkt1Strict(name), name);
    assert.equal(crs.crsEquals(name, name), terrio.crsEquals(name, name), name);
  }
  assert.equal(crs.crsEquals("EPSG:4326", "OGC:CRS84", false), terrio.crsEquals("EPSG:4326", "OGC:CRS84", false));
  assert.equal(crs.crsEquals("EPSG:4326", "OGC:CRS84", true), terrio.crsEquals("EPSG:4326", "OGC:CRS84", true));
  for (const target of ["EPSG:27700", "EPSG:2056", "EPSG:3035", "ESRI:54030", "+proj=eck6 +R=6371000"]) {
    const args = [[2.5, 7.4, -1.2], [50.1, 46.9, 53.3], "EPSG:4326", target];
    assert.deepEqual(crs.transformPoints(...args), terrio.transformPoints(...args), target);
  }
  assert.deepEqual(crs.listCrs("utm zone 33"), terrio.listCrs("utm zone 33"));
  assert.deepEqual(
    crs.operationAt(530000, 180000, "EPSG:27700", "EPSG:4326"),
    terrio.operationAt(530000, 180000, "EPSG:27700", "EPSG:4326")
  );
  assert.equal(
    crs.operationAt(10, 45, "EPSG:4326", "EPSG:3857"),
    terrio.operationAt(10, 45, "EPSG:4326", "EPSG:3857")
  );
  assert.deepEqual(
    crs.bestOperationGridsAt(-100, 40, "EPSG:4267", "EPSG:4326"),
    terrio.bestOperationGridsAt(-100, 40, "EPSG:4267", "EPSG:4326")
  );
  assert.deepEqual(
    crs.bestOperationGrids3dAt(10, 50, "EPSG:4979", "EPSG:4326+5773", 100),
    terrio.bestOperationGrids3dAt(10, 50, "EPSG:4979", "EPSG:4326+5773", 100)
  );
  // The same errors for the same bad input.
  const message = (f) => {
    try {
      f();
    } catch (e) {
      return e.message;
    }
    assert.fail("did not throw");
  };
  for (const [name, call] of Object.entries({
    "an unparsable CRS": (m) => m.describeCrs("nonsense"),
    "an unknown EPSG code": (m) => m.crsToProj4("EPSG:999999"),
    "a bad PROJ flag": (m) => m.describeCrs("+proj=utm +zone=33 +south=maybe"),
    "an unwritable PROJJSON": (m) => m.crsToProjjson("+proj=longlat +lon_0=10 +datum=WGS84"),
    "arrays of different lengths": (m) => m.transformPoints([0, 1], [0], "EPSG:4326", "EPSG:3857"),
    "an unknown option": (m) => m.transformPoints([0], [0], "EPSG:4326", "EPSG:3857", undefined, { sCoordEpoc: 2010 }),
    "a non-finite option": (m) => m.transformPoints([0], [0], "EPSG:4326", "EPSG:3857", undefined, { sCoordEpoch: NaN }),
    "an infinite option": (m) => m.transformPoints([0], [0], "EPSG:4326", "EPSG:3857", undefined, { tCoordEpoch: Infinity }),
    "an option of the wrong type": (m) => m.transformPoints([0], [0], "EPSG:4326", "EPSG:3857", undefined, { onlyBest: "yes" }),
    "an unknown authority": (m) => m.listCrs(undefined, { authority: "OGC" }),
    "an unknown kind": (m) => m.listCrs(undefined, { kind: "geographic" }),
    "operationAt out of domain": (m) => m.operationAt(0, 95, "EPSG:4326", "EPSG:3857"),
    "bestOperationGridsAt unknown option": (m) => m.bestOperationGridsAt(0, 0, "EPSG:4326", "EPSG:3857", 0, { sCoordEpoc: 2010 }),
  })) {
    assert.equal(message(() => call(crs)), message(() => call(terrio)), name);
  }
});
