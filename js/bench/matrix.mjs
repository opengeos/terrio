// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//
// The performance matrix's Node.js readers (`scripts/perf_matrix.py run --js`): terrio's lean
// WebAssembly modules (terrio-js/cog, /zarr, /geoparquet), the full module (terrio-js) and, built
// for the web, its threaded and memory64 builds (`terrio_js_full`, `terrio_js_threads`,
// `terrio_js_memory64`), and a reference library per format (geotiff.js, zarrita, hyparquet) read
// the items of one case, timed as the matrix's Python worker times its readers. That worker runs
// `node js/bench/matrix.mjs JOB`, JOB being JSON:
//
//   { tool, format, src, warm, items, threads, cold, pkg, web, out }
//
// `src` and `warm` are a local path or an HTTP URL (the case's fixture and the format's warm-up
// file; an S3 source arrives as the path-style URL of the harness's server); `items` the parts
// read: `{ window: [x, y, w, h] }`, `{ overview: [w, h] }` (the overview of that size, whole),
// `{ band }` (1-based), `{ bbox }`, `{ columns }`, `{ where: [column, below] }` or `{}` (everything); `threads` N > 0 opens N handles at once, each reading every Nth item,
// concurrently in this one thread; `pkg` the directory of the Node.js builds of terrio's modules
// (`terrio.js`, the full module, and `cog/`, `zarr/`, `geoparquet/`); `web` the directory of the
// package `node js/build.mjs` builds (`load.js`, `threads/`, `memory64/`); the threaded module's
// pool has as many threads as the environment's `RAYON_NUM_THREADS`. With `cold` the script prints `ready` after the warm-up and reads on
// at a line on its standard input, once the runner has dropped the fixture from the page cache;
// it then also reports `disk_bytes` (`read_bytes` of /proc/self/io over the open and the read).
// The libraries come from js/node_modules. The script writes each item's values to `out` one
// after another: a raster's samples band after band, a table's `id`
// (else `value`) column as float64; and prints one JSON line: the times in seconds, `open_bytes`
// and `read_bytes` (`rchar` of a local read: the bytes this process read through system calls
// between the probes, the fixture's and any other file's such as a module loaded on first use, less
// the probes' own reads of /proc/self/io), `t0` (CLOCK_MONOTONIC, as Python's `perf_counter`),
// `rss_mb` (`VmHWM`, taken before the values are written) and each item's `dtype` and `shape`.
// A read a library cannot do throws, with what it cannot do.

import { closeSync, fstatSync, openSync, readFileSync, readSync, writeSync } from "node:fs";
import { createRequire } from "node:module";
import { join } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const job = JSON.parse(process.argv[2]);
const local = !/^https?:/.test(job.src);
const now = () => Number(process.hrtime.bigint()) / 1e9;
const proc = (file, key) => Number(new RegExp(`${key}:\\s+(\\d+)`).exec(readFileSync(`/proc/self/${file}`, "utf8"))[1]);
const rchar = () => (local ? proc("io", "rchar") : 0); // over HTTP the matrix's server counts the bytes
// Each probe reads /proc/self/io itself, which `rchar` counts at the next probe: the delta of two
// back-to-back probes, subtracted from each interval, leaves the reader's bytes alone.
const probeBytes = local ? -rchar() + rchar() : 0;
const rcharSince = (r0, r1) => Math.max(0, r1 - r0 - probeBytes);

/** `fetch` over local files, for terrio's modules, which read through `fetch`: ranges and HEAD. */
async function fileFetch(url, init = {}) {
  let fd;
  try {
    fd = openSync(fileURLToPath(url));
  } catch (e) {
    if (e?.code === "ENOENT") return new Response(null, { status: 404 });
    throw e; // a permission or other error is not a missing file
  }
  try {
    const size = fstatSync(fd).size;
    if (init.method === "HEAD") return new Response(null, { status: 200, headers: { "Content-Length": String(size) } });
    const m = /bytes=(\d*)-(\d*)/.exec(init.headers?.Range ?? "");
    const a = !m ? 0 : m[1] === "" ? Math.max(0, size - Number(m[2])) : Number(m[1]);
    const b = !m || m[2] === "" || m[1] === "" ? size - 1 : Math.min(Number(m[2]), size - 1);
    const body = Buffer.alloc(Math.max(0, b - a + 1));
    const n = readSync(fd, body, 0, body.length, a);
    if (n !== body.length) throw new Error(`short read: ${n} of ${body.length} bytes at ${a}`);
    const headers = { "Content-Length": String(body.length), ...(m && { "Content-Range": `bytes ${a}-${b}/${size}` }) };
    return new Response(body, { status: m ? 206 : 200, headers });
  } finally {
    closeSync(fd);
  }
}

const url = (src) => (local ? pathToFileURL(src).href : src);
const loadTerrio = (name) => createRequire(import.meta.url)(join(job.pkg, name, "terrio.js"));
/**
 * A build of the full module (`terrio-js/threads`, `/memory64`) through the package's `load`, which
 * falls back to another build, or to no pool, silently: refuse that, with `threads` threads.
 */
async function loadWeb(options, build, threads = 1) {
  const { load } = await import(pathToFileURL(join(job.web, "load.js")).href);
  const fallbacks = [];
  const terrio = await load({ ...options, onFallback: (e) => fallbacks.push(String(e?.message ?? e)) });
  const got = terrio.features();
  if (got.build !== build || got.threads !== threads) {
    unsupported(`loaded ${got.build} with ${got.threads} threads, not ${build} with ${threads}${fallbacks.length ? `: ${fallbacks.join("; ")}` : ""}`);
  }
  return terrio;
}
const terrioOptions = local ? { fetch: fileFetch } : {};
/** A typed array's numpy type name. */
const NUMPY_DTYPE = { Uint8Array: "uint8", Int8Array: "int8", Uint16Array: "uint16", Int16Array: "int16", Uint32Array: "uint32", Int32Array: "int32", Float32Array: "float32", Float64Array: "float64", BigUint64Array: "uint64", BigInt64Array: "int64" };
const dtype = (a) => (a instanceof Uint8ClampedArray ? "uint8" : NUMPY_DTYPE[a.constructor.name] ?? unsupported(`no numpy dtype for ${a.constructor.name}`));
/** Bands of one shape, as one raster. */
const raster = (bands, h, w) => ({ dtype: dtype(bands[0]), shape: [bands.length, h, w], parts: bands });
const unsupported = (what) => {
  throw new Error(what);
};

// Each reader: `open(src)` returns a handle, `read(handle, item)` the item's values.
const READERS = {
  "terrio_js/geotiff": () => {
    const cog = loadTerrio("cog");
    return {
      open: (src) => cog.openCog(url(src), terrioOptions),
      async read(r, item) {
        const bands = Array.from({ length: r.count }, (_, i) => i + 1);
        if (item.overview) {
          const level = r.overviews.findIndex(([w, h]) => w === item.overview[0] && h === item.overview[1]);
          if (level < 0) unsupported(`no ${item.overview.join(" x ")} overview`);
          return raster(await r.read({ overview: level, bands }), item.overview[1], item.overview[0]);
        }
        const [, , w, h] = item.window ?? [0, 0, r.width, r.height];
        return raster(await r.read({ ...(item.window && { window: item.window }), bands }), h, w);
      },
    };
  },
  "geotiff_js/geotiff": async () => {
    const { fromFile, fromUrl } = await import("geotiff");
    return {
      open: (src) => (local ? fromFile(src) : fromUrl(src)),
      async read(tiff, item) {
        let image = await tiff.getImage(0);
        if (item.overview) {
          const n = await tiff.getImageCount();
          for (let i = 1; i < n && image.getWidth() !== item.overview[0]; i++) image = await tiff.getImage(i);
          if (image.getWidth() !== item.overview[0]) unsupported(`no ${item.overview.join(" x ")} overview`);
        }
        const [x, y, w, h] = item.window ?? [0, 0, image.getWidth(), image.getHeight()];
        const options = { window: [x, y, x + w, y + h], interleave: false };
        // A YCbCr JPEG as RGB, as GDAL reads it: `readRasters` returns its YCbCr samples
        const ycbcr = image.fileDirectory.getValue("PhotometricInterpretation") === 6;
        return raster(await (ycbcr ? image.readRGB(options) : image.readRasters(options)), h, w);
      },
    };
  },
  "terrio_js/zarr": () => {
    const zarr = loadTerrio("zarr");
    return {
      open: (src) => zarr.openZarr(url(src), terrioOptions),
      async read(a, item) {
        const bands = item.band ? [item.band] : Array.from({ length: a.count }, (_, i) => i + 1);
        const [, , w, h] = item.window ?? [0, 0, a.width, a.height];
        return raster(await a.read({ ...(item.window && { window: item.window }), bands }), h, w);
      },
    };
  },
  "zarrita/zarr": async () => {
    const zarr = await import("zarrita");
    const { default: FileSystemStore } = await import("@zarrita/storage/fs");
    return {
      open: (src) => zarr.open(zarr.root(local ? new FileSystemStore(src) : new zarr.FetchStore(src)), { kind: "array" }),
      async read(a, item) {
        const [x, y, w, h] = item.window ?? [0, 0, a.shape.at(-1), a.shape.at(-2)];
        const yx = [zarr.slice(y, y + h), zarr.slice(x, x + w)];
        const sel = a.shape.length === 2 ? yx : [item.band ? item.band - 1 : null, ...yx];
        const { data, shape } = await zarr.get(a, sel);
        return { dtype: dtype(data), shape, parts: [data] };
      },
    };
  },
  "terrio_js/geoparquet": () => {
    const gp = loadTerrio("geoparquet");
    return {
      open: (src) => gp.openGeoParquet(url(src), terrioOptions),
      async read(f, item) {
        if (item.where) unsupported("no attribute filter");
        const fc = await f.read({ ...(item.bbox && { bbox: item.bbox }), ...(item.columns && { columns: item.columns }) });
        return { features: fc.features };
      },
    };
  },
  "hyparquet/geoparquet": async () => {
    const { asyncBufferFromFile, asyncBufferFromUrl, parquetMetadataAsync, parquetReadObjects } = await import("hyparquet");
    const { compressors } = await import("hyparquet-compressors");
    return {
      async open(src) {
        const file = local ? await asyncBufferFromFile(src) : await asyncBufferFromUrl({ url: src });
        return { file, metadata: await parquetMetadataAsync(file), compressors };
      },
      async read(handle, item) {
        if (item.bbox) unsupported("no spatial filter");
        const filter = item.where && { [item.where[0]]: { $lt: item.where[1] } };
        // The geometry and the columns, as the other readers read them
        const geo = JSON.parse(handle.metadata.key_value_metadata.find((kv) => kv.key === "geo").value);
        const columns = item.columns && [geo.primary_column, ...item.columns];
        return { rows: await parquetReadObjects({ ...handle, ...(columns && { columns }), ...(filter && { filter }) }) };
      },
    };
  },
};

// The full module's readers: `openUrl` and `read`, which returns a dataset to take the samples (or
// the GeoJSON) from: the lean modules' lazy reads, not `open(bytes)`, which holds the whole file.
const OPEN_FORMAT = { geotiff: "GTiff", zarr: "Zarr", geoparquet: "Parquet" };
const fullReader = (getModule, { hasPool = false } = {}) => async () => {
  const terrio = await getModule();
  return {
    hasPool,
    open: (src) => terrio.openUrl(url(src), { ...terrioOptions, format: OPEN_FORMAT[job.format] }),
    async read(r, item) {
      if (job.format === "geoparquet") {
        if (item.where) unsupported("no attribute filter");
        const ds = await r.read({ ...(item.bbox && { bbox: item.bbox }), ...(item.columns && { columns: item.columns }) });
        try {
          return { features: ds.toGeoJSON().features };
        } finally {
          ds.free();
        }
      }
      const bands = item.band ? [item.band] : Array.from({ length: r.count }, (_, i) => i + 1);
      let options = { bands };
      let [w, h] = [r.width, r.height];
      if (item.overview) {
        const level = r.overviews.findIndex(([ow, oh]) => ow === item.overview[0] && oh === item.overview[1]);
        if (level < 0) unsupported(`no ${item.overview.join(" x ")} overview`);
        options = { bands, overview: level };
        [w, h] = item.overview;
      } else if (item.window) {
        options = { bands, window: item.window };
        [, , w, h] = item.window;
      }
      const ds = await r.read(options);
      try {
        return raster(bands.map((_, i) => ds.readBand(i + 1)), h, w);
      } finally {
        ds.free();
      }
    },
  };
};
// The threaded module's pool is as large as the matrix's `--threads` (`RAYON_NUM_THREADS`).
const poolThreads = Number(process.env.RAYON_NUM_THREADS) || 4;
const FULL_MODULES = {
  terrio_js_full: { getModule: () => loadTerrio(""), hasPool: false },
  terrio_js_threads: { getModule: () => loadWeb({ threads: poolThreads }, "terrio-js/threads", poolThreads), hasPool: poolThreads > 1 },
  terrio_js_memory64: { getModule: () => loadWeb({ memory64: true, threads: false }, "terrio-js/memory64"), hasPool: false },
};
for (const [tool, { getModule, hasPool }] of Object.entries(FULL_MODULES)) {
  for (const format of Object.keys(OPEN_FORMAT)) READERS[`${tool}/${format}`] = fullReader(getModule, { hasPool });
}

/**
 * A table's checked column: `id`, else `value` (as the matrix's `table_checksum`), as float64.
 * Built after the timed read and the peak memory, as the Python worker checksums after them.
 */
function column({ rows, features }) {
  rows ??= features.map((x) => x.properties);
  const key = rows.length && !("id" in rows[0]) ? "value" : "id";
  const values = Float64Array.from(rows, (r) => Number(r[key]));
  return { dtype: "float64", shape: [values.length], parts: [values] };
}

/** Times the case and prints its sample. */
async function main() {
  const reader = READERS[`${job.tool}/${job.format}`];
  if (!reader) unsupported(`does not read ${job.format}`);
  const ti = now();
  const { open, read, hasPool = false } = await reader();
  await read(await open(job.warm), job.format === "geoparquet" ? {} : { window: [0, 0, 64, 64] }); // as the Python readers' warm-up
  const init = now() - ti; // before a cold read waits for the fixture's eviction
  if (job.cold) {
    // The runner drops the fixture from the page cache, then says go: neither is `init` or the read.
    console.log("ready");
    await new Promise((resolve) => process.stdin.once("data", resolve));
    process.stdin.pause(); // no longer read: the process may end
  }
  const d0 = job.cold ? proc("io", "read_bytes") : 0;
  const r0 = rchar();
  const t0 = now();
  let t1, r1, out;
  if (job.threads) {
    // A handle per reader, opened concurrently and timed as the read, as the Python worker's threads.
    t1 = t0;
    r1 = r0;
    out = new Array(job.items.length);
    await Promise.all(Array.from({ length: job.threads }, async (_, k) => {
      const h = await open(job.src);
      for (let i = k; i < job.items.length; i += job.threads) out[i] = await read(h, job.items[i]);
    }));
  } else {
    const h = await open(job.src);
    t1 = now();
    r1 = rchar();
    out = [];
    for (const item of job.items) out.push(await read(h, item));
  }
  const t2 = now();
  const r2 = rchar();
  const d2 = job.cold ? proc("io", "read_bytes") : 0;
  const rss = proc("status", "VmHWM") / 1024;
  out = out.map((x) => (x.parts ? x : column(x))); // a table's checked column, untimed
  const fd = openSync(job.out, "w");
  for (const { parts } of out) {
    for (const p of parts) {
      const bytes = new Uint8Array(p.buffer, p.byteOffset, p.byteLength);
      for (let at = 0; at < bytes.length; ) at += writeSync(fd, bytes, at); // a write may be partial
    }
  }
  closeSync(fd);
  // In a threaded case `r1` is `r0`, one interval: its probe's bytes are subtracted once.
  return {
    hasPool,
    sample: {
      init_s: init, open_s: t1 - t0, read_s: t2 - t1, open_bytes: job.threads ? 0 : rcharSince(r0, r1),
      read_bytes: rcharSince(r1, r2), ...(job.cold && { disk_bytes: d2 - d0 }), t0, rss_mb: rss,
      items: out.map(({ dtype, shape }) => ({ dtype, shape })),
    },
  };
}

// One line for the matrix's report: the reader and what failed. The process ends here when the
// reader started a worker thread pool, which would otherwise keep Node.js alive.
main().then(
  ({ sample, hasPool }) => process.stdout.write(`${JSON.stringify(sample)}\n`, () => hasPool && process.exit(0)),
  (e) => {
    console.error(`${job.tool}: ${String(e?.message ?? e).replace(/\s+/g, " ")}`);
    process.exit(1);
  },
);
