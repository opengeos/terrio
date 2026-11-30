// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

use super::{Enter, Pool, native};
use crate::{Error, Result};
use rayon::prelude::*;
use std::cell::{Cell, RefCell};
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

thread_local! {
    // Ordinary reads do not touch the destructor-bearing Arc TLS slot.
    static HAS_SCOPE: Cell<bool> = const { Cell::new(false) };
    static CURRENT: RefCell<Execution> = const { RefCell::new(Execution(None)) };
}

// Pack the fork generation and occupancy into one atomic word. No budget mutex or waiter
// registry can be copied in a locked state, and reservations of vanished threads are ignored.
const COUNT_BITS: u32 = 16;
const COUNT_MASK: u64 = (1 << COUNT_BITS) - 1;

fn generation() -> u64 {
    native::fork_generation() << COUNT_BITS
}

struct Slots {
    limit: usize,
    state: AtomicU64,
}

impl Slots {
    fn available(&self, generation: u64) -> usize {
        let state = self.state.load(Ordering::Relaxed);
        let used = if state & !COUNT_MASK == generation { (state & COUNT_MASK) as usize } else { 0 };
        self.limit - used
    }

    fn reserve(&self, count: usize, generation: u64) -> Option<Permit<'_>> {
        let mut state = self.state.load(Ordering::Relaxed);
        loop {
            let used = if state & !COUNT_MASK == generation { (state & COUNT_MASK) as usize } else { 0 };
            if count > self.limit - used {
                return None;
            }
            match self.state.compare_exchange_weak(state, generation | (used + count) as u64, Ordering::AcqRel, Ordering::Relaxed) {
                Ok(_) => return Some(Permit { slots: self, count, generation }),
                Err(now) => state = now,
            }
        }
    }
}

struct Permit<'a> {
    slots: &'a Slots,
    count: usize,
    generation: u64,
}

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        if self.generation == generation() {
            self.slots.state.fetch_sub(self.count as u64, Ordering::Release);
        }
    }
}

/// A shareable count of native Terrio execution slots.
///
/// Clone the budget or borrow it from different application threads, and call
/// [`ThreadBudget::run`] around each operation that should share its capacity. Every admitted
/// calling thread occupies one slot. Terrio can use the remaining slots for native workers.
/// Independent operations only share this limit when they use the same budget.
///
/// This budget governs the Terrio worker paths described by [`super::with_thread_limit`].
#[derive(Clone)]
pub struct ThreadBudget(Arc<Slots>);

impl ThreadBudget {
    /// Creates an independent budget. The capacity includes calling threads.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidArgument`] if the capacity exceeds the supported native thread
    /// limit.
    pub fn new(limit: NonZeroUsize) -> Result<Self> {
        let max = rayon::max_num_threads().min(COUNT_MASK as usize);
        let limit = limit.get();
        if limit > max {
            return Err(Error::InvalidArgument(format!("thread budget must be between 1 and {max}")));
        }
        Ok(Self(Arc::new(Slots { limit, state: AtomicU64::new(0) })))
    }

    /// Runs an operation with one caller slot held for its duration.
    ///
    /// An outside caller without an active scope waits if the budget is full. A caller that
    /// already holds this budget uses the same slot. A caller in another Terrio scope or on a
    /// worker of Terrio's own pool never waits to acquire an additional budget. It returns
    /// [`Error::ResourceLimit`] if one is unavailable. Acquire a budget before locks or other
    /// resources needed by its current callers. A closure holding a budget slot must not wait
    /// for a new caller to enter that budget.
    ///
    /// Slots are released on return and on unwind. Forked children can reuse the budget with
    /// fresh slots by entering a new scope.
    ///
    /// ```no_run
    /// use std::num::NonZeroUsize;
    /// use terrio::{ThreadBudget, open_raster};
    ///
    /// # fn main() -> terrio::Result<()> {
    /// let budget = ThreadBudget::new(NonZeroUsize::new(4).unwrap())?;
    /// std::thread::scope(|scope| {
    ///     let left = scope.spawn(|| budget.run(|| open_raster("left.tif")));
    ///     let right = budget.run(|| open_raster("right.tif"));
    ///     left.join().unwrap()??;
    ///     right??;
    ///     Ok::<_, terrio::Error>(())
    /// })?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn run<R>(&self, work: impl FnOnce() -> R) -> Result<R> {
        super::fork_safe();
        let current = Execution::capture();
        if current.0.as_ref().is_some_and(|scope| scope.slots.iter().any(|s| Arc::ptr_eq(s, &self.0))) {
            return Ok(work());
        }
        let generation = generation();
        let can_wait = current.0.is_none() && native::started().is_none_or(|pool| pool.current_thread_index().is_none());
        let _caller = loop {
            if let Some(permit) = self.0.reserve(1, generation) {
                break permit;
            }
            if !can_wait {
                return Err(Error::ResourceLimit("all execution slots in the nested thread budget are in use".into()));
            }
            // A caller's Rayon worker sleeps on its own stack without asking Rayon to run
            // other jobs. Terrio's workers must stay available to the calls that already entered.
            std::thread::sleep(std::time::Duration::from_micros(100));
        };
        Ok(current.push(self.0.clone(), generation).enter(work))
    }
}

struct Scope {
    slots: Vec<Arc<Slots>>,
    limit: usize,
    generation: u64,
    // Pool workers never wait for more pool work while running a bounded shard.
    pinned: bool,
}

#[derive(Clone)]
pub(crate) struct Execution(Option<Arc<Scope>>);

impl Execution {
    #[inline]
    pub(crate) fn active() -> bool {
        HAS_SCOPE.try_with(Cell::get).unwrap_or(false)
            && CURRENT
                .try_with(|current| current.borrow().0.as_ref().is_some_and(|scope| scope.generation == generation()))
                .unwrap_or(false)
    }

    pub(crate) fn capture() -> Self {
        if !HAS_SCOPE.try_with(Cell::get).unwrap_or(false) {
            return Self(None);
        }
        CURRENT
            .try_with(|current| {
                let current = current.borrow();
                Self(current.0.as_ref().filter(|scope| scope.generation == generation()).cloned())
            })
            .unwrap_or(Self(None))
    }

    fn push(&self, slots: Arc<Slots>, generation: u64) -> Self {
        let limit = self.0.as_ref().map_or(slots.limit, |parent| parent.limit.min(slots.limit));
        let pinned = self.0.as_ref().is_some_and(|parent| parent.pinned);
        let mut all = self.0.as_ref().map_or_else(Vec::new, |parent| parent.slots.clone());
        all.push(slots);
        Self(Some(Arc::new(Scope { slots: all, limit, generation, pinned })))
    }

    /// Runs a pre-admitted worker with the captured scope. Unscoped work needs no TLS update.
    pub(crate) fn enter<R>(&self, work: impl FnOnce() -> R) -> R {
        let Some(scope) = &self.0 else { return work() };
        if scope.generation != generation() {
            return work();
        }
        struct Restore(Execution);
        impl Drop for Restore {
            fn drop(&mut self) {
                let _ = CURRENT.try_with(|current| current.replace(self.0.clone()));
                let _ = HAS_SCOPE.try_with(|active| active.set(self.0.0.is_some()));
            }
        }
        let _restore = Restore(CURRENT.with(|current| current.replace(self.clone())));
        HAS_SCOPE.set(true);
        work()
    }

    /// Upper bound for work sizing, independent of momentary contention or worker placement.
    pub(crate) fn limit(&self) -> Option<usize> {
        self.0.as_ref().map(|scope| scope.limit.min(native::explicit_thread_limit().unwrap_or(usize::MAX)))
    }

    /// Resolves the pool size under this context. Uses the ordinary pool policy without a scope.
    pub(crate) fn threads(&self) -> usize {
        match self.limit() {
            Some(limit) => pool_size(limit),
            None => native::pool().current_num_threads(),
        }
    }

    pub(crate) fn available(&self) -> Option<usize> {
        self.0.as_ref().map(|scope| {
            if scope.pinned {
                return 0;
            }
            scope.slots.iter().fold(self.limit().unwrap_or(1) - 1, |free, slots| free.min(slots.available(scope.generation)))
        })
    }

    /// Reserves extra workers across all enclosing scopes without waiting. Races or insufficient
    /// capacity leave the caller to work with fewer workers, including serial execution.
    pub(crate) fn reserve(&self, want: usize, minimum: usize) -> Option<WorkerSlots<'_>> {
        let count = self.available().map_or(want, |free| free.min(want));
        if count < minimum {
            return None;
        }
        let permits = match &self.0 {
            Some(scope) => scope.slots.iter().map(|slots| slots.reserve(count, scope.generation)).collect::<Option<Vec<_>>>()?,
            None => Vec::new(),
        };
        Some(WorkerSlots { count, _permits: permits })
    }

    /// Runs a scoped indexed Rayon iterator with a lower bound on each leaf's item count.
    /// The waiting caller lends its slot to a leaf. On a foreign pool worker the existing
    /// wait bridge protects the scope from unrelated jobs that Rayon might run on that worker.
    #[cold]
    pub(super) fn run_pool<R: Send>(&self, pieces: usize, split: usize, work: impl FnOnce(Option<(&Self, usize)>) -> R + Send) -> R {
        if pieces < split || self.available() == Some(0) || native::started().is_some_and(|pool| pool.current_thread_index().is_some()) {
            return work(None);
        }
        let mut work = Some(work);
        if let Ok(Some(result)) = super::try_without_stealing(|| self.try_run_pool(pieces, &mut work)) {
            return result;
        }
        // Placement, permit contention, a fork, or failure to get a waiter rejected parallel
        // execution before taking the work. Serial fallback stays on the original caller.
        work.expect("the work was not dispatched")(None)
    }

    fn try_run_pool<R: Send>(&self, pieces: usize, work: &mut Option<impl FnOnce(Option<(&Self, usize)>) -> R + Send>) -> Option<R> {
        let pool = Pool(pool_for_scope()?);
        let want = pieces.min(pool.0.current_num_threads()) - 1;
        let workers = self.reserve(want, 1)?;
        let Enter::Pool(_outside) = pool.enter() else { return None };
        let Some(scope) = &self.0 else { unreachable!() };
        let worker =
            Self(Some(Arc::new(Scope { slots: scope.slots.clone(), limit: scope.limit, generation: scope.generation, pinned: true })));
        let min_len = pieces.div_ceil(workers.count + 1);
        let work = work.take().expect("the work is dispatched once");
        Some(pool.install(|| work(Some((&worker, min_len)))))
    }
}

/// Called from a regular thread or from the established wait bridge when the pool is cold.
fn pool_for_scope() -> Option<&'static rayon::ThreadPool> {
    if let Some(pool) = native::started() {
        return Some(pool);
    }
    // Register the pool's startup with the existing fork gate, without waiting for a fork.
    let _starting = super::count_scoped_workers()?;
    Some(native::pool())
}

#[cold]
fn pool_size(limit: usize) -> usize {
    if limit == 1 {
        return 1;
    }
    let pool = native::started().or_else(|| super::try_without_stealing(pool_for_scope).ok().flatten());
    pool.map_or(1, |pool| limit.min(pool.current_num_threads()))
}

// The scoped variants are monomorphized by their item/result types, not by each operation's
// closure type. Keep the unscoped iterator bodies and their inlining independent of these paths.
#[cold]
#[inline(never)]
pub(super) fn map_range<R: Send>(n: usize, f: &(dyn Fn(usize) -> R + Sync)) -> Vec<R> {
    Execution::capture().run_pool(n, 2, |placement| match placement {
        Some((worker, min_len)) => (0..n).into_par_iter().with_min_len(min_len).map(|i| worker.enter(|| f(i))).collect(),
        None => (0..n).map(f).collect(),
    })
}

#[cold]
#[inline(never)]
pub(super) fn map_init<T: Sync, S, R: Send>(items: &[T], init: &(dyn Fn() -> S + Sync), f: &(dyn Fn(&mut S, &T) -> R + Sync)) -> Vec<R> {
    Execution::capture().run_pool(items.len(), 4, |placement| match placement {
        Some((worker, min_len)) => {
            items.par_iter().with_min_len(min_len.max(2)).map_init(|| worker.enter(init), |s, item| worker.enter(|| f(s, item))).collect()
        }
        None => {
            let mut scratch = init();
            items.iter().map(|item| f(&mut scratch, item)).collect()
        }
    })
}

#[cold]
#[inline(never)]
pub(super) fn for_each_owned<T: Send>(items: Vec<T>, f: &(dyn Fn(usize, T) + Sync)) {
    Execution::capture().run_pool(items.len(), 2, |placement| match placement {
        Some((worker, min_len)) => {
            items.into_par_iter().with_min_len(min_len).enumerate().for_each(|(i, item)| worker.enter(|| f(i, item)))
        }
        None => items.into_iter().enumerate().for_each(|(i, item)| f(i, item)),
    });
}

#[cold]
#[inline(never)]
pub(super) fn chunks_mut<T: Send>(data: &mut [T], size: usize, f: &(dyn Fn(usize, &mut [T]) + Sync)) {
    Execution::capture().run_pool(data.len().div_ceil(size), 2, |placement| match placement {
        Some((worker, min_len)) => {
            data.par_chunks_mut(size).with_min_len(min_len).enumerate().for_each(|(i, chunk)| worker.enter(|| f(i, chunk)))
        }
        None => data.chunks_mut(size).enumerate().for_each(|(i, chunk)| f(i, chunk)),
    });
}

#[cold]
#[inline(never)]
pub(super) fn map_range_init<S, R: Send>(n: usize, init: &(dyn Fn() -> S + Sync), f: &(dyn Fn(&mut S, usize) -> R + Sync)) -> Vec<R> {
    Execution::capture().run_pool(n, 2, |placement| match placement {
        Some((worker, min_len)) => (0..n)
            .into_par_iter()
            .with_min_len(min_len)
            .map_init(|| worker.enter(init), |scratch, i| worker.enter(|| f(scratch, i)))
            .collect(),
        None => {
            let mut scratch = init();
            (0..n).map(|i| f(&mut scratch, i)).collect()
        }
    })
}

pub(crate) struct WorkerSlots<'a> {
    pub(crate) count: usize,
    _permits: Vec<Permit<'a>>,
}

/// Runs `work` with a native execution limit that counts its calling thread.
///
/// Nested limits take the minimum. This scope follows Terrio's bounded CPU loops, GeoTIFF
/// decoder and band-copy workers, and native HTTP and I/O batches. Background work submitted
/// in this scope runs inline, so it finishes before the operation returns. The startup pool
/// setting from [`super::set_max_threads`] and the default Rayon pool size remain upper bounds
/// for the CPU paths that use them.
///
/// The limit applies to work initiated by this synchronous scope. Idle pool threads and
/// unrelated callers are outside its accounting. Native baseline JPEG and JPEG XL decoding
/// are supported. The JPEG fallback decoder, streamed E57 writes, and fallback GeoTIFF
/// encoders cannot run under a limit. Scoped operations use native drivers, without GDAL
/// fallback or automatic wbraster format detection, and cannot open HEC-RAS engine sessions.
/// Create streamed raster and GeoParquet writers in a scope to keep their workers within it.
/// Already opened HEC-RAS sessions and work submitted outside a scope keep their prior
/// execution policies.
///
/// Independent application threads do not inherit the scope. A forked child may enter a fresh
/// scope. The calling thread's prior scope is restored on return and unwind. Very large limits
/// are clamped to the maximum native worker count supported by Rayon and the budget counters.
///
/// ```no_run
/// use std::num::NonZeroUsize;
/// let raster = terrio::with_thread_limit(NonZeroUsize::new(2).unwrap(), || {
///     terrio::open_raster("terrain.tif")
/// })?;
/// # Ok::<(), terrio::Error>(())
/// ```
pub fn with_thread_limit<R>(limit: NonZeroUsize, work: impl FnOnce() -> R) -> R {
    super::fork_safe();
    let generation = generation();
    let limit = limit.get().min(rayon::max_num_threads()).min(COUNT_MASK as usize);
    // This scope is initially private to its caller, which occupies its first slot.
    let slots = Arc::new(Slots { limit, state: AtomicU64::new(generation | 1) });
    Execution::capture().push(slots, generation).enter(work)
}

/// Runs `work` on the calling thread with Terrio's scoped workers disabled.
///
/// This is [`with_thread_limit`] with a limit of one.
///
/// ```no_run
/// let raster = terrio::with_serial_execution(|| terrio::open_raster("terrain.tif"))?;
/// # Ok::<(), terrio::Error>(())
/// ```
pub fn with_serial_execution<R>(work: impl FnOnce() -> R) -> R {
    with_thread_limit(NonZeroUsize::MIN, work)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::par::{alone, install, map_range, map_waiting, spawn, threads};
    use std::sync::{Barrier, mpsc};
    use std::time::Duration;

    fn cap(n: usize) -> NonZeroUsize {
        NonZeroUsize::new(n).unwrap()
    }

    #[test]
    fn serial_scope_stays_on_the_caller_and_restores_on_errors_and_unwind() {
        alone(30, || {
            assert!(native::started().is_none());
            let caller = std::thread::current().id();
            let read: Result<()> = with_serial_execution(|| {
                with_thread_limit(cap(8), || {
                    assert_eq!(threads(), 1);
                    assert_eq!(map_range(16, |_| std::thread::current().id()), [caller; 16]);
                    assert_eq!(map_waiting(16, 8, |_| Ok(std::thread::current().id())).unwrap(), [caller; 16]);
                    assert_eq!(install(|parallel| (parallel, std::thread::current().id())), (false, caller));
                    let (tx, rx) = mpsc::channel();
                    spawn(move || tx.send(std::thread::current().id()).unwrap());
                    assert_eq!(rx.try_recv().unwrap(), caller);
                    Err(Error::InvalidData("example error".into()))
                })
            });
            assert!(read.is_err());
            assert!(native::started().is_none(), "serial work did not start the Rayon pool");
            assert!(!Execution::active());
            with_thread_limit(cap(4), || {
                let unwound = std::panic::catch_unwind(|| with_serial_execution(|| panic!("example panic")));
                assert!(unwound.is_err());
                assert_eq!(Execution::capture().limit(), Some(4));
            });
            assert!(!Execution::active());
            assert!(native::started().is_none());
            true
        });
    }

    #[test]
    fn bounded_pool_and_io_workers_inherit_the_scope() {
        alone(30, || {
            crate::set_max_threads(4).unwrap();
            let caller = std::thread::current().id();
            with_thread_limit(cap(2), || {
                let together = Barrier::new(2);
                let workers = map_range(2, |_| {
                    together.wait();
                    assert_eq!(threads(), 2);
                    let worker = std::thread::current().id();
                    assert_ne!(worker, caller);
                    assert_eq!(map_range(16, |_| std::thread::current().id()), [worker; 16]);
                    assert_eq!(map_waiting(16, 8, |_| Ok(std::thread::current().id())).unwrap(), [worker; 16]);
                    worker
                });
                assert_ne!(workers[0], workers[1]);
                let together = Barrier::new(2);
                let workers = map_waiting(2, 4, |_| {
                    together.wait();
                    let worker = std::thread::current().id();
                    assert_eq!(threads(), 2);
                    assert_eq!(install(|parallel| (parallel, std::thread::current().id())), (false, worker));
                    Ok(worker)
                })
                .unwrap();
                assert_ne!(workers[0], workers[1]);
                assert!(workers.contains(&caller));
            });
            true
        });
    }

    #[test]
    fn shared_budget_admits_callers_and_refuses_to_wait_in_nested_work() {
        alone(30, || {
            let budget = ThreadBudget::new(cap(1)).unwrap();
            let other = ThreadBudget::new(cap(2)).unwrap();
            let (entered, admission) = mpsc::channel();
            let (release, wait) = mpsc::channel();
            std::thread::scope(|scope| {
                let budget = &budget;
                scope.spawn(move || {
                    budget
                        .run(move || {
                            assert_eq!(budget.run(threads).unwrap(), 1);
                            entered.send(()).unwrap();
                            wait.recv_timeout(Duration::from_secs(10)).unwrap();
                        })
                        .unwrap();
                });
                admission.recv_timeout(Duration::from_secs(10)).unwrap();
                other.run(|| assert!(matches!(budget.run(|| ()), Err(Error::ResourceLimit(_))))).unwrap();
                Pool(native::pool()).run(|parallel| {
                    assert!(parallel);
                    assert!(matches!(budget.run(|| ()), Err(Error::ResourceLimit(_))));
                });
                let (entered, admission) = mpsc::channel();
                let (attempt, attempted) = mpsc::channel();
                scope.spawn(move || {
                    attempt.send(()).unwrap();
                    budget.run(|| entered.send(threads()).unwrap()).unwrap();
                });
                attempted.recv_timeout(Duration::from_secs(10)).unwrap();
                assert!(admission.recv_timeout(Duration::from_millis(50)).is_err(), "the second caller cannot enter a full budget");
                release.send(()).unwrap();
                assert_eq!(admission.recv_timeout(Duration::from_secs(10)).unwrap(), 1);
            });

            let unwound = std::panic::catch_unwind(|| budget.run(|| panic!("example panic")));
            assert!(unwound.is_err());
            assert_eq!(budget.run(threads).unwrap(), 1, "unwind releases the caller permit");
            assert!(!Execution::active());
            true
        });
    }

    #[test]
    fn foreign_rayon_callers_wait_for_shared_budget_admission() {
        alone(30, || {
            use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

            let budget = ThreadBudget::new(cap(2)).unwrap();
            let foreign = rayon::ThreadPoolBuilder::new().num_threads(4).build().unwrap();
            let together = Barrier::new(2);
            let (live, peak) = (AtomicUsize::new(0), AtomicUsize::new(0));
            let finished = foreign.broadcast(|ctx| {
                budget.run(|| {
                    assert_eq!(Execution::capture().limit(), Some(2));
                    peak.fetch_max(live.fetch_add(1, SeqCst) + 1, SeqCst);
                    together.wait();
                    live.fetch_sub(1, SeqCst);
                    ctx.index()
                })
            });
            assert_eq!(finished.into_iter().collect::<Result<Vec<_>>>().unwrap(), [0, 1, 2, 3]);
            assert_eq!(peak.load(SeqCst), 2);
            assert!(native::started().is_none());
            true
        });
    }

    #[test]
    fn a_foreign_rayon_caller_uses_bounded_terrio_helpers_when_slots_are_free() {
        alone(30, || {
            crate::set_max_threads(4).unwrap();
            let budget = ThreadBudget::new(cap(2)).unwrap();
            let foreign = rayon::ThreadPoolBuilder::new().num_threads(1).build().unwrap();
            let helpers = Barrier::new(2);
            let result = foreign
                .install(|| {
                    budget.run(|| {
                        let caller = std::thread::current().id();
                        map_range(2, |_| {
                            helpers.wait();
                            assert_eq!(threads(), 2);
                            assert_eq!(Execution::capture().available(), Some(0));
                            assert_ne!(std::thread::current().id(), caller);
                            std::thread::current().id()
                        })
                    })
                })
                .unwrap();
            assert_ne!(result[0], result[1]);
            true
        });
    }

    #[test]
    #[cfg(unix)]
    fn a_pending_fork_leaves_bounded_foreign_work_on_its_caller() {
        alone(30, || {
            let foreign = rayon::ThreadPoolBuilder::new().num_threads(1).build().unwrap();
            let _fork = crate::par::ForkInProgress::begin();
            foreign.install(|| {
                let caller = std::thread::current().id();
                with_thread_limit(cap(2), || {
                    assert_eq!(threads(), 1);
                    assert_eq!(map_range(2, |_| std::thread::current().id()), [caller; 2]);
                });
            });
            assert!(native::started().is_none());
            true
        });
    }

    #[test]
    fn limited_work_does_not_wait_for_an_occupied_pool_or_leave_a_foreign_pool_worker() {
        alone(30, || {
            crate::set_max_threads(2).unwrap();
            let (entered, admission) = mpsc::channel();
            let (release, wait) = mpsc::channel();
            let occupied = std::thread::spawn(move || {
                Pool(native::pool()).run(move |parallel| {
                    assert!(parallel);
                    entered.send(()).unwrap();
                    wait.recv_timeout(Duration::from_secs(10)).unwrap();
                });
            });
            admission.recv_timeout(Duration::from_secs(10)).unwrap();
            let caller = std::thread::current().id();
            with_thread_limit(cap(2), || {
                assert_eq!(map_range(32, |_| std::thread::current().id()), [caller; 32]);
            });
            let foreign = rayon::ThreadPoolBuilder::new().num_threads(1).build().unwrap();
            foreign.install(|| {
                let caller = std::thread::current().id();
                with_thread_limit(cap(2), || assert_eq!(map_range(32, |_| std::thread::current().id()), [caller; 32]));
            });
            release.send(()).unwrap();
            occupied.join().unwrap();
            true
        });
    }

    #[test]
    #[cfg(unix)]
    fn a_forked_child_can_enter_a_budget_full_in_its_parent() {
        alone(30, || {
            let budget = ThreadBudget::new(cap(1)).unwrap();
            let (entered, admission) = mpsc::channel();
            let (release, wait) = mpsc::channel();
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    budget
                        .run(move || {
                            entered.send(()).unwrap();
                            wait.recv_timeout(Duration::from_secs(10)).unwrap();
                        })
                        .unwrap();
                });
                admission.recv_timeout(Duration::from_secs(10)).unwrap();
                with_thread_limit(cap(2), || {
                    assert_eq!(
                        crate::par::in_child(10, || {
                            !Execution::active() && budget.run(|| map_range(8, |i| i * 2)).is_ok_and(|v| v == [0, 2, 4, 6, 8, 10, 12, 14])
                        }),
                        Some(0)
                    );
                    assert_eq!(Execution::capture().limit(), Some(2));
                });
                release.send(()).unwrap();
            });
            assert_eq!(budget.run(threads).unwrap(), 1);
            true
        });
    }
}
