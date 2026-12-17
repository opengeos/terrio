// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! The stored tables of SQLite databases written by Python's sqlite3 (`data/gpkg_tables`), read
//! with their storage classes and compared with what SQLite's `SELECT rowid, *` gives for the rows
//! `generate.py` inserts: from a file, from bytes, from `/vsimem/` and over HTTP. Also the limits, the refusals and the snapshot policy.

#![cfg(feature = "sqlite")]

use StoredValue::{Blob, Integer as I, Null, Real as R};
use terrio::Error;
use terrio::gpkg_tables::{GpkgTables, StoredRow, StoredTableLimits, StoredValue, TextEncoding};

const DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/gpkg_tables");

fn fixture(name: &str) -> String {
    format!("{DIR}/{name}")
}

fn t(text: &str) -> StoredValue {
    StoredValue::Text(text.into())
}

/// Values equal as SQLite stores them: reals by their bits, so that 0.0 and -0.0 differ.
fn same(a: &StoredValue, b: &StoredValue) -> bool {
    match (a, b) {
        (R(x), R(y)) => x.to_bits() == y.to_bits(),
        (a, b) => a == b,
    }
}

fn read(db: &GpkgTables, table: &str) -> Vec<StoredRow> {
    db.rows(table).unwrap().collect::<terrio::Result<_>>().unwrap()
}

fn assert_rows(db: &GpkgTables, table: &str, want: &[(i64, Vec<StoredValue>)], what: &str) {
    let got = read(db, table);
    assert_eq!(got.len(), want.len(), "{what}: {table}");
    for (row, (rowid, values)) in got.iter().zip(want) {
        assert_eq!(row.rowid, *rowid, "{what}: {table}");
        assert_eq!(row.values.len(), values.len(), "{what}: {table} row {rowid}");
        for (a, b) in row.values.iter().zip(values) {
            assert!(same(a, b), "{what}: {table} row {rowid}: {a:?} != {b:?}");
        }
    }
}

/// What SQLite 3.54's `SELECT rowid, *` and `typeof()` give for `storage.gpkg`, from the rows
/// `generate.py` inserts and SQLite's affinity rules; `scripts/compare_gpkg_tables.py` and the
/// Python tests compare the same file with sqlite3 itself.
fn check_storage(db: &GpkgTables, what: &str) {
    let kinds: Vec<(&str, &str)> = db.tables().iter().map(|t| (t.name.as_str(), t.kind.name())).collect();
    #[rustfmt::skip]
    assert_eq!(kinds, [
        ("mixed values", "rowid"), ("implicit", "rowid"), ("negative", "rowid"), ("sqlite_sequence", "rowid"),
        ("added", "rowid"), ("added_unread", "rowid"), ("wr", "without rowid"), ("rt", "virtual"),
        ("rt_rowid", "rowid"), ("rt_node", "rowid"), ("rt_parent", "rowid"), ("gen", "rowid"), ("st", "rowid"), ("st_added", "rowid"),
    ], "{what}");
    let columns = |name: &str| -> Vec<(String, String)> {
        db.table(name).unwrap().columns.iter().map(|c| (c.name.clone(), c.declared_type.clone())).collect()
    };
    let pairs = |p: &[(&str, &str)]| -> Vec<(String, String)> { p.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect() };
    assert_eq!(
        columns("mixed values"),
        pairs(&[("id", "INTEGER"), ("a", ""), ("r", "REAL"), ("n", "NUMERIC"), ("t", "TEXT"), ("b", "BLOB")]),
        "{what}"
    );
    assert_eq!(db.table("mixed values").unwrap().rowid_column, Some(0));
    assert_eq!(db.table("implicit").unwrap().rowid_column, None);
    assert_eq!(columns("st"), pairs(&[("id", "INTEGER"), ("x", "REAL"), ("y", "ANY")]), "{what}");
    for refused in ["wr", "rt", "gen"] {
        assert!(matches!(db.rows(refused), Err(Error::Unsupported(_))), "{what}: {refused}");
    }

    let blob: Vec<u8> = (0..12).flat_map(|_| 0..=255u8).collect();
    #[rustfmt::skip]
    let mixed = [
        (-5, vec![I(-5), Null, R(1.0), I(12), t("123"), Blob(vec![])]),
        (1, vec![I(1), I(0), R(3.0), R(1.5), t("it's é水😀"), Blob(vec![0, 0xff])]),
        // -0.0 in a REAL column is stored as the integer 0 and reads back as 0.0.
        (2, vec![I(2), I(1), R(0.0), t("x"), t(""), Blob(blob)]),
        (3, vec![I(3), I(255), R(1e300), I(7), t(&"long ".repeat(1000)), Null]),
        (4, vec![I(4), I(65535), R(f64::INFINITY), R(2f64.powi(70)), Null, Blob(b"blob".to_vec())]),
        (5, vec![I(5), I(1 << 31), R(f64::NEG_INFINITY), Null, t("end"), Blob(vec![1])]),
        (6, vec![I(6), I(1 << 47), R(5e-324), t("0x10"), t("a\0b"), Null]),
        (7, vec![I(7), I(1 << 48), R(1.5), I(4), t("t"), Null]),
        (8, vec![I(8), I(i64::MAX), R(2f64.powi(53)), I(0), t("t"), Null]),
        (9, vec![I(9), I(i64::MIN), Null, R(9223372036854775808.0), t("t"), Null]),
        (10, vec![I(10), R(1.5), Null, Null, Null, Null]),
        (11, vec![I(11), t("text"), Null, Null, Null, Null]),
        (12, vec![I(12), Blob(b"bytes".to_vec()), Null, Null, Null, Null]),
    ];
    assert_rows(db, "mixed values", &mixed, what);
    // 600 rows inserted, every 7th rowid deleted: the table spans interior pages.
    let implicit: Vec<_> = (1..=600).filter(|r| r % 7 != 0).map(|r| (r, vec![t(&format!("row {:04}", r - 1))])).collect();
    assert_rows(db, "implicit", &implicit, what);
    assert_rows(db, "negative", &[(-10, vec![I(-10), I(1)]), (-1, vec![I(-1), I(2)]), (0, vec![I(0), I(3)]), (5, vec![I(5), I(4)])], what);
    assert_rows(db, "sqlite_sequence", &[(1, vec![t("negative"), I(5)])], what);
    // Rows stored before ALTER TABLE ADD COLUMN take each default converted to the column's affinity.
    let defaults =
        || vec![I(5), R(5.0), t("x'y"), Blob(vec![1, 0xff]), t("7"), I(1), I(-3), I(2), I(12), R(12.0), t("abc"), Null, R(f64::INFINITY)];
    let added = [
        (1, [vec![I(1), t("old")], defaults()].concat()),
        (2, [vec![I(2), Null], defaults()].concat()),
        (3, vec![I(3), t("new"), I(1), R(2.0), t("z"), Blob(vec![0]), t("w"), I(0), I(9), R(1.5), I(4), R(5.0), I(6), t("set"), I(7)]),
    ];
    assert_rows(db, "added", &added, what);
    // SQLite formats a real default of a TEXT column as text; this reader refuses it.
    let error = db.rows("added_unread").unwrap().collect::<terrio::Result<Vec<_>>>().unwrap_err();
    assert!(matches!(&error, Error::Unsupported(m) if m.contains("default (1.5)")), "{error}");
    assert_rows(db, "st", &[(1, vec![I(1), R(2.0), I(2)]), (2, vec![I(2), R(2.5), t("2")]), (3, vec![I(3), Null, Blob(vec![2])])], what);
    // A STRICT table's ANY column keeps a text default as text.
    assert_rows(db, "st_added", &[(1, vec![I(1), t("000123"), I(123)])], what);
    assert_rows(db, "rt_rowid", &[(1, vec![I(1), I(1)])], what);
    let node = read(db, "rt_node");
    assert!(matches!(&node[..], [StoredRow { rowid: 1, values }] if matches!(&values[..], [I(1), Blob(_)])), "{what}: {node:?}");
}

/// The issue's reproduction, as SQLite reads it.
fn check_tables(db: &GpkgTables, what: &str) {
    let names: Vec<&str> = db.tables().iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, ["gpkg_contents", "gpkg_geometry_columns", "gpkg_spatial_ref_sys", "features", "extension_metadata"], "{what}");
    assert_rows(db, "gpkg_contents", &[(1, vec![t("features"), t("attributes"), t("")])], what);
    assert_rows(db, "gpkg_geometry_columns", &[], what);
    assert_rows(db, "features", &[(1, vec![I(1), t("example")])], what);
    assert_rows(db, "extension_metadata", &[(1, vec![Blob(vec![0x00, 0xff])])], what);
}

#[test]
fn stored_tables_read_as_sqlite_reads_them() {
    for (name, check) in [("tables.gpkg", check_tables as fn(&GpkgTables, &str)), ("storage.gpkg", check_storage)] {
        let path = fixture(name);
        check(&GpkgTables::open(&path, StoredTableLimits::default()).unwrap(), &format!("{name} (file)"));
        let bytes = std::fs::read(&path).unwrap();
        check(&GpkgTables::from_bytes(bytes.clone(), StoredTableLimits::default()).unwrap(), &format!("{name} (bytes)"));
        let memory = format!("/vsimem/gpkg_tables/{name}");
        terrio::vsi::write(&memory, &bytes).unwrap();
        check(&GpkgTables::open(&memory, StoredTableLimits::default()).unwrap(), &format!("{name} (vsimem)"));
        terrio::vsi::delete(&memory, false).unwrap();
    }
}

/// The reproduction of issue #623: the catalog and extension tables that vector layers do not
/// expose are listed, and their cells keep their storage classes.
#[test]
fn catalog_and_unregistered_tables_are_listed() {
    let path = fixture("tables.gpkg");
    let layers: Vec<String> = terrio::open_vector(&path, &Default::default()).unwrap().layers.into_iter().map(|l| l.name).collect();
    assert_eq!(layers, ["features"]);
    let db = GpkgTables::open(&path, StoredTableLimits::default()).unwrap();
    let names: Vec<&str> = db.tables().iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, ["gpkg_contents", "gpkg_geometry_columns", "gpkg_spatial_ref_sys", "features", "extension_metadata"]);
    assert_eq!(db.encoding(), TextEncoding::Utf8);
    let row = |table: &str| db.rows(table).unwrap().next().unwrap().unwrap();
    assert_eq!(row("extension_metadata"), StoredRow { rowid: 1, values: vec![StoredValue::Blob(vec![0x00, 0xff])] });
    assert_eq!(row("GPKG_CONTENTS").values, ["features", "attributes", ""].map(|t| StoredValue::Text(t.into())));
    assert_eq!(row("features").values, [StoredValue::Integer(1), StoredValue::Text("example".into())]);
    assert_eq!(db.table("features").unwrap().rowid_column, Some(0));
    assert!(db.rows("gpkg_geometry_columns").unwrap().next().is_none());
    assert!(matches!(db.rows("absent"), Err(Error::InvalidArgument(_))));
    // A name reaches an error message escaped, never as a terminal escape.
    let error = db.rows("absent\x1b[2J").err().expect("no such table").to_string();
    assert!(error.contains("absent\\u{1b}[2J") && !error.contains('\x1b'), "{error}");
    let text: Vec<String> = db.rows("extension_metadata").unwrap().map(|r| r.unwrap().values[0].to_string()).collect();
    assert_eq!(text, ["X'00FF'"]);
}

/// Text in UTF-16 databases is decoded from the encoding of the header; text that is not valid in
/// it is an error, not replaced.
#[test]
fn text_is_decoded_from_the_database_encoding() {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/sqlite_encodings");
    for (name, encoding) in [
        ("UTF-8", TextEncoding::Utf8),
        ("UTF-8-encoding0", TextEncoding::Utf8),
        ("UTF-16le", TextEncoding::Utf16le),
        ("UTF-16be", TextEncoding::Utf16be),
    ] {
        let db = GpkgTables::open(&format!("{dir}/{name}.gpkg"), StoredTableLimits::default()).unwrap();
        assert_eq!(db.encoding(), encoding, "{name}");
        let contents = db.rows("gpkg_contents").unwrap().next().unwrap().unwrap();
        assert_eq!(contents.values[0], StoredValue::Text("couches_é水".into()), "{name}");
        assert_eq!(contents.values[3], StoredValue::Text("é水😀".into()), "{name}");
        assert_eq!(contents.values[5], StoredValue::Real(0.0), "{name}: min_x DOUBLE, stored as an integer");
        let invalid = GpkgTables::open(&format!("{dir}/{name}-invalid.gpkg"), StoredTableLimits::default())
            .and_then(|db| db.rows("gpkg_contents")?.collect::<terrio::Result<Vec<_>>>());
        if !name.ends_with("encoding0") {
            assert!(matches!(invalid, Err(Error::InvalidData(_))), "{name}: {invalid:?}");
        }
    }
}

#[test]
fn limits_are_errors_before_the_work_they_bound() {
    let path = fixture("storage.gpkg");
    let open = |limits| GpkgTables::open(&path, limits);
    let refusal = |limits: StoredTableLimits, table: &str| -> String {
        let db = open(limits).unwrap();
        let mut rows = db.rows(table).unwrap();
        let error = rows.by_ref().find_map(Result::err).expect("a limit");
        assert!(rows.next().is_none(), "the rows end after an error");
        assert!(matches!(error, Error::ResourceLimit(_)), "{error}");
        error.to_string()
    };
    let limits = StoredTableLimits::default();
    assert!(refusal(StoredTableLimits { max_rows: 100, ..limits }, "implicit").contains("max_rows (100)"));
    let db = open(StoredTableLimits { max_rows: 100, ..limits }).unwrap();
    assert_eq!(db.rows("implicit").unwrap().take(100).filter(Result::is_ok).count(), 100);
    // Row 2 holds a 3072-byte blob on overflow pages.
    assert!(refusal(StoredTableLimits { max_record_bytes: 3000, ..limits }, "mixed values").contains("row 2 of table 'mixed values'"));
    assert!(refusal(StoredTableLimits { max_total_bytes: 4000, ..limits }, "mixed values").contains("max_total_bytes"));
    assert!(refusal(StoredTableLimits { max_row_bytes: 1000, ..limits }, "mixed values").contains("max_row_bytes"));
    assert!(refusal(StoredTableLimits { max_row_bytes: 50, ..limits }, "implicit").contains("row 1 of table 'implicit'"));
    let error = open(StoredTableLimits { max_schema_bytes: 100, ..limits }).unwrap_err();
    assert!(matches!(&error, Error::ResourceLimit(m) if m.contains("max_schema_bytes")), "{error}");
}

/// A pending write-ahead log is refused, and a change to the file while its rows are read fails
/// the read rather than mixing two versions of the table.
#[test]
fn a_local_file_is_read_as_one_version() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("storage.gpkg");
    std::fs::copy(fixture("storage.gpkg"), &path).unwrap();
    let path_text = path.to_str().unwrap();
    let wal = dir.path().join("storage.gpkg-wal");
    std::fs::write(&wal, b"pending").unwrap();
    assert!(matches!(GpkgTables::open(path_text, StoredTableLimits::default()), Err(Error::Unsupported(_))));
    std::fs::write(&wal, b"").unwrap();
    let db = GpkgTables::open(path_text, StoredTableLimits::default()).unwrap();
    let mut rows = db.rows("implicit").unwrap();
    assert!(rows.next().unwrap().is_ok());
    let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
    file.set_modified(std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1)).unwrap();
    let error = rows.find_map(Result::err).expect("a changed file");
    assert!(error.to_string().contains("changed while it was being read"), "{error}");
}

/// A rollback journal is looked for beside the file a link points to, where SQLite writes it, and
/// a path that is not a regular file is refused before it is opened (a FIFO would block).
#[cfg(unix)]
#[test]
fn a_journal_beside_a_linked_file_and_a_fifo_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let real = dir.path().join("real.gpkg");
    std::fs::copy(fixture("storage.gpkg"), &real).unwrap();
    let alias = dir.path().join("alias.gpkg");
    std::os::unix::fs::symlink(&real, &alias).unwrap();
    let mut journal = vec![0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7];
    journal.extend_from_slice(&[0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2, 0]);
    std::fs::write(dir.path().join("real.gpkg-journal"), &journal).unwrap();
    let error = GpkgTables::open(alias.to_str().unwrap(), StoredTableLimits::default()).unwrap_err();
    assert!(error.to_string().contains("hot rollback journal"), "{error}");
    // Only the header is read: a journal with no pages to roll back is refused as well.
    let mut empty = journal[..8].to_vec();
    empty.extend_from_slice(&[0; 16]);
    empty.extend_from_slice(&512u32.to_be_bytes());
    std::fs::write(dir.path().join("real.gpkg-journal"), &empty).unwrap();
    assert!(GpkgTables::open(real.to_str().unwrap(), StoredTableLimits::default()).is_err());
    std::fs::remove_file(dir.path().join("real.gpkg-journal")).unwrap();
    assert!(GpkgTables::open(alias.to_str().unwrap(), StoredTableLimits::default()).is_ok());
    let fifo = dir.path().join("fifo.gpkg");
    assert!(std::process::Command::new("mkfifo").arg(&fifo).status().unwrap().success());
    let error = GpkgTables::open(fifo.to_str().unwrap(), StoredTableLimits::default()).unwrap_err();
    assert!(error.to_string().contains("not a regular file"), "{error}");
}

#[cfg(feature = "remote")]
#[path = "common/serve.rs"]
mod serve;

#[cfg(feature = "remote")]
#[test]
fn a_remote_file_is_read_in_place() {
    let (url, _, sent) = serve::serve(DIR.into());
    let db = GpkgTables::open(&format!("{url}/storage.gpkg"), StoredTableLimits::default()).unwrap();
    check_storage(&db, "storage.gpkg (http)");
    // The schema and one small table's pages, not the file.
    let before = sent.load(std::sync::atomic::Ordering::Relaxed);
    let db = GpkgTables::open(&format!("{url}/storage.gpkg"), StoredTableLimits::default()).unwrap();
    assert_eq!(db.rows("negative").unwrap().count(), 4);
    let read = sent.load(std::sync::atomic::Ordering::Relaxed) - before;
    assert!(read < std::fs::metadata(fixture("storage.gpkg")).unwrap().len() / 2, "{read} bytes");
}

#[test]
fn values_display_as_sql_literals() {
    let shown: Vec<String> = [
        StoredValue::Null,
        StoredValue::Integer(-3),
        StoredValue::Real(1.0),
        StoredValue::Real(f64::NEG_INFINITY),
        StoredValue::Text("it's".into()),
        StoredValue::Blob(vec![0, 0xab]),
    ]
    .iter()
    .map(ToString::to_string)
    .collect();
    assert_eq!(shown, ["NULL", "-3", "1.0", "-9.0e+999", "'it''s'", "X'00AB'"]);
}
