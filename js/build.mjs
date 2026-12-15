// Builds the npm package `terrio-js`: the full module (every format) at the package's root, the
// lighter `terrio-js/core` module (without GeoParquet and Arrow, netCDF/HDF5, point clouds,
// JPEG 2000, Zarr, AVIF and OSM) in `core/`, the Zarr-only `terrio-js/zarr` module (its own
// crate, js/zarr) in `zarr/`, the GeoTIFF-only `terrio-js/cog` module (js/cog) in `cog/`, the
// GeoParquet-only `terrio-js/geoparquet` module (js/geoparquet) in `geoparquet/`, and
// `terrio-js/load`, which picks the module a page or process can run. The package's `exports`
// name them.
//
// The threaded module (every format, with `initThreadPool`) and the memory64 module (every
// format, with 64-bit memory, for datasets larger than 4 GB) are packages of their own,
// `terrio-js-threads` and `terrio-js-memory64`, built next to the output directory (`pkg-threads/`
// and `pkg-memory64/` for `pkg/`). In one package with the others they made terrio-js larger than
// the 150 MB CDNs such as jsDelivr serve. terrio-js names both as optional dependencies, so npm
// installs them with it, and `terrio-js/threads` and `terrio-js/memory64` re-export them.
// `node_modules/` links in the output directory make it resolve them as an installed package
// would, for the tests and benchmarks that load it from there; npm never packs `node_modules/`.
//
// All are optimized for size (the `wasm-release` profile, and wasm-opt -Oz but for memory64,
// whose 64-bit tables the wasm-opt wasm-pack downloads cannot read).
//
// The threaded and memory64 modules need a nightly Rust with `rust-src` and the wasm32 target
// (`NIGHTLY`, below; TERRIO_JS_NIGHTLY overrides it), as they rebuild the standard library (with
// atomics; for wasm64-unknown-unknown, a target without a prebuilt one). `--no-threads` and
// `--no-memory64` leave them out, and so does any target but `web`.
//
// Usage: node js/build.mjs [--target web|nodejs|bundler] [--out-dir pkg] [--profile wasm-release]
//        [--no-threads] [--no-memory64]
//        [--no-default-features --features netcdf-hdf5] (one selective module)
// (run from the repository's root; the output directory is relative to js/, as wasm-pack's is).

import { execFileSync } from "node:child_process";
import { copyFileSync, cpSync, existsSync, mkdirSync, readdirSync, readFileSync, rmSync, statSync, symlinkSync, writeFileSync } from "node:fs";
import { homedir } from "node:os";
import { dirname, join, relative } from "node:path";
import { fileURLToPath } from "node:url";
import { parseArgs } from "node:util";

const { values } = parseArgs({
  options: {
    "no-default-features": { type: "boolean", default: false },
    features: { type: "string" },
    target: { type: "string", default: "web" },
    "out-dir": { type: "string", default: "pkg" },
    profile: { type: "string", default: "wasm-release" },
    "no-threads": { type: "boolean", default: false },
    "no-memory64": { type: "boolean", default: false },
  },
});
const selective = values["no-default-features"] || values.features !== undefined;
if (!["web", "nodejs", "bundler"].includes(values.target)) throw new Error("target must be web, nodejs or bundler");
if (selective && !values["no-default-features"]) throw new Error("selective builds require --no-default-features");
if (selective && /(^|[,\s])(?:[^,\s/]+\/)?threads([,\s]|$)/.test(values.features ?? "")) {
  throw new Error("selective builds are single-threaded; use the standard threaded build instead");
}
/** The nightly Rust the threaded module is built with, pinned so that builds repeat. */
const NIGHTLY = process.env.TERRIO_JS_NIGHTLY ?? "nightly-2026-10-15";
const threads = !selective && values.target === "web" && !values["no-threads"];
const memory64 = !selective && values.target === "web" && !values["no-memory64"];
const crate = fileURLToPath(new URL(".", import.meta.url));
const out = join(crate, values["out-dir"]);
/** The packages built next to terrio-js: their names, directories and what they hold. */
const SPLIT = [
  ...(threads ? [{ name: "terrio-js-threads", sub: "threads", dir: `${out.replace(/[\\/]+$/, "")}-threads`, what: "the threaded module (every format, and `initThreadPool`)" }] : []),
  ...(memory64 ? [{ name: "terrio-js-memory64", sub: "memory64", dir: `${out.replace(/[\\/]+$/, "")}-memory64`, what: "the memory64 module (every format, with 64-bit memory, for datasets larger than 4 GB)" }] : []),
];
const splitDir = (sub) => SPLIT.find((p) => p.sub === sub).dir;
const profile = values.profile === "release" ? ["--release"] : ["--profile", values.profile];

/** Runs wasm-pack on a crate (terrio-js by default), with cargo's options after `--`. */
function wasmPack(outDir, extra, cargo = [], env = undefined, dir = crate) {
  const args = ["build", dir, ...profile, "--target", values.target, "--out-dir", outDir, "--out-name", "terrio", ...extra];
  const command = env ? ["rustup", ["run", NIGHTLY, "wasm-pack", ...args]] : ["wasm-pack", args];
  const all = cargo.length ? [...command[1], "--", ...cargo] : command[1];
  execFileSync(command[0], all, { stdio: "inherit", env: env ? { ...process.env, ...env } : process.env });
}

// Refuse an existing package for selective output so stale variants cannot be shipped.
if (selective && existsSync(out)) throw new Error("selective output directory must not exist; choose a fresh --out-dir");
const selectedCargo = selective ? ["--no-default-features", ...(values.features ? ["--features", values.features] : []), "--locked"] : [];
wasmPack(out, [], selectedCargo);
if (!selective) wasmPack(join(out, "core"), ["--no-pack"], ["--no-default-features", "--features", "core"]);
// `terrio-js/zarr`: Zarr reads alone, from its own crate (js/zarr), so that nothing else is linked.
if (!selective) wasmPack(join(out, "zarr"), ["--no-pack"], [], undefined, join(crate, "zarr"));
// `terrio-js/cog`: GeoTIFF and COG reads alone, from its own crate (js/cog).
if (!selective) wasmPack(join(out, "cog"), ["--no-pack"], [], undefined, join(crate, "cog"));
// `terrio-js/geoparquet`: GeoParquet reads alone, out as GeoJSON (js/geoparquet).
if (!selective) wasmPack(join(out, "geoparquet"), ["--no-pack"], [], undefined, join(crate, "geoparquet"));
if (threads) {
  // Shared memory (up to 4 GB, as without threads), and the thread-local storage symbols
  // wasm-bindgen sets up each thread with; the target's own flags (.cargo/config.toml) are
  // replaced by RUSTFLAGS, so they are repeated.
  const link = ["--allow-undefined", "--shared-memory", "--max-memory=4294967296", "--import-memory"];
  link.push(...["__wasm_init_tls", "__tls_size", "__tls_align", "__tls_base"].map((s) => `--export=${s}`));
  const rustflags = ["-C", "target-feature=+atomics,+bulk-memory", ...link.flatMap((a) => ["-C", `link-arg=${a}`])];
  rmSync(splitDir("threads"), { recursive: true, force: true });
  wasmPack(splitDir("threads"), ["--no-pack"], ["--features", "threads", "-Z", "build-std=panic_abort,std"], {
    RUSTFLAGS: rustflags.join(" "),
    // Its own target directory: the standard library rebuilt with atomics.
    CARGO_TARGET_DIR: join(crate, "..", "target", "wasm-threads"),
  });
}
if (memory64) {
  rmSync(splitDir("memory64"), { recursive: true, force: true });
  buildMemory64(splitDir("memory64"));
}
// wasm-pack ignores everything in its output directories; npm must still pack them.
for (const sub of (selective ? [] : ["core", "zarr", "cog", "geoparquet"])) rmSync(join(out, sub, ".gitignore"), { force: true });
// No module of the package is left from an earlier build that put them in it, and no package,
// link or re-export from an earlier build that made one this build leaves out.
for (const sub of (selective ? [] : ["threads", "memory64"])) {
  rmSync(join(out, sub), { recursive: true, force: true });
  if (SPLIT.some((p) => p.sub === sub)) continue;
  rmSync(`${out.replace(/[\\/]+$/, "")}-${sub}`, { recursive: true, force: true });
  rmSync(join(out, "node_modules", `terrio-js-${sub}`), { recursive: true, force: true });
  for (const f of [`${sub}.js`, `${sub}.d.ts`]) rmSync(join(out, f), { force: true });
}
// The loader, which picks a module.
for (const f of (selective ? [] : ["load.js", "load.d.ts"])) copyFileSync(join(crate, f), join(out, f));

const path = join(out, "package.json");
const pkg = JSON.parse(readFileSync(path, "utf8"));
// A module's files, and the JavaScript its glue imports (wasm-bindgen snippets), when it has some.
const module = (dir) => [`${dir}terrio_bg.wasm`, `${dir}terrio_bg.wasm.d.ts`, `${dir}terrio.js`, `${dir}terrio.d.ts`, ...(existsSync(join(out, dir, "snippets")) ? [`${dir}snippets/`] : [])];
// `terrio-js/threads` and `terrio-js/memory64`: the packages of their own, re-exported.
for (const { name, sub } of SPLIT) {
  const reexport = `export * from "${name}";\nexport { default } from "${name}";\n`;
  writeFileSync(join(out, `${sub}.js`), `// terrio-js/${sub}: the package ${name}, which npm installs with terrio-js.\n${reexport}`);
  writeFileSync(join(out, `${sub}.d.ts`), reexport);
}
const files = [...module(""), ...(selective ? [] : [...module("core/"), ...module("zarr/"), ...module("cog/"), ...module("geoparquet/")]), ...SPLIT.flatMap(({ sub }) => [`${sub}.js`, `${sub}.d.ts`]), ...(selective ? [] : ["load.js", "load.d.ts"])];
// Carry project attribution alongside generated glue, declarations and WASM.
const notices = ["LICENSE", "NOTICE", "LICENSE-THIRD-PARTY.md"];
for (const name of notices) copyFileSync(join(crate, "..", name), join(out, name));
files.push(...notices);
// An earlier build's entries for the modules now in packages of their own are dropped.
pkg.files = [...new Set([...(pkg.files ?? []).filter((f) => !/^(threads|memory64)\//.test(f)), ...files])];
if (pkg.sideEffects) pkg.sideEffects = pkg.sideEffects.filter((f) => !f.startsWith("./threads/"));
const entry = (dir, name = "terrio") => ({ types: `./${dir}${name}.d.ts`, default: `./${dir}${name}.js` });
// The files stay importable by their paths (`terrio-js/terrio_bg.wasm`), as without `exports`.
pkg.exports = {
  ".": entry(""),
  ...(!selective ? { "./core": entry("core/"), "./zarr": entry("zarr/"), "./cog": entry("cog/"), "./geoparquet": entry("geoparquet/") } : {}),
  ...Object.fromEntries(SPLIT.map(({ sub }) => [`./${sub}`, entry("", sub)])),
  ...(!selective ? { "./load": entry("", "load") } : {}),
  "./package.json": "./package.json",
  "./*": "./*",
};
// At terrio-js's own version: a module from another release would not match its API.
if (SPLIT.length) pkg.optionalDependencies = { ...pkg.optionalDependencies, ...Object.fromEntries(SPLIT.map(({ name }) => [name, pkg.version])) };
writeFileSync(path, JSON.stringify(pkg, null, 2) + "\n");
for (const split of SPLIT) writeSplitPackage(split, pkg);

for (const f of ["terrio_bg.wasm", "core/terrio_bg.wasm", "zarr/terrio_bg.wasm", "cog/terrio_bg.wasm", "geoparquet/terrio_bg.wasm"].filter((f) => existsSync(join(out, f)))) {
  console.log(`${values["out-dir"]}/${f}: ${(statSync(join(out, f)).size / 1e6).toFixed(2)} MB`);
}
for (const { dir } of SPLIT) console.log(`${dir}/terrio_bg.wasm: ${(statSync(join(dir, "terrio_bg.wasm")).size / 1e6).toFixed(2)} MB`);

/**
 * Writes the package.json, README and license files of a package built next to terrio-js
 * (`terrio-js-threads`, `terrio-js-memory64`), and links it into the output directory's
 * `node_modules/`, so that `load.js` there resolves it.
 */
function writeSplitPackage({ name, sub, dir, what }, main) {
  rmSync(join(dir, ".gitignore"), { force: true });
  // The threaded module's worker script is a wasm-bindgen snippet, in `snippets/`.
  const snippets = existsSync(join(dir, "snippets")) ? ["snippets/"] : [];
  for (const notice of notices) copyFileSync(join(crate, "..", notice), join(dir, notice));
  const pkgJson = {
    name,
    type: "module",
    description: `terrio-js's ${what.replace(/^the /, "")}. Install terrio-js, which brings it, and load it with terrio-js/load.`,
    version: main.version,
    ...(main.license && { license: main.license }),
    ...(main.repository && { repository: main.repository }),
    ...(main.homepage && { homepage: main.homepage }),
    ...(main.collaborators && { collaborators: main.collaborators }),
    keywords: [...new Set([...(main.keywords ?? []), sub])],
    files: ["terrio_bg.wasm", "terrio_bg.wasm.d.ts", "terrio.js", "terrio.d.ts", ...snippets, "README.md", ...notices],
    main: "terrio.js",
    types: "terrio.d.ts",
    // The threaded module's worker script runs on its own when loaded: bundlers must keep it whole.
    ...(snippets.length && { sideEffects: ["./snippets/*"] }),
    exports: { ".": entry(""), "./package.json": "./package.json", "./*": "./*" },
  };
  writeFileSync(join(dir, "package.json"), JSON.stringify(pkgJson, null, 2) + "\n");
  writeFileSync(
    join(dir, "README.md"),
    `# ${name}\n\n${what[0].toUpperCase()}${what.slice(1)}, from [terrio-js](https://www.npmjs.com/package/terrio-js), pure-Rust geospatial data I/O compiled to WebAssembly.\n\n` +
      `It is a package of its own so that terrio-js stays small enough for CDNs to serve. Install terrio-js, which installs this package with it, and load the module with \`terrio-js/load\` or import \`terrio-js/${sub}\`:\n\n` +
      "```js\nimport { load } from \"terrio-js/load\";\n" +
      (sub === "threads" ? "const terrio = await load(); // the threaded module where threads run\n" : "const terrio = await load({ memory64: true });\n") +
      "```\n\nSee the [terrio-js documentation](https://terrio.dev/javascript/).\n",
  );
  const link = join(out, "node_modules", name);
  rmSync(link, { recursive: true, force: true });
  mkdirSync(join(out, "node_modules"), { recursive: true });
  // Relative, so that the directory can move; Windows makes a junction's target absolute itself.
  symlinkSync(relative(join(out, "node_modules"), dir), link, "junction");
}

/**
 * The crates that do not build for wasm64-unknown-unknown as published, and the edits that make
 * them: they treat wasm32 as WebAssembly. `arrow-buffer` leaves out its alignment constant, and
 * acadrust its mmap/thread target guards. Copies of the locked versions are edited (replacing
 * `target_arch = "wasm32"` with `target_family = "wasm"`) for this build only, through cargo's
 * `--config patch...`.
 */
function wasm64Patches() {
  return {
    // acadrust uses wasm32-specific guards for mmap and thread spawning.
    acadrust: (dir) => ["Cargo.toml", ...readdirSync(join(dir, "src"), { recursive: true }).filter((f) => f.endsWith(".rs")).map((f) => join("src", f))]
      .filter((f) => /target_arch = "wasm32"/.test(readFileSync(join(dir, f), "utf8")))
      .map((f) => [f, /target_arch = "wasm32"/g, 'target_family = "wasm"']),
    "arrow-buffer": () => [["src/alloc/alignment.rs", /#\[cfg\(target_arch = "wasm32"\)\]/g, '#[cfg(target_family = "wasm")]']],
  };
}

/** The copies of a tool wasm-pack downloaded into its cache, as `wasm-bindgen`. */
function wasmPackTool(prefix, file) {
  const cache = process.env.WASM_PACK_CACHE ?? (process.platform === "darwin" ? join(homedir(), "Library", "Caches", ".wasm-pack") : join(homedir(), ".cache", ".wasm-pack"));
  const found = existsSync(cache) ? readdirSync(cache).filter((d) => d.startsWith(prefix)).map((d) => join(cache, d, file)) : [];
  return found.filter((f) => existsSync(f));
}

/**
 * Builds the memory64 module (wasm64-unknown-unknown): cargo, then wasm-bindgen, which wasm-pack
 * does not run for that target. Up to 16 GB of memory, V8's limit for 64-bit memories.
 */
function buildMemory64(outDir) {
  const target = "wasm64-unknown-unknown";
  const targetDir = join(crate, "..", "target", "wasm-memory64");
  // The patches make cargo rewrite Cargo.lock: it is put back as it is now, before anything runs.
  const lockPath = join(crate, "..", "Cargo.lock");
  const lock = readFileSync(lockPath);
  const meta = JSON.parse(
    execFileSync("cargo", ["metadata", "--format-version", "1", "--filter-platform", target, "--manifest-path", join(crate, "Cargo.toml")], {
      maxBuffer: 1 << 28,
    }),
  );
  const patches = [];
  for (const [name, edits] of Object.entries(wasm64Patches())) {
    // One version of each, from crates.io: a patch replaces every version of a crate.
    const found = meta.packages.filter((p) => p.name === name && p.source?.startsWith("registry+"));
    if (found.length !== 1) throw new Error(`memory64 patch of ${name}: ${found.length} versions from crates.io in the build, not 1`);
    const dir = join(targetDir, "patched", name);
    rmSync(dir, { recursive: true, force: true });
    cpSync(dirname(found[0].manifest_path), dir, { recursive: true });
    let changed = 0;
    for (const [file, from, to] of edits(dir)) {
      const path = join(dir, file);
      const source = readFileSync(path, "utf8");
      const patched = source.replace(from, to);
      if (patched === source) throw new Error(`memory64 patch of ${name}: ${file} has no match for ${from}`);
      changed += 1;
      writeFileSync(path, patched);
    }
    if (changed === 0) throw new Error(`memory64 patch of ${name}: nothing to edit (has it gained wasm64 support?)`);
    patches.push("--config", `patch.crates-io.${name}.path=${JSON.stringify(dir)}`);
  }
  const link = ["--allow-undefined", "--max-memory=17179869184"].flatMap((a) => ["-C", `link-arg=${a}`]);
  // zlib-rs's SIMD for wasm64 (core::arch::wasm64) is unstable; ahash seeds with getrandom, whose
  // wasm64 backend js/src/lib.rs defines.
  const rustflags = ["-Zcrate-attr=feature(simd_wasm64)", "--cfg", 'getrandom_backend="custom"', ...link];
  try {
    execFileSync("rustup", ["run", NIGHTLY, "cargo", "build", "-p", "terrio-js", "--target", target, ...profile, "-Z", "build-std=panic_abort,std", ...patches], {
      cwd: crate,
      stdio: "inherit",
      env: { ...process.env, RUSTFLAGS: rustflags.join(" "), CARGO_TARGET_DIR: targetDir },
    });
  } finally {
    writeFileSync(lockPath, lock);
  }
  const profileDir = values.profile === "release" ? "release" : values.profile;
  const wasm = join(targetDir, target, profileDir, "terrio_js.wasm");
  // The wasm-bindgen of the crate's version, as wasm-pack installed it for the other modules.
  const version = /name = "wasm-bindgen"\r?\nversion = "([^"]+)"/.exec(lock.toString())?.[1];
  if (!version) throw new Error("wasm-bindgen is not in Cargo.lock");
  const bindgen = ["wasm-bindgen", ...wasmPackTool("wasm-bindgen-", "wasm-bindgen")].find((b) => {
    try {
      return execFileSync(b, ["--version"]).toString().trim() === `wasm-bindgen ${version}`;
    } catch {
      return false;
    }
  });
  if (!bindgen) throw new Error(`wasm-bindgen ${version} not found (on PATH or in wasm-pack's cache)`);
  mkdirSync(outDir, { recursive: true });
  execFileSync(bindgen, ["--target", values.target, "--out-dir", outDir, "--out-name", "terrio", wasm], { stdio: "inherit" });
}
