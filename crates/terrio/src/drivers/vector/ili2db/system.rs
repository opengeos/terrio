// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! The database around the tables of the classes: the GeoPackage tables as `ili2gpkg` declares
//! them, its `T_ILI2DB_*` system tables with the rows that describe the mapping, and
//! `T_KEY_OBJECT`. The rows of a system table are in the order of the model, where `ili2gpkg`
//! writes them in no fixed order.

use super::super::geopackage::{now, now_ms};
use super::super::sqlite::{Index, Table, Value, write_database_parts};
use super::tables::{BASKET_INDEX, BASKET_INDEX_NAME, Declared, GEOPACKAGE, SENDER, SETTINGS, SYSTEM};
use crate::Result;

/// The names and the authority codes of the reference systems `ili2gpkg` puts in every file, with
/// their definitions, from the EPSG dataset (see `NOTICE`).
const SPATIAL_REF_SYS: &str = include_str!("spatial_ref_sys.tsv");

/// The table of a class.
pub(super) struct ClassTable {
    /// The qualified name in the model, `Model.Topic.Class`.
    pub ili: String,
    pub name: String,
    pub sql: String,
    pub description: Option<String>,
    pub display_name: Option<String>,
    pub columns: Vec<Column>,
}

/// A column of a text attribute.
pub(super) struct Column {
    /// The name of the attribute.
    pub ili: String,
    pub name: String,
    /// `MTEXT`.
    pub multiline: bool,
    pub display_name: Option<String>,
}

/// The model the tables come from.
pub(super) struct Source<'a> {
    pub name: &'a str,
    pub file_name: &'a str,
    pub content: &'a str,
}

/// The names that the schema takes besides those of the classes.
pub(super) fn taken_names() -> impl Iterator<Item = String> {
    GEOPACKAGE.iter().chain(SYSTEM).map(|t| t.0.to_ascii_lowercase()).chain([BASKET_INDEX_NAME.to_ascii_lowercase()])
}

fn text(s: impl Into<String>) -> Value {
    Value::Text(s.into())
}

fn numbered(rows: Vec<Vec<Value>>) -> Vec<(i64, Vec<Value>)> {
    rows.into_iter().zip(1..).map(|(r, id)| (id, r)).collect()
}

fn declared((name, sql, autoindexes): &Declared, rows: Vec<(i64, Vec<Value>)>) -> Table {
    Table { name: (*name).into(), sql: (*sql).into(), rows, autoindexes: autoindexes.iter().map(|c| c.to_vec()).collect() }
}

/// The GeoPackage of the empty tables of `classes`, as `ili2gpkg --schemaimport` leaves it.
pub(super) fn database(source: &Source, classes: Vec<ClassTable>) -> Result<Vec<u8>> {
    let changed = now();
    let mut srs: Vec<(i64, Vec<Value>)> = SPATIAL_REF_SYS
        .lines()
        .map(|line| {
            let mut fields = line.split('\t');
            let mut field = || fields.next().expect("four fields in each line of spatial_ref_sys.tsv");
            let (name, code, organization, definition) = (field(), field(), field(), field());
            let code = code.parse().expect("a numeric code in spatial_ref_sys.tsv");
            (code, vec![text(name), Value::Null, text(organization), Value::Int(code), text(definition), Value::Null])
        })
        .collect();
    srs.sort_by_key(|(id, _)| *id);

    let contents = classes
        .iter()
        .map(|c| (c.name.as_str(), c.description.as_deref()))
        .chain(SYSTEM.iter().map(|t| (t.0, None)))
        .map(|(name, description)| {
            let mut row = vec![text(name), text("attributes"), text(name), description.map_or(Value::Null, text), text(changed.clone())];
            row.resize(10, Value::Null);
            row
        })
        .collect();
    let extensions = ["gpkg_data_columns", "gpkg_data_column_constraints"]
        .map(|table| {
            let definition = "http://www.geopackage.org/spec120/#extension_schema";
            // `ili2gpkg` 5.3.1 writes the empty text in `column_name` of these table-scoped rows, where
            // the plain GeoPackage writer (and the specification) has NULL; this layout follows `ili2gpkg`.
            vec![text(table), text(""), text("gpkg_schema"), text(definition), text("read-write")]
        })
        .to_vec();

    let (mut inheritance, mut trafo, mut class_names, mut attribute_names, mut column_props, mut table_props) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for class in &classes {
        let (ili, table) = (class.ili.as_str(), class.name.as_str());
        inheritance.push(vec![text(ili), Value::Null]);
        trafo.push(vec![text(ili), text("ch.ehi.ili2db.inheritance"), text("newClass")]);
        class_names.push(vec![text(ili), text(table)]);
        table_props.push(vec![text(table), text("ch.ehi.ili2db.tableKind"), text("CLASS")]);
        if let Some(name) = &class.display_name {
            table_props.push(vec![text(table), text("ch.ehi.ili2db.dispName"), text(name.as_str())]);
        }
        for column in &class.columns {
            attribute_names.push(vec![text(format!("{ili}.{}", column.ili)), text(column.name.as_str()), text(table), Value::Null]);
            let kind = if column.multiline { "MTEXT" } else { "TEXT" };
            let tags: &[&str] = if column.multiline { &["textKind", "typeKind"] } else { &["typeKind"] };
            for short in tags {
                let tag = text(format!("ch.ehi.ili2db.{short}"));
                column_props.push(vec![text(table), Value::Null, text(column.name.as_str()), tag, text(kind)]);
            }
            if let Some(name) = &column.display_name {
                let tag = text("ch.ehi.ili2db.dispName");
                column_props.push(vec![text(table), Value::Null, text(column.name.as_str()), tag, text(name.as_str())]);
            }
        }
    }
    let settings = SETTINGS
        .iter()
        .map(|&(tag, value)| {
            let value = if tag == SENDER { format!("terrio-{}", env!("CARGO_PKG_VERSION")) } else { value.to_string() };
            vec![text(tag), text(value)]
        })
        .collect();
    // `importDate` is an integer (epoch milliseconds), as ili2gpkg 5.3.1 stores it, unlike the ISO
    // text of `gpkg_contents.last_change`.
    let model = vec![text(source.file_name), text("2.3"), text(source.name), text(source.content), Value::Int(now_ms())];

    // One entry per table: a different count does not compile.
    let gpkg_rows: [_; GEOPACKAGE.len()] = [srs, numbered(contents), vec![], numbered(extensions), vec![], vec![]];
    let system_rows: [_; SYSTEM.len()] =
        [vec![], vec![], inheritance, settings, trafo, vec![model], class_names, attribute_names, column_props, table_props, vec![]];
    let mut tables: Vec<Table> = GEOPACKAGE.iter().zip(gpkg_rows).map(|(t, rows)| declared(t, rows)).collect();
    let mut indexes = Vec::new();
    for class in classes {
        let index = super::tables::class_basket_index(&class.name);
        let sql = format!("CREATE INDEX {index} ON {} ( t_basket )", class.name);
        indexes.push(Index { name: index, table: class.name.clone(), sql, columns: vec![1] });
        tables.push(Table { name: class.name, sql: class.sql, rows: Vec::new(), autoindexes: Vec::new() });
    }
    indexes.push(Index { name: BASKET_INDEX_NAME.into(), table: "T_ILI2DB_BASKET".into(), sql: BASKET_INDEX.into(), columns: vec![1] });
    tables.extend(SYSTEM.iter().zip(system_rows).map(|(t, rows)| declared(t, numbered(rows))));
    // As `ili2gpkg`: the application id `GP10` and no user version.
    let (first, rest) = write_database_parts(&tables, &[], &indexes, &[], 0, 0x4750_3130, 2)?;
    Ok([first, rest].concat())
}
