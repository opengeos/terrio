import assert from "node:assert/strict";
import * as fs from "node:fs";
import { tmpdir, homedir } from "node:os";
import { dirname, join, relative } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { parseArgs } from "node:util";
import vm from "node:vm";
import test from "node:test";

const source = fs.readFileSync(new URL("../build.mjs", import.meta.url), "utf8");

// Exercise the real build orchestration and filesystem packaging, substituting only
// wasm-pack. No Rust build, tool download, network access or repository output.
function build(args, before = () => {}) {
  const root = fs.mkdtempSync(join(tmpdir(), "terrio-build-"));
  const crate = join(root, "js");
  fs.mkdirSync(crate);
  for (const name of ["LICENSE", "NOTICE", "LICENSE-THIRD-PARTY.md"]) fs.writeFileSync(join(root, name), name);
  for (const name of ["load.js", "load.d.ts"]) fs.writeFileSync(join(crate, name), name);
  const calls = [];
  before(crate);
  const execFileSync = (command, argv) => {
    // The threaded module runs wasm-pack through the pinned nightly: `rustup run <nightly> wasm-pack`.
    if (command === "rustup") {
      assert.equal(argv[0], "run");
      assert.equal(argv[2], "wasm-pack");
      argv = argv.slice(3);
    } else assert.equal(command, "wasm-pack");
    calls.push(argv);
    const out = argv[argv.indexOf("--out-dir") + 1];
    fs.mkdirSync(out, { recursive: true });
    fs.mkdirSync(join(out, "snippets"));
    fs.writeFileSync(join(out, "snippets", "helper.js"), "export {};\n");
    const files = ["terrio.js", "terrio.d.ts", "terrio_bg.wasm", "terrio_bg.wasm.d.ts"];
    for (const file of files) fs.writeFileSync(join(out, file), file);
    // wasm-pack generates WASM declarations but omits them from its npm files list.
    fs.writeFileSync(join(out, "package.json"), JSON.stringify({ name: "terrio-js", version: "1.2.3", license: "MIT", files: files.filter((f) => f !== "terrio_bg.wasm.d.ts") }));
    fs.writeFileSync(join(out, ".gitignore"), "*");
  };
  try {
    const code = source.replace(/^import .*;\r?\n/gm, "").replaceAll("import.meta.url", JSON.stringify(pathToFileURL(join(crate, "build.mjs")).href));
    vm.runInNewContext(code, { ...fs, homedir, dirname, join, relative, fileURLToPath, URL, parseArgs: (options) => parseArgs({ ...options, args }), process: { env: {} }, execFileSync, console: { log() {} } });
    const out = join(crate, "pkg");
    // The packages built next to it, with what their directory holds and where the link points.
    const split = {};
    for (const sub of ["threads", "memory64"]) {
      const dir = join(crate, `pkg-${sub}`);
      if (!fs.existsSync(dir)) continue;
      const link = join(out, "node_modules", `terrio-js-${sub}`);
      split[sub] = { pkg: JSON.parse(fs.readFileSync(join(dir, "package.json"))), files: fs.readdirSync(dir), linked: fs.realpathSync(link) === fs.realpathSync(dir) };
    }
    return { pkg: JSON.parse(fs.readFileSync(join(out, "package.json"))), calls, files: fs.readdirSync(out), split, shims: Object.fromEntries(["threads.js", "memory64.js"].filter((f) => fs.existsSync(join(out, f))).map((f) => [f, fs.readFileSync(join(out, f), "utf8")])) };
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
}

for (const target of ["web", "nodejs", "bundler"]) {
  test(`selective ${target}: one locked feature build and complete package`, () => {
    const { pkg, calls, files } = build(["--target", target, "--no-default-features", "--features", "netcdf-hdf5"]);
    assert.equal(calls.length, 1);
    assert.deepEqual(Array.from(calls[0].slice(calls[0].indexOf("--") + 1)), ["--no-default-features", "--features", "netcdf-hdf5", "--locked"]);
    assert.deepEqual(Object.keys(pkg.exports).sort(), [".", "./*", "./package.json"]);
    for (const file of ["terrio.js", "terrio.d.ts", "terrio_bg.wasm", "terrio_bg.wasm.d.ts", "LICENSE", "NOTICE", "LICENSE-THIRD-PARTY.md"]) {
      assert.ok(pkg.files.includes(file), file);
      assert.ok(files.includes(file), file);
    }
    assert.ok(pkg.files.includes("snippets/"));
    assert.ok(!files.includes("load.js"));
    assert.ok(!files.includes("core"));
  });
}
test("standard full/core/zarr/cog/geoparquet exports and loader remain available", () => {
  const { pkg, calls, files } = build(["--no-threads", "--no-memory64"]);
  assert.equal(calls.length, 5);
  assert.ok(pkg.exports["./core"]);
  // terrio-js/zarr: its own crate (js/zarr), built into `zarr/`.
  assert.deepEqual(pkg.exports["./zarr"], { types: "./zarr/terrio.d.ts", default: "./zarr/terrio.js" });
  assert.match(calls[2][1], /[\\/]js[\\/]zarr$/);
  for (const file of ["zarr/terrio.js", "zarr/terrio_bg.wasm", "zarr/terrio.d.ts"]) assert.ok(pkg.files.includes(file), file);
  // terrio-js/cog: its own crate (js/cog), built into `cog/`.
  assert.deepEqual(pkg.exports["./cog"], { types: "./cog/terrio.d.ts", default: "./cog/terrio.js" });
  assert.match(calls[3][1], /[\\/]js[\\/]cog$/);
  for (const file of ["cog/terrio.js", "cog/terrio_bg.wasm", "cog/terrio.d.ts"]) assert.ok(pkg.files.includes(file), file);
  // terrio-js/geoparquet: its own crate (js/geoparquet), built into `geoparquet/`.
  assert.deepEqual(pkg.exports["./geoparquet"], { types: "./geoparquet/terrio.d.ts", default: "./geoparquet/terrio.js" });
  assert.match(calls[4][1], /[\\/]js[\\/]geoparquet$/);
  for (const file of ["geoparquet/terrio.js", "geoparquet/terrio_bg.wasm", "geoparquet/terrio.d.ts"]) assert.ok(pkg.files.includes(file), file);
  assert.ok(pkg.exports["./load"]);
  assert.ok(files.includes("load.d.ts"));
  // Each module's glue imports its own snippets.
  assert.ok(pkg.files.includes("snippets/"));
  assert.ok(pkg.files.includes("core/snippets/"));
  // build.mjs lists terrio-js/geoparquet's snippets when wasm-pack writes them (CI checks it does).
  assert.ok(pkg.files.includes("geoparquet/snippets/"));
});
test("the threaded module is a package of its own, which terrio-js depends on and re-exports", () => {
  const { pkg, calls, files, split, shims } = build(["--no-memory64"]);
  assert.equal(calls.length, 6);
  assert.match(calls[5][calls[5].indexOf("--out-dir") + 1], /[\\/]js[\\/]pkg-threads$/);
  // terrio-js: a re-export at `terrio-js/threads`, and the package as an optional dependency at its version.
  assert.deepEqual(pkg.exports["./threads"], { types: "./threads.d.ts", default: "./threads.js" });
  assert.deepEqual(pkg.optionalDependencies, { "terrio-js-threads": "1.2.3" });
  assert.ok(!pkg.exports["./memory64"]);
  for (const f of ["threads.js", "threads.d.ts"]) assert.ok(pkg.files.includes(f) && files.includes(f), f);
  assert.ok(!files.includes("threads"));
  assert.ok(!pkg.files.some((f) => f.startsWith("threads/")));
  assert.match(shims["threads.js"], /export \* from "terrio-js-threads";\nexport \{ default \} from "terrio-js-threads";/);
  // terrio-js-threads: the module, its worker snippet, a README and the license files.
  const t = split.threads;
  assert.equal(t.pkg.name, "terrio-js-threads");
  assert.equal(t.pkg.version, "1.2.3");
  assert.equal(t.pkg.license, "MIT");
  assert.match(t.pkg.description, /^terrio-js's threaded module \(/);
  assert.deepEqual(t.pkg.exports["."], { types: "./terrio.d.ts", default: "./terrio.js" });
  assert.deepEqual(t.pkg.sideEffects, ["./snippets/*"]);
  for (const f of ["terrio.js", "terrio.d.ts", "terrio_bg.wasm", "terrio_bg.wasm.d.ts", "snippets/", "README.md", "LICENSE", "NOTICE", "LICENSE-THIRD-PARTY.md"]) {
    assert.ok(t.pkg.files.includes(f), f);
    assert.ok(t.files.includes(f.replace(/\/$/, "")), f);
  }
  assert.ok(!t.files.includes(".gitignore"));
  // Linked into the output directory's node_modules, so that load.js there resolves it.
  assert.ok(t.linked);
});
test("a build after one that put the modules in the package leaves none of them there", () => {
  const { pkg, files } = build(["--no-memory64"], (crate) => {
    fs.mkdirSync(join(crate, "pkg", "threads"), { recursive: true });
    fs.writeFileSync(join(crate, "pkg", "threads", "terrio_bg.wasm"), "old");
  });
  assert.ok(!files.includes("threads"));
  assert.ok(!pkg.files.some((f) => f.startsWith("threads/")));
});
test("a build that leaves a module out removes its package from an earlier build", () => {
  const { pkg, files, split } = build(["--no-threads", "--no-memory64"], (crate) => {
    fs.mkdirSync(join(crate, "pkg-memory64"));
    fs.writeFileSync(join(crate, "pkg-memory64", "terrio_bg.wasm"), "old");
    fs.mkdirSync(join(crate, "pkg", "node_modules"), { recursive: true });
    fs.symlinkSync(join("..", "..", "pkg-memory64"), join(crate, "pkg", "node_modules", "terrio-js-memory64"), "junction");
    fs.writeFileSync(join(crate, "pkg", "memory64.js"), "old");
  });
  assert.deepEqual(Object.keys(split), []);
  assert.ok(!files.includes("memory64.js"));
  assert.ok(!pkg.exports["./memory64"] && !pkg.optionalDependencies);
});
test("selective output refuses stale assets", () => {
  assert.throws(() => build(["--no-default-features"], (crate) => fs.mkdirSync(join(crate, "pkg"))), /must not exist/);
});
test("feature selection cannot silently retain full defaults", () => {
  assert.throws(() => build(["--features", "netcdf-hdf5"]), /require --no-default-features/);
});
test("selective threading and invalid targets fail before tools run", () => {
  assert.throws(() => build(["--no-default-features", "--features", "netcdf-hdf5,threads"]), /single-threaded/);
  assert.throws(() => build(["--no-default-features", "--features", "terrio-js/threads"]), /single-threaded/);
  assert.throws(() => build(["--target", "typo"]), /target must be/);
});

test("selective build without optional features remains locked", () => {
  const { calls, pkg } = build(["--no-default-features"]);
  assert.equal(calls.length, 1);
  assert.deepEqual(Array.from(calls[0].slice(calls[0].indexOf("--") + 1)), ["--no-default-features", "--locked"]);
  assert.ok(!pkg.exports["./core"]);
});
