// Builds the npm package `terrio-crs`: terrio's coordinate reference system engine alone
// (js/crs, over crates/terrio-crs), optimized for size (the `wasm-release` profile and wasm-opt
// -Oz), with its license files and `crs.json`, the catalog of the CRSs it carries as the module
// itself lists them, for use without WebAssembly. The package takes the version of the terrio-crs
// crate.
//
// Usage: node js/crs/build.mjs [--target web|nodejs] [--out-dir pkg-crs]
// (run from anywhere; the output directory is relative to js/, as js/build.mjs's is).

import { execFileSync } from "node:child_process";
import { copyFileSync, readFileSync, statSync, writeFileSync } from "node:fs";
import { createRequire } from "node:module";
import { join } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { parseArgs } from "node:util";

const { values } = parseArgs({
  options: {
    target: { type: "string", default: "web" },
    "out-dir": { type: "string", default: "pkg-crs" },
  },
});
// Not `bundler`, whose glue imports the module as a bundler would: this script runs the module it
// built, to write the catalog. A bundler takes the `web` target.
if (!["web", "nodejs"].includes(values.target)) throw new Error("target must be web or nodejs");
const crate = fileURLToPath(new URL(".", import.meta.url));
const root = join(crate, "..", "..");
const out = join(crate, "..", values["out-dir"]);

/** The version a crate's manifest declares. */
const version = (manifest) => /^version = "([^"]+)"/m.exec(readFileSync(manifest, "utf8"))?.[1];
const engine = version(join(root, "crates", "terrio-crs", "Cargo.toml"));
if (!engine || version(join(crate, "Cargo.toml")) !== engine) {
  throw new Error(`js/crs/Cargo.toml must have the version of crates/terrio-crs (${engine})`);
}

execFileSync("wasm-pack", ["build", crate, "--profile", "wasm-release", "--target", values.target, "--out-dir", out, "--out-name", "terrio_crs"], {
  stdio: "inherit",
});

// The crate's own license and notices (those of crates.io's terrio-crs), and the licenses of the
// crates in the module.
const notices = { LICENSE: join(root, "crates", "terrio-crs", "LICENSE"), NOTICE: join(root, "crates", "terrio-crs", "NOTICE"), "LICENSE-THIRD-PARTY.md": join(crate, "LICENSE-THIRD-PARTY.md") };
for (const [name, from] of Object.entries(notices)) copyFileSync(from, join(out, name));

// The catalog, from the module just built: every CRS of its registries, the deprecated ones
// included, as `listCrs(undefined, { includeDeprecated: true })` returns them.
let crs;
if (values.target === "web") {
  crs = await import(pathToFileURL(join(out, "terrio_crs.js")).href);
  await crs.default({ module_or_path: readFileSync(join(out, "terrio_crs_bg.wasm")) });
} else {
  crs = createRequire(import.meta.url)(join(out, "terrio_crs.js"));
}
const catalog = crs.listCrs(undefined, { includeDeprecated: true });
if (catalog.length < 10000) throw new Error(`the catalog has ${catalog.length} CRSs only`);
// One CRS a line: the file stays readable, and a diff of two versions shows the CRSs that changed.
writeFileSync(join(out, "crs.json"), `[\n${catalog.map((e) => JSON.stringify(e)).join(",\n")}\n]\n`);

const path = join(out, "package.json");
const pkg = JSON.parse(readFileSync(path, "utf8"));
// wasm-pack names the package after the binding crate (terrio-crs-js).
pkg.name = "terrio-crs";
pkg.files = [...new Set([...(pkg.files ?? []), "terrio_crs_bg.wasm.d.ts", "crs.json", ...Object.keys(notices)])];
// The files stay importable by their paths (`terrio-crs/terrio_crs_bg.wasm`), as without `exports`.
pkg.exports = {
  ".": { types: "./terrio_crs.d.ts", default: "./terrio_crs.js" },
  "./crs.json": "./crs.json",
  "./package.json": "./package.json",
  "./*": "./*",
};
writeFileSync(path, JSON.stringify(pkg, null, 2) + "\n");
for (const f of ["terrio_crs_bg.wasm", "crs.json"]) console.log(`${values["out-dir"]}/${f}: ${(statSync(join(out, f)).size / 1e6).toFixed(2)} MB`);
console.log(`crs.json: ${catalog.length} CRSs`);
