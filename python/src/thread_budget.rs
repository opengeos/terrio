// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

use crate::{Detach, PyResultExt};
use pyo3::prelude::*;
use std::num::NonZeroUsize;

/// Set the native CPU pool size once, before Terrio starts the pool.
#[pyfunction]
fn set_max_threads(threads: usize) -> PyResult<()> {
    terrio::set_max_threads(threads).py()
}

/// Run a callable with an upper bound on its native Terrio workers, counting the caller.
/// Nested limits take the minimum. The prior execution scope resumes when the callable ends.
#[pyfunction]
fn with_thread_limit(py: Python<'_>, threads: usize, work: Py<PyAny>) -> PyResult<Py<PyAny>> {
    terrio::with_thread_limit(nonzero(threads)?, || work.call0(py))
}

fn nonzero(threads: usize) -> PyResult<NonZeroUsize> {
    NonZeroUsize::new(threads).ok_or_else(|| terrio::Error::InvalidArgument("thread limit must be positive".into())).py()
}

/// Run a callable with Terrio's scoped native workers disabled.
#[pyfunction]
fn with_serial_execution(py: Python<'_>, work: Py<PyAny>) -> PyResult<Py<PyAny>> {
    terrio::with_serial_execution(|| work.call0(py))
}

/// A native Terrio execution limit shared by callers that use the same budget.
#[pyclass(name = "ThreadBudget", module = "terrio._terrio")]
struct PyThreadBudget(terrio::ThreadBudget);

#[pymethods]
impl PyThreadBudget {
    #[new]
    fn new(threads: usize) -> PyResult<Self> {
        terrio::ThreadBudget::new(nonzero(threads)?).map(Self).py()
    }

    /// Run a callable with one caller slot. If a top-level call needs to wait for capacity,
    /// it releases the GIL while waiting. A nested call never waits on a different budget.
    fn run(&self, py: Python<'_>, work: Py<PyAny>) -> PyResult<Py<PyAny>> {
        py.detach_value(|| self.0.run(|| Python::attach(|py| work.call0(py))))?.py()?
    }
}

pub(crate) fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(set_max_threads, m)?)?;
    m.add_function(wrap_pyfunction!(with_thread_limit, m)?)?;
    m.add_function(wrap_pyfunction!(with_serial_execution, m)?)?;
    m.add_class::<PyThreadBudget>()
}
