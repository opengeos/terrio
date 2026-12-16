// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! The stored tables of SQLite databases written by Python's sqlite3 (`data/gpkg_tables`), read
//! with their storage classes and compared with what SQLite's `SELECT rowid, *` gives
//! (`expected.json`, recorded when the fixtures were generated): from a file, from bytes, from
//! `/vsimem/` and over HTTP. Also the limits, the refusals and the snapshot policy.

#![cfg(feature = "sqlite")]

use serde_json::Value as Json;
use terrio::Error;
use terrio::gpkg_tables::{GpkgTables, StoredRow, StoredTableKind, StoredTableLimits, StoredValue, TextEncoding};

const DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/gpkg_tables");

fn fixture(name: &str) -> String {
    format!("{DIR}/{name}")
}

fn expected() -> Json {
    serde_json::from_str(&std::fs::read_to_string(fixture("expected.json")).unwrap()).unwrap()
}

/// A value as `expected.json` records it.
fn expected_value(cell: &Json) -> StoredValue {
    let Some((kind, value)) = cell.as_object().and_then(|o| o.iter().next()) else { return StoredValue::Null };
    let value = value.as_str().unwrap();
    match kind.as_str() {
        "integer" => StoredValue::Integer(value.parse().unwrap()),
        "real" => StoredValue::Real(match value {
            "inf" => f64::INFINITY,
            "-inf" => f64::NEG_INFINITY,
            v => v.parse().unwrap(),
        }),
        "text" => StoredValue::Text(value.into()),
        "blob" => StoredValue::Blob((0..value.len()).step_by(2).map(|i| u8::from_str_radix(&value[i..i + 2], 16).unwrap()).collect()),
        other => panic!("{other}"),
    }
}

/// Values equal as SQLite stores them: reals by their bits, so that 0.0 and -0.0 differ.
fn same(a: &StoredValue, b: &StoredValue) -> bool {
    match (a, b) {
        (StoredValue::Real(x), StoredValue::Real(y)) => x.to_bits() == y.to_bits(),
        (a, b) => a == b,
    }
}

/// Checks a database's tables and rows against what SQLite read from the same file.
fn check(db: &GpkgTables, expected: &Json, what: &str) {
    assert_eq!(db.encoding().name(), expected["encoding"].as_str().unwrap(), "{what}");
    let tables = expected["tables"].as_array().unwrap();
    assert_eq!(
        db.tables().iter().map(|t| t.name.as_str()).collect::<Vec<_>>(),
        tables.iter().map(|t| t["name"].as_str().unwrap()).collect::<Vec<_>>(),
        "{what}"
    );
    for (table, want) in db.tables().iter().zip(tables) {
        let name = &table.name;
        assert_eq!(table.kind.name(), want["kind"].as_str().unwrap(), "{what}: {name}");
        if table.kind == StoredTableKind::Virtual {
            assert!(matches!(db.rows(name), Err(Error::Unsupported(_))), "{what}: {name}");
            continue;
        }
        let columns: Vec<(String, String)> = table.columns.iter().map(|c| (c.name.clone(), c.declared_type.clone())).collect();
        let want_columns: Vec<(String, String)> =
            want["columns"].as_array().unwrap().iter().map(|c| (c[0].as_str().unwrap().into(), c[1].as_str().unwrap().into())).collect();
        assert_eq!(columns, want_columns, "{what}: {name}");
        if table.kind == StoredTableKind::WithoutRowid || want.get("refused").is_some() {
            assert!(matches!(db.rows(name), Err(Error::Unsupported(_))), "{what}: {name}");
            continue;
        }
        assert_eq!(table.rowid_column, want["rowid_column"].as_u64().map(|c| c as usize), "{what}: {name}");
        let rows = want["rows"].as_array().unwrap();
        if name == "added_unread" {
            // SQLite formats a real default of a TEXT column as text; this reader refuses it.
            let error = db.rows(name).unwrap().collect::<terrio::Result<Vec<_>>>().unwrap_err();
            assert!(matches!(&error, Error::Unsupported(m) if m.contains("default (1.5)")), "{error}");
            continue;
        }
        let got: Vec<StoredRow> = db.rows(name).unwrap().collect::<terrio::Result<_>>().unwrap();
        assert_eq!(got.len(), rows.len(), "{what}: {name}");
        for (row, want) in got.iter().zip(rows) {
            assert_eq!(row.rowid, want[0].as_i64().unwrap(), "{what}: {name}");
            let values: Vec<StoredValue> = want[1].as_array().unwrap().iter().map(expected_value).collect();
            assert_eq!(row.values.len(), values.len(), "{what}: {name} row {}", row.rowid);
            for (a, b) in row.values.iter().zip(&values) {
                assert!(same(a, b), "{what}: {name} row {}: {a:?} != {b:?}", row.rowid);
            }
        }
    }
}

#[test]
fn stored_tables_read_as_sqlite_reads_them() {
    let expected = expected();
    for name in ["tables.gpkg", "storage.gpkg"] {
        let path = fixture(name);
        check(&GpkgTables::open(&path, StoredTableLimits::default()).unwrap(), &expected[name], &format!("{name} (file)"));
        let bytes = std::fs::read(&path).unwrap();
        check(&GpkgTables::from_bytes(bytes.clone(), StoredTableLimits::default()).unwrap(), &expected[name], &format!("{name} (bytes)"));
        let memory = format!("/vsimem/gpkg_tables/{name}");
        terrio::vsi::write(&memory, &bytes).unwrap();
        check(&GpkgTables::open(&memory, StoredTableLimits::default()).unwrap(), &expected[name], &format!("{name} (vsimem)"));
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

#[cfg(feature = "remote")]
#[path = "common/serve.rs"]
mod serve;

#[cfg(feature = "remote")]
#[test]
fn a_remote_file_is_read_in_place() {
    let (url, _, sent) = serve::serve(DIR.into());
    let expected = expected();
    let db = GpkgTables::open(&format!("{url}/storage.gpkg"), StoredTableLimits::default()).unwrap();
    check(&db, &expected["storage.gpkg"], "storage.gpkg (http)");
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
