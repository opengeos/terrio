//! Data parallelism: terrio's rayon thread pool in native builds and in WebAssembly built with
//! threads (`cfg(threads)`, the pool being started by the host: `initThreadPool` in `terrio-js`),
//! sequential loops in other WebAssembly builds. Results never depend on how the work is split:
//! each item is computed alone, and outputs keep the input order.
//!
//! The `_coarse` functions are for work that computes much and allocates little per item (tiles
//! and chunks to compress or decode, rows of pixels): in WebAssembly with threads, only they run
//! in parallel. Its allocator takes one lock that waiting threads spin on, so that fine-grained
//! work allocating as it goes (a JSON value or a geometry per feature) runs several times slower
//! on more threads; it runs on the calling thread there, as without threads.
//!
//! # One pool, which survives `fork()`
//!
//! All of terrio's parallel and background work runs on this module's pool, through its
//! functions:
//!
//! - the `map_*`, `for_each_owned*` and `chunks_mut*` functions, for data parallelism;
//! - `spawn`, for work in the background (native builds);
//! - `with_waiting_workers`, for scoped native I/O workers, cancelled and joined before a fork;
//! - `install`, around rayon code that cannot be written with the functions above, and around
//!   a call into a dependency that parallelizes with rayon by itself (`jpeg-decoder`,
//!   `jxl-oxide`): rayon's free functions and parallel iterators run on the pool of the thread
//!   that calls them, so inside `install` they run on this one.
//!
//! Nothing else may use rayon's global pool (`rayon::spawn`, `rayon::join`, `rayon::scope`, a
//! parallel iterator outside `install`) or start a pool of its own. The reason is `fork()`,
//! which Python's `multiprocessing` uses on Linux: the child has only the thread that called it.
//! A pool started before the fork exists in the child without its threads, so work given to it
//! waits forever; rayon's global pool cannot be started again. This one is per process: a
//! `pthread_atfork` handler counts forks in each child, and the first parallel call in a child
//! starts a new pool there. The parent's pool is left alone in the child, neither used nor
//! dropped, since its threads are not there to stop. A fork also waits for the background work
//! running (`spawn`) to finish, so that a child never copies an initialization half done, which
//! would block it: the EPSG table that `crs::prefetch` builds. Background jobs that would start
//! meanwhile are set aside, off the pool, and queued again when the last fork in progress is done:
//! none of them holds a thread of the pool in the meantime.

//! Data-parallel closures must use resolved, captured options and return diagnostics explicitly.
//! Thread-local configuration and warnings stay on their originating thread. Contention can
//! select serial execution on that thread instead of a worker, so closures that consult thread
//! locals can observe different state; placement does not promise to propagate those locals.
//!
//! In native builds, a worker of another rayon pool (a pool of the caller's own) that waits on this
//! one does so from a thread of its own: waiting through rayon, it would run its own pool's other
//! jobs on its stack meanwhile, nested in its call (see `without_stealing`). A fork waits for that
//! thread, as for `map_waiting`'s, until the call it waits for has ended.

// The one place rayon is called directly: the methods clippy.toml disallows elsewhere.
#![allow(clippy::disallowed_methods)]

#[cfg(threads)]
use rayon::prelude::*;

/// The pool of native builds, one per process (see the module's documentation).
#[cfg(not(target_family = "wasm"))]
mod native {
    use std::sync::atomic::{AtomicPtr, AtomicU64, AtomicUsize, Ordering};

    /// A pool, with the number of forks of the process that started it.
    struct Started {
        forks: u64,
        pool: rayon::ThreadPool,
        /// The pool's threads that have run the pool's first job (see [`start`]); read by tests.
        #[cfg_attr(not(all(test, unix)), allow(dead_code))]
        warmed: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    /// This process's pool, once started. A pool is never freed once published, so references to
    /// it stay valid; the one a child replaces is its parent's, whose threads it does not have.
    static POOL: AtomicPtr<Started> = AtomicPtr::new(std::ptr::null_mut());
    /// Zero before configuration or first use, then either an explicit cap or the default
    /// sentinel. The first pool startup and the setter compete for the same initial state.
    static THREAD_LIMIT: AtomicUsize = AtomicUsize::new(0);
    const DEFAULT_THREADS: usize = usize::MAX;

    pub(super) fn set_max_threads(threads: usize) -> crate::Result<()> {
        let max = rayon::max_num_threads().min(DEFAULT_THREADS - 1);
        if !(1..=max).contains(&threads) {
            return Err(crate::Error::InvalidArgument(format!("thread limit must be between 1 and {max}")));
        }
        THREAD_LIMIT.compare_exchange(0, threads, Ordering::Relaxed, Ordering::Relaxed).map_err(|state| {
            crate::Error::InvalidArgument(if state == DEFAULT_THREADS {
                "terrio's default number of threads is already in use: set the limit before the first parallel operation".into()
            } else {
                "terrio's native thread limit has already been set".into()
            })
        })?;
        Ok(())
    }

    pub(super) fn explicit_thread_limit() -> Option<usize> {
        match THREAD_LIMIT.load(Ordering::Relaxed) {
            0 | DEFAULT_THREADS => None,
            threads => Some(threads),
        }
    }
    /// The forks this process descends from, counted in each child by `child` (Unix).
    static FORKS: AtomicU64 = AtomicU64::new(0);

    /// The generation of guards belonging to this process, advanced in the child after a fork.
    pub(super) fn fork_generation() -> u64 {
        FORKS.load(Ordering::Acquire)
    }
    /// Whether [`prepare`], [`parent`] and [`child`] are registered.
    #[cfg(unix)]
    static HANDLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    /// The background jobs running (the low 32 bits), and [`FORK`] times the forks in progress,
    /// which wait for them to finish: counted, so that the jobs held back by forks from several
    /// threads at once start only once the last is done. Sequentially consistent throughout, as
    /// [`hold_back`] and [`end_fork`] each write one of `GATE` and [`HELD_BACK`] and then read
    /// the other.
    static GATE: AtomicU64 = AtomicU64::new(0);
    const FORK: u64 = 1 << 32;
    /// The jobs running, in [`GATE`].
    #[cfg(unix)]
    const JOBS: u64 = FORK - 1;
    /// How long a fork sleeps between checks for the background jobs running.
    #[cfg(unix)]
    const NAP: std::time::Duration = std::time::Duration::from_micros(50);
    /// Active waiting batches whose workers must stop before a fork can copy thread state. Entries
    /// are added after Running::enter and removed before its guard drops. The registry itself
    /// is held across fork too, because another forking thread may inspect it without a job.
    #[cfg(unix)]
    static CANCELLATIONS: std::sync::Mutex<Vec<std::sync::Arc<std::sync::atomic::AtomicBool>>> = std::sync::Mutex::new(Vec::new());

    #[cfg(unix)]
    fn cancellations() -> std::sync::MutexGuard<'static, Vec<std::sync::Arc<std::sync::atomic::AtomicBool>>> {
        CANCELLATIONS.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    #[cfg(unix)]
    pub(super) struct CancelOnFork(std::sync::Arc<std::sync::atomic::AtomicBool>);

    #[cfg(unix)]
    pub(super) fn cancel_on_fork(flag: std::sync::Arc<std::sync::atomic::AtomicBool>) -> CancelOnFork {
        cancellations().push(flag.clone());
        // A fork may have inspected the registry after this job was counted but before its
        // flag was published. In that case this registering thread publishes cancellation.
        if GATE.load(Ordering::SeqCst) >= FORK {
            flag.store(true, Ordering::SeqCst);
        }
        CancelOnFork(flag)
    }

    #[cfg(unix)]
    impl Drop for CancelOnFork {
        fn drop(&mut self) {
            let mut active = cancellations();
            if let Some(index) = active.iter().position(|flag| std::sync::Arc::ptr_eq(flag, &self.0)) {
                active.swap_remove(index);
            }
        }
    }

    #[cfg(unix)]
    pub(super) fn hold_for_fork(held: &mut Vec<Box<dyn std::any::Any>>) {
        held.push(Box::new(cancellations()));
    }

    #[cfg(all(test, unix))]
    pub(super) fn all_cancellations_signaled() -> bool {
        let active = cancellations();
        !active.is_empty() && active.iter().all(|flag| flag.load(Ordering::SeqCst))
    }

    /// The background jobs held back by the forks in progress, newest first (see [`submit`]).
    static HELD_BACK: AtomicPtr<HeldBack> = AtomicPtr::new(std::ptr::null_mut());

    /// A background job in [`HELD_BACK`], with the one held back before it.
    struct HeldBack {
        job: Box<dyn FnOnce() + Send>,
        next: *mut HeldBack,
    }

    /// The pool of this process, if started, without starting it.
    pub(super) fn started() -> Option<&'static rayon::ThreadPool> {
        // SAFETY: a published pool is never freed.
        unsafe { POOL.load(Ordering::Acquire).as_ref() }.filter(|s| s.forks == FORKS.load(Ordering::Acquire)).map(|s| &s.pool)
    }

    /// The pool of this process, started on first use.
    pub(super) fn pool() -> &'static rayon::ThreadPool {
        let p = POOL.load(Ordering::Acquire);
        // SAFETY: a published pool is never freed.
        match unsafe { p.as_ref() } {
            Some(s) if s.forks == FORKS.load(Ordering::Acquire) => &s.pool,
            _ => start(p),
        }
    }

    /// The number of threads of this process's pool, without starting it. Asked for, it settles
    /// whether a limit was set, as starting the pool does.
    pub(super) fn pool_threads() -> usize {
        match started() {
            Some(pool) => pool.current_num_threads(),
            None => {
                #[cfg(unix)]
                register();
                settled_threads(FORKS.load(Ordering::Acquire))
            }
        }
    }

    /// The number of threads of this process's pool without starting it or settling the default
    /// thread policy against [`set_max_threads`].
    pub(super) fn pool_threads_hint() -> usize {
        match started() {
            Some(pool) => pool.current_num_threads(),
            None => {
                #[cfg(unix)]
                register();
                configured_or_default_threads(FORKS.load(Ordering::Acquire))
            }
        }
    }

    /// The number of threads the pool of a process of `forks` forks starts with: the limit set, else
    /// rayon's default, computed once a process (it reads files on Linux) and kept.
    fn settled_threads(forks: u64) -> usize {
        let _ = THREAD_LIMIT.compare_exchange(0, DEFAULT_THREADS, Ordering::Relaxed, Ordering::Relaxed);
        configured_or_default_threads(forks)
    }

    /// The explicit limit if set, else rayon's default cached per process generation, without
    /// modifying [`THREAD_LIMIT`].
    fn configured_or_default_threads(forks: u64) -> usize {
        // The forks, and the threads in the low 32 bits: 0 before the first process asks. No lock,
        // which a fork could leave held in the child.
        static DEFAULT: AtomicU64 = AtomicU64::new(0);
        if let Some(limit) = explicit_thread_limit() {
            return limit;
        }
        let kept = DEFAULT.load(Ordering::Acquire);
        let threads = kept & u64::from(u32::MAX);
        if threads > 0 && kept >> 32 == forks & u64::from(u32::MAX) {
            return threads as usize;
        }
        let cores = || std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
        let threads = default_threads(|name| std::env::var(name).ok(), cores).clamp(1, rayon::max_num_threads().min(u32::MAX as usize));
        // Threads asking at once keep the first one's answer.
        match DEFAULT.compare_exchange(kept, forks << 32 | threads as u64, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => threads,
            Err(other) => (other & u64::from(u32::MAX)) as usize,
        }
    }

    /// The threads rayon starts a pool with when it is given no number (rayon-core 1.13,
    /// `ThreadPoolBuilder::get_num_threads`), from the environment and the number of cores.
    pub(super) fn default_threads(var: impl Fn(&str) -> Option<String>, cores: impl FnOnce() -> usize) -> usize {
        let number = |name| var(name).and_then(|v| v.parse::<usize>().ok());
        match (number("RAYON_NUM_THREADS"), number("RAYON_RS_NUM_CPUS")) {
            (Some(threads @ 1..), _) => threads,
            (None, Some(threads @ 1..)) => threads,
            _ => cores(),
        }
    }

    /// Starts this process's pool, `seen` being the one published, if any, which another process
    /// started (this process's parent), unless another thread starts this process's first.
    #[cold]
    fn start(mut seen: *mut Started) -> &'static rayon::ThreadPool {
        // Registered before the pool starts, so that every fork after it is counted.
        #[cfg(unix)]
        register();
        let forks = FORKS.load(Ordering::Acquire);
        // rayon's defaults, as its global pool has: `RAYON_NUM_THREADS` threads, else one a core.
        // A job spawned on the pool that panics stops there, the panic hook having reported it:
        // without a handler, rayon aborts the process (rayon-core 1.13). This covers `spawn` and a
        // `rayon::spawn` by a dependency inside `install`; `join`, `scope` and parallel iterators
        // still give the panic to their caller. A job's result reaches its caller through a
        // channel or a lazily initialized value, so the caller sees a closed channel (an error) or
        // an uninitialized value (computed again on its own thread). Under memory pressure, a
        // decoder that panics on a failed allocation (`ruzstd`'s ring buffer did, in the EPSG table
        // `crs::prefetch` loads) thus no longer aborts a process that would answer.
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(settled_threads(forks))
            .thread_name(|i| format!("terrio-par-{i}"))
            .panic_handler(|_| {})
            .build()
            .expect("terrio's thread pool starts");
        // Each thread of the pool runs a first job before the pool is used, so that none of them is
        // still starting, nor making a one-time initialization, when the call that started the
        // pool returns: a child forked then would inherit what the thread held, and wait for it
        // forever. A thread starting (or ending) holds the standard library's record of the
        // threads' stack guards (1.95: `stack_overflow::thread_info::LOCK`), without which the
        // child can start no thread. And the process's first thread to look for work initializes
        // crossbeam-epoch's global collector (a `OnceLock`, `COLLECTOR`), on which every thread of
        // the child's pool would then wait. A thread takes this job by stealing it from its own
        // queue of broadcasts, which it does once started, and which uses the collector.
        let warmed = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let w = warmed.clone();
        super::without_stealing(|| {
            pool.broadcast(move |_| {
                w.fetch_add(1, Ordering::AcqRel);
            })
        });
        let new = Box::into_raw(Box::new(Started { forks, pool, warmed }));
        loop {
            match POOL.compare_exchange(seen, new, Ordering::AcqRel, Ordering::Acquire) {
                // SAFETY: published, `new` is never freed.
                Ok(_) => return unsafe { &(*new).pool },
                // SAFETY: a published pool is never freed.
                Err(other) => match unsafe { other.as_ref() } {
                    Some(s) if s.forks == forks => {
                        // Another thread started this process's pool first: this one stops.
                        // SAFETY: `new` was never published.
                        drop(unsafe { Box::from_raw(new) });
                        return &s.pool;
                    }
                    _ => seen = other,
                },
            }
        }
    }

    /// Registers [`prepare`], [`parent`] and [`child`] with `pthread_atfork`, once. Threads racing
    /// here may all register: a fork then runs them several times, which serves as well (the
    /// locks are taken by the first [`prepare`], and the others find none to take).
    #[cfg(unix)]
    pub(super) fn register() {
        if !HANDLED.load(Ordering::Acquire) {
            // SAFETY: the handlers are functions without arguments, as `pthread_atfork` wants.
            // It fails only for lack of memory; then the handlers are tried again next time.
            if unsafe { libc::pthread_atfork(Some(prepare), Some(parent), Some(child)) } == 0 {
                HANDLED.store(true, Ordering::Release);
            }
        }
    }

    #[cfg(unix)]
    thread_local! {
        /// The process-wide locks the forking thread holds across a fork (see [`prepare`]).
        static HELD: std::cell::RefCell<Vec<Box<dyn std::any::Any>>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    /// Runs `f` in the background on the pool, unless a fork is waiting for the background work
    /// running, in which case `f` starts after the fork.
    pub(super) fn spawn(f: impl FnOnce() + Send + 'static) {
        submit(Box::new(f));
    }

    /// Queues a background job on the pool. A job that would start while a fork is in progress is
    /// set aside in [`HELD_BACK`] until the last fork in progress ends, and its thread goes on with
    /// other work. That thread may be running, further down its stack, a job the fork waits for
    /// (a thread waiting for part of its parallel work runs queued work meanwhile), so the held
    /// back job must not wait on it. Nor may it go back to the pool's queue: queued from a thread
    /// of the pool, it would go to that thread's own queue, whose newest job the thread runs first,
    /// so the thread would run it again and again for the length of the fork, never helping with
    /// the work of the jobs the fork waits for, nor running other parallel work, nor reaching the
    /// work queued below it (when a running job queued it: that job's own parallel work).
    fn submit(f: Box<dyn FnOnce() + Send>) {
        pool().spawn(move || match Running::enter() {
            Some(_running) => f(),
            None => hold_back(f),
        });
    }

    /// Sets `job` aside in [`HELD_BACK`] (see [`submit`]).
    fn hold_back(job: Box<dyn FnOnce() + Send>) {
        let node = Box::into_raw(Box::new(HeldBack { job, next: std::ptr::null_mut() }));
        let mut head = HELD_BACK.load(Ordering::SeqCst);
        loop {
            // SAFETY: `node` is not published yet, so this thread alone has it.
            unsafe { (*node).next = head };
            match HELD_BACK.compare_exchange_weak(head, node, Ordering::SeqCst, Ordering::SeqCst) {
                Ok(_) => break,
                Err(now) => head = now,
            }
        }
        // The last fork in progress may have ended since `Running::enter` saw it, and its
        // `end_fork` taken the jobs held back before this one: then this one is queued here.
        if GATE.load(Ordering::SeqCst) < FORK {
            release_held_back();
        }
    }

    /// Queues the jobs in [`HELD_BACK`] again, oldest first.
    fn release_held_back() {
        let mut node = HELD_BACK.swap(std::ptr::null_mut(), Ordering::SeqCst);
        let mut jobs = Vec::new();
        while !node.is_null() {
            // SAFETY: nodes come from `Box::into_raw` in `hold_back`, and the swap above took
            // these out of the list, whole, for this thread alone.
            let held = unsafe { Box::from_raw(node) };
            node = held.next;
            jobs.push(held.job);
        }
        for job in jobs.into_iter().rev() {
            submit(job);
        }
    }

    /// A background job running, counted in [`GATE`] while it lives (also the threads of a
    /// [`super::map_waiting`], and the thread a worker of another pool waits from in
    /// [`super::without_stealing`]).
    pub(super) struct Running;

    impl Running {
        /// Counts a job as running, unless a fork is in progress.
        pub(super) fn enter() -> Option<Self> {
            let mut g = GATE.load(Ordering::SeqCst);
            loop {
                if g >= FORK {
                    return None;
                }
                match GATE.compare_exchange_weak(g, g + 1, Ordering::SeqCst, Ordering::SeqCst) {
                    Ok(_) => return Some(Self),
                    Err(now) => g = now,
                }
            }
        }
    }

    impl Drop for Running {
        fn drop(&mut self) {
            GATE.fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// Counts a fork as in progress, and waits for the background jobs running to finish; those
    /// that would start from then on are held back (see [`submit`]).
    #[cfg(unix)]
    pub(super) fn begin_fork() {
        GATE.fetch_add(FORK, Ordering::SeqCst);
        for flag in cancellations().iter() {
            flag.store(true, Ordering::SeqCst);
        }
        while GATE.load(Ordering::SeqCst) & JOBS != 0 {
            std::thread::sleep(NAP);
        }
    }

    /// Counts a fork in progress as done, in the parent: the last of them to end queues the jobs
    /// held back again.
    #[cfg(unix)]
    pub(super) fn end_fork() {
        if GATE.fetch_sub(FORK, Ordering::SeqCst) - FORK < FORK {
            release_held_back();
        }
    }

    /// Before a fork, in the forking thread: waits for the background jobs running to finish,
    /// and holds back those about to start; then takes the process-wide locks of terrio's modules
    /// (see [`super::hold_locks`]), so that no other thread holds one when the process is copied.
    #[cfg(unix)]
    extern "C" fn prepare() {
        begin_fork();
        let _ = HELD.try_with(|held| {
            if let Ok(mut held) = held.try_borrow_mut()
                && held.is_empty()
            {
                super::hold_locks(&mut held);
            }
        });
    }

    /// Lets go of the locks [`prepare`] took.
    #[cfg(unix)]
    fn release_locks() {
        let _ = HELD.try_with(|held| {
            if let Ok(mut held) = held.try_borrow_mut() {
                held.clear();
            }
        });
    }

    /// After a fork, in the parent: the locks are let go, and the background jobs held back
    /// start, unless another fork is in progress.
    #[cfg(unix)]
    extern "C" fn parent() {
        release_locks();
        end_fork();
    }

    /// After a fork, in the child, where only the forking thread is left: the locks, which that
    /// thread holds, are let go; no job runs, and the pool is started again on first use. The
    /// jobs held back are the parent's, like its pool: left alone, neither run nor dropped.
    /// Besides unlocking (atomics, a futex wake) and freeing the guards (glibc's malloc is usable
    /// in the child once `fork` returns), only atomics here, as a child of a process with threads
    /// may only call async-signal-safe functions until `exec`. The one lock taken, of the files of
    /// a memory limit's budget, is among those just let go, and is only tried.
    #[cfg(unix)]
    extern "C" fn child() {
        release_locks();
        HELD_BACK.store(std::ptr::null_mut(), Ordering::SeqCst);
        GATE.store(0, Ordering::SeqCst);
        // Other threads' guards are gone; surviving caller guards belong to the old generation.
        super::OUTSIDE_ON_POOL.store(false, Ordering::SeqCst);
        super::OUTSIDE_CALLERS.store(0, Ordering::SeqCst);
        crate::geotiff::reset_decode_workers_after_fork();
        #[cfg(remote)]
        crate::http::budget_after_fork();
        FORKS.fetch_add(1, Ordering::AcqRel);
    }

    /// Whether a fork is waiting for the background work running.
    #[cfg(unix)]
    pub(super) fn fork_in_progress() -> bool {
        GATE.load(Ordering::SeqCst) >= FORK
    }

    /// The threads of this process's pool that have run its first job, and the pool's threads.
    #[cfg(all(test, unix))]
    pub(super) fn threads_warmed() -> (usize, usize) {
        let s = pool();
        // SAFETY: a published pool is never freed; `pool()` published this process's.
        let started = unsafe { &*POOL.load(Ordering::Acquire) };
        (started.warmed.load(Ordering::Acquire), s.current_num_threads())
    }
}

/// Takes the process-wide locks of terrio's modules, for a fork (`native::prepare`): the decoded
/// chunks' cache, the spare TIFF decoders, the remote files' cache, the requests in flight, the
/// request statistics, path options and retry warnings, the process's HTTP agent, the STAC
/// tokens, the allow-list, the files in memory, the grids' caches, the warper's nodata warnings
/// and the open Zarr arrays' shared chunk handles. Each is held for map operations (the agent while
/// one is built) only, never while another is taken, so any order is free of deadlocks.
#[cfg(all(unix, not(target_family = "wasm")))]
fn hold_locks(held: &mut Vec<Box<dyn std::any::Any>>) {
    crate::block_cache::hold_for_fork(held);
    crate::geotiff::hold_for_fork(held);
    crate::formats::hold_for_fork(held);
    crate::memfs::hold_for_fork(held);
    crate::crs::hold_for_fork(held);
    crate::ops::warp::hold_for_fork(held);
    #[cfg(feature = "zarr")]
    crate::drivers::zarr::hold_for_fork(held);
    native::hold_for_fork(held);
    #[cfg(remote)]
    {
        crate::stac::hold_for_fork(held);
        crate::http::hold_for_fork(held);
    }
}

/// Makes sure that a fork holds the process-wide locks (see [`hold_locks`]), so that a child
/// never starts with one locked by a thread it does not have: called by the modules that keep
/// state behind such a lock, before taking it. One atomic load once registered.
#[inline]
pub(crate) fn fork_safe() {
    #[cfg(all(unix, not(target_family = "wasm")))]
    native::register();
}

/// Sets the worker limit for terrio's native CPU pool and built-in GeoTIFF chunk decoding.
///
/// Call once, before any terrio operation starts the pool. The positive limit overrides
/// `RAYON_NUM_THREADS`, and child processes created by `fork()` inherit the setting and start
/// their own pool when needed. Without this call, terrio uses its usual thread settings.
///
/// During GeoTIFF chunk decoding, the limit includes the calling thread when it places chunks
/// alongside decoder workers. Band-copy workers of pixel-interleaved windows share this budget
/// with decoders. Other application threads, including concurrent terrio callers,
/// can run independently. I/O and streaming workers and external backends have separate thread
/// policies. This API is available on native targets.
///
/// # Errors
///
/// Returns [`crate::Error::InvalidArgument`] if the count is zero or exceeds the pool's
/// supported limit, if the limit has already been set, or if pool startup has begun or an
/// operation has already shared its work out by the default number of threads.
///
/// ```no_run
/// fn main() -> terrio::Result<()> {
///     terrio::set_max_threads(2)?;
///     let _raster = terrio::open_raster("terrain.tif")?;
///     Ok(())
/// }
/// ```
#[cfg(not(target_family = "wasm"))]
pub fn set_max_threads(threads: usize) -> crate::Result<()> {
    native::set_max_threads(threads)
}

/// Returns the explicit process-wide worker limit set by [`set_max_threads`], if any.
///
/// Does not initialize the native thread pool. Returns `None` when no explicit limit has been set
/// (the default `RAYON_NUM_THREADS` / core-count policy applies).
#[cfg(not(target_family = "wasm"))]
pub fn max_threads() -> Option<usize> {
    native::explicit_thread_limit()
}

/// The application-configured cap, if any. Before choosing between the default and capped
/// worker paths, use `threads()` to settle a possible race between initialization and setting it.
#[cfg(not(target_family = "wasm"))]
pub(crate) fn explicit_thread_limit() -> Option<usize> {
    native::explicit_thread_limit()
}

thread_local! {
    /// Per-thread scoped concurrency cap set by [`with_thread_limit`].
    /// `0` means no scoped limit is active on this thread.
    static SCOPED_LIMIT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Restores the calling thread's previous scoped thread limit on drop (including unwind). Not
/// `Send`: it restores the thread that entered.
pub(crate) struct ScopedLimitGuard(usize, std::marker::PhantomData<*const ()>);

impl ScopedLimitGuard {
    #[inline]
    pub(crate) fn enter(limit: usize) -> Self {
        Self(enter_thread_limit(limit), std::marker::PhantomData)
    }
}

impl Drop for ScopedLimitGuard {
    #[inline]
    fn drop(&mut self) {
        exit_thread_limit(self.0);
    }
}

/// Runs `f` with a per-thread concurrency limit of at most `limit` threads on the calling thread.
///
/// The scoped cap applies to terrio's data-parallel operations (such as overview building,
/// reprojection, rasterization, and vector/point-cloud processing) as well as built-in GeoTIFF
/// chunk decoding and band-copy workers initiated on the calling thread. A limit of `0` is
/// treated as `1` (run on the calling thread).
///
/// Nested calls compose by taking the minimum of the outer and inner limits, and the previous
/// limit is always restored when `f` returns or unwinds. The effective budget is also bounded by
/// any process-wide cap configured with `set_max_threads`. Other threads are unaffected, and
/// fork safety and serialization of overlapping outside pool calls are preserved.
///
/// Third-party codecs that parallelize internally on the shared pool (`jpeg-decoder`, `jxl-oxide`),
/// network I/O workers, and external backends follow their own policies or the process-wide pool
/// size set by `set_max_threads`. On single-threaded WebAssembly builds, `f` runs directly on the
/// calling thread.
///
/// ```
/// let sum: usize = terrio::with_thread_limit(2, || (0..10).sum());
/// assert_eq!(sum, 45);
/// ```
pub fn with_thread_limit<R>(limit: usize, f: impl FnOnce() -> R) -> R {
    let _guard = ScopedLimitGuard::enter(limit);
    f()
}

/// Returns the active scoped thread limit on the calling thread, if any.
#[inline]
pub(crate) fn scoped_thread_limit() -> Option<usize> {
    let limit = SCOPED_LIMIT.with(std::cell::Cell::get);
    (limit > 0).then_some(limit)
}

/// What a thread set for its own calls, for a thread that does part of its work: its thread limit, its
/// configuration scopes (such as the credentials and HTTP headers of remote files), and the policy of
/// the remote document it reads, which limits where those credentials go. All are thread-local.
#[cfg(not(target_family = "wasm"))]
pub(crate) struct CallerSettings {
    limit: Option<usize>,
    context: crate::stac::AssetReadContext,
}

#[cfg(not(target_family = "wasm"))]
impl CallerSettings {
    /// Those of the calling thread.
    pub(crate) fn capture() -> Self {
        let policy = crate::stac::AssetReadPolicy::current();
        Self { limit: scoped_thread_limit(), context: crate::stac::AssetReadContext::capture(policy) }
    }

    /// Runs `f`, on the thread started for the caller, with them. An error, `f` not run, when the
    /// policy no longer allows reads.
    pub(crate) fn run<R>(&self, f: impl FnOnce() -> crate::Result<R>) -> crate::Result<R> {
        let _context = self.context.enter()?;
        with_optional_limit(self.limit, f)
    }
}

/// Runs `f` with the thread limit `limit` captured on the thread that started this one, if it had one.
#[cfg(not(target_family = "wasm"))]
pub(crate) fn with_optional_limit<R>(limit: Option<usize>, f: impl FnOnce() -> R) -> R {
    match limit {
        Some(limit) => with_thread_limit(limit, f),
        None => f(),
    }
}

/// What helper threads under test saw: the value of the option `tag` and the thread limit, noted by
/// [`note_helper`].
#[cfg(test)]
pub(crate) static HELPERS: std::sync::Mutex<Vec<(Option<String>, Option<usize>)>> = std::sync::Mutex::new(Vec::new());

/// Notes, in a helper thread under test, the option `tag` and the thread limit it runs with.
#[cfg(test)]
pub(crate) fn note_helper(tag: &str) {
    HELPERS.lock().unwrap().push((crate::config::get(tag), scoped_thread_limit()));
}

/// Enters a scoped thread limit on the calling thread and returns an opaque token to pass to
/// [`exit_thread_limit`]. Shared by [`ScopedLimitGuard`] and language bindings implementing
/// context managers.
#[inline]
pub(crate) fn enter_thread_limit(limit: usize) -> usize {
    let limit = limit.max(1);
    SCOPED_LIMIT.with(|cell| {
        let prev = cell.get();
        let effective = if prev == 0 { limit } else { prev.min(limit) };
        cell.set(effective);
        prev
    })
}

/// Restores the scoped thread limit saved by [`enter_thread_limit`].
#[inline]
pub(crate) fn exit_thread_limit(previous: usize) {
    SCOPED_LIMIT.with(|cell| cell.set(previous));
}

/// Count a scoped native worker batch until all its threads have joined. When a fork is
/// already in progress the caller must do its work serially.
#[cfg(not(target_family = "wasm"))]
pub(crate) fn count_scoped_workers() -> Option<impl Drop> {
    fork_safe();
    native::Running::enter()
}

/// The fork generation of this process, incremented in each child after `fork()`.
#[cfg(not(target_family = "wasm"))]
pub(crate) fn fork_generation() -> u64 {
    native::fork_generation()
}

/// Whether a fork is waiting for the background work running: work waiting on another thread
/// stops waiting then, as the fork cancels I/O batches (see [`with_waiting_workers`]), and a
/// GRIB reader waiting for a band another reader decodes ([`crate::block_cache::wait_decoded`])
/// stops waiting and decodes it itself. A thread helping a call ([`map_range_helped`]) leaves it.
#[cfg(any(remote, feature = "grib", all(threads, not(target_family = "wasm"))))]
pub(crate) fn fork_pending() -> bool {
    #[cfg(all(unix, not(target_family = "wasm")))]
    return native::fork_in_progress();
    #[cfg(not(all(unix, not(target_family = "wasm"))))]
    false
}

/// A fork in progress in this process, for tests of work that must notice one; it ends when
/// dropped.
#[cfg(all(test, unix, not(target_family = "wasm")))]
pub(crate) struct ForkInProgress;

#[cfg(all(test, unix, not(target_family = "wasm")))]
impl ForkInProgress {
    pub(crate) fn begin() -> Self {
        native::begin_fork();
        Self
    }
}

#[cfg(all(test, unix, not(target_family = "wasm")))]
impl Drop for ForkInProgress {
    fn drop(&mut self) {
        native::end_fork();
    }
}

/// Runs a native I/O batch with its worker threads counted until they have joined. A fork
/// cancels the batch before waiting for its threads. When a fork already holds background
/// work back, `work(false)` runs without worker threads instead, as map_waiting's fallback does.
#[cfg(remote)]
pub(crate) fn with_waiting_workers<R>(cancel: std::sync::Arc<std::sync::atomic::AtomicBool>, work: impl FnOnce(bool) -> R) -> R {
    if let Some(_running) = count_scoped_workers() {
        #[cfg(unix)]
        let _cancel = native::cancel_on_fork(cancel);
        #[cfg(not(unix))]
        let _ = cancel;
        work(true)
    } else {
        work(false)
    }
}

/// A thread pool parallel work runs on: [`native::pool`], or the one the host started in
/// WebAssembly.
#[cfg(threads)]
struct Pool(&'static rayon::ThreadPool);

/// Whether a call from a thread outside the pool has its parallel work on the pool. While one
/// has, another outside call runs serially instead of queueing on the pool (see
/// [`Pool::enter`]). A fork clears it; surviving guards must not change the child's.
#[cfg(all(threads, not(target_family = "wasm")))]
static OUTSIDE_ON_POOL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Outside caller threads currently executing inside [`Pool::run`] (either on the pool or on the
/// serial fallback). Used together with active GeoTIFF decode workers so concurrent outside callers
/// do not oversubscribe the machine by waking the full Rayon pool on top of already-busy cores.
#[cfg(all(threads, not(target_family = "wasm")))]
static OUTSIDE_CALLERS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[cfg(all(threads, not(target_family = "wasm")))]
thread_local! {
    /// Nesting depth of active [`OutsideCallerGuard`]s on the calling thread so nested `par`
    /// calls from serial outside work never double-count the calling thread in [`OUTSIDE_CALLERS`].
    static OUTSIDE_CALLER_DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(all(threads, not(target_family = "wasm")))]
struct OutsideCallerGuard {
    forks: u64,
    counted: bool,
}

#[cfg(all(threads, not(target_family = "wasm")))]
impl OutsideCallerGuard {
    fn enter() -> Self {
        let forks = native::fork_generation();
        let counted = OUTSIDE_CALLER_DEPTH.with(|depth| {
            let prev = depth.get();
            depth.set(prev + 1);
            prev == 0
        });
        if counted {
            OUTSIDE_CALLERS.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        }
        Self { forks, counted }
    }
}

#[cfg(all(threads, not(target_family = "wasm")))]
impl Drop for OutsideCallerGuard {
    fn drop(&mut self) {
        OUTSIDE_CALLER_DEPTH.with(|depth| depth.set(depth.get().saturating_sub(1)));
        if self.counted && self.forks == native::fork_generation() {
            OUTSIDE_CALLERS.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
        }
    }
}

/// Number of *other* outside caller threads currently inside [`Pool::run`], excluding the calling
/// thread whether it is entering an outermost call or a nested `par` call from serial work.
#[cfg(all(threads, not(target_family = "wasm")))]
#[inline]
fn other_outside_callers() -> usize {
    let self_counted = usize::from(OUTSIDE_CALLER_DEPTH.with(std::cell::Cell::get) > 0);
    OUTSIDE_CALLERS.load(std::sync::atomic::Ordering::Relaxed).saturating_sub(self_counted)
}

/// How a [`Pool`] call runs: on the pool, or serially on the calling thread (see [`Pool::enter`]).
/// In WebAssembly `enter` only returns `Pool`, so the serial variant is never built there.
#[cfg(threads)]
#[cfg_attr(target_family = "wasm", allow(dead_code))]
enum Enter {
    /// Runs on the caller's thread without holding the pool, so a nested `par` call inside it
    /// can take the pool when no other outside call holds it.
    Serial,
    Pool(Option<OutsideGuard>),
}

/// Holds the pool for one outside thread's call while it lives; does nothing in WebAssembly.
#[cfg(threads)]
#[cfg_attr(target_family = "wasm", allow(dead_code))]
struct OutsideGuard {
    #[cfg(not(target_family = "wasm"))]
    forks: u64,
}

#[cfg(all(threads, not(target_family = "wasm")))]
impl Drop for OutsideGuard {
    fn drop(&mut self) {
        // The forking thread can retain a guard while new child work holds the child's pool.
        if self.forks == native::fork_generation() {
            OUTSIDE_ON_POOL.store(false, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

#[cfg(threads)]
impl Pool {
    fn install<R: Send>(&self, f: impl FnOnce() -> R + Send) -> R {
        without_stealing(|| self.0.install(f))
    }

    /// Whether an outside call now would not work on the pool: another holds it, or the outside
    /// callers and decode workers leave it fewer than two threads (as [`pool_for`] counts them).
    fn contended(&self) -> bool {
        #[cfg(not(target_family = "wasm"))]
        {
            let busy = other_outside_callers().saturating_add(crate::geotiff::active_decode_workers());
            busy.saturating_add(1) >= self.0.current_num_threads() || OUTSIDE_ON_POOL.load(std::sync::atomic::Ordering::Relaxed)
        }
        #[cfg(target_family = "wasm")]
        {
            false
        }
    }

    /// Applies placement; a call on the pool keeps its outside guard until it returns or unwinds.
    fn run<R: Send>(&self, f: impl FnOnce(bool) -> R + Send) -> R {
        #[cfg(not(target_family = "wasm"))]
        let _caller = self.0.current_thread_index().is_none().then(OutsideCallerGuard::enter);
        match self.enter() {
            Enter::Serial => f(false),
            Enter::Pool(_outside) => self.install(|| f(true)),
        }
    }

    /// Uses the pool for its workers and for one outside call at a time, which holds a guard for
    /// the whole call; an outside call overlapping it runs serially. Serial calls do not hold the
    /// pool: two outside threads at work keep it busy with one of their calls while the other
    /// runs on its own thread, rather than both running serially. Serial work must not use
    /// rayon's iterators, which would enter its global pool. A nested `par` call made from serial
    /// work can take the pool when it is free, so it must not hold a lock that a pool job takes.
    ///
    /// Thread-local configuration and warnings do not follow work to pool threads.
    /// Serial fallback observes the caller's state, so that observation can depend on
    /// contention. Capture resolved options and return warnings explicitly from worker work.
    fn enter(&self) -> Enter {
        #[cfg(not(target_family = "wasm"))]
        {
            if self.0.current_thread_index().is_none() {
                use std::sync::atomic::Ordering::Relaxed;
                // When other outside callers and active GeoTIFF decode workers already occupy
                // every slot of the pool, keep this call on the calling thread instead of waking
                // Rayon workers into an oversubscribed machine.
                let busy = other_outside_callers().saturating_add(crate::geotiff::active_decode_workers());
                if busy >= self.0.current_num_threads() {
                    return Enter::Serial;
                }
                return match OUTSIDE_ON_POOL.compare_exchange(false, true, Relaxed, Relaxed) {
                    Ok(_) => Enter::Pool(Some(OutsideGuard { forks: native::fork_generation() })),
                    Err(_) => Enter::Serial,
                };
            }
            Enter::Pool(None)
        }
        #[cfg(target_family = "wasm")]
        {
            Enter::Pool(None)
        }
    }
}

/// The thread pool parallel work runs on in WebAssembly: the one the host started (see
/// [`set_thread_pool`]), never rayon's global pool, which would fall back to the calling thread
/// for good when used before the host's workers exist.
#[cfg(all(threads, target_family = "wasm"))]
static POOL: std::sync::OnceLock<rayon::ThreadPool> = std::sync::OnceLock::new();

/// Makes `pool` the thread pool of terrio's parallel work, in WebAssembly built with threads
/// (whose workers the host starts, as Web Workers or Node.js worker threads). Until it is set,
/// the work runs on the calling thread. Fails, giving the pool back, when one was set already.
#[cfg(all(threads, target_family = "wasm"))]
pub fn set_thread_pool(pool: rayon::ThreadPool) -> Result<(), rayon::ThreadPool> {
    POOL.set(pool)
}

/// Worker-task cap returned by [`pool_for`].
///
/// `propagate_scoped` is `true` only when the cap came from [`with_thread_limit`]: concurrency
/// coordination caps limit the number of worker tasks without installing `SCOPED_LIMIT` on worker
/// threads (which would alter `par::threads()` observed inside un-scoped closures).
#[cfg(threads)]
#[derive(Clone, Copy)]
struct TaskCap {
    limit: usize,
    propagate_scoped: bool,
}

/// The pool to run `pieces` pieces of work on, if any, along with an optional worker-task cap
/// when a tighter [`with_thread_limit`] or concurrent outside/decode activity is present.
/// Natively, work that rayon would not split, fewer than `split` pieces, runs on the calling
/// thread, as it did on rayon's global pool: in the same thread as the code around it.
#[cfg(threads)]
fn pool_for(coarse: bool, pieces: usize, split: usize) -> Option<(Pool, Option<TaskCap>)> {
    let scoped = scoped_thread_limit();
    if scoped == Some(1) {
        return None;
    }
    #[cfg(not(target_family = "wasm"))]
    {
        let _ = coarse;
        if pieces < split || explicit_thread_limit() == Some(1) {
            return None;
        }
        let pool = native::pool();
        let pool_n = pool.current_num_threads();
        if pool_n <= 1 {
            return None;
        }
        let mut cap = scoped.filter(|&limit| limit < pool_n).map(|limit| TaskCap { limit, propagate_scoped: true });
        if pool.current_thread_index().is_none() {
            let busy = other_outside_callers().saturating_add(crate::geotiff::active_decode_workers());
            if busy > 0 {
                let avail = pool_n.saturating_sub(busy);
                if avail <= 1 {
                    return None;
                }
                cap = Some(match cap {
                    Some(existing) => TaskCap { limit: existing.limit.min(avail), propagate_scoped: existing.propagate_scoped },
                    None => TaskCap { limit: avail, propagate_scoped: false },
                });
            }
        }
        Some((Pool(pool), cap))
    }
    #[cfg(target_family = "wasm")]
    {
        let _ = (pieces, split);
        let pool = POOL.get().filter(|_| coarse)?;
        let cap = scoped.filter(|&limit| limit < pool.current_num_threads()).map(|limit| TaskCap { limit, propagate_scoped: true });
        Some((Pool(pool), cap))
    }
}

/// Whether the calling thread may block until another thread ends work it does for it too (a
/// decode another reader of a file started): natively, a thread of no rayon pool. A worker of a
/// pool must not: while it waits for work of its own further up its stack, it may have taken a job
/// that waits for that very work. In WebAssembly, no thread blocks.
#[cfg(feature = "grib")]
pub(crate) fn may_wait_for_others() -> bool {
    #[cfg(not(target_family = "wasm"))]
    {
        rayon::current_thread_index().is_none()
    }
    #[cfg(target_family = "wasm")]
    {
        false
    }
}

/// The number of threads in terrio's pool, ignoring any per-thread scoped limit. It does not start
/// the pool: a read that decodes on threads of its own would have the pool's, looking for work,
/// compete with them.
pub(crate) fn pool_threads() -> usize {
    #[cfg(not(target_family = "wasm"))]
    {
        native::pool_threads()
    }
    #[cfg(target_family = "wasm")]
    {
        #[cfg(threads)]
        if let Some(p) = POOL.get() {
            return p.current_num_threads();
        }
        1
    }
}

/// The number of threads parallel work runs on, respecting any active [`with_thread_limit`].
pub(crate) fn threads() -> usize {
    match scoped_thread_limit() {
        None => pool_threads(),
        Some(1) => 1,
        Some(limit) => pool_threads().min(limit),
    }
}

/// The number of threads parallel work would currently run on, respecting any active
/// [`with_thread_limit`], without settling the default thread policy against `set_max_threads`.
/// Use only for non-binding hints such as memory allocation advice.
pub(crate) fn threads_hint() -> usize {
    #[cfg(not(target_family = "wasm"))]
    let pool = native::pool_threads_hint;
    #[cfg(target_family = "wasm")]
    let pool = pool_threads;
    match scoped_thread_limit() {
        None => pool(),
        Some(1) => 1,
        Some(limit) => pool().min(limit),
    }
}

/// Runs `f` on terrio's thread pool natively, and returns its result; in WebAssembly, on the
/// calling thread. For rayon code that the other functions cannot express, and for calls into a
/// dependency that parallelizes with rayon by itself: their parallel work then runs on this pool,
/// never on rayon's global pool (see the module's documentation). `f` runs on a thread of the
/// pool, so it does not see the calling thread's thread-local state (`config`, `warnings`).
pub(crate) fn install<R: Send>(f: impl FnOnce() -> R + Send) -> R {
    #[cfg(not(target_family = "wasm"))]
    {
        without_stealing(|| native::pool().install(f))
    }
    #[cfg(target_family = "wasm")]
    {
        f()
    }
}

/// Runs `wait`, which waits on terrio's pool, so that the calling thread runs nothing else in the
/// meantime. A worker of another rayon pool (a pool of the caller's own) waiting on this one through
/// rayon runs jobs of its own pool while it waits, nested on its stack: as many as that pool has
/// queued, such as reads of the VRT the waiting read is reading. Such a worker waits on a thread of
/// its own instead, which runs nothing else, counted as background work for the fork protocol from
/// before it starts until it has ended (see [`map_waiting`]). When a fork is in progress, or the OS
/// refuses the thread, the worker waits itself.
#[cfg(not(target_family = "wasm"))]
fn without_stealing<R: Send>(wait: impl FnOnce() -> R + Send) -> R {
    if rayon::current_thread_index().is_none() || native::started().is_some_and(|p| p.current_thread_index().is_some()) {
        return wait();
    }
    #[cfg(unix)]
    native::register();
    let Some(running) = native::Running::enter() else {
        return wait();
    };
    let wait = std::sync::Mutex::new(Some(wait));
    let take = || wait.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take().expect("the wait runs once");
    let waited = std::thread::scope(|s| {
        std::thread::Builder::new().name("terrio-wait".into()).spawn_scoped(s, || take()()).ok().map(|waiter| waiter.join())
    });
    drop(running);
    match waited {
        Some(waited) => waited.unwrap_or_else(|p| std::panic::resume_unwind(p)),
        // Without its waiting thread, this worker waits itself and may run its pool's other jobs:
        // this wait no longer counts for a fork.
        None => take()(),
    }
}

/// Runs `wait`: WebAssembly has no thread of its own to wait from.
#[cfg(all(threads, target_family = "wasm"))]
fn without_stealing<R: Send>(wait: impl FnOnce() -> R + Send) -> R {
    wait()
}

/// Runs `f` in the background on terrio's thread pool (native builds). A fork waits for the
/// background work running to finish (see the module's documentation), so `f` must be short, and
/// must not wait for other background work. A panic in `f` stops `f` alone, never the process:
/// the panic hook reports it, and a channel `f` would answer through is closed.
#[cfg(not(target_family = "wasm"))]
pub(crate) fn spawn(f: impl FnOnce() + Send + 'static) {
    native::spawn(f);
}

/// Runs `tasks` bounded worker closures on the active Rayon pool, installing `sub_limit` on each
/// worker when `cap.propagate_scoped` is set so nested `par` calls stay within an enclosing
/// [`with_thread_limit`]. Non-generic (`&dyn Fn() + Sync`) and `#[cold]` so monomorphized callers
/// pay zero code-size or inlining overhead on the default path.
#[cfg(threads)]
#[cold]
#[inline(never)]
fn run_bounded_tasks(tasks: usize, cap: TaskCap, work: &(dyn Fn() + Sync)) {
    let sub_limit = (cap.limit / tasks).max(1);
    (0..tasks).into_par_iter().for_each(|_| {
        let _guard = cap.propagate_scoped.then(|| ScopedLimitGuard::enter(sub_limit));
        work();
    });
}

/// Collects `(index, value)` buckets from bounded parallel workers back into index order.
#[cfg(threads)]
#[cold]
#[inline(never)]
fn gather_indexed<R>(n: usize, buckets: Vec<Vec<(usize, R)>>) -> Vec<R> {
    let mut slots: Vec<Option<R>> = std::iter::repeat_with(|| None).take(n).collect();
    for bucket in buckets {
        for (i, value) in bucket {
            slots[i] = Some(value);
        }
    }
    slots.into_iter().map(|v| v.expect("every index visited once")).collect()
}

#[cfg(threads)]
#[cold]
#[inline(never)]
fn map_range_bounded<R: Send>(n: usize, cap: TaskCap, f: &(dyn Fn(usize) -> R + Sync)) -> Vec<R> {
    let tasks = cap.limit.min(n);
    let next = std::sync::atomic::AtomicUsize::new(0);
    let buckets: std::sync::Mutex<Vec<Vec<(usize, R)>>> = std::sync::Mutex::new(Vec::with_capacity(tasks));
    run_bounded_tasks(tasks, cap, &|| {
        let mut local = Vec::new();
        loop {
            let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if i >= n {
                break;
            }
            local.push((i, f(i)));
        }
        buckets.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(local);
    });
    gather_indexed(n, buckets.into_inner().unwrap_or_else(std::sync::PoisonError::into_inner))
}

#[cfg(threads)]
#[cold]
#[inline(never)]
fn map_init_bounded<T: Sync, S, R: Send>(
    items: &[T],
    cap: TaskCap,
    init: &(dyn Fn() -> S + Sync),
    f: &(dyn Fn(&mut S, &T) -> R + Sync),
) -> Vec<R> {
    let n = items.len();
    let tasks = cap.limit.min(n);
    let next = std::sync::atomic::AtomicUsize::new(0);
    let buckets: std::sync::Mutex<Vec<Vec<(usize, R)>>> = std::sync::Mutex::new(Vec::with_capacity(tasks));
    run_bounded_tasks(tasks, cap, &|| {
        let mut s = init();
        let mut local = Vec::new();
        loop {
            let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if i >= n {
                break;
            }
            local.push((i, f(&mut s, &items[i])));
        }
        buckets.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(local);
    });
    gather_indexed(n, buckets.into_inner().unwrap_or_else(std::sync::PoisonError::into_inner))
}

#[cfg(threads)]
#[cold]
#[inline(never)]
fn map_range_init_bounded<S, R: Send>(
    n: usize,
    cap: TaskCap,
    init: &(dyn Fn() -> S + Sync),
    f: &(dyn Fn(&mut S, usize) -> R + Sync),
) -> Vec<R> {
    let tasks = cap.limit.min(n);
    let next = std::sync::atomic::AtomicUsize::new(0);
    let buckets: std::sync::Mutex<Vec<Vec<(usize, R)>>> = std::sync::Mutex::new(Vec::with_capacity(tasks));
    run_bounded_tasks(tasks, cap, &|| {
        let mut scratch = init();
        let mut local = Vec::new();
        loop {
            let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if i >= n {
                break;
            }
            local.push((i, f(&mut scratch, i)));
        }
        buckets.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(local);
    });
    gather_indexed(n, buckets.into_inner().unwrap_or_else(std::sync::PoisonError::into_inner))
}

#[cfg(threads)]
#[cold]
#[inline(never)]
fn for_each_owned_bounded<T: Send>(items: Vec<T>, cap: TaskCap, f: &(dyn Fn(usize, T) + Sync)) {
    let n = items.len();
    let tasks = cap.limit.min(n);
    let batch = (n / (tasks * 16)).clamp(1, 64);
    let queue = std::sync::Mutex::new(items.into_iter().enumerate());
    run_bounded_tasks(tasks, cap, &|| {
        let mut mine = Vec::with_capacity(batch);
        loop {
            {
                let mut iter = queue.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                mine.extend(iter.by_ref().take(batch));
            }
            if mine.is_empty() {
                break;
            }
            for (i, t) in mine.drain(..) {
                f(i, t);
            }
        }
    });
}

#[cfg(threads)]
#[cold]
#[inline(never)]
fn chunks_mut_bounded<T: Send>(data: &mut [T], size: usize, cap: TaskCap, f: &(dyn Fn(usize, &mut [T]) + Sync)) {
    let total = data.len().div_ceil(size);
    let tasks = cap.limit.min(total);
    let batch = (total / (tasks * 16)).clamp(1, 64);
    let queue = std::sync::Mutex::new(data.chunks_mut(size).enumerate());
    run_bounded_tasks(tasks, cap, &|| {
        let mut mine = Vec::with_capacity(batch);
        loop {
            {
                let mut iter = queue.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                mine.extend(iter.by_ref().take(batch));
            }
            if mine.is_empty() {
                break;
            }
            for (i, c) in mine.drain(..) {
                f(i, c);
            }
        }
    });
}

/// Maps `f` over `0..n`, in parallel, keeping the order.
fn map_range_on<const COARSE: bool, R: Send>(n: usize, f: impl Fn(usize) -> R + Sync + Send) -> Vec<R> {
    #[cfg(threads)]
    if let Some((p, cap)) = pool_for(COARSE, n, 2) {
        return p.run(|parallel| match (parallel, cap) {
            (true, None) => (0..n).into_par_iter().map(&f).collect(),
            (true, Some(limit)) if n > 1 => map_range_bounded(n, limit, &f),
            _ => (0..n).map(&f).collect(),
        });
    }
    (0..n).map(f).collect()
}

/// Maps `f` over items in parallel, keeping the order, with a scratch value from `init` that
/// each piece of work (several items in a row) starts with.
#[cfg_attr(not(all(threads, target_family = "wasm")), allow(dead_code))]
pub(crate) fn map_init<T: Sync, S, R: Send>(
    items: &[T],
    init: impl Fn() -> S + Sync + Send,
    f: impl Fn(&mut S, &T) -> R + Sync + Send,
) -> Vec<R> {
    #[cfg(threads)]
    if let Some((p, cap)) = pool_for(true, items.len(), 4) {
        return p.run(|parallel| match (parallel, cap) {
            (true, None) => items.par_iter().with_min_len(2).map_init(&init, |s, t| f(s, t)).collect(),
            (true, Some(limit)) if items.len() > 1 => map_init_bounded(items, limit, &init, &f),
            _ => {
                let mut s = init();
                items.iter().map(|t| f(&mut s, t)).collect()
            }
        });
    }
    let mut s = init();
    items.iter().map(|t| f(&mut s, t)).collect()
}

/// Calls `f` on each item of an owned list with its index, in parallel.
fn for_each_owned_on<const COARSE: bool, T: Send>(items: Vec<T>, f: impl Fn(usize, T) + Sync + Send) {
    #[cfg(threads)]
    if let Some((p, cap)) = pool_for(COARSE, items.len(), 2) {
        return p.run(|parallel| match (parallel, cap) {
            (true, None) => items.into_par_iter().enumerate().for_each(|(i, t)| f(i, t)),
            (true, Some(limit)) if items.len() > 1 => for_each_owned_bounded(items, limit, &f),
            _ => items.into_iter().enumerate().for_each(|(i, t)| f(i, t)),
        });
    }
    items.into_iter().enumerate().for_each(|(i, t)| f(i, t));
}

/// Calls `f` on consecutive chunks of `size` items (the last may be shorter) with the chunk's
/// index, in parallel.
fn chunks_mut_on<const COARSE: bool, T: Send>(data: &mut [T], size: usize, f: impl Fn(usize, &mut [T]) + Sync + Send) {
    let size = size.max(1);
    #[cfg(threads)]
    if let Some((p, cap)) = pool_for(COARSE, data.len().div_ceil(size), 2) {
        return p.run(|parallel| match (parallel, cap) {
            (true, None) => data.par_chunks_mut(size).enumerate().for_each(|(i, c)| f(i, c)),
            (true, Some(limit)) if data.len().div_ceil(size) > 1 => chunks_mut_bounded(data, size, limit, &f),
            _ => data.chunks_mut(size).enumerate().for_each(|(i, c)| f(i, c)),
        });
    }
    data.chunks_mut(size).enumerate().for_each(|(i, c)| f(i, c));
}

/// Maps `f` over `0..n`, in parallel (fine-grained work: see the module's documentation),
/// keeping the order.
pub(crate) fn map_range<R: Send>(n: usize, f: impl Fn(usize) -> R + Sync + Send) -> Vec<R> {
    map_range_on::<false, R>(n, f)
}

/// [`map_range`] for coarse work, in parallel in WebAssembly with threads too.
pub(crate) fn map_range_coarse<R: Send>(n: usize, f: impl Fn(usize) -> R + Sync + Send) -> Vec<R> {
    map_range_on::<true, R>(n, f)
}

/// Maps `f` over `0..n`, keeping the order, with up to `at_once` calls at a time on the calling
/// thread and threads of their own (native builds), for work that mostly waits on a server: on
/// the pool, as many requests would be in flight as the machine has cores. The first observed
/// error is returned, and once a call has failed, no worker starts another. Native HTTP reads
/// already in flight and their retry waits are cancelled; nested waiting work inherits this
/// cancellation. An HTTP cancellation error never replaces the error that stopped the batch.
/// When independent calls fail concurrently, completion timing determines which error is
/// observed first; error selection is therefore not deterministic across runs.
///
/// The threads see the caller's scoped options and STAC asset read policy
/// ([`crate::stac::AssetReadContext`]), which a new thread would not have. They count as
/// background work for the fork protocol (see the module's documentation) from before the first
/// starts until the last has ended (joined): a fork waits for them, so that a child never copies a
/// thread starting, ending or half way through an initialization. On Unix, a fork in progress also
/// cancels unclaimed items in active `map_waiting` batches so `fork()` does not stall behind a
/// long queue, surfacing `Error::Io(ErrorKind::Interrupted)` instead of returning partial results
/// if any item did not run (local CPU-parallel decodes use `map_range*` / `for_each_owned*` on the
/// rayon pool rather than `map_waiting`). Requests in flight are abandoned too, except those sent
/// within `http::answered_within`, such as the parts of an upload whose abort must follow them: the
/// fork waits for their answers up to their grace. When a fork is already in progress, the calls run one
/// after another on the calling thread instead of waiting for it, so that a call nested in work
/// the fork waits for cannot deadlock. One call at a time, and in WebAssembly, on the calling
/// thread.
pub(crate) fn map_waiting<R: Send>(n: usize, at_once: usize, f: impl Fn(usize) -> crate::Result<R> + Sync) -> crate::Result<Vec<R>> {
    // The fork handlers, registered before the threads are counted: the pool may not be started.
    #[cfg(all(unix, not(target_family = "wasm")))]
    if at_once.min(n) > 1 {
        native::register();
    }
    #[cfg(not(target_family = "wasm"))]
    if at_once.min(n) > 1
        && let Some(_running) = native::Running::enter()
    {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        let context = crate::stac::AssetReadContext::capture(crate::stac::AssetReadPolicy::current());
        let (next, failed) = (AtomicUsize::new(0), std::sync::Arc::new(AtomicBool::new(false)));
        // Declared after `_running` so cancellation is unregistered before a fork can proceed.
        #[cfg(unix)]
        let _cancel = native::cancel_on_fork(failed.clone());
        #[cfg(remote)]
        let cancellation = crate::http::ReadCancellation::capture_with(failed.clone());
        // A worker that cannot enter the context (consent revoked since the read began) claims no
        // item. Publish any initiating error before cancelling the other workers.
        let failure = std::sync::Mutex::new(None);
        let fail = |error| {
            failure.lock().unwrap().get_or_insert(error);
            failed.store(true, Ordering::SeqCst);
        };
        // A worker's loop: items claimed until none is left or one has failed. The calling thread
        // runs one too, already in its own context.
        let work = |enter: bool| {
            #[cfg(remote)]
            let _cancellation = cancellation.enter();
            let mut mine = Vec::new();
            let _scope = match enter.then(|| context.enter()).transpose() {
                Ok(scope) => scope,
                Err(e) => {
                    fail(e);
                    return mine;
                }
            };
            while !failed.load(Ordering::Relaxed) {
                let i = next.fetch_add(1, Ordering::Relaxed);
                if i >= n {
                    break;
                }
                match f(i) {
                    Ok(value) => mine.push((i, value)),
                    Err(error) => {
                        fail(error);
                        break;
                    }
                }
            }
            mine
        };
        // Joined when the scope ends, before `_running` lets a fork go on. A thread the OS
        // refuses leaves its share to the others and the calling thread.
        let mut done: Vec<(usize, R)> = std::thread::scope(|s| {
            let workers: Vec<_> = (1..at_once.min(n))
                .map_while(|_| std::thread::Builder::new().name("terrio-wait".into()).spawn_scoped(s, || work(true)).ok())
                .collect();
            let mut done = work(false);
            for w in workers {
                done.extend(w.join().unwrap_or_else(|p| std::panic::resume_unwind(p)));
            }
            done
        });
        done.sort_by_key(|(i, _)| *i);
        // Record an error before publishing cancellation, so that a lower-index cancelled
        // request cannot hide the actual failure. When a fork cancelled the batch before all
        // items were claimed and no worker recorded an error, report the interruption instead of
        // returning partial results.
        return match failure.into_inner().unwrap() {
            Some(e) => Err(e),
            None if done.len() != n => {
                Err(crate::Error::Io(std::io::Error::new(std::io::ErrorKind::Interrupted, "parallel wait cancelled by fork")))
            }
            None => Ok(done.into_iter().map(|(_, value)| value).collect()),
        };
    }
    #[cfg(target_family = "wasm")]
    let _ = at_once;
    (0..n).map(f).collect()
}

/// [`map_range_coarse`], shared with the pool when another outside call works on it: the calling
/// thread does the pieces itself, and the pool's threads that come free join it, where
/// [`map_range_coarse`] would leave it alone to the end. It never waits for a thread of the pool to
/// come: they may all be waiting for a lock the caller holds. `f` runs alone on a thread that joins:
/// parallel work in it would run other jobs of the pool meanwhile, such as one waiting for that lock.
pub(crate) fn map_range_helped<R: Send>(n: usize, f: impl Fn(usize) -> R + Sync + Send) -> Vec<R> {
    #[cfg(all(threads, not(target_family = "wasm")))]
    if n > 1
        && scoped_thread_limit().is_none()
        && explicit_thread_limit() != Some(1)
        && rayon::current_thread_index().is_none()
        && Pool(native::pool()).contended()
    {
        let _caller = OutsideCallerGuard::enter();
        let done = std::sync::Mutex::new(Vec::with_capacity(n));
        let next = std::sync::atomic::AtomicUsize::new(0);
        let work = |helping: bool| {
            // A fork waits for the helpers: they leave the pieces left to the caller.
            while !(helping && fork_pending()) {
                let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if i >= n {
                    break;
                }
                let r = f(i);
                done.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push((i, r));
            }
        };
        helped(pool_threads().min(n) - 1, &work);
        return gather_indexed(n, vec![done.into_inner().unwrap_or_else(std::sync::PoisonError::into_inner)]);
    }
    map_range_coarse(n, f)
}

/// Runs `work(false)` on the calling thread, and `work(true)` on up to `helpers` threads of the pool,
/// those that come before the caller's own call ends. Returns when every call that began has ended; a job that
/// begins later does nothing. A panic in any of them is resumed here.
#[cfg(all(threads, not(target_family = "wasm")))]
fn helped(helpers: usize, work: &(dyn Fn(bool) + Sync)) {
    use std::sync::{Arc, Condvar, Mutex, PoisonError};
    /// What the jobs share with the caller.
    struct State {
        /// The work, until the caller takes it back.
        work: Option<&'static (dyn Fn(bool) + Sync)>,
        /// How many jobs are in it.
        running: usize,
        /// The first panic of a job.
        panic: Option<Box<dyn std::any::Any + Send>>,
    }
    struct Shared {
        state: Mutex<State>,
        left: Condvar,
    }
    /// Takes `work` back and waits for the jobs in it, also when the caller's own call panics.
    struct TakeBack(Arc<Shared>);
    impl Drop for TakeBack {
        fn drop(&mut self) {
            let mut state = self.0.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.work = None;
            while state.running > 0 {
                state = self.0.left.wait(state).unwrap_or_else(PoisonError::into_inner);
            }
        }
    }
    // SAFETY: only the lifetime changes. A job takes the reference from `state` and is counted there
    // under one lock, and `TakeBack`, dropped before this function returns or unwinds, removes it
    // and waits for the count to be zero: no job uses `work` after the borrow ends.
    let lent = unsafe { std::mem::transmute::<&(dyn Fn(bool) + Sync), &'static (dyn Fn(bool) + Sync)>(work) };
    let shared = Arc::new(Shared { state: Mutex::new(State { work: Some(lent), running: 0, panic: None }), left: Condvar::new() });
    let back = TakeBack(shared.clone());
    for _ in 0..helpers {
        let shared = shared.clone();
        spawn(move || {
            let work = {
                let mut state = shared.state.lock().unwrap_or_else(PoisonError::into_inner);
                let Some(work) = state.work else { return };
                state.running += 1;
                work
            };
            let ended = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| with_thread_limit(1, || work(true))));
            let mut state = shared.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.running -= 1;
            if let Err(panic) = ended {
                state.panic.get_or_insert(panic);
            }
            shared.left.notify_all();
        });
    }
    work(false);
    drop(back);
    let panic = shared.state.lock().unwrap_or_else(PoisonError::into_inner).panic.take();
    if let Some(panic) = panic {
        std::panic::resume_unwind(panic);
    }
}

/// Maps a coarse range in order with scratch owned by each Rayon work piece.
/// The serial fallback reuses one scratch value per serial stretch; no state outlives this call.
pub(crate) fn map_range_init_coarse<S, R: Send>(
    n: usize,
    init: impl Fn() -> S + Sync + Send,
    f: impl Fn(&mut S, usize) -> R + Sync + Send,
) -> Vec<R> {
    // The pool is asked for again after each piece done serially, not once for the call: another
    // outside call, or a read's decode workers, may hold it when this call starts and let go soon
    // after, and a call of many pieces should not stay on its thread to the end.
    #[cfg(threads)]
    if n > 1 {
        let mut done: Vec<R> = Vec::new();
        let mut scratch = None;
        while done.len() < n {
            let (start, rest) = (done.len(), n - done.len());
            let Some((p, cap)) = pool_for(true, rest, 2) else {
                let scratch = scratch.get_or_insert_with(&init);
                done.push(f(scratch, start));
                continue;
            };
            // The serial stretch's scratch is dropped before the pool's threads make theirs.
            scratch = None;
            let part = p.run(|parallel| match (parallel, cap) {
                (true, None) => (start..n).into_par_iter().map_init(&init, &f).collect(),
                (true, Some(limit)) if rest > 1 => map_range_init_bounded(rest, limit, &init, &|s, i| f(s, start + i)),
                (true, _) => {
                    let mut scratch = init();
                    (start..n).map(|i| f(&mut scratch, i)).collect()
                }
                // Another outside caller holds the pool: work serially until it lets go.
                (false, _) => {
                    let mut scratch = init();
                    let mut part = Vec::new();
                    for i in start..n {
                        part.push(f(&mut scratch, i));
                        if !p.contended() {
                            break;
                        }
                    }
                    part
                }
            });
            // The first pool result is the accumulator, as it was the whole result before.
            if done.is_empty() {
                done = part;
            } else {
                done.extend(part);
            }
        }
        return done;
    }
    let mut scratch = init();
    (0..n).map(|i| f(&mut scratch, i)).collect()
}

/// Calls `f` on each item of an owned list with its index, in parallel (fine-grained work).
pub(crate) fn for_each_owned<T: Send>(items: Vec<T>, f: impl Fn(usize, T) + Sync + Send) {
    for_each_owned_on::<false, T>(items, f)
}

/// [`for_each_owned`] for coarse work.
pub(crate) fn for_each_owned_coarse<T: Send>(items: Vec<T>, f: impl Fn(usize, T) + Sync + Send) {
    for_each_owned_on::<true, T>(items, f)
}

/// Calls `f` on consecutive chunks of `size` items (the last may be shorter) with the chunk's
/// index, in parallel (fine-grained work).
pub(crate) fn chunks_mut<T: Send>(data: &mut [T], size: usize, f: impl Fn(usize, &mut [T]) + Sync + Send) {
    chunks_mut_on::<false, T>(data, size, f)
}

/// [`chunks_mut`] for coarse work.
pub(crate) fn chunks_mut_coarse<T: Send>(data: &mut [T], size: usize, f: impl Fn(usize, &mut [T]) + Sync + Send) {
    chunks_mut_on::<true, T>(data, size, f)
}

/// A chunk length that splits `n` items into a few chunks per thread, of at least `min` items.
pub(crate) fn chunk_len(n: usize, min: usize) -> usize {
    n.div_ceil(threads() * 4).max(min).max(1)
}

/// Reads a whole file, as `std::fs::read` does. Large files are read in parts in parallel (on
/// Unix), which mostly spreads the cost of mapping the buffer's fresh memory over the threads.
pub(crate) fn read_file(path: &std::path::Path) -> std::io::Result<Vec<u8>> {
    #[cfg(all(unix, not(target_family = "wasm")))]
    {
        use std::os::unix::fs::FileExt;
        const PART: usize = 1 << 21;
        let file = std::fs::File::open(path)?;
        let len = file.metadata()?.len() as usize;
        if len >= 4 * PART && threads() > 1 {
            let mut buf = vec![0u8; len];
            let parts: Vec<&mut [u8]> = buf.chunks_mut(PART).collect();
            let failed = std::sync::atomic::AtomicBool::new(false);
            for_each_owned(parts, |i, part| {
                if file.read_exact_at(part, (i * PART) as u64).is_err() {
                    failed.store(true, std::sync::atomic::Ordering::Relaxed);
                }
            });
            // A file that changed while being read is read again, simply.
            if !failed.into_inner() && file.metadata()?.len() as usize == len {
                return Ok(buf);
            }
        }
    }
    std::fs::read(path)
}

/// Runs `child` in a fork()ed child of this process: its exit code (0 when `child` returns
/// true), or `None` when it is still running after `secs` seconds (it is killed then).
#[cfg(all(test, unix))]
pub(crate) fn in_child(secs: u64, child: impl FnOnce() -> bool) -> Option<i32> {
    // SAFETY: the child runs `child` and leaves with `_exit`, never returning to the harness.
    let pid = unsafe { libc::fork() };
    assert!(pid >= 0, "fork failed");
    if pid == 0 {
        let ok = std::panic::catch_unwind(std::panic::AssertUnwindSafe(child)).unwrap_or(false);
        // SAFETY: ends the child without running the parent's exit handlers.
        unsafe { libc::_exit(if ok { 0 } else { 1 }) };
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(secs);
    let mut status = 0;
    loop {
        // SAFETY: `pid` is this process's child; `status` is a valid pointer.
        if unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) } == pid {
            return Some(if libc::WIFEXITED(status) { libc::WEXITSTATUS(status) } else { -libc::WTERMSIG(status) });
        }
        if std::time::Instant::now() > deadline {
            // SAFETY: as above.
            unsafe {
                libc::kill(pid, libc::SIGKILL);
                libc::waitpid(pid, &mut status, 0);
            }
            return None;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// Runs a fork test's `scenario`, or one that needs terrio's pool not started yet, in a process of
/// its own, where it must return true: this test binary started again for this one test
/// (`--exact`), killed when still running after `secs` seconds. A fork copies every thread's state, and the test binary runs other tests on other
/// threads, which hold locks of their own when the fork comes (the standard library's, for one,
/// while a thread starts or ends): a child forked from the test process may wait for them
/// forever. In a process of its own, a scenario's forks copy only the scenario's threads.
#[cfg(all(test, not(target_family = "wasm")))]
pub(crate) fn alone(secs: u64, scenario: impl FnOnce() -> bool) {
    alone_with(None, secs, scenario);
}

/// [`alone`], with a pool of `threads` threads in the test's own process, whatever the machine has:
/// for a scenario whose memory checks count what each thread of the pool may keep.
#[cfg(all(test, target_os = "linux", target_pointer_width = "64"))]
pub(crate) fn alone_on(threads: usize, secs: u64, scenario: impl FnOnce() -> bool) {
    alone_with(Some(threads), secs, || {
        assert_eq!(pool_threads(), threads);
        scenario()
    });
}

#[cfg(all(test, not(target_family = "wasm")))]
fn alone_with(threads: Option<usize>, secs: u64, scenario: impl FnOnce() -> bool) {
    const ALONE: &str = "TERRIO_TEST_ALONE";
    let name = std::thread::current().name().expect("a test thread is named after its test").to_string();
    if std::env::var_os(ALONE).is_some_and(|v| v == name.as_str()) {
        assert!(scenario(), "the scenario failed");
        return;
    }
    let log = std::env::temp_dir().join(format!("terrio-alone-{}-{}.log", std::process::id(), name.replace("::", "-")));
    let out = std::fs::File::create(&log).expect("a log file for the test's own process");
    let mut process = std::process::Command::new(std::env::current_exe().expect("the test binary"))
        .args([name.as_str(), "--exact", "--test-threads=1", "--nocapture"])
        .env(ALONE, &name)
        .envs(threads.map(|n| ("RAYON_NUM_THREADS", n.to_string())))
        .stdout(out.try_clone().expect("the log file"))
        .stderr(out)
        .spawn()
        .expect("the test binary starts again");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(secs);
    let status = loop {
        if let Some(status) = process.try_wait().expect("the test's own process") {
            break Some(status);
        }
        if std::time::Instant::now() > deadline {
            let _ = process.kill();
            let _ = process.wait();
            break None;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    let output = std::fs::read_to_string(&log).unwrap_or_default();
    let _ = std::fs::remove_file(&log);
    let ran = output.contains("test result: ok. 1 passed");
    assert!(
        status.is_some_and(|s| s.success()) && ran,
        "{name} in a process of its own: {status:?} (None: killed after {secs} s)\n{output}"
    );
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "linux")]
    #[test]
    fn pool_threads_registers_fork_handler_before_caching_default() {
        alone(30, || {
            assert!(native::started().is_none());
            assert!(pool_threads() >= 1);
            let before = fork_generation();
            let exit = in_child(15, || fork_generation() > before);
            assert_eq!(exit, Some(0));
            true
        });
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn the_default_thread_count_follows_rayons_rules() {
        let threads = |vars: &[(&str, &str)]| {
            native::default_threads(|name| vars.iter().find(|(n, _)| *n == name).map(|(_, v)| (*v).to_string()), || 7)
        };
        assert_eq!(threads(&[]), 7);
        assert_eq!(threads(&[("RAYON_NUM_THREADS", "3")]), 3);
        assert_eq!(threads(&[("RAYON_NUM_THREADS", "0"), ("RAYON_RS_NUM_CPUS", "5")]), 7);
        assert_eq!(threads(&[("RAYON_NUM_THREADS", "many"), ("RAYON_RS_NUM_CPUS", "5")]), 5);
        assert_eq!(threads(&[("RAYON_RS_NUM_CPUS", "0")]), 7);
        assert_eq!(pool_threads(), native::pool().current_num_threads());
    }

    #[test]
    fn initialized_range_keeps_order_and_serial_scratch() {
        let init_count = std::sync::atomic::AtomicUsize::new(0);
        let init = || {
            init_count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            std::rc::Rc::new(std::cell::Cell::new(0usize))
        };
        let empty: Vec<usize> = map_range_init_coarse(0, init, |_, i| i);
        assert!(empty.is_empty());
        let one = map_range_init_coarse(1, init, |s, i| {
            s.set(s.get() + 1);
            (i, s.get())
        });
        assert_eq!(one, [(0, 1)]);
        assert_eq!(init_count.load(std::sync::atomic::Ordering::Relaxed), 2, "one initialization per serial call");
        let results = map_range_init_coarse(1000, init, |s, i| {
            s.set(s.get() + 1);
            if i % 7 == 0 { Err(i) } else { Ok(i) }
        });
        assert_eq!(results, (0..1000).map(|i| if i % 7 == 0 { Err(i) } else { Ok(i) }).collect::<Vec<_>>());
    }

    use super::*;

    #[test]
    #[cfg(not(target_family = "wasm"))]
    fn explicit_native_thread_limit_bounds_nested_work_and_keeps_outside_calls_serial() {
        alone(30, || {
            use std::sync::mpsc;
            use std::time::Duration;
            for invalid in [0, usize::MAX] {
                assert!(matches!(crate::set_max_threads(invalid), Err(crate::Error::InvalidArgument(_))));
            }
            crate::set_max_threads(2).unwrap();
            assert!(native::started().is_none(), "setting the limit is lazy");
            assert!(crate::set_max_threads(1).is_err());
            assert_eq!(native::pool().broadcast(|ctx| (ctx.index(), threads())), [(0, 2), (1, 2)]);

            let (entered, wait) = mpsc::channel();
            let (release, done) = mpsc::channel();
            let holder = std::thread::spawn(move || {
                Pool(native::pool()).run(move |parallel| {
                    assert!(parallel);
                    assert_eq!(install(|| rayon::join(threads, threads)), (2, 2));
                    entered.send(()).unwrap();
                    done.recv_timeout(Duration::from_secs(10)).unwrap();
                });
            });
            wait.recv_timeout(Duration::from_secs(10)).unwrap();
            let caller = std::thread::current().id();
            assert_eq!(map_range(32, |_| std::thread::current().id()), vec![caller; 32]);
            release.send(()).unwrap();
            holder.join().unwrap();
            assert!(crate::set_max_threads(2).is_err());
            true
        });
    }

    #[test]
    #[cfg(not(target_family = "wasm"))]
    fn unset_native_thread_limit_uses_rayons_default_and_rejects_late_setting() {
        alone(30, || {
            let threads = threads();
            assert_eq!(explicit_thread_limit(), None);
            if let Some(expected) = std::env::var("RAYON_NUM_THREADS").ok().and_then(|s| s.parse::<std::num::NonZeroUsize>().ok()) {
                assert_eq!(threads, expected.get().min(rayon::max_num_threads()));
            }
            assert!(matches!(crate::set_max_threads(2), Err(crate::Error::InvalidArgument(_))));
            assert_eq!(native::pool().current_num_threads(), threads);
            true
        });
    }

    #[test]
    #[cfg(not(target_family = "wasm"))]
    fn native_thread_limit_races_with_first_use() {
        alone(30, || {
            let gate = std::sync::Barrier::new(3);
            let (set, observed) = std::thread::scope(|scope| {
                let first_use = || {
                    gate.wait();
                    threads()
                };
                let first = scope.spawn(first_use);
                let second = scope.spawn(first_use);
                gate.wait();
                let set = crate::set_max_threads(2);
                (set, [first.join().unwrap(), second.join().unwrap()])
            });
            assert_eq!(observed[0], observed[1]);
            if set.is_ok() {
                assert_eq!(observed, [2, 2]);
                assert_eq!(explicit_thread_limit(), Some(2));
                assert_eq!(crate::max_threads(), Some(2));
            } else {
                assert_eq!(explicit_thread_limit(), None);
                assert_eq!(crate::max_threads(), None);
            }
            true
        });
    }

    #[test]
    fn scoped_thread_limit_nests_and_restores_after_panic() {
        assert_eq!(scoped_thread_limit(), None);
        let out = crate::with_thread_limit(4, || {
            assert_eq!(scoped_thread_limit(), Some(4));
            crate::with_thread_limit(2, || {
                assert_eq!(scoped_thread_limit(), Some(2));
                // Inner scopes narrow but never widen an enclosing cap.
                crate::with_thread_limit(8, || {
                    assert_eq!(scoped_thread_limit(), Some(2));
                });
                assert_eq!(scoped_thread_limit(), Some(2));
            });
            assert_eq!(scoped_thread_limit(), Some(4));
            // Zero clamps to 1.
            crate::with_thread_limit(0, || {
                assert_eq!(scoped_thread_limit(), Some(1));
                assert_eq!(threads(), 1);
            });
            assert_eq!(scoped_thread_limit(), Some(4));
            // Panic unwind restores the outer scope.
            let caught = std::panic::catch_unwind(|| {
                crate::with_thread_limit(1, || {
                    assert_eq!(scoped_thread_limit(), Some(1));
                    panic!("unwind inside scoped limit");
                });
            });
            assert!(caught.is_err());
            assert_eq!(scoped_thread_limit(), Some(4));
            42
        });
        assert_eq!(out, 42);
        assert_eq!(scoped_thread_limit(), None);
    }

    #[test]
    #[cfg(not(target_family = "wasm"))]
    fn scoped_thread_limit_is_isolated_to_calling_thread() {
        alone(30, || {
            let full = threads();
            let entered = std::sync::Barrier::new(2);
            let release = std::sync::Barrier::new(2);
            let other = std::thread::scope(|scope| {
                let handle = scope.spawn(|| {
                    entered.wait();
                    let before = (scoped_thread_limit(), threads());
                    let inside = crate::with_thread_limit(2, || (scoped_thread_limit(), threads()));
                    let after = (scoped_thread_limit(), threads());
                    release.wait();
                    (before, inside, after)
                });
                crate::with_thread_limit(1, || {
                    assert_eq!(scoped_thread_limit(), Some(1));
                    assert_eq!(threads(), 1);
                    entered.wait();
                    release.wait();
                    assert_eq!(scoped_thread_limit(), Some(1));
                });
                handle.join().unwrap()
            });
            assert_eq!(other.0, (None, full));
            assert_eq!(other.1, (Some(2), full.min(2)));
            assert_eq!(other.2, (None, full));
            assert_eq!(scoped_thread_limit(), None);
            true
        });
    }

    #[test]
    #[cfg(not(target_family = "wasm"))]
    fn scoped_thread_limit_caps_peak_concurrency_across_par_helpers() {
        alone(30, || {
            use std::sync::atomic::{AtomicUsize, Ordering};
            use std::time::Duration;

            // Ensure a pool with at least 4 threads so limit=2 and limit=3 are genuinely bounded.
            crate::set_max_threads(4).unwrap();
            assert_eq!(crate::max_threads(), Some(4));
            assert_eq!(threads(), 4);

            // Limit 1 runs everything on the calling thread.
            let caller = std::thread::current().id();
            let ids = crate::with_thread_limit(1, || map_range(64, |_| std::thread::current().id()));
            assert_eq!(ids, vec![caller; 64]);
            let ids0 = crate::with_thread_limit(0, || map_range(64, |_| std::thread::current().id()));
            assert_eq!(ids0, vec![caller; 64]);

            // Limit 2 bounds peak active workers <= 2 across map_range, map_init,
            // map_range_init_coarse, for_each_owned, chunks_mut, and nested map_range.
            for limit in [1usize, 2, 3] {
                let live = AtomicUsize::new(0);
                let peak = AtomicUsize::new(0);
                let track = || {
                    let cur = live.fetch_add(1, Ordering::AcqRel) + 1;
                    peak.fetch_max(cur, Ordering::AcqRel);
                    std::thread::sleep(Duration::from_millis(2));
                    live.fetch_sub(1, Ordering::AcqRel);
                };

                let mapped = crate::with_thread_limit(limit, || {
                    map_range(24, |i| {
                        track();
                        i * 3
                    })
                });
                assert_eq!(mapped, (0..24).map(|i| i * 3).collect::<Vec<_>>());
                assert!(peak.load(Ordering::Acquire) <= limit, "map_range peak {} > {limit}", peak.load(Ordering::Acquire));

                peak.store(0, Ordering::Release);
                let items: Vec<usize> = (0..24).collect();
                let init_mapped = crate::with_thread_limit(limit, || {
                    map_init(
                        &items,
                        || 10usize,
                        |s, &x| {
                            track();
                            *s + x
                        },
                    )
                });
                assert_eq!(init_mapped, (0..24).map(|x| x + 10).collect::<Vec<_>>());
                assert!(peak.load(Ordering::Acquire) <= limit, "map_init peak {} > {limit}", peak.load(Ordering::Acquire));

                peak.store(0, Ordering::Release);
                let range_init = crate::with_thread_limit(limit, || {
                    map_range_init_coarse(
                        24,
                        || 5usize,
                        |s, i| {
                            track();
                            *s + i
                        },
                    )
                });
                assert_eq!(range_init, (0..24).map(|i| i + 5).collect::<Vec<_>>());
                assert!(peak.load(Ordering::Acquire) <= limit, "map_range_init_coarse peak {} > {limit}", peak.load(Ordering::Acquire));

                peak.store(0, Ordering::Release);
                let visited = AtomicUsize::new(0);
                crate::with_thread_limit(limit, || {
                    for_each_owned((0..24).collect(), |i, v| {
                        assert_eq!(i, v);
                        track();
                        visited.fetch_add(1, Ordering::Relaxed);
                    });
                });
                assert_eq!(visited.load(Ordering::Acquire), 24);
                assert!(peak.load(Ordering::Acquire) <= limit, "for_each_owned peak {} > {limit}", peak.load(Ordering::Acquire));

                peak.store(0, Ordering::Release);
                let mut buf = vec![0usize; 48];
                crate::with_thread_limit(limit, || {
                    chunks_mut(&mut buf, 2, |i, chunk| {
                        track();
                        chunk.fill(i + 1);
                    });
                });
                assert!(buf.chunks(2).enumerate().all(|(i, c)| c == [i + 1, i + 1]));
                assert!(peak.load(Ordering::Acquire) <= limit, "chunks_mut peak {} > {limit}", peak.load(Ordering::Acquire));

                // Nested par::map_range inside a scoped limit must not fan out beyond `limit`.
                peak.store(0, Ordering::Release);
                let nested = crate::with_thread_limit(limit, || {
                    map_range(8, |outer| {
                        map_range(4, |inner| {
                            track();
                            outer * 10 + inner
                        })
                    })
                });
                assert_eq!(nested.len(), 8);
                assert!(peak.load(Ordering::Acquire) <= limit, "nested map_range peak {} > {limit}", peak.load(Ordering::Acquire));
            }

            // Effective budget composes with global set_max_threads(4).
            assert_eq!(crate::with_thread_limit(8, threads), 4);
            assert_eq!(crate::with_thread_limit(2, threads), 2);
            assert_eq!(threads(), 4);
            true
        });
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn scoped_thread_limit_survives_fork() {
        alone(30, || {
            let expected: Vec<usize> = (0..128).map(|i| i * 2).collect();
            let got = crate::with_thread_limit(2, || map_range(128, |i| i * 2));
            assert_eq!(got, expected);
            let exit = crate::with_thread_limit(2, || {
                in_child(15, || scoped_thread_limit() == Some(2) && threads() <= 2 && map_range(128, |i| i * 2) == expected)
            });
            assert_eq!(exit, Some(0));
            true
        });
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn bounded_background_work_and_pool_survive_fork() {
        alone(30, || {
            use std::sync::mpsc;
            use std::time::Duration;
            crate::set_max_threads(2).unwrap();
            let check = || {
                let (send, recv) = mpsc::channel();
                spawn(move || send.send(install(|| rayon::join(threads, threads))).unwrap());
                assert_eq!(recv.recv_timeout(Duration::from_secs(10)), Ok((2, 2)));
                assert_eq!(native::threads_warmed(), (2, 2));
                true
            };
            assert!(check());
            assert_eq!(in_child(15, check), Some(0));
            true
        });
    }

    // Linux only: on macOS the forked child of a multi-threaded test process dies of SIGTRAP.
    #[test]
    #[cfg(target_os = "linux")]
    fn parallel_work_runs_in_a_child_forked_after_parallel_work() {
        alone(60, || {
            // The parent's pool is started, as after any read or write.
            let doubled: Vec<usize> = (0..10_000).map(|i| i * 2).collect();
            assert_eq!(map_range(10_000, |i| i * 2), doubled);
            let (tx, rx) = std::sync::mpsc::channel();
            spawn(move || tx.send(threads()).unwrap());
            assert!(rx.recv_timeout(std::time::Duration::from_secs(10)).is_ok_and(|n| n >= 1));
            // In the child, the parent's pool has no threads: each call below waited forever on it.
            let exit = in_child(30, || {
                let mapped = map_range_coarse(10_000, |i| i * 2) == doubled;
                let mut chunks = vec![0usize; 10_000];
                chunks_mut(&mut chunks, 100, |i, c| c.fill(i));
                let chunked = chunks.iter().enumerate().all(|(k, v)| *v == k / 100);
                let (tx, rx) = std::sync::mpsc::channel();
                spawn(move || tx.send(()).unwrap());
                let spawned = rx.recv_timeout(std::time::Duration::from_secs(10)).is_ok();
                // A dependency's rayon calls (here `rayon::join`) inside `install`.
                let joined = install(|| rayon::join(|| 1, || 2)) == (1, 2);
                mapped && chunked && spawned && joined
            });
            assert_eq!(exit, Some(0), "the child hung (None) or failed (1)");
            true
        });
    }

    #[test]
    #[cfg(unix)]
    fn a_fork_waits_for_background_work_running() {
        alone(60, || {
            static TABLE: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
            let (started, wait) = std::sync::mpsc::channel();
            spawn(move || {
                TABLE.get_or_init(|| {
                    started.send(()).unwrap();
                    std::thread::sleep(std::time::Duration::from_millis(500));
                    7
                });
            });
            // The initialization has begun on the pool: a fork now copies it half done, and the
            // child waits for it forever, unless the fork waits for it to finish.
            wait.recv().unwrap();
            assert_eq!(in_child(30, || *TABLE.get_or_init(|| 0) == 7), Some(0), "the child hung (None) or failed (1)");
            true
        });
    }

    #[test]
    #[cfg(unix)]
    fn a_dependency_that_uses_rayon_runs_in_a_forked_child() {
        alone(60, || {
            // A progressive JPEG, which `jpeg-decoder` decodes (terrio's own decoder reads baseline
            // ones), with `rayon::in_place_scope` above 128 x 128 pixels: on rayon's global pool
            // when called outside `install`, which the parent's call starts here.
            let (w, h) = (512u16, 512u16);
            let rgb: Vec<u8> = (0..usize::from(w) * usize::from(h) * 3).map(|i| (i * 7 % 251) as u8).collect();
            let mut jpeg = Vec::new();
            let mut encoder = jpeg_encoder::Encoder::new(&mut jpeg, 90);
            encoder.set_progressive(true);
            encoder.encode(&rgb, w, h, jpeg_encoder::ColorType::Rgb).unwrap();
            let decoded = crate::jpeg::decode_file(&jpeg).unwrap().data;
            assert_eq!(decoded.len(), rgb.len());
            let exit = in_child(30, || crate::jpeg::decode_file(&jpeg).is_ok_and(|i| i.data == decoded));
            assert_eq!(exit, Some(0), "the child hung (None) or failed (1)");
            true
        });
    }

    /// A background job that panics stops alone: the process goes on, and the pool runs later
    /// jobs.
    #[test]
    fn a_background_job_that_panics_does_not_abort_the_process() {
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        spawn(move || {
            let _keep = tx;
            panic!("a background job panics");
        });
        // The job's sender is dropped as it unwinds: its caller sees the channel closed.
        assert_eq!(rx.recv_timeout(std::time::Duration::from_secs(30)), Err(std::sync::mpsc::RecvTimeoutError::Disconnected));
        let (tx, rx) = std::sync::mpsc::channel();
        spawn(move || tx.send(7).unwrap());
        assert_eq!(rx.recv_timeout(std::time::Duration::from_secs(30)), Ok(7));
    }

    #[test]
    fn install_runs_on_terrios_pool() {
        let name = install(|| std::thread::current().name().map(str::to_string));
        assert!(name.as_deref().is_some_and(|n| n.starts_with("terrio-par-")), "{name:?}");
        let nested = install(rayon::current_num_threads);
        assert_eq!(nested, threads());
        // Work rayon would not split stays on the calling thread, as on rayon's global pool.
        let caller = std::thread::current().id();
        assert_eq!(map_range(1, |_| std::thread::current().id()), vec![caller]);
        // Bigger work runs on the pool when no other outside call holds it — or serially on the
        // caller when another test's outside call does (the flag is process-wide, so a strict
        // pool-use assertion is not deterministic in a shared test process) — but never on
        // rayon's global pool.
        let ran = map_range(64, |_| (std::thread::current().id(), std::thread::current().name().map(str::to_string)));
        assert!(ran.iter().all(|(id, name)| *id == caller || name.as_deref().is_some_and(|n| n.starts_with("terrio-par-"))), "{ran:?}");
    }

    /// Pool placement is checked alone, so that no unrelated module's call holds the pool.
    #[test]
    #[cfg(all(threads, not(target_family = "wasm")))]
    fn lone_outside_work_uses_terrios_pool() {
        alone(30, || {
            let caller = std::thread::current().id();
            let p = Pool(native::pool());
            let entry = p.enter();
            assert!(matches!(entry, Enter::Pool(_)));
            drop(entry);
            map_range(64, |_| (std::thread::current().id(), std::thread::current().name().map(str::to_string)))
                .iter()
                .all(|(id, name)| *id != caller && name.as_deref().is_some_and(|n| n.starts_with("terrio-par-")))
        });
    }

    /// The thread that forks can retain a guard after the child clears its outside pool call.
    #[test]
    #[cfg(all(threads, unix))]
    fn a_guard_surviving_fork_does_not_disable_later_pool_work() {
        alone(30, || {
            let first = Pool(native::pool()).enter();
            assert!(matches!(first, Enter::Pool(_)));
            let serial = Pool(native::pool()).enter();
            assert!(matches!(serial, Enter::Serial));
            in_child(10, || {
                let current = Pool(native::pool()).enter();
                assert!(matches!(current, Enter::Pool(_)));
                drop(serial);
                drop(first);
                assert!(OUTSIDE_ON_POOL.load(std::sync::atomic::Ordering::Relaxed));
                let overlap = Pool(native::pool()).enter();
                assert!(matches!(overlap, Enter::Serial));
                drop(overlap);
                drop(current);
                !OUTSIDE_ON_POOL.load(std::sync::atomic::Ordering::Relaxed) && matches!(Pool(native::pool()).enter(), Enter::Pool(_))
            }) == Some(0)
        });
    }

    /// While another thread outside the pool has a call on the pool, an outside call enters
    /// serially, so overlapping outside callers do not queue on the pool together. Alone, so that
    /// no other test's call holds the pool when the first call enters.
    #[test]
    #[cfg(all(threads, not(target_family = "wasm")))]
    fn an_outside_call_enters_serially_while_another_outside_call_holds_the_pool() {
        alone(30, || {
            use std::sync::atomic::{AtomicBool, Ordering};
            let busy = std::sync::Arc::new(AtomicBool::new(false));
            let release = std::sync::Arc::new(AtomicBool::new(false));
            let (b, done) = (busy.clone(), release.clone());
            let h = std::thread::spawn(move || {
                Pool(native::pool()).run(|parallel| {
                    b.store(true, Ordering::SeqCst);
                    assert!(wait_for(&done, 10), "the observer did not release the first call");
                    parallel
                })
            });
            assert!(wait_for(&busy, 10), "the first outside call did not start");
            let entered = Pool(native::pool()).enter();
            let serial = matches!(entered, Enter::Serial);
            drop(entered);
            release.store(true, Ordering::SeqCst);
            h.join().unwrap() && serial
        });
    }

    /// A fork waits for the pieces the helping threads are in, not for the rest of the call: they leave
    /// it to the caller, which does every piece left.
    #[test]
    #[cfg(all(threads, unix, not(target_family = "wasm")))]
    fn a_fork_does_not_wait_for_the_end_of_helped_work() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        alone(60, || {
            crate::set_max_threads(4).unwrap();
            let (held, release, done) = (AtomicUsize::new(0), std::sync::atomic::AtomicBool::new(false), AtomicUsize::new(0));
            std::thread::scope(|s| {
                s.spawn(|| {
                    map_range_coarse(2, |_| {
                        held.fetch_add(1, Ordering::SeqCst);
                        assert!(wait_for(&release, 50), "the first call was not released");
                    })
                });
                while held.load(Ordering::SeqCst) < 2 {
                    std::thread::yield_now();
                }
                let helped = s.spawn(|| {
                    map_range_helped(100, |i| {
                        std::thread::sleep(std::time::Duration::from_millis(20));
                        done.fetch_add(1, Ordering::SeqCst);
                        i
                    })
                });
                while done.load(Ordering::SeqCst) < 6 {
                    std::thread::yield_now();
                }
                let fork = ForkInProgress::begin();
                let before = done.load(Ordering::SeqCst);
                drop(fork);
                release.store(true, Ordering::SeqCst);
                helped.join().unwrap() == (0..100).collect::<Vec<_>>() && before < 50
            })
        });
    }

    /// A piece that panics, on the caller's thread or on one that helps it, panics in the caller, once
    /// no thread is in the borrowed work any more; the jobs left do nothing, and the pool goes on.
    #[test]
    #[cfg(all(threads, not(target_family = "wasm")))]
    fn a_panic_in_helped_work_reaches_the_caller_after_every_helper_left() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        alone(30, || {
            crate::set_max_threads(4).unwrap();
            let caller = std::thread::current().id();
            (0..200).all(|k| {
                let (begun, ended) = (AtomicUsize::new(0), AtomicUsize::new(0));
                let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    helped(3, &|_| {
                        let first = begun.fetch_add(1, Ordering::SeqCst) == 0;
                        std::thread::yield_now();
                        ended.fetch_add(1, Ordering::SeqCst);
                        assert!(!(first || k % 2 == 0 && std::thread::current().id() == caller), "a piece failed");
                    })
                }));
                panicked.is_err() && begun.load(Ordering::SeqCst) == ended.load(Ordering::SeqCst)
            }) && map_range_coarse(8, |i| i) == (0..8).collect::<Vec<_>>()
        });
    }

    /// A long coarse call that starts while another outside call holds the pool works serially only
    /// until the pool is free: the pieces after it run on the pool's threads, in order. (Compressing
    /// a strip's tiles in a writer thread, while the reader's call held the pool, took the whole
    /// strip on the writer's thread.) With a pool of 4 threads the call enters it serially; with 2,
    /// the holder leaves it no second thread and the call does not enter it at all.
    #[cfg(all(threads, not(target_family = "wasm")))]
    fn a_coarse_call_that_began_serially_goes_on_the_pool_when_it_is_free(threads: usize) -> bool {
        use std::sync::atomic::{AtomicBool, Ordering};
        crate::set_max_threads(threads).unwrap();
        let (busy, release) = (std::sync::Arc::new(AtomicBool::new(false)), std::sync::Arc::new(AtomicBool::new(false)));
        let (b, done) = (busy.clone(), release.clone());
        let holder = std::thread::spawn(move || {
            Pool(native::pool()).run(|_| {
                b.store(true, Ordering::SeqCst);
                assert!(wait_for(&done, 10), "the first call was not released");
            })
        });
        assert!(wait_for(&busy, 10), "the first outside call did not start");
        let caller = std::thread::current().id();
        let ran = map_range_init_coarse(
            64,
            || (),
            |_, i| {
                if i == 0 {
                    // The pool is held: this piece runs serially, then the holder ends.
                    release.store(true, Ordering::SeqCst);
                    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
                    // The holder's whole call has ended: its pool flag is clear and its guard has left
                    // the count of outside callers (which this thread is in, when inside a call).
                    while (OUTSIDE_ON_POOL.load(Ordering::Acquire) || other_outside_callers() > 0) && std::time::Instant::now() < deadline {
                        std::thread::sleep(std::time::Duration::from_millis(1));
                    }
                }
                (i, std::thread::current().id())
            },
        );
        holder.join().unwrap();
        ran.iter().enumerate().all(|(k, (i, _))| *i == k) && ran[0].1 == caller && ran[1..].iter().any(|(_, id)| *id != caller)
    }

    /// Alone, so that no other test's call holds the pool.
    #[test]
    #[cfg(all(threads, not(target_family = "wasm")))]
    fn a_coarse_call_that_began_serially_goes_on_the_pool_when_it_is_free_of_four_threads() {
        alone(30, || a_coarse_call_that_began_serially_goes_on_the_pool_when_it_is_free(4));
    }

    #[test]
    #[cfg(all(threads, not(target_family = "wasm")))]
    fn a_coarse_call_that_did_not_enter_the_pool_goes_on_it_when_it_is_free_of_two_threads() {
        alone(30, || a_coarse_call_that_began_serially_goes_on_the_pool_when_it_is_free(2));
    }

    /// An outside call that enters while only a serial outside call is still in flight (the
    /// pool-served one it raced with has ended) uses the pool: serial calls do not hold it, so two
    /// outside threads at work keep the pool busy with one call while the other runs serially.
    /// Alone, so that no other test's work holds the pool.
    #[test]
    #[cfg(all(threads, not(target_family = "wasm")))]
    fn an_outside_call_uses_the_pool_while_only_a_serial_outside_call_is_in_flight() {
        alone(30, || {
            use std::sync::atomic::{AtomicBool, Ordering};
            let (first_started, release_first, serial_started, release_serial) = (
                std::sync::Arc::new(AtomicBool::new(false)),
                std::sync::Arc::new(AtomicBool::new(false)),
                std::sync::Arc::new(AtomicBool::new(false)),
                std::sync::Arc::new(AtomicBool::new(false)),
            );
            let p = Pool(native::pool());
            let (a, b) = (first_started.clone(), release_first.clone());
            let h = std::thread::spawn(move || {
                p.run(|parallel| {
                    a.store(true, Ordering::SeqCst);
                    assert!(wait_for(&b, 10), "the observer did not release the first call");
                    parallel
                })
            });
            assert!(wait_for(&first_started, 10), "the first outside call did not start");
            let p = Pool(native::pool());
            let (b, c) = (serial_started.clone(), release_serial.clone());
            let serial = std::thread::spawn(move || {
                p.run(|parallel| {
                    b.store(true, Ordering::SeqCst);
                    assert!(wait_for(&c, 10), "the observer did not release the serial call");
                    parallel
                })
            });
            assert!(wait_for(&serial_started, 10), "the second outside call did not start");
            // The first call ends while the serial one is still in flight.
            release_first.store(true, Ordering::SeqCst);
            let first_parallel = h.join().unwrap();
            // This call sees only the serial one in flight, and takes the pool.
            let entered = Pool(native::pool()).enter();
            let pool = matches!(entered, Enter::Pool(Some(_)));
            drop(entered);
            release_serial.store(true, Ordering::SeqCst);
            let second_parallel = serial.join().unwrap();
            first_parallel && !second_parallel && pool
        });
    }

    /// Every process-wide lock terrio's modules list for a fork is free in the child, even when
    /// another thread of the parent holds them all when the fork is asked for.
    #[test]
    #[cfg(unix)]
    fn a_child_never_starts_with_a_process_wide_lock_held() {
        alone(60, || {
            use std::sync::atomic::{AtomicBool, Ordering};
            use std::time::Duration;
            let (holding, released) = (std::sync::Arc::new(AtomicBool::new(false)), std::sync::Arc::new(AtomicBool::new(false)));
            let (h, r) = (holding.clone(), released.clone());
            let holder = std::thread::spawn(move || {
                let mut held = Vec::new();
                hold_locks(&mut held);
                h.store(true, Ordering::Release);
                std::thread::sleep(Duration::from_millis(300));
                r.store(true, Ordering::Release);
                drop(held);
            });
            while !holding.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(1));
            }
            // The child takes every lock, as its first remote read, allow-list check or CRS lookup
            // would.
            let exit = in_child(30, || {
                let mut held = Vec::new();
                hold_locks(&mut held);
                !held.is_empty()
            });
            assert_eq!(exit, Some(0), "the child hung on a lock (None) or failed (1)");
            // The fork waited for the locks: it happened once the other thread was letting them go.
            assert!(released.load(Ordering::Acquire));
            holder.join().unwrap();
            true
        });
    }

    /// A background job running when a fork starts may wait for parallel work of its own (a COG
    /// tile's compression does); while it waits, its thread runs other queued work, among which
    /// background jobs the fork holds back. Those must not wait on that thread for the fork to
    /// end: the fork waits for the job below them on the same stack.
    #[test]
    #[cfg(unix)]
    fn a_fork_ends_while_a_running_job_waits_for_its_parallel_work() {
        alone(60, || {
            use std::sync::Arc;
            use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
            use std::time::{Duration, Instant};
            let wait_for = |flag: &AtomicBool| {
                while !flag.load(Ordering::Acquire) {
                    std::thread::sleep(Duration::from_millis(1));
                }
            };
            let (other_started, release) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
            let (s, r) = (other_started.clone(), release.clone());
            // The running job: two halves; the second is taken by another thread, so the job's own
            // thread, once its half is done, waits for it, running queued work meanwhile.
            spawn(move || {
                install(|| {
                    rayon::join(
                        || {
                            wait_for(&s);
                            wait_for(&r);
                        },
                        || {
                            s.store(true, Ordering::Release);
                            wait_for(&r);
                            std::thread::sleep(Duration::from_millis(300));
                        },
                    )
                });
            });
            wait_for(&other_started);
            // The fork, from another thread, so that a fork that never ends fails the test.
            let (forked, fork_result) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let _ = forked.send(in_child(30, || true));
            });
            let deadline = Instant::now() + Duration::from_secs(10);
            while !native::fork_in_progress() {
                assert!(Instant::now() < deadline, "the fork did not start");
                std::thread::sleep(Duration::from_millis(1));
            }
            // More jobs than threads, held back by the fork: some stay queued for the running job's
            // thread to take while it waits.
            let ran = Arc::new(AtomicUsize::new(0));
            let jobs = 2 * threads() + 2;
            for _ in 0..jobs {
                let ran = ran.clone();
                spawn(move || {
                    ran.fetch_add(1, Ordering::AcqRel);
                });
            }
            std::thread::sleep(Duration::from_millis(100));
            release.store(true, Ordering::Release);
            let exit = fork_result.recv_timeout(Duration::from_secs(60));
            assert_eq!(exit, Ok(Some(0)), "the fork never ended (Err) or the child hung (None)");
            // The jobs held back run once the fork is done.
            let deadline = Instant::now() + Duration::from_secs(10);
            while ran.load(Ordering::Acquire) < jobs && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(ran.load(Ordering::Acquire), jobs);
            true
        });
    }

    /// The calls of a `map_waiting` run at once on threads of their own, results in order; once a
    /// call fails, no worker starts another and an initiating error is returned. The
    /// calls on the calling thread (one at a time) stop at the first error as well.
    #[test]
    fn map_waiting_runs_at_once_and_stops_after_a_failure() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let arrived = AtomicUsize::new(0);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        // Each call waits for the others: one at a time, each would wait out the deadline.
        let together = map_waiting(4, 4, |i| {
            arrived.fetch_add(1, Ordering::SeqCst);
            while arrived.load(Ordering::SeqCst) < 4 && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            Ok((i, arrived.load(Ordering::SeqCst)))
        })
        .unwrap();
        assert_eq!(together, (0..4).map(|i| (i, 4)).collect::<Vec<_>>());
        assert_eq!(map_waiting(100, 8, |i| Ok(i * 2)).unwrap(), (0..100).map(|i| i * 2).collect::<Vec<_>>());
        for at_once in [1, 4] {
            let calls = AtomicUsize::new(0);
            let observed = std::sync::Mutex::new(Vec::new());
            let r: crate::Result<Vec<usize>> = map_waiting(1000, at_once, |i| {
                calls.fetch_add(1, Ordering::SeqCst);
                if i < 3 {
                    Ok(i)
                } else {
                    observed.lock().unwrap().push(i);
                    Err(crate::Error::InvalidArgument(format!("call {i}")))
                }
            });
            let observed = observed.into_inner().unwrap();
            assert!(
                matches!(&r, Err(crate::Error::InvalidArgument(m)) if m.strip_prefix("call ").and_then(|s| s.parse::<usize>().ok()).is_some_and(|i| observed.contains(&i))),
                "{:?}",
                r.err()
            );
            // The 3 that succeed, and at most one failing call a worker.
            let calls = calls.load(Ordering::SeqCst);
            assert!(calls <= 3 + at_once, "{calls} calls, {at_once} at once");
        }
    }

    /// The threads of a `map_waiting` see the caller's scoped options, which a new thread would
    /// not: a read's chunk policy (`TERRIO_ZARR_ALLOW_BIG_TILE_SIZE`) and its HTTP options.
    #[test]
    fn map_waiting_threads_see_the_callers_options() {
        let key = "TERRIO_TEST_MAP_WAITING_OPTION";
        let seen = crate::config::with_options(&[(key, "scoped")], || map_waiting(8, 8, |_| Ok(crate::config::get(key)))).unwrap();
        assert!(seen.iter().all(|v| v.as_deref() == Some("scoped")), "{seen:?}");
        assert!(map_waiting(8, 8, |_| Ok(crate::config::get(key))).unwrap().iter().all(Option::is_none));
    }

    /// The threads of a `map_waiting` count as background work for a fork: a fork asked for while
    /// they wait (on a server) waits for them to end, so that the child copies none of them
    /// starting, ending or half way through; the child then runs a `map_waiting` of its own. In a
    /// process of its own (`alone`), so that a fork that never ends stops only that process.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_fork_waits_for_the_threads_of_map_waiting() {
        alone(60, || {
            use std::sync::Arc;
            use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
            use std::time::{Duration, Instant};
            let (live, done, release) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)), Arc::new(AtomicBool::new(false)));
            let reader = {
                let (live, done, release) = (live.clone(), done.clone(), release.clone());
                std::thread::spawn(move || {
                    map_waiting(4, 4, |i| {
                        live.fetch_add(1, Ordering::SeqCst);
                        while !release.load(Ordering::SeqCst) {
                            std::thread::sleep(Duration::from_millis(1));
                        }
                        done.fetch_add(1, Ordering::SeqCst);
                        Ok(i)
                    })
                })
            };
            let deadline = Instant::now() + Duration::from_secs(20);
            while live.load(Ordering::SeqCst) < 4 {
                assert!(Instant::now() < deadline, "the waiting threads did not start");
                std::thread::sleep(Duration::from_millis(1));
            }
            // The fork, from another thread, while the 4 threads wait.
            let (forked, fork_result) = std::sync::mpsc::channel();
            let in_fork = done.clone();
            std::thread::spawn(move || {
                let _ = forked.send(in_child(30, move || {
                    // Copied once the threads had all ended; the child's own threads start.
                    in_fork.load(Ordering::SeqCst) == 4 && map_waiting(8, 4, Ok).is_ok_and(|v| v == (0..8).collect::<Vec<_>>())
                }));
            });
            while !native::fork_in_progress() {
                assert!(Instant::now() < deadline, "the fork did not start");
                std::thread::sleep(Duration::from_millis(1));
            }
            std::thread::sleep(Duration::from_millis(100));
            let waited = fork_result.try_recv().is_err() && done.load(Ordering::SeqCst) == 0;
            release.store(true, Ordering::SeqCst);
            let exit = fork_result.recv_timeout(Duration::from_secs(60));
            let read = reader.join().unwrap();
            waited && exit == Ok(Some(0)) && read.is_ok_and(|v| v == [0, 1, 2, 3])
        });
    }

    #[test]
    #[cfg(all(unix, remote))]
    fn waiting_workers_are_counted_cancelled_and_fall_back_during_a_fork() {
        alone(30, || {
            use std::sync::Arc;
            use std::sync::atomic::{AtomicBool, Ordering};
            use std::time::{Duration, Instant};
            let cancel = Arc::new(AtomicBool::new(false));
            let (sent, result) = std::sync::mpsc::channel();
            let mut forking = None;
            with_waiting_workers(cancel.clone(), |parallel| {
                assert!(parallel);
                // A nested scope may share the cancellation flag. Dropping it removes one
                // registry entry, while the enclosing batch remains cancellable and counted.
                assert!(with_waiting_workers(cancel.clone(), |nested| nested));
                forking = Some(std::thread::spawn(move || {
                    native::begin_fork();
                    sent.send(()).unwrap();
                    native::end_fork();
                }));
                let deadline = Instant::now() + Duration::from_secs(10);
                while !native::fork_in_progress() {
                    assert!(Instant::now() < deadline);
                    std::thread::sleep(Duration::from_millis(1));
                }
                assert!(wait_for(&cancel, 10), "the fork must cancel the active batch");
                assert!(result.try_recv().is_err(), "the fork must wait for this scope to end");
                let serial = with_waiting_workers(Arc::new(AtomicBool::new(false)), |parallel| !parallel);
                assert!(serial, "nested work during a fork must fall back without waiting");
            });
            result.recv_timeout(Duration::from_secs(10)).unwrap();
            forking.unwrap().join().unwrap();
            // Model a fork inspecting the registry between counting a batch and publishing its
            // flag. The publishing side must notice the fork and set its own cancellation.
            native::begin_fork();
            let late = Arc::new(AtomicBool::new(false));
            let registration = native::cancel_on_fork(late.clone());
            assert!(late.load(Ordering::SeqCst));
            drop(registration);
            native::end_fork();
            with_waiting_workers(Arc::new(AtomicBool::new(false)), |parallel| parallel)
        });
    }

    /// Waits for `flag`, for at most `secs` seconds: whether it was set.
    #[cfg(not(target_family = "wasm"))]
    fn wait_for(flag: &std::sync::atomic::AtomicBool, secs: u64) -> bool {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(secs);
        while !flag.load(std::sync::atomic::Ordering::Acquire) {
            if std::time::Instant::now() > deadline {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        true
    }

    /// Queues `jobs` background jobs that count themselves in `ran` when they run.
    #[cfg(unix)]
    fn count_jobs(jobs: usize, ran: &std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        for _ in 0..jobs {
            let ran = ran.clone();
            spawn(move || {
                ran.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            });
        }
    }

    /// Waits for `ran` to reach `jobs`, for at most 10 seconds: what it reached.
    #[cfg(unix)]
    fn wait_for_jobs(jobs: usize, ran: &std::sync::atomic::AtomicUsize) -> usize {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while ran.load(std::sync::atomic::Ordering::Acquire) < jobs && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        ran.load(std::sync::atomic::Ordering::Acquire)
    }

    /// A background job running when a fork starts may queue another one (`spawn` allows it).
    /// Queued from a thread of the pool, that job goes on the thread's own queue, above the
    /// running job's work still queued there (here the second half of a `join`). The fork holds it
    /// back: if it went back to the same queue, the thread would take it again and again, never
    /// reaching the half below it, which the other threads, kept just as busy by the other jobs
    /// held back, never take; the running job, and so the fork, would never finish. In a process
    /// of its own (`alone`), so that a fork that never ends stops only that process.
    #[test]
    #[cfg(unix)]
    fn a_running_job_that_queues_one_during_a_fork_finishes() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::time::{Duration, Instant};
        alone(60, || {
            let flag = || Arc::new(AtomicBool::new(false));
            let (entered, go, queued_ran, half_ran) = (flag(), flag(), flag(), flag());
            let (e, g, q, h) = (entered.clone(), go.clone(), queued_ran.clone(), half_ran.clone());
            spawn(move || {
                e.store(true, Ordering::Release);
                wait_for(&g, 30);
                install(|| rayon::join(move || spawn(move || q.store(true, Ordering::Release)), move || h.store(true, Ordering::Release)));
            });
            if !wait_for(&entered, 10) {
                return false;
            }
            let (forked, fork_result) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let _ = forked.send(in_child(30, || true));
            });
            let deadline = Instant::now() + Duration::from_secs(10);
            while !native::fork_in_progress() {
                if Instant::now() > deadline {
                    return false;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            // More jobs held back than threads: each other thread of the pool takes one.
            let ran = Arc::new(AtomicUsize::new(0));
            let jobs = 2 * threads() + 2;
            count_jobs(jobs, &ran);
            std::thread::sleep(Duration::from_millis(100));
            go.store(true, Ordering::Release);
            if fork_result.recv_timeout(Duration::from_secs(20)) != Ok(Some(0)) {
                return false;
            }
            wait_for_jobs(jobs, &ran) == jobs && wait_for(&queued_ran, 10) && half_ran.load(Ordering::Acquire)
        });
    }

    /// Background jobs held back by a fork leave the pool's threads to other work: parallel work
    /// started meanwhile (a read in another thread) runs at once, while those jobs still wait.
    #[test]
    #[cfg(unix)]
    fn parallel_work_runs_while_a_fork_holds_background_jobs_back() {
        alone(30, || {
            use std::sync::Arc;
            use std::sync::atomic::{AtomicUsize, Ordering};
            use std::time::Duration;
            // A fork in progress, as `prepare` counts one, with more jobs held back than threads.
            native::begin_fork();
            let ran = Arc::new(AtomicUsize::new(0));
            let jobs = 2 * threads() + 2;
            count_jobs(jobs, &ran);
            std::thread::sleep(Duration::from_millis(100));
            let (mapped, result) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let _ = mapped.send(map_range(64, |i| i * 2));
            });
            let result = result.recv_timeout(Duration::from_secs(10));
            let ran_during_fork = ran.load(Ordering::Acquire);
            native::end_fork();
            assert_eq!(result, Ok((0..64).map(|i| i * 2).collect::<Vec<_>>()), "the parallel work waited for the fork");
            assert_eq!(ran_during_fork, 0, "a job held back ran during the fork");
            assert_eq!(wait_for_jobs(jobs, &ran), jobs, "the jobs held back did not all run after the fork");
            true
        });
    }

    /// Two threads fork at once, while a background job runs that takes the process-wide locks as
    /// it ends: both forks wait for it, take the locks in turn, end, and leave children that work;
    /// the jobs held back meanwhile run once both are done. In a process of its own (`alone`), so
    /// that forks that never end stop only that process.
    #[test]
    #[cfg(unix)]
    fn two_threads_fork_at_once() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::{Arc, Barrier};
        use std::time::Duration;
        alone(90, || {
            let started = Arc::new(AtomicBool::new(false));
            let s = started.clone();
            spawn(move || {
                s.store(true, Ordering::Release);
                std::thread::sleep(Duration::from_millis(200));
                let mut held = Vec::new();
                hold_locks(&mut held);
            });
            if !wait_for(&started, 10) {
                return false;
            }
            let barrier = Arc::new(Barrier::new(3));
            let (forked, fork_results) = std::sync::mpsc::channel();
            for _ in 0..2 {
                let (b, forked) = (barrier.clone(), forked.clone());
                std::thread::spawn(move || {
                    b.wait();
                    let _ = forked.send(in_child(30, || {
                        let mapped = map_range(1000, |i| i * 2) == (0..1000).map(|i| i * 2).collect::<Vec<_>>();
                        let (tx, rx) = std::sync::mpsc::channel();
                        spawn(move || {
                            let _ = tx.send(());
                        });
                        let spawned = rx.recv_timeout(Duration::from_secs(10)).is_ok();
                        let mut held = Vec::new();
                        hold_locks(&mut held);
                        mapped && spawned && !held.is_empty()
                    }));
                });
            }
            barrier.wait();
            std::thread::sleep(Duration::from_millis(50));
            let ran = Arc::new(AtomicUsize::new(0));
            count_jobs(8, &ran);
            let exits: Vec<_> = (0..2).map(|_| fork_results.recv_timeout(Duration::from_secs(40))).collect();
            exits == [Ok(Some(0)), Ok(Some(0))] && wait_for_jobs(8, &ran) == 8 && !native::fork_in_progress()
        });
    }

    /// The forks in progress are counted: when two overlap and the first ends, the jobs held back
    /// still wait for the second. In a process of its own (`alone`), so that no other test's fork
    /// overlaps.
    #[test]
    #[cfg(unix)]
    fn jobs_held_back_wait_for_the_last_of_two_forks() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;
        alone(60, || {
            // A fork in progress, as `prepare` counts one.
            native::begin_fork();
            let ran = Arc::new(AtomicUsize::new(0));
            count_jobs(4, &ran);
            // Another fork, from another thread, which starts and ends meanwhile.
            let other = std::thread::spawn(|| in_child(30, || true)).join();
            std::thread::sleep(Duration::from_millis(100));
            let held = ran.load(Ordering::Acquire) == 0 && native::fork_in_progress();
            native::end_fork();
            matches!(other, Ok(Some(0))) && held && wait_for_jobs(4, &ran) == 4 && !native::fork_in_progress()
        });
    }

    /// A fork that ends while the pool's threads are setting jobs it held back aside leaves none
    /// of them behind: each job either is in the list the fork's end takes, or finds no fork in
    /// progress once in it. 200 forks, each ending while 2,000 jobs it held back are being set
    /// aside; all of each fork's jobs must run before the next fork begins. In a process of its
    /// own (`alone`), so that no other test's job is held back by these forks.
    #[test]
    #[cfg(unix)]
    fn a_fork_that_ends_while_jobs_are_set_aside_leaves_none_behind() {
        use std::sync::Arc;
        use std::sync::atomic::AtomicUsize;
        alone(60, || {
            let ran = Arc::new(AtomicUsize::new(0));
            let jobs = 2_000;
            (1..=200).all(|fork| {
                native::begin_fork();
                count_jobs(jobs, &ran);
                native::end_fork();
                wait_for_jobs(fork * jobs, &ran) == fork * jobs
            })
        });
    }

    /// When a call that started the pool returns, every thread of the pool has run a job: it has
    /// started, and looked for work once (see `native::start`), so that none of them holds the
    /// standard library's lock of starting threads, or is initializing crossbeam-epoch's
    /// collector, when the process forks. In a process of its own, 20 times: a child queues a
    /// background job, which starts the child's pool and returns at once, and counts the threads.
    #[test]
    #[cfg(unix)]
    fn a_call_that_starts_the_pool_returns_once_its_threads_have_run_a_job() {
        alone(60, || {
            (0..20).all(|_| {
                in_child(30, || {
                    spawn(|| ());
                    let (warmed, threads) = native::threads_warmed();
                    warmed == threads
                }) == Some(0)
            })
        });
    }

    /// A child forked right after a call that started the pool returned runs parallel work of its
    /// own. A background job (`spawn`: opening a vector file queues one, the EPSG table's) starts
    /// the pool and returns at once; the pool's threads, meanwhile, start (holding the standard
    /// library's `stack_overflow::thread_info::LOCK`) and look for work (the first one
    /// initializing crossbeam-epoch's `COLLECTOR`). A child forked in the middle of either inherits
    /// it held, and its first parallel call waits forever (both seen: the second with the
    /// grandchild's threads all in futex_do_wait at `COLLECTOR`+0x8). 50 times, in a process of
    /// its own: a child queues a background job and at once forks a grandchild, whose parallel call
    /// starts its own pool. The scenario; `a_call_that_starts_the_pool_returns_once_its_threads_have_run_a_job`
    /// is the guard.
    #[test]
    #[cfg(unix)]
    fn a_child_forked_right_after_the_pool_started_starts_threads() {
        alone(120, || {
            let doubled: Vec<usize> = (0..64).map(|i| i * 2).collect();
            (0..50).all(|_| {
                in_child(30, || {
                    spawn(|| ());
                    in_child(30, || map_range(64, |i| i * 2) == doubled) == Some(0)
                }) == Some(0)
            })
        });
    }

    /// A fork cancels an active `map_waiting` batch so workers stop claiming remaining items and
    /// surfaces an `Interrupted` error instead of returning a truncated result when no item failed.
    #[test]
    #[cfg(unix)]
    fn map_waiting_cancels_on_fork_and_reports_interruption_when_incomplete() {
        alone(30, || {
            use std::sync::Arc;
            use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
            use std::time::{Duration, Instant};
            let (started, release) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicBool::new(false)));
            let reader = {
                let (started, release) = (started.clone(), release.clone());
                std::thread::spawn(move || {
                    map_waiting(8, 2, |i| {
                        started.fetch_add(1, Ordering::SeqCst);
                        while !release.load(Ordering::SeqCst) {
                            std::thread::sleep(Duration::from_millis(1));
                        }
                        Ok(i)
                    })
                })
            };
            let deadline = Instant::now() + Duration::from_secs(10);
            while started.load(Ordering::SeqCst) < 2 {
                assert!(Instant::now() < deadline, "workers did not start");
                std::thread::sleep(Duration::from_millis(1));
            }
            let (forked, fork_done) = std::sync::mpsc::channel();
            let forking = std::thread::spawn(move || {
                native::begin_fork();
                let _ = forked.send(());
                native::end_fork();
            });
            while !native::all_cancellations_signaled() {
                assert!(Instant::now() < deadline, "fork cancellation was not published");
                std::thread::sleep(Duration::from_millis(1));
            }
            release.store(true, Ordering::SeqCst);
            fork_done.recv_timeout(Duration::from_secs(10)).unwrap();
            forking.join().unwrap();
            let result = reader.join().unwrap();
            let interrupted = matches!(result, Err(crate::Error::Io(ref e)) if e.kind() == std::io::ErrorKind::Interrupted);
            interrupted && started.load(Ordering::SeqCst) < 8
        });
    }

    #[test]
    #[cfg(all(threads, not(target_family = "wasm")))]
    fn explicit_thread_limit_of_one_runs_on_calling_thread_without_starting_pool() {
        alone(30, || {
            crate::set_max_threads(1).unwrap();
            assert!(native::started().is_none());
            let caller = std::thread::current().id();
            let ids = map_range(64, |_| std::thread::current().id());
            ids == vec![caller; 64] && native::started().is_none()
        });
    }

    #[test]
    #[cfg(all(threads, not(target_family = "wasm")))]
    fn nested_par_call_from_serial_outside_work_does_not_double_count_caller() {
        alone(30, || {
            crate::set_max_threads(2).unwrap();
            let _outer = OutsideCallerGuard::enter();
            assert_eq!(other_outside_callers(), 0);
            let _nested = OutsideCallerGuard::enter();
            assert_eq!(other_outside_callers(), 0);
            let entered = Pool(native::pool()).enter();
            let on_pool = matches!(entered, Enter::Pool(_));
            drop(entered);
            on_pool && pool_for(false, 64, 2).is_some()
        });
    }

    #[test]
    #[cfg(all(threads, not(target_family = "wasm")))]
    fn concurrency_coordination_cap_preserves_par_threads_inside_workers() {
        alone(30, || {
            use std::sync::{Arc, Barrier};
            crate::set_max_threads(4).unwrap();
            let entered = Arc::new(Barrier::new(2));
            let release = Arc::new(Barrier::new(2));
            let (e, r) = (entered.clone(), release.clone());
            let other = std::thread::spawn(move || {
                let _caller = OutsideCallerGuard::enter();
                e.wait();
                r.wait();
            });
            entered.wait();
            assert_eq!(other_outside_callers(), 1);
            let (_, cap) = pool_for(false, 32, 2).expect("3 available threads should still use pool");
            let cap = cap.expect("other outside caller should install a concurrency cap");
            assert_eq!(cap.limit, 3);
            assert!(!cap.propagate_scoped);
            let observed = map_range(32, |_| (threads(), scoped_thread_limit()));
            release.wait();
            other.join().unwrap();
            observed.into_iter().all(|(t, scoped)| t == 4 && scoped.is_none())
        });
    }
}
