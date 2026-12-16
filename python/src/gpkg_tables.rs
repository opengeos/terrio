//! The stored tables of a GeoPackage or SQLite database: `open_gpkg_tables`, and the `GpkgTables`
//! and `StoredRows` classes.

use crate::{Detach, PyResultExt, invalid};
use pyo3::IntoPyObjectExt;
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyDict, PyList, PyTuple};
use std::sync::{Arc, Mutex};
use terrio::gpkg_tables::{GpkgTables, StoredRows, StoredTableLimits, StoredValue};

/// Registers the functions and classes in the module.
pub(crate) fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<PyGpkgTables>()?;
    m.add_class::<PyStoredRows>()?;
    m.add_function(wrap_pyfunction!(open_gpkg_tables, m)?)?;
    Ok(())
}

/// A GeoPackage, or any SQLite database, opened to read its stored tables.
///
/// `tables()` lists every table of the schema (the GeoPackage catalog tables, extension
/// tables and tables no catalog registers) and `rows(table)` iterates a table's rows with
/// their SQLite storage classes: `None`, `int`, `float`, `str` and `bytes`, as Python's
/// `sqlite3` reads them.
#[pyclass(module = "terrio", name = "GpkgTables", frozen)]
pub struct PyGpkgTables {
    db: Arc<GpkgTables>,
}

/// The rows of a stored table, read as they are iterated: `(rowid, values)` tuples, in rowid
/// order. The iteration stops after an error.
#[pyclass(module = "terrio", name = "StoredRows", frozen)]
pub struct PyStoredRows {
    rows: Mutex<StoredRows<Arc<GpkgTables>>>,
}

/// Opens a GeoPackage or any SQLite database to read its stored tables, separately from its
/// vector layers.
///
/// Only the header and the schema are read here; rows are read as they are iterated, a page at
/// a time. Every read is bounded: going past a limit raises `ResourceLimitError`.
///
/// A local file with a pending write-ahead log or a hot rollback journal is refused, and a
/// change to the file while its rows are read raises an error rather than mixing two versions.
///
/// Args:
///     source: The database: a local path, a `/vsimem/` path, a URL or cloud object read by
///         range requests, or its bytes.
///     max_rows: The most rows one iteration of a table gives; one more is an error.
///     max_record_bytes: The most bytes one stored row may take, checked before its overflow
///         pages are read.
///     max_row_bytes: The most bytes a decoded row may allocate.
///     max_total_bytes: The most stored bytes one iteration of a table reads.
///     max_schema_bytes: The most bytes of schema records read when the database is opened.
///
/// Returns:
///     GpkgTables: The opened database.
///
/// Raises:
///     UnsupportedError: If the file has a pending write-ahead log or a hot journal.
///     ResourceLimitError: If the schema is larger than `max_schema_bytes`.
///     InvalidDataError: If the file is not an SQLite database.
#[pyfunction]
#[pyo3(signature = (source, *, max_rows=None, max_record_bytes=None, max_row_bytes=None, max_total_bytes=None, max_schema_bytes=None))]
fn open_gpkg_tables(
    py: Python<'_>,
    source: &Bound<'_, PyAny>,
    max_rows: Option<u64>,
    max_record_bytes: Option<usize>,
    max_row_bytes: Option<usize>,
    max_total_bytes: Option<u64>,
    max_schema_bytes: Option<usize>,
) -> PyResult<PyGpkgTables> {
    let d = StoredTableLimits::default();
    let limits = StoredTableLimits {
        max_rows: max_rows.unwrap_or(d.max_rows),
        max_record_bytes: max_record_bytes.unwrap_or(d.max_record_bytes),
        max_row_bytes: max_row_bytes.unwrap_or(d.max_row_bytes),
        max_total_bytes: max_total_bytes.unwrap_or(d.max_total_bytes),
        max_schema_bytes: max_schema_bytes.unwrap_or(d.max_schema_bytes),
    };
    let db = if let Ok(bytes) = source.cast::<PyBytes>() {
        let bytes = bytes.as_bytes().to_vec();
        crate::with_warnings(py, || GpkgTables::from_bytes(bytes, limits))?
    } else {
        let path: std::path::PathBuf = source.extract()?;
        let path = path.to_str().map(str::to_owned).ok_or_else(|| invalid("the path is not valid UTF-8"))?;
        crate::with_warnings(py, || GpkgTables::open(&path, limits))?
    };
    Ok(PyGpkgTables { db: Arc::new(db) })
}

#[pymethods]
impl PyGpkgTables {
    /// The database's text encoding: `UTF-8`, `UTF-16le` or `UTF-16be`.
    #[getter]
    fn encoding(&self) -> &'static str {
        self.db.encoding().name()
    }

    /// The tables of the schema, in its order.
    ///
    /// Returns:
    ///     list[dict]: For each table, its `name`, `kind` (`rowid`, `without rowid` or
    ///     `virtual`), `columns` (a list of `(name, declared type)`), `rowid_column` (the name
    ///     of its `INTEGER PRIMARY KEY` column, or None) and `sql` (its `CREATE TABLE`
    ///     statement).
    fn tables<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyList>> {
        let list = PyList::empty(py);
        for t in self.db.tables() {
            let table = PyDict::new(py);
            table.set_item("name", &t.name)?;
            table.set_item("kind", t.kind.name())?;
            let columns: Vec<(&str, &str)> = t.columns.iter().map(|c| (c.name.as_str(), c.declared_type.as_str())).collect();
            table.set_item("columns", columns)?;
            table.set_item("rowid_column", t.rowid_column.map(|c| t.columns[c].name.as_str()))?;
            table.set_item("sql", &t.sql)?;
            list.append(table)?;
        }
        Ok(list)
    }

    /// The rows of a table, read as they are iterated.
    ///
    /// Args:
    ///     table: The table's name, compared without regard to ASCII case.
    ///
    /// Returns:
    ///     StoredRows: An iterator of `(rowid, values)` tuples, `values` a tuple with one value
    ///     for each column: None, int, float, str or bytes.
    ///
    /// Raises:
    ///     InvalidArgumentError: If the database has no such table.
    ///     UnsupportedError: If the table is a WITHOUT ROWID or virtual table, or has generated
    ///         columns.
    fn rows(&self, table: &str) -> PyResult<PyStoredRows> {
        Ok(PyStoredRows { rows: Mutex::new(StoredRows::new(self.db.clone(), table).py()?) })
    }

    fn __repr__(&self) -> String {
        format!("GpkgTables({} tables, {})", self.db.tables().len(), self.db.encoding().name())
    }
}

impl PyStoredRows {
    /// The rows, unless another thread is reading them: waiting would hold this thread's GIL
    /// against the one reading, which needs it back.
    fn lock(&self) -> PyResult<std::sync::MutexGuard<'_, StoredRows<Arc<GpkgTables>>>> {
        self.rows.try_lock().map_err(|e| match e {
            std::sync::TryLockError::WouldBlock => invalid("the rows are in use by another thread"),
            std::sync::TryLockError::Poisoned(_) => invalid("the rows are poisoned"),
        })
    }
}

#[pymethods]
impl PyStoredRows {
    /// The table's name, as the schema spells it.
    #[getter]
    fn table(&self) -> PyResult<String> {
        Ok(self.lock()?.table().to_owned())
    }

    fn __iter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    fn __next__<'py>(&self, py: Python<'py>) -> PyResult<Option<Bound<'py, PyTuple>>> {
        let mut rows = self.lock()?;
        let rows = &mut *rows;
        let Some(row) = py.detach_result(|| rows.next().transpose()).py()? else { return Ok(None) };
        let values = row
            .values
            .into_iter()
            .map(|v| match v {
                StoredValue::Null => Ok(py.None().into_bound(py)),
                StoredValue::Integer(v) => v.into_bound_py_any(py),
                StoredValue::Real(v) => v.into_bound_py_any(py),
                StoredValue::Text(v) => v.into_bound_py_any(py),
                StoredValue::Blob(v) => Ok(PyBytes::new(py, &v).into_any()),
            })
            .collect::<PyResult<Vec<_>>>()?;
        Ok(Some(PyTuple::new(py, [row.rowid.into_bound_py_any(py)?, PyTuple::new(py, values)?.into_any()])?))
    }
}
