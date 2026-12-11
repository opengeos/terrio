//! Python bindings for cooperative cancellation (`CancelToken` and `_CancelScope`).

use std::sync::atomic::{AtomicUsize, Ordering};
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
use std::time::{Duration, Instant};

use pyo3::prelude::*;
use terrio::cancel::{CancelToken, Cancellation};

/// Count of live `_CancelScope` objects in the process (including any retained by copied
/// `contextvars.Context` instances). When zero, Rust entry points skip Python `ContextVar`
/// lookups altogether.
static LIVE_SCOPES: AtomicUsize = AtomicUsize::new(0);

/// A thread-safe, one-shot cancellation flag checked by terrio reads and warps.
///
/// Calling `cancel()` from any thread asks operations running inside a `cancel_scope(token)`
/// to stop cooperatively and raise `terrio.errors.CancelledError`.
#[pyclass(module = "terrio", name = "CancelToken", frozen)]
pub(crate) struct PyCancelToken {
    inner: CancelToken,
}

#[pymethods]
impl PyCancelToken {
    /// Creates an active (uncancelled) token.
    #[new]
    fn new() -> Self {
        Self { inner: CancelToken::new() }
    }

    /// Marks the token as cancelled. Idempotent and safe to call from any thread.
    fn cancel(&self) {
        self.inner.cancel();
    }

    /// Whether `cancel()` has been called on this token.
    #[getter]
    fn cancelled(&self) -> bool {
        self.inner.is_cancelled()
    }

    fn __repr__(&self) -> &'static str {
        if self.inner.is_cancelled() { "<CancelToken cancelled>" } else { "<CancelToken active>" }
    }
}

/// Internal scope state held in `terrio._cancel._CANCEL_STATE`.
///
/// Stores cloned Rust `CancelToken` handles and a native monotonic deadline so Rust inner loops
/// can check cancellation without acquiring the Python GIL.
#[pyclass(module = "terrio", name = "_CancelScope", frozen)]
pub(crate) struct PyCancelScope {
    tokens: Vec<CancelToken>,
    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    deadline: Option<Instant>,
    expired: bool,
}

impl Drop for PyCancelScope {
    fn drop(&mut self) {
        LIVE_SCOPES.fetch_sub(1, Ordering::Relaxed);
    }
}

impl PyCancelScope {
    pub(crate) fn to_cancellation(&self) -> Cancellation {
        #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
        {
            Cancellation::with_tokens_and_deadline(self.tokens.clone(), self.deadline, self.expired)
        }
        #[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
        {
            Cancellation::with_tokens(self.tokens.clone(), self.expired)
        }
    }
}

#[pymethods]
impl PyCancelScope {
    #[new]
    #[pyo3(signature = (token, remaining_secs=None, parent=None))]
    fn new(token: PyRef<'_, PyCancelToken>, remaining_secs: Option<f64>, parent: Option<PyRef<'_, PyCancelScope>>) -> Self {
        let mut tokens = parent.as_ref().map_or_else(Vec::new, |p| p.tokens.clone());
        tokens.push(token.inner.clone());
        let parent_expired = parent.as_ref().is_some_and(|p| p.expired);
        let own_expired = remaining_secs.is_some_and(|s| s <= 0.0);
        #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
        let deadline = {
            let own_deadline = remaining_secs
                .filter(|s| *s > 0.0)
                .and_then(|s| Duration::try_from_secs_f64(s).ok())
                .and_then(|d| Instant::now().checked_add(d));
            let parent_deadline = parent.as_ref().and_then(|p| p.deadline);
            match (parent_deadline, own_deadline) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            }
        };
        LIVE_SCOPES.fetch_add(1, Ordering::Relaxed);
        Self {
            tokens,
            #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
            deadline,
            expired: parent_expired || own_expired,
        }
    }

    /// Returns whether this scope is currently cancelled or past its deadline.
    fn is_cancelled(&self) -> bool {
        self.to_cancellation().is_cancelled()
    }
}

/// Returns the active cancellation state from the current Python context, or `None` when no
/// `cancel_scope` is active.
pub(crate) fn current_cancellation(py: Python<'_>) -> PyResult<Option<Cancellation>> {
    if LIVE_SCOPES.load(Ordering::Relaxed) == 0 {
        return Ok(None);
    }
    let state = py.import("terrio._cancel")?.getattr("_CANCEL_STATE")?.call_method0("get")?;
    if state.is_none() {
        return Ok(None);
    }
    let scope = state.extract::<PyRef<'_, PyCancelScope>>()?;
    let cancel = scope.to_cancellation();
    Ok((!cancel.is_empty()).then_some(cancel))
}

pub(crate) fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<PyCancelToken>()?;
    m.add_class::<PyCancelScope>()?;
    Ok(())
}
