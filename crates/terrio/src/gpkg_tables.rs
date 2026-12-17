// Written to match the behavior of:
//   SQLite 3.54.1:
//     the database file format (https://sqlite.org/fileformat2.html), column affinity
//     (https://sqlite.org/datatype3.html) and ALTER TABLE ADD COLUMN defaults
//     (https://sqlite.org/lang_altertable.html)
// No code is translated from these sources.

//! The stored tables of a GeoPackage, or of any SQLite database, and their rows as SQLite stores
//! them: separate from vector layers and from SQL.
//!
//! [`GpkgTables`] lists every table of the database's schema, the GeoPackage catalog tables
//! (`gpkg_contents`, `gpkg_geometry_columns`, `gpkg_spatial_ref_sys`), extension tables, R-tree
//! shadow tables and tables no catalog registers, and [`GpkgTables::rows`] iterates a table's
//! rows with their SQLite storage classes: NULL, 64-bit signed integers, reals, text and blobs
//! ([`StoredValue`]), not converted to vector field types. Values are those SQLite's `SELECT *`
//! gives and `typeof()` reports:
//!
//! - The `INTEGER PRIMARY KEY` column, which SQLite stores as NULL, holds the rowid, and every row
//!   carries its rowid ([`StoredRow::rowid`]).
//! - A real that SQLite stored as an integer in a column of REAL affinity reads as a real.
//! - A stored REAL NaN reads as NULL, as SQLite reads it.
//! - Text is decoded from the database's encoding (UTF-8, UTF-16LE or UTF-16BE, from its header,
//!   [`GpkgTables::encoding`]); text that is not valid in it is an error.
//! - A row stored before `ALTER TABLE ADD COLUMN` added columns has their declared default, a
//!   literal converted to the column's affinity; a real default of a column of TEXT affinity,
//!   which SQLite formats as text in its own way, is an error.
//!
//! Rows come one at a time, in rowid order, from the pages they are on: a table is never read
//! whole. Every read is bounded by [`StoredTableLimits`]: the schema read at open, the stored size
//! of a row (checked before its overflow pages are read), what a decoded row allocates, and the
//! rows and stored bytes of an iteration. Going past a limit is an [`Error::ResourceLimit`]
//! naming it, not an allocation.
//!
//! `WITHOUT ROWID` tables, virtual tables (R-tree indexes among them) and tables with generated
//! columns are listed, but reading their rows is refused ([`Error::Unsupported`]): their records
//! are not laid out as a rowid table's.
//!
//! A local file is read as one version of it: one with a pending write-ahead log (`-wal`) is
//! refused, as terrio's other GeoPackage readers refuse it, and so is one with a rollback journal
//! (`-journal`) whose header is valid, which the vector reader instead rolls back in memory; only
//! the journal's 28-byte header is read, so a leftover journal with no pages to roll back is
//! refused too. A change to the file while it is open (its length, modification or status-change
//! time) fails the next page read. A file renamed over the path is never read in its place, but
//! the replacement can change the opened file's status-change time, which then fails the read too.
//! A remote file (HTTP(S), S3, Google Cloud Storage,
//! Azure) is read in place by range requests, and a response showing another `ETag` or
//! `Last-Modified` than the open's fails the read (a server that sends neither, or leaves one out,
//! is not checked); its `-wal` is not looked for. A `/vsimem/` file
//! or bytes ([`GpkgTables::from_bytes`]) are read as they are.
//!
//! ```no_run
//! use terrio::gpkg_tables::{GpkgTables, StoredTableLimits, StoredValue};
//!
//! let db = GpkgTables::open("data.gpkg", StoredTableLimits::default())?;
//! for table in db.tables() {
//!     println!("{} ({:?})", table.name, table.kind);
//! }
//! for row in db.rows("gpkg_contents")?.take(10) {
//!     let row = row?;
//!     if let Some(StoredValue::Text(name)) = row.values.first() {
//!         println!("{}: {name}", row.rowid);
//!     }
//! }
//! # Ok::<(), terrio::Error>(())
//! ```

use crate::drivers::sqlite::Value;
use crate::drivers::sqlite_repack::RecordMode;
use crate::drivers::vector::gpkg_read::Tables;
use crate::gpkg_validation::schema::Schema;
use crate::stream::sqlite::{FileDb, RecordCursor};
use crate::vector::cursor::DecodeBudget;
use crate::{Error, Result};

/// The limits on what reading a database's tables allocates and does. Each is checked before the
/// work or allocation it bounds; going past one is an [`Error::ResourceLimit`] naming it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StoredTableLimits {
    /// The most bytes of `sqlite_schema` records read when the database is opened. Default 16 MiB.
    pub max_schema_bytes: usize,
    /// The most bytes of one stored row (its record as SQLite encodes it, overflow pages
    /// included), checked before the row's overflow pages are read. Default 64 MiB.
    pub max_record_bytes: usize,
    /// The most bytes a decoded row allocates: a slot for each value, and its text and blobs
    /// (UTF-16 text counted at the most its UTF-8 form can take). Default 128 MiB.
    pub max_row_bytes: usize,
    /// The most rows one iteration of a table gives: a table with more is an error when the
    /// iteration reaches the row past the limit. Default 10,000,000.
    pub max_rows: u64,
    /// The most stored bytes one iteration of a table reads, the records of its rows together.
    /// Default 1 GiB.
    pub max_total_bytes: u64,
}

impl Default for StoredTableLimits {
    fn default() -> Self {
        Self {
            max_schema_bytes: 16 << 20,
            max_record_bytes: 64 << 20,
            max_row_bytes: 128 << 20,
            max_rows: 10_000_000,
            max_total_bytes: 1 << 30,
        }
    }
}

/// The text encoding of an SQLite database, from its header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextEncoding {
    /// UTF-8.
    Utf8,
    /// UTF-16, little-endian.
    Utf16le,
    /// UTF-16, big-endian.
    Utf16be,
}

impl TextEncoding {
    /// The encoding's name, as SQLite's `PRAGMA encoding` gives it: `UTF-8`, `UTF-16le` or
    /// `UTF-16be`.
    pub fn name(self) -> &'static str {
        match self {
            Self::Utf8 => "UTF-8",
            Self::Utf16le => "UTF-16le",
            Self::Utf16be => "UTF-16be",
        }
    }
}

/// How a table is stored, which says whether [`GpkgTables::rows`] reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoredTableKind {
    /// An ordinary table, its rows keyed by rowid: read, unless it has generated columns or a
    /// declaration this reader cannot parse, which [`GpkgTables::rows`] refuses.
    Rowid,
    /// A `WITHOUT ROWID` table, its rows stored in a b-tree keyed by its primary key: listed, not
    /// read.
    WithoutRowid,
    /// A virtual table (`CREATE VIRTUAL TABLE`, such as an R-tree index), whose rows a module
    /// gives: listed, not read. An R-tree's shadow tables (`*_node`, `*_rowid`, `*_parent`) are
    /// ordinary tables.
    Virtual,
}

impl StoredTableKind {
    /// The kind's name: `rowid`, `without rowid` or `virtual`.
    pub fn name(self) -> &'static str {
        match self {
            Self::Rowid => "rowid",
            Self::WithoutRowid => "without rowid",
            Self::Virtual => "virtual",
        }
    }
}

/// A column of a stored table, as its `CREATE TABLE` statement declares it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredColumn {
    /// The column's name.
    pub name: String,
    /// The declared type, upper case (`INTEGER`, `TEXT(32)`, `POINT`...), empty when none is.
    pub declared_type: String,
}

/// A table of a database's schema.
#[derive(Debug, Clone, PartialEq)]
pub struct StoredTable {
    /// The table's name.
    pub name: String,
    /// How the table is stored.
    pub kind: StoredTableKind,
    /// The columns, in order. Empty for a virtual table, and for a table whose declaration this
    /// reader cannot parse (reading its rows says why).
    pub columns: Vec<StoredColumn>,
    /// The column that is the rowid (its `INTEGER PRIMARY KEY`), when one is.
    pub rowid_column: Option<usize>,
    /// The `CREATE TABLE` statement, as the schema stores it.
    pub sql: String,
    root: u32,
    /// Why the rows cannot be read, when they cannot.
    refusal: Option<String>,
    /// The layout of a rowid table's records.
    layout: Option<Layout>,
}

/// What reading a rowid table's records needs of its declaration.
#[derive(Debug, Clone, PartialEq)]
struct Layout {
    /// Whether each column has REAL affinity, whose integer-stored reals read as reals.
    real: Vec<bool>,
    /// Each column's value in a record stored before the column was added, or the declared
    /// default that cannot be read as one.
    defaults: Vec<std::result::Result<StoredValue, String>>,
}

/// A value as SQLite stores it: one of its five storage classes.
#[derive(Debug, Clone, PartialEq)]
pub enum StoredValue {
    /// NULL.
    Null,
    /// A signed 64-bit integer.
    Integer(i64),
    /// An IEEE 754 double. Never NaN, which SQLite reads as NULL.
    Real(f64),
    /// Text, decoded from the database's encoding.
    Text(String),
    /// A blob.
    Blob(Vec<u8>),
}

impl StoredValue {
    /// The storage class's name, as SQLite's `typeof()` gives it: `null`, `integer`, `real`,
    /// `text` or `blob`.
    pub fn type_name(&self) -> &'static str {
        match self {
            Self::Null => "null",
            Self::Integer(_) => "integer",
            Self::Real(_) => "real",
            Self::Text(_) => "text",
            Self::Blob(_) => "blob",
        }
    }

    fn from_value(value: Value) -> Self {
        match value {
            Value::Null => Self::Null,
            Value::Int(v) => Self::Integer(v),
            Value::Real(v) => Self::Real(v),
            Value::Text(v) => Self::Text(v),
            Value::Blob(v) => Self::Blob(v),
        }
    }
}

/// The value as an SQL literal, in the form of SQLite's `quote()`: `NULL`, `42`, `1.5`, `'it''s'`,
/// `X'00FF'`. A real is written in the fewest digits that read back to it, with a fraction or an
/// exponent (`1e300`, where `quote()` writes `1.0e+300`), and an infinity as `9.0e+999` or
/// `-9.0e+999`.
impl std::fmt::Display for StoredValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Null => f.write_str("NULL"),
            Self::Integer(v) => write!(f, "{v}"),
            Self::Real(v) if v.is_infinite() => f.write_str(if *v > 0.0 { "9.0e+999" } else { "-9.0e+999" }),
            Self::Real(v) => write!(f, "{v:?}"),
            Self::Text(v) => write!(f, "'{}'", v.replace('\'', "''")),
            Self::Blob(v) => {
                f.write_str("X'")?;
                for b in v {
                    write!(f, "{b:02X}")?;
                }
                f.write_str("'")
            }
        }
    }
}

/// A row of a stored table.
#[derive(Debug, Clone, PartialEq)]
pub struct StoredRow {
    /// The row's rowid.
    pub rowid: i64,
    /// The values, one for each of the table's columns, in order.
    pub values: Vec<StoredValue>,
}

/// An SQLite database (a GeoPackage or any other) opened to read its stored tables.
pub struct GpkgTables {
    db: FileDb,
    tables: Vec<StoredTable>,
    limits: StoredTableLimits,
}

impl std::fmt::Debug for GpkgTables {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GpkgTables").field("tables", &self.tables).field("limits", &self.limits).finish_non_exhaustive()
    }
}

impl GpkgTables {
    /// Opens a database file: a local path, a `/vsimem/` file, or a URL or cloud object
    /// (`https://`, `s3://`, `gs://`, `az://`) read by range requests. Reads its header and schema
    /// (at most [`StoredTableLimits::max_schema_bytes`] of schema records); rows are read when
    /// iterated. Other virtual locations (archive members) are refused: read them into memory
    /// and use [`GpkgTables::from_bytes`].
    ///
    /// # Errors
    ///
    /// A local file with a pending write-ahead log or a hot rollback journal is
    /// [`Error::Unsupported`], as is a location of another kind; a schema larger than the limit is
    /// [`Error::ResourceLimit`]; a file that is not an SQLite database is [`Error::InvalidData`].
    pub fn open(path: &str, limits: StoredTableLimits) -> Result<Self> {
        crate::formats::check_driver_allowed("GPKG", path, crate::formats::Kind::Vector)?;
        let local = std::path::Path::new(path);
        if crate::memfs::is_virtual(local) {
            return Self::from_db(|budget| FileDb::from_bytes(crate::memfs::read(local)?, budget), limits);
        }
        match crate::vfs::Location::parse(path) {
            crate::vfs::Location::Local(file) => Self::from_db(|budget| FileDb::open_pinned(&file, budget), limits),
            #[cfg(remote)]
            location if location.remote().is_some() => {
                let remote = location.remote().ok_or_else(|| Error::Unsupported("not a remote location".into()))?;
                let (reader, http) = crate::stream::open_remote_gpkg(&remote)?;
                Self::from_db(|budget| FileDb::open_remote_with(reader, &http, Some(budget), true), limits)
            }
            _ => Err(Error::Unsupported(format!(
                "{}: stored tables are read from a local, /vsimem/ or remote file; read the database into memory and open its bytes",
                crate::vsi::redact_diagnostic_location(path)
            ))),
        }
    }

    /// Opens a database image held in memory.
    ///
    /// # Errors
    ///
    /// As [`GpkgTables::open`].
    pub fn from_bytes(bytes: Vec<u8>, limits: StoredTableLimits) -> Result<Self> {
        crate::formats::check_driver_allowed("GPKG", "a GeoPackage in memory", crate::formats::Kind::Vector)?;
        Self::from_db(|budget| FileDb::from_bytes(bytes, budget), limits)
    }

    fn from_db(open: impl FnOnce(&mut usize) -> Result<FileDb>, limits: StoredTableLimits) -> Result<Self> {
        let mut budget = limits.max_schema_bytes;
        // The schema budget's refusal, which names the feature cursor that shares it.
        let db = open(&mut budget).map_err(|e| match e {
            Error::ResourceLimit(m) if m.starts_with("SQLite metadata exceeds") => {
                Error::ResourceLimit(format!("the database's schema is larger than max_schema_bytes ({} bytes)", limits.max_schema_bytes))
            }
            e => e,
        })?;
        let tables = db.schema()?.into_iter().filter(|e| e.0 == "table").map(|(_, name, _, root, sql)| describe(name, root, sql)).collect();
        Ok(Self { db, tables, limits })
    }

    /// The tables of the schema, in its order: every entry of type `table` of `sqlite_schema`.
    /// Views, indexes and triggers are not tables, and `sqlite_schema` itself is not listed.
    pub fn tables(&self) -> &[StoredTable] {
        &self.tables
    }

    /// The table named `name`, compared without regard to ASCII case, as SQLite compares names.
    pub fn table(&self, name: &str) -> Option<&StoredTable> {
        self.tables.iter().find(|t| t.name.eq_ignore_ascii_case(name))
    }

    /// The database's text encoding.
    pub fn encoding(&self) -> TextEncoding {
        match self.db.text_encoding() {
            2 => TextEncoding::Utf16le,
            3 => TextEncoding::Utf16be,
            _ => TextEncoding::Utf8,
        }
    }

    /// The limits the database was opened with.
    pub fn limits(&self) -> StoredTableLimits {
        self.limits
    }

    /// The rows of table `name`, in rowid order, read as they are iterated.
    ///
    /// # Errors
    ///
    /// A table the schema does not have is [`Error::InvalidArgument`]; a `WITHOUT ROWID` or
    /// virtual table, one with generated columns, or one whose declaration cannot be parsed is
    /// [`Error::Unsupported`]. The iterator's items are errors for a row past a limit, a corrupt
    /// page or record, invalid text, and a change to the file; it ends after one.
    pub fn rows(&self, name: &str) -> Result<StoredRows<&Self>> {
        StoredRows::new(self, name)
    }
}

/// The rows of a stored table, one at a time, in rowid order: an iterator of
/// `Result<StoredRow>` that ends after its first error. `D` is how it holds the database: a
/// reference ([`GpkgTables::rows`]), or a shared owner such as `Arc<GpkgTables>`
/// ([`StoredRows::new`]).
pub struct StoredRows<D> {
    db: D,
    table: String,
    columns: usize,
    rowid_column: Option<usize>,
    layout: Layout,
    cursor: RecordCursor,
    rows: u64,
    bytes: u64,
    done: bool,
}

impl<D: std::ops::Deref<Target = GpkgTables>> StoredRows<D> {
    /// The rows of table `name` of `db`, which the iterator holds (a reference, or a shared owner
    /// such as `Arc<GpkgTables>`).
    ///
    /// # Errors
    ///
    /// As [`GpkgTables::rows`].
    pub fn new(db: D, name: &str) -> Result<Self> {
        let table = db.table(name).ok_or_else(|| Error::InvalidArgument(format!("the database has no table '{}'", shown(name))))?;
        if let Some(why) = &table.refusal {
            return Err(Error::Unsupported(format!("table '{}': {}", shown(&table.name), shown(why))));
        }
        let layout = table.layout.clone().ok_or_else(|| Error::Unsupported(format!("table '{}' cannot be read", shown(&table.name))))?;
        let (table_name, columns, rowid_column, root) = (table.name.clone(), table.columns.len(), table.rowid_column, table.root);
        let cursor = db.db.record_cursor(root);
        Ok(Self { db, table: table_name, columns, rowid_column, layout, cursor, rows: 0, bytes: 0, done: false })
    }

    /// The table's name, as the schema spells it.
    pub fn table(&self) -> &str {
        &self.table
    }

    fn step(&mut self) -> Result<Option<StoredRow>> {
        let db = &*self.db;
        let limits = db.limits;
        let Some((rowid, size)) = self.cursor.peek(&db.db)? else { return Ok(None) };
        // Names are the database's content: escaped before they reach an error message.
        let table = Shown(&self.table);
        if self.rows >= limits.max_rows {
            return Err(Error::ResourceLimit(format!("table '{table}' has more than max_rows ({}) rows", limits.max_rows)));
        }
        if size > limits.max_record_bytes {
            return Err(Error::ResourceLimit(format!(
                "row {rowid} of table '{table}' is stored in {size} bytes, more than max_record_bytes ({})",
                limits.max_record_bytes
            )));
        }
        self.bytes = self.bytes.saturating_add(size as u64);
        if self.bytes > limits.max_total_bytes {
            return Err(Error::ResourceLimit(format!(
                "reading table '{table}' through row {rowid} reads more than max_total_bytes ({} bytes)",
                limits.max_total_bytes
            )));
        }
        let payload = self.cursor.read(&db.db)?;
        self.cursor.advance();
        self.rows += 1;
        let over = || {
            Error::ResourceLimit(format!(
                "row {rowid} of table '{table}' decodes to more than max_row_bytes ({} bytes)",
                limits.max_row_bytes
            ))
        };
        let mut budget = DecodeBudget::with_limit(limits.max_row_bytes);
        budget.claim_vec::<StoredValue>(self.columns).map_err(|_| over())?;
        let decoded = db.db.decode_projected(&payload, RecordMode::Strict, self.columns, None, Some(&mut budget)).map_err(|e| match e {
            Error::ResourceLimit(_) => over(),
            e => e,
        })?;
        drop(payload);
        let mut values: Vec<StoredValue> = decoded.into_iter().map(StoredValue::from_value).collect();
        for (column, default) in self.layout.defaults.iter().enumerate().skip(values.len()) {
            let default = default.as_ref().map_err(|default| {
                Error::Unsupported(format!(
                    "row {rowid} of table '{table}' was stored before column {column} was added, and this reader does not convert its default ({}) to the column's affinity",
                    shown(default)
                ))
            })?;
            if let StoredValue::Text(t) = default {
                budget.claim(t.len()).map_err(|_| over())?;
            } else if let StoredValue::Blob(b) = default {
                budget.claim(b.len()).map_err(|_| over())?;
            }
            values.push(default.clone());
        }
        if let Some(c) = self.rowid_column {
            values[c] = StoredValue::Integer(rowid);
        }
        for (value, &real) in values.iter_mut().zip(&self.layout.real) {
            if real && let StoredValue::Integer(i) = *value {
                *value = StoredValue::Real(i as f64);
            }
        }
        Ok(Some(StoredRow { rowid, values }))
    }
}

impl<D: std::ops::Deref<Target = GpkgTables>> Iterator for StoredRows<D> {
    type Item = Result<StoredRow>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        let row = self.step().transpose();
        if !matches!(row, Some(Ok(_))) {
            self.done = true;
        }
        row
    }
}

impl<D: std::ops::Deref<Target = GpkgTables>> std::iter::FusedIterator for StoredRows<D> {}

/// A table of the schema, described from its root page and `CREATE TABLE` statement.
fn describe(name: String, root: u32, sql: String) -> StoredTable {
    let mut table =
        StoredTable { name, kind: StoredTableKind::Rowid, columns: Vec::new(), rowid_column: None, sql, root, refusal: None, layout: None };
    let words: Vec<String> = table.sql.split_whitespace().take(3).map(str::to_ascii_uppercase).collect();
    if root == 0 || words.get(1).is_some_and(|w| w == "VIRTUAL") {
        table.kind = StoredTableKind::Virtual;
        table.refusal = Some("a virtual table's rows are given by its module, not stored as a table's".into());
        return table;
    }
    let schema = match Schema::parse(&table.sql) {
        Ok(schema) => schema,
        Err(e) => {
            table.refusal = Some(format!("its declaration cannot be parsed: {e}"));
            return table;
        }
    };
    table.columns = schema.columns.iter().map(|c| StoredColumn { name: c.name.clone(), declared_type: c.data_type.clone() }).collect();
    if schema.without_rowid {
        table.kind = StoredTableKind::WithoutRowid;
        table.refusal = Some("a WITHOUT ROWID table is stored as an index b-tree, which this reader does not read".into());
        return table;
    }
    table.rowid_column = schema.rowid_alias;
    if schema.columns.iter().any(|c| c.generated.is_some()) {
        table.refusal = Some("a table with generated columns stores its records without them, which this reader does not read".into());
        return table;
    }
    // A STRICT table's ANY column keeps values as they are given.
    let affinity = |declared: &str| if schema.strict && declared.eq_ignore_ascii_case("ANY") { Affinity::Blob } else { affinity(declared) };
    table.layout = Some(Layout {
        real: schema.columns.iter().map(|c| affinity(&c.data_type) == Affinity::Real).collect(),
        defaults: schema
            .columns
            .iter()
            .map(|c| match &c.default {
                None => Ok(StoredValue::Null),
                Some(sql) => literal(sql).and_then(|v| with_affinity(v, affinity(&c.data_type))).ok_or_else(|| sql.clone()),
            })
            .collect(),
    });
    table
}

/// Text from the database as an error message shows it: each control character, line or
/// paragraph separator and bidirectional override or isolate written as `\u{N}`, so that it
/// cannot move the cursor or send a terminal escape.
fn shown(text: &str) -> String {
    Shown(text).to_string()
}

/// [`shown`] as it is formatted, so that a name is escaped only when a message is written.
struct Shown<'a>(&'a str);

impl std::fmt::Display for Shown<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use std::fmt::Write;
        let escaped = |c: char| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
        for c in self.0.chars() {
            if escaped(c) { write!(f, "\\u{{{:x}}}", u32::from(c))? } else { f.write_char(c)? }
        }
        Ok(())
    }
}

/// A column affinity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Affinity {
    Integer,
    Text,
    Blob,
    Real,
    Numeric,
}

/// The affinity of a declared type, by SQLite's rules, in order: `INT`; `CHAR`, `CLOB` or `TEXT`;
/// `BLOB` or no type; `REAL`, `FLOA` or `DOUB`; otherwise NUMERIC.
fn affinity(declared: &str) -> Affinity {
    let t = declared.to_ascii_uppercase();
    if t.contains("INT") {
        Affinity::Integer
    } else if ["CHAR", "CLOB", "TEXT"].iter().any(|s| t.contains(s)) {
        Affinity::Text
    } else if t.is_empty() || t.contains("BLOB") {
        Affinity::Blob
    } else if ["REAL", "FLOA", "DOUB"].iter().any(|s| t.contains(s)) {
        Affinity::Real
    } else {
        Affinity::Numeric
    }
}

/// A literal default value: `NULL`, `TRUE`, `FALSE`, a signed number, a string or a blob; `None`
/// for anything else (an expression in parentheses, `CURRENT_TIMESTAMP`...).
fn literal(sql: &str) -> Option<StoredValue> {
    let sql = sql.trim();
    if sql.eq_ignore_ascii_case("NULL") {
        return Some(StoredValue::Null);
    }
    if sql.eq_ignore_ascii_case("TRUE") || sql.eq_ignore_ascii_case("FALSE") {
        return Some(StoredValue::Integer(i64::from(sql.eq_ignore_ascii_case("TRUE"))));
    }
    if let Some(body) = sql.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
        // A quote that is not doubled ends the string early: not one literal.
        return (!body.replace("''", "").contains('\'')).then(|| StoredValue::Text(body.replace("''", "'")));
    }
    if let Some(hex) = sql.strip_prefix(['X', 'x']).and_then(|s| s.strip_prefix('\'')).and_then(|s| s.strip_suffix('\'')) {
        if hex.len() % 2 != 0 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        return (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).ok())
            .collect::<Option<Vec<u8>>>()
            .map(StoredValue::Blob);
    }
    let (negative, digits) = match sql.as_bytes().first() {
        Some(b'-') => (true, sql[1..].trim_start()),
        Some(b'+') => (false, sql[1..].trim_start()),
        _ => (false, sql),
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'+' || b == b'-') {
        return None;
    }
    if let Some(hex) = digits.strip_prefix("0x").or_else(|| digits.strip_prefix("0X")) {
        // A hexadecimal integer is its 64 bits, as two's complement.
        let v = u64::from_str_radix(hex, 16).ok()? as i64;
        return Some(StoredValue::Integer(if negative { v.wrapping_neg() } else { v }));
    }
    if !digits.as_bytes()[0].is_ascii_digit() && digits.as_bytes()[0] != b'.' {
        return None;
    }
    let signed = if negative { format!("-{digits}") } else { digits.to_string() };
    if digits.bytes().all(|b| b.is_ascii_digit()) {
        // An integer literal too large for 64 bits is a real.
        return Some(
            signed.parse::<i64>().map(StoredValue::Integer).unwrap_or_else(|_| StoredValue::Real(signed.parse().unwrap_or(f64::NAN))),
        );
    }
    // 1e999 is an infinity, as SQLite reads it.
    signed.parse::<f64>().ok().filter(|v| !v.is_nan()).map(StoredValue::Real)
}

/// A literal default converted to a column's affinity, as SQLite converts it: text that reads as
/// a number becomes one in a column of INTEGER, REAL or NUMERIC affinity, an integer becomes text
/// or a real, and an integral real an integer. `None` for a real in a column of TEXT affinity,
/// whose text SQLite formats in its own way, which this reader does not.
fn with_affinity(value: StoredValue, affinity: Affinity) -> Option<StoredValue> {
    use StoredValue::{Integer, Real, Text};
    let numeric = matches!(affinity, Affinity::Integer | Affinity::Real | Affinity::Numeric);
    let value = match value {
        Text(t) if numeric => match crate::gpkg_validation::integrity::numeric(&t) {
            Some(Value::Int(i)) => Integer(i),
            Some(Value::Real(r)) => Real(r),
            _ => Text(t),
        },
        value => value,
    };
    Some(match (value, affinity) {
        (Real(_), Affinity::Text) => return None,
        (Integer(i), Affinity::Text) => Text(i.to_string()),
        (Integer(i), Affinity::Real) => Real(i as f64),
        (Real(r), Affinity::Integer | Affinity::Numeric) if r.fract() == 0.0 && r >= i64::MIN as f64 && r < 9_223_372_036_854_775_808.0 => {
            Integer(r as i64)
        }
        (value, _) => value,
    })
}
