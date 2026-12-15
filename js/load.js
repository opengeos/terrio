// terrio-js/load: loads and initializes the module a page or process can run. The threaded
// module (the package `terrio-js-threads`), with its thread pool started, where WebAssembly
// threads work: Node.js, and cross-origin isolated pages (`crossOriginIsolated`, served with the
// `Cross-Origin-Opener-Policy: same-origin` and `Cross-Origin-Embedder-Policy: require-corp`
// headers), where `SharedArrayBuffer` exists. The single-threaded module (`terrio-js`)
// otherwise, or the lighter one (`terrio-js/core`) when asked for. For datasets larger than
// 4 GB, `{ memory64: true }` loads the module with 64-bit memory (the package `terrio-js-memory64`,
// up to 16 GB, single-threaded) where the runtime supports memory64.
//
// The threaded and memory64 modules are packages of their own, which npm installs with terrio-js
// (its optional dependencies), so that terrio-js stays under the size CDNs serve. Where one cannot
// be imported (installed without optional dependencies, or a page without an import map that maps
// its name), `load` falls back as it does where the module cannot run.
//
//   import { load } from "terrio-js/load";
//   const terrio = await load();            // { threads: true } by default
//   terrio.features();                      // { build: "terrio-js/threads", threads: 8, ... }
//   const ds = terrio.open(bytes, "dem.tif");

const isNode = typeof process !== "undefined" && process.versions != null && process.versions.node != null;

/** The most threads started by default. */
const MAX_DEFAULT_THREADS = 16;

/** What `init` takes for a module's `.wasm`: its bytes in Node.js (no `fetch` of files), its URL elsewhere. */
function source(url) {
  if (!isNode) return url;
  return readFile(process.getBuiltinModule("node:url").fileURLToPath(url));
}

/** A file's bytes, in Node.js. */
function readFile(path) {
  return process.getBuiltinModule("node:fs").readFileSync(path);
}

/**
 * Initializes a module from a package of its own: in Node.js from its `.wasm`'s bytes, which
 * `require.resolve` finds (through `node:module`, which bundlers do not follow, since only Node.js
 * runs it); elsewhere from the URL next to its JavaScript, its default.
 */
async function initPackage(mod, name) {
  if (!isNode) return mod.default();
  if (name !== "terrio-js-threads" && name !== "terrio-js-memory64") throw new Error(`not a terrio-js package: ${name}`);
  const require = process.getBuiltinModule("node:module").createRequire(import.meta.url);
  return mod.default({ module_or_path: readFile(require.resolve(`${name}/terrio_bg.wasm`)) });
}

/** The number of threads to start when not given: the processors, up to 16. */
function defaultThreads() {
  const n = isNode ? process.getBuiltinModule("node:os").availableParallelism() : globalThis.navigator?.hardwareConcurrency;
  return Math.max(1, Math.min(n || 1, MAX_DEFAULT_THREADS));
}

/** Whether WebAssembly's 64-bit memories (memory64) work here: a module declaring one validates. */
export function memory64Supported() {
  // The header, then a memory section holding one memory of 64-bit limits (flag 4), minimum 0.
  const module = new Uint8Array([0, 0x61, 0x73, 0x6d, 1, 0, 0, 0, 5, 3, 1, 4, 0]);
  try {
    return WebAssembly.validate(module);
  } catch {
    return false;
  }
}

/** Whether WebAssembly threads can run here. */
export function threadsSupported() {
  if (typeof SharedArrayBuffer !== "function" || typeof Atomics !== "object") return false;
  if (isNode) return typeof process.getBuiltinModule === "function";
  return globalThis.crossOriginIsolated === true && typeof Worker === "function";
}

/**
 * Loads and initializes a module. Options:
 * - `threads`: `true` by default (as many threads as processors, up to 16), a number of threads,
 *   or `false` for the single-threaded module;
 * - `core`: the lighter module, single-threaded;
 * - `memory64`: the module with 64-bit memory, for datasets larger than 4 GB, where the runtime
 *   supports it (single-threaded, so `threads` is not used; not with `core`). Elsewhere a 32-bit
 *   module loads as without `memory64` (the threaded one where threads run), limited to 4 GB:
 *   check `features().build`, or pass `onFallback`;
 * - `onFallback`: called with the error each time a module asked for (memory64, then threaded)
 *   is not loaded and another is tried.
 */
export async function load(options = {}) {
  const { threads = true, core = false, memory64 = false, onFallback } = options;
  if (memory64 && core) throw new TypeError("load: terrio-js/core has no memory64 module (memory64 and core together)");
  // The memory64 module is single-threaded: `threads` is not used with it.
  if (memory64) {
    if (memory64Supported()) {
      try {
        const mod = await import("terrio-js-memory64");
        await initPackage(mod, "terrio-js-memory64");
        return mod;
      } catch (e) {
        onFallback?.(e);
      }
    } else {
      onFallback?.(new Error("this runtime has no WebAssembly memory64"));
    }
  }
  if (!core && threads !== false && threadsSupported()) {
    let mod;
    try {
      mod = await import("terrio-js-threads");
      await initPackage(mod, "terrio-js-threads");
    } catch (e) {
      mod = undefined;
      onFallback?.(e);
    }
    if (mod) {
      const n = typeof threads === "number" ? threads : defaultThreads();
      // Without its pool (workers refused by the page's policy, for one), the threaded module
      // still works, on the calling thread.
      if (n > 1) await mod.initThreadPool(n).catch((e) => onFallback?.(e));
      return mod;
    }
  }
  const mod = core ? await import("./core/terrio.js") : await import("./terrio.js");
  const wasm = core ? new URL("./core/terrio_bg.wasm", import.meta.url) : new URL("./terrio_bg.wasm", import.meta.url);
  await mod.default({ module_or_path: source(wasm) });
  return mod;
}
