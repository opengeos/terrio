// The workers of the threaded module's thread pool (`initThreadPool`): Web Workers in browsers,
// worker threads in Node.js. Each instantiates the same WebAssembly module over the same shared
// memory, then runs a rayon worker thread until the page or process ends.
//
// This file is both the main thread's helper (`startWorkers`) and the workers' script: a worker
// loads it and waits for the message that starts it.

const INIT = "terrio_worker_init";
const READY = "terrio_worker_ready";
const isNode = typeof process !== "undefined" && process.versions != null && process.versions.node != null;
// Node.js's worker threads (Node.js 20.16 or later), loaded without a top-level await.
const threads = isNode ? process.getBuiltinModule("node:worker_threads") : null;

/** Starts one worker: instantiates the module, says it is ready, then runs its rayon thread. */
async function run(data, post) {
  const pkg = await import(data.mainJS);
  await pkg.default({ module_or_path: data.module, memory: data.memory });
  post({ type: READY });
  pkg.__terrio_start_worker(data.receiver);
}

if (isNode) {
  if (!threads.isMainThread && threads.workerData?.type === INIT) {
    run(threads.workerData, (m) => threads.parentPort.postMessage(m));
  }
} else if (typeof WorkerGlobalScope !== "undefined" && self instanceof WorkerGlobalScope) {
  // Other messages may reach a worker that loads terrio for its own use: only ours start one.
  self.addEventListener("message", function onMessage({ data }) {
    if (data?.type !== INIT) return;
    self.removeEventListener("message", onMessage);
    run(data, (m) => self.postMessage(m));
  });
}

// The workers, kept referenced: Firefox collects Web Workers that share memory with the page but
// are not (https://bugzilla.mozilla.org/show_bug.cgi?id=1702191).
let workers = [];
// Temporary startup/teardown listener for Node.js workers so errors emitted before `waitFor`
// attaches or while terminating sibling workers on failed startup never crash as uncaught
// EventEmitter errors; replaced with `logWorkerError` once the pool reaches READY.
const ignoreStartupError = () => {};
// Logs uncaught post-READY worker thread errors rather than swallowing them silently or crashing
// the host process with an unhandled EventEmitter 'error'.
const logWorkerError = (err) => {
  console.error("terrio worker thread error:", err);
};

/** Waits for a worker's message of a type. */
function waitFor(worker, type) {
  return new Promise((resolve, reject) => {
    let settled = false;
    let cleanup = () => {};
    const finish = (fn, value) => {
      if (settled) return;
      settled = true;
      cleanup();
      fn(value);
    };
    const onMessage = (event) => {
      const data = isNode ? event : event.data;
      if (data?.type === type) finish(resolve, data);
    };
    if (isNode) {
      const onError = (err) => finish(reject, err);
      const onExit = (code) => finish(reject, new Error(`worker exited with code ${code} before becoming ready`));
      cleanup = () => {
        worker.off("message", onMessage);
        worker.off("error", onError);
        worker.off("exit", onExit);
      };
      worker.on("message", onMessage);
      worker.once("error", onError);
      worker.once("exit", onExit);
    } else {
      const onError = (e) => finish(reject, e.error ?? new Error(e.message));
      cleanup = () => {
        worker.removeEventListener("message", onMessage);
        worker.removeEventListener("error", onError);
      };
      worker.addEventListener("message", onMessage);
      worker.addEventListener("error", onError, { once: true });
    }
  });
}

/**
 * Starts `count` workers over the module and its shared memory, and resolves once each is ready
 * to take a rayon thread from `receiver` (the address of the channel the pool sends them on).
 */
export async function startWorkers(module, memory, mainJS, count, receiver) {
  const data = { type: INIT, module, memory, mainJS, receiver };
  const url = new URL(import.meta.url);
  const started = [];
  try {
    for (let i = 0; i < count; i++) {
      if (isNode) {
        const worker = new threads.Worker(url, { workerData: data });
        worker.on("error", ignoreStartupError);
        started.push(worker);
      } else {
        const worker = new Worker(url, { type: "module" });
        started.push(worker);
        worker.postMessage(data);
      }
    }
    await Promise.all(started.map((w) => waitFor(w, READY)));
  } catch (error) {
    await Promise.allSettled(started.map((w) => Promise.resolve().then(() => w.terminate())));
    throw error;
  }
  // The pool's threads never end: once started, surface any unexpected runtime errors via stderr
  // and unref the workers so they do not keep the process alive.
  if (isNode) {
    for (const w of started) {
      w.off("error", ignoreStartupError);
      w.on("error", logWorkerError);
      w.unref();
    }
  }
  workers = workers.concat(started);
}
