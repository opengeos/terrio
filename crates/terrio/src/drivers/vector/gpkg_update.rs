// Written to match the behavior of:
//   GDAL v3.13.3:
//     apps/ogr2ogr_lib.cpp
// No code is translated from these sources.

//! Updating GeoPackage files, as `ogr2ogr -append`, `-overwrite` and `-update` do: features added
//! to an existing layer (feature ids continuing its sequence, its R-tree index, extent in
//! `gpkg_contents` and feature count in `gpkg_ogr_contents` updated), a layer replaced, layers
//! added, and everything else in the file kept: other layers, rasters, metadata, extensions,
//! triggers and views.
//!
//! Files are changed in place (see [`super::gpkg_inplace`]). Those that cannot be (auto-vacuum
//! or triggers this module does not emulate) and GeoPackages held in memory are
//! read whole (every table's rows as stored, every index, trigger and view) and written anew;
//! a file is then renamed over the original. A pending WAL must be checkpointed with SQLite
//! first; rewriting only the main file would lose committed changes. Files with tables or
//! indexes that cannot be rewritten (`WITHOUT ROWID` tables, indexes on expressions, UTF-16
//! text), or accompanied by a hot rollback journal, are left untouched with an error.

use super::geopackage::{self as gw, Builder};
use super::sqlite::{self as w, Index, SchemaObject, Table};
use crate::drivers::sqlite::{self as r, Db};
use crate::vector::{FieldValue, Layer};
use crate::{Error, Result};

/// What to do with the layers of an existing file that have the name of a layer written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateMode {
    /// Add the features to the layer.
    Append,
    /// Replace the layer.
    Overwrite,
}

fn unsupported(msg: impl std::fmt::Display) -> Error {
    Error::Unsupported(format!("GeoPackage update: {msg}"))
}

pub(super) fn to_w(v: r::Value) -> w::Value {
    match v {
        r::Value::Null => w::Value::Null,
        r::Value::Int(i) => w::Value::Int(i),
        r::Value::Real(f) => w::Value::Real(f),
        r::Value::Text(s) => w::Value::Text(s),
        r::Value::Blob(b) => w::Value::Blob(b),
    }
}

pub(super) fn text(v: &w::Value) -> Option<&str> {
    match v {
        w::Value::Text(s) => Some(s),
        _ => None,
    }
}

pub(super) fn int(v: &w::Value) -> Option<i64> {
    match v {
        w::Value::Int(i) => Some(*i),
        w::Value::Real(f) => Some(*f as i64),
        _ => None,
    }
}

fn real(v: &w::Value) -> Option<f64> {
    match v {
        w::Value::Int(i) => Some(*i as f64),
        w::Value::Real(f) => Some(*f),
        _ => None,
    }
}

/// Adds layers to a GeoPackage file, or features to its layers, as `mode` says for the layers
/// that exist. The file is changed in place, as SQLite changes it (only the pages that change
/// are written, in a transaction protected by a rollback journal); files that cannot be changed
/// that way are rewritten, the new file replacing the original once complete.
pub(crate) fn update_with_options(path: &str, layers: &[Layer], mode: UpdateMode, options: &crate::VectorWriteOptions) -> Result<()> {
    let resolved = std::fs::canonicalize(path)?;
    // Reject pending WAL state before selecting the in-place or rewrite path.
    crate::drivers::sqlite_edit::ensure_no_wal(&resolved)?;
    if super::gpkg_inplace::update_in_place_with_options(&resolved, layers, mode, options)? {
        return Ok(());
    }
    rewrite_with_options(&resolved, layers, mode, options)
}

/// Updates a GeoPackage file by writing it anew, the new file renamed over the original. A file
/// with a hot rollback journal is left untouched, with an error: without SQLite's locks (where
/// files are not changed in place) a transaction interrupted cannot be told from one under way,
/// and the journal, left next to the new file, would be rolled back over it.
#[cfg(test)]
fn rewrite(path: impl AsRef<std::path::Path>, layers: &[Layer], mode: UpdateMode) -> Result<()> {
    rewrite_with_options(path, layers, mode, &Default::default())
}
fn rewrite_with_options(
    path: impl AsRef<std::path::Path>,
    layers: &[Layer],
    mode: UpdateMode,
    options: &crate::VectorWriteOptions,
) -> Result<()> {
    let path = path.as_ref();
    // Recheck at the rewrite boundary before reading only the main image.
    crate::drivers::sqlite_edit::ensure_no_wal(path)?;
    if crate::drivers::sqlite_edit::has_hot_journal(path)? {
        return Err(Error::Unsupported(format!(
            "{}: the database has a hot rollback journal (a transaction interrupted or under way); \
             open it with SQLite to recover it first",
            path.display()
        )));
    }
    let bytes = update_bytes_with_options(std::fs::read(path)?, layers, mode, options)?;
    use std::io::Write;
    crate::vsi::write_local_atomic(path, |file| {
        file.write_all(&bytes)?;
        Ok(())
    })
}

fn update_bytes_with_options(bytes: Vec<u8>, layers: &[Layer], mode: UpdateMode, options: &crate::VectorWriteOptions) -> Result<Vec<u8>> {
    let db = Db::new(bytes)?;
    let (existing, _) = super::gpkg_read::contents(&db)?;
    let mut d = Database::load(&db)?;
    drop(db);
    for layer in layers {
        match (existing.iter().find(|c| c.name.eq_ignore_ascii_case(&layer.name)), mode) {
            (Some(c), UpdateMode::Append) => d.append(&c.name, layer, options.preserve_fid)?,
            (Some(c), UpdateMode::Overwrite) => {
                d.remove_layer(&c.name);
                d.add_layer(layer, options)?;
            }
            (None, _) => {
                if d.has(&layer.name) {
                    return Err(Error::InvalidArgument(format!(
                        "the GeoPackage has a table named '{}' that is not a vector layer",
                        layer.name
                    )));
                }
                d.add_layer(layer, options)?;
            }
        }
    }
    d.finish()
}

/// A database read whole: its tables with their rows as stored, indexes and schema objects.
pub(crate) struct Database {
    pub(super) tables: Vec<Table>,
    pub(super) indexes: Vec<Index>,
    pub(super) objects: Vec<SchemaObject>,
    pub(super) user_version: u32,
    pub(super) application_id: u32,
}

impl Database {
    pub(super) fn load(db: &Db) -> Result<Self> {
        if db.text_encoding() > 1 {
            return Err(unsupported("UTF-16 databases cannot be rewritten"));
        }
        let mut tables = Vec::new();
        let mut objects = Vec::new();
        let mut autos: Vec<(String, String)> = Vec::new();
        let mut explicit: Vec<(String, String, String)> = Vec::new();
        for (kind, name, table, root, sql) in db.schema()? {
            match kind.as_str() {
                "table" if root > 0 => {
                    if keywords_contain(&sql, "WITHOUT ROWID") {
                        return Err(unsupported(format!("'{name}' is a WITHOUT ROWID table")));
                    }
                    let rows = db.stored_rows(root)?.into_iter().map(|(id, v)| (id, v.into_iter().map(to_w).collect())).collect();
                    tables.push(Table { name, sql, rows, autoindexes: Vec::new() });
                }
                "table" => objects.push(SchemaObject { kind: "table", name, table, sql }),
                "trigger" => objects.push(SchemaObject { kind: "trigger", name, table, sql }),
                "view" => objects.push(SchemaObject { kind: "view", name, table, sql }),
                "index" if sql.is_empty() => autos.push((table, name)),
                "index" => explicit.push((name, table, sql)),
                other => return Err(unsupported(format!("schema entry '{name}' of type '{other}'"))),
            }
        }
        for t in &mut tables {
            let cols = r::autoindex_columns(&t.sql);
            let mine: Vec<&String> = autos.iter().filter(|(table, _)| table.eq_ignore_ascii_case(&t.name)).map(|(_, n)| n).collect();
            let expected: Vec<String> = (1..=cols.len()).map(|i| format!("sqlite_autoindex_{}_{i}", t.name)).collect();
            if mine.len() != cols.len() || !mine.iter().all(|n| expected.iter().any(|e| e.eq_ignore_ascii_case(n))) {
                return Err(unsupported(format!("cannot rebuild the indexes of table '{}'", t.name)));
            }
            t.autoindexes = cols;
        }
        let mut indexes = Vec::new();
        for (name, table, sql) in explicit {
            let t = tables
                .iter()
                .find(|t| t.name.eq_ignore_ascii_case(&table))
                .ok_or_else(|| unsupported(format!("index '{name}' of a missing table")))?;
            let columns = r::index_columns(&sql, &t.sql).ok_or_else(|| unsupported(format!("index '{name}' is not on plain columns")))?;
            indexes.push(Index { name, table, sql, columns });
        }
        Ok(Self { tables, indexes, objects, user_version: db.header_u32(60), application_id: db.header_u32(68) })
    }

    pub(super) fn has(&self, name: &str) -> bool {
        self.tables.iter().any(|t| t.name.eq_ignore_ascii_case(name)) || self.objects.iter().any(|o| o.name.eq_ignore_ascii_case(name))
    }

    pub(super) fn table(&self, name: &str) -> Option<&Table> {
        self.tables.iter().find(|t| t.name.eq_ignore_ascii_case(name))
    }

    pub(super) fn table_mut(&mut self, name: &str) -> Option<&mut Table> {
        self.tables.iter_mut().find(|t| t.name.eq_ignore_ascii_case(name))
    }

    /// The table, created (empty, with its automatic indexes) when the file lacks it.
    pub(super) fn ensure(&mut self, name: &str, sql: &str) -> &mut Table {
        if self.table(name).is_none() {
            self.tables.push(Table { name: name.into(), sql: sql.into(), rows: Vec::new(), autoindexes: r::autoindex_columns(sql) });
        }
        self.table_mut(name).expect("the table exists")
    }

    /// Removes the rows whose `column` is `value` (case-insensitively, as GDAL compares table
    /// names).
    pub(super) fn delete_rows(&mut self, table: &str, column: &str, value: &str) {
        let Some(t) = self.table_mut(table) else { return };
        let Some(c) = columns(&t.sql).iter().position(|n| n.eq_ignore_ascii_case(column)) else { return };
        t.rows.retain(|(_, v)| !v.get(c).and_then(text).is_some_and(|s| s.eq_ignore_ascii_case(value)));
    }

    /// Inserts a row given by column name into a table, the rowid alias column (when given)
    /// setting the rowid.
    pub(super) fn insert(t: &mut Table, values: &[(String, w::Value)]) {
        let names = columns(&t.sql);
        let ipk = r::rowid_column(&t.sql);
        let mut row = vec![w::Value::Null; names.len()];
        let mut rowid = None;
        for (name, v) in values {
            if let Some(i) = names.iter().position(|n| n.eq_ignore_ascii_case(name)) {
                if Some(i) == ipk {
                    rowid = int(v);
                } else {
                    row[i] = v.clone();
                }
            }
        }
        let rowid = rowid.unwrap_or_else(|| t.rows.iter().map(|(id, _)| *id).max().unwrap_or(0) + 1);
        t.rows.retain(|(id, _)| *id != rowid);
        t.rows.push((rowid, row));
    }

    /// The value of `column` in the row of `table` whose `key` column is `name`.
    pub(super) fn lookup(&self, table: &str, key: &str, name: &str, column: &str) -> Option<w::Value> {
        let t = self.table(table)?;
        let cols = columns(&t.sql);
        let k = cols.iter().position(|c| c.eq_ignore_ascii_case(key))?;
        let c = cols.iter().position(|c2| c2.eq_ignore_ascii_case(column))?;
        t.rows
            .iter()
            .find(|(_, v)| v.get(k).and_then(text).is_some_and(|s| s.eq_ignore_ascii_case(name)))
            .and_then(|(_, v)| v.get(c).cloned())
    }

    /// Sets `column` in the rows of `table` whose `key` column is `name`.
    pub(super) fn set(&mut self, table: &str, key: &str, name: &str, column: &str, value: w::Value) {
        let Some(t) = self.table_mut(table) else { return };
        let cols = columns(&t.sql);
        let (Some(k), Some(c)) =
            (cols.iter().position(|x| x.eq_ignore_ascii_case(key)), cols.iter().position(|x| x.eq_ignore_ascii_case(column)))
        else {
            return;
        };
        for (_, v) in t.rows.iter_mut().filter(|(_, v)| v.get(k).and_then(text).is_some_and(|s| s.eq_ignore_ascii_case(name))) {
            v[c] = value.clone();
        }
    }

    /// The geometry column of a layer: its name, SRS id and `z` flag.
    pub(super) fn geometry_column(&self, layer: &str) -> Option<(String, i64, i64)> {
        let column = self.lookup("gpkg_geometry_columns", "table_name", layer, "column_name")?;
        let srs = self.lookup("gpkg_geometry_columns", "table_name", layer, "srs_id").as_ref().and_then(int).unwrap_or(0);
        let z = self.lookup("gpkg_geometry_columns", "table_name", layer, "z").as_ref().and_then(int).unwrap_or(0);
        Some((text(&column)?.to_string(), srs, z))
    }

    /// Removes a layer: its table, R-tree, triggers, indexes and the rows describing it.
    pub(super) fn remove_layer(&mut self, name: &str) {
        let rtree = self.geometry_column(name).map(|(g, ..)| format!("rtree_{name}_{g}"));
        let gone = |n: &str| {
            n.eq_ignore_ascii_case(name)
                || rtree.as_ref().is_some_and(|rt| {
                    n.eq_ignore_ascii_case(rt) || ["_rowid", "_node", "_parent"].iter().any(|s| n.eq_ignore_ascii_case(&format!("{rt}{s}")))
                })
        };
        self.tables.retain(|t| !gone(&t.name));
        self.objects.retain(|o| !gone(&o.name) && !o.table.eq_ignore_ascii_case(name));
        self.indexes.retain(|i| !i.table.eq_ignore_ascii_case(name));
        for t in [
            "gpkg_contents",
            "gpkg_geometry_columns",
            "gpkg_ogr_contents",
            "gpkg_extensions",
            "gpkg_metadata_reference",
            "gpkg_data_columns",
        ] {
            self.delete_rows(t, "table_name", name);
        }
        self.delete_rows("sqlite_sequence", "name", name);
    }

    /// Adds a layer, as a new file would hold it, its CRS reusing an entry of
    /// `gpkg_spatial_ref_sys` that matches.
    pub(super) fn add_layer(&mut self, layer: &Layer, options: &crate::VectorWriteOptions) -> Result<()> {
        let mut b = Builder::new();
        b.add_layer_with_options(layer, options)?;
        let mut parts = b.into_layer_parts();

        let remap = self.merge_srs(&parts.srs)?;
        let remapped = |v: &mut w::Value| {
            if let Some((_, to)) = int(v).and_then(|x| remap.iter().find(|(from, _)| *from == x)) {
                *v = w::Value::Int(*to);
            }
        };
        for row in parts.contents.iter_mut() {
            remapped(&mut row[9]);
        }
        for row in parts.geometry_columns.iter_mut() {
            remapped(&mut row[3]);
        }
        // The SRS id in the geometry blobs of the new table.
        if !remap.is_empty()
            && let Some(t) = parts.tables.iter_mut().find(|t| t.name == layer.name)
        {
            for (_, v) in t.rows.iter_mut() {
                for value in v.iter_mut() {
                    if let w::Value::Blob(b) = value
                        && b.len() >= 8
                        && &b[..2] == b"GP"
                    {
                        let from = i64::from(i32::from_le_bytes([b[4], b[5], b[6], b[7]]));
                        if let Some((_, to)) = remap.iter().find(|(f, _)| *f == from) {
                            b[4..8].copy_from_slice(&(*to as i32).to_le_bytes());
                        }
                    }
                }
            }
        }

        let add_rows = |d: &mut Database, table: &str, sql: &str, rows: Vec<Vec<w::Value>>| {
            if rows.is_empty() {
                return;
            }
            let names = columns(sql);
            let t = d.ensure(table, sql);
            for row in rows {
                let values: Vec<(String, w::Value)> = names.iter().cloned().zip(row).collect();
                if table == "gpkg_extensions" {
                    // Unique (table_name, column_name, extension_name).
                    let key: Vec<Option<&str>> = values.iter().take(3).map(|(_, v)| text(v)).collect();
                    let cols = columns(&t.sql);
                    let pos: Vec<Option<usize>> = ["table_name", "column_name", "extension_name"]
                        .iter()
                        .map(|n| cols.iter().position(|c| c.eq_ignore_ascii_case(n)))
                        .collect();
                    let dup = t.rows.iter().any(|(_, v)| {
                        pos.iter().zip(&key).all(|(p, k)| {
                            p.and_then(|p| v.get(p)).and_then(text).map(str::to_ascii_lowercase) == k.map(str::to_ascii_lowercase)
                        })
                    });
                    if dup {
                        continue;
                    }
                }
                Self::insert(t, &values);
            }
        };
        add_rows(self, "gpkg_contents", gw::CONTENTS_SQL, parts.contents);
        add_rows(self, "gpkg_geometry_columns", gw::GEOMETRY_COLUMNS_SQL, parts.geometry_columns);
        add_rows(self, "gpkg_ogr_contents", gw::OGR_CONTENTS_SQL, parts.ogr_contents);
        add_rows(self, "gpkg_extensions", gw::EXTENSIONS_SQL, parts.extensions);
        if !parts.data_columns.is_empty() {
            let constraints_sql = if self.application_id == 0x4750_3130 {
                // GeoPackage 1.0 uses camel case for these two columns.
                std::borrow::Cow::Owned(
                    gw::DATA_COLUMN_CONSTRAINTS_SQL
                        .replace("min_is_inclusive", "minIsInclusive")
                        .replace("max_is_inclusive", "maxIsInclusive"),
                )
            } else {
                std::borrow::Cow::Borrowed(gw::DATA_COLUMN_CONSTRAINTS_SQL)
            };
            self.ensure("gpkg_data_column_constraints", &constraints_sql);
            add_rows(self, "gpkg_data_columns", gw::DATA_COLUMNS_SQL, parts.data_columns);
        }
        for (name, seq) in parts.sequence {
            self.set_sequence(&name, seq);
        }
        self.tables.append(&mut parts.tables);
        self.objects.append(&mut parts.objects);
        Ok(())
    }

    /// Adds the `gpkg_spatial_ref_sys` rows a [`Builder`] made (numbered by their code) to the
    /// file, reusing its entries for the same SRSs: returns the ids that changed, `(builder's
    /// id, file's id)`.
    pub(super) fn merge_srs(&mut self, srs_rows: &[Vec<w::Value>]) -> Result<Vec<(i64, i64)>> {
        let mut remap: Vec<(i64, i64)> = Vec::new();
        let srs_names = columns(gw::SRS_SQL);
        let srs =
            self.table_mut("gpkg_spatial_ref_sys").ok_or_else(|| Error::InvalidData("not a GeoPackage: no gpkg_spatial_ref_sys".into()))?;
        let srs_cols = columns(&srs.sql);
        let col = |n: &str| srs_cols.iter().position(|c| c.eq_ignore_ascii_case(n));
        let (org_c, code_c, def_c) = (col("organization"), col("organization_coordsys_id"), col("definition"));
        for row in srs_rows {
            let assumed = int(&row[3]).unwrap_or_default();
            let org = text(&row[2]).unwrap_or_default();
            let def = text(&row[4]).unwrap_or_default();
            let same = |v: &[w::Value]| -> bool {
                let get = |c: Option<usize>| c.and_then(|c| v.get(c));
                let vorg = get(org_c).and_then(text).unwrap_or_default();
                let vcode = get(code_c).and_then(int);
                if org.eq_ignore_ascii_case("NONE") && assumed > 0 {
                    vorg.eq_ignore_ascii_case("NONE") && get(def_c).and_then(text) == Some(def)
                } else {
                    vorg.eq_ignore_ascii_case(org) && vcode == Some(assumed)
                }
            };
            let id = match srs.rows.iter().find(|(_, v)| same(v)) {
                Some((id, _)) => *id,
                None => {
                    let id = if srs.rows.iter().any(|(id, _)| *id == assumed) {
                        srs.rows.iter().map(|(id, _)| *id).max().unwrap_or(0).max(100000) + 1
                    } else {
                        assumed
                    };
                    let mut values: Vec<(String, w::Value)> = srs_names.iter().cloned().zip(row.iter().cloned()).collect();
                    values[1].1 = w::Value::Int(id);
                    Self::insert(srs, &values);
                    id
                }
            };
            if id != assumed {
                remap.push((assumed, id));
            }
        }
        Ok(remap)
    }

    pub(super) fn set_sequence(&mut self, name: &str, seq: i64) {
        let t = self.ensure("sqlite_sequence", "CREATE TABLE sqlite_sequence(name,seq)");
        match t.rows.iter_mut().find(|(_, v)| v.first().and_then(text).is_some_and(|s| s.eq_ignore_ascii_case(name))) {
            Some((_, v)) => v[1] = w::Value::Int(seq),
            None => Self::insert(t, &[("name".into(), w::Value::Text(name.into())), ("seq".into(), w::Value::Int(seq))]),
        }
    }

    /// Adds the features of `layer` to the existing layer `name`, as `ogr2ogr -append` does:
    /// fields matched by name (ignoring case; others dropped), new feature ids, geometries
    /// as they are (in the layer's SRS id).
    fn append(&mut self, name: &str, layer: &Layer, preserve_fid: bool) -> Result<()> {
        let geometry = self.geometry_column(name);
        let t = self.table(name).ok_or_else(|| Error::InvalidData(format!("GeoPackage: no table '{name}'")))?;
        let sql = t.sql.clone();
        let max_rowid = || Ok(self.sequence(name).max(t.rows.iter().map(|(id, _)| *id).max().unwrap_or(0)));
        let enc = encode_append(&sql, geometry.as_ref(), layer, preserve_fid, max_rowid)?;
        if preserve_fid {
            for (id, _) in &t.rows {
                if enc.rows.binary_search_by_key(id, |(rowid, _)| *rowid).is_ok() {
                    return Err(existing_fid(name, *id));
                }
            }
        }
        let geom_col = enc.geom_col;
        let total = {
            let t = self.table_mut(name).expect("the table exists");
            t.rows.extend(enc.rows.iter().cloned());
            t.rows.len()
        };

        if let (Some((g, ..)), Some(gi)) = (&geometry, geom_col) {
            self.rebuild_rtree(name, g, gi);
        }
        self.appended(name, &sql, &enc, total as i64);
        Ok(())
    }

    /// Rebuilds the R-tree of layer `name` (geometry column `g`, the `gi`-th column) over all
    /// its features, when it has one.
    pub(super) fn rebuild_rtree(&mut self, name: &str, g: &str, gi: usize) {
        let rt = format!("rtree_{name}_{g}");
        if self.table(&format!("{rt}_node")).is_none() {
            return;
        }
        let Some(t) = self.table(name) else { return };
        let entries: Vec<gw::RtreeEntry> = t
            .rows
            .iter()
            .filter_map(|(id, v)| match v.get(gi) {
                Some(w::Value::Blob(b)) => envelope(b).map(|e| (*id, rtree_box(e))),
                _ => None,
            })
            .collect();
        let (nodes, rowids, parents) = gw::build_rtree(entries);
        for (suffix, rows) in [("_node", nodes), ("_rowid", rowids), ("_parent", parents)] {
            if let Some(t) = self.table_mut(&format!("{rt}{suffix}")) {
                t.rows = rows;
            }
        }
    }

    /// The `sqlite_sequence` value of a table (0 when it has none).
    pub(super) fn sequence(&self, name: &str) -> i64 {
        self.table("sqlite_sequence")
            .and_then(|s| s.rows.iter().find(|(_, v)| v.first().and_then(text).is_some_and(|x| x.eq_ignore_ascii_case(name))))
            .and_then(|(_, v)| v.get(1).and_then(int))
            .unwrap_or(0)
    }

    /// Updates what describes a layer after features were appended to it: its sequence,
    /// dimension flags, extent, last change and feature count (`total`).
    pub(super) fn appended(&mut self, name: &str, sql: &str, enc: &Encoded, total: i64) {
        if keywords_contain(sql, "AUTOINCREMENT")
            && let Some((last, _)) = enc.rows.last()
        {
            let seq = self.sequence(name).max(*last);
            self.set_sequence(name, seq);
        }
        if let Some((_, _, z)) = self.geometry_column(name)
            && ((z == 0 && enc.has_z) || (z == 1 && enc.missing_z))
        {
            self.set("gpkg_geometry_columns", "table_name", name, "z", w::Value::Int(2));
        }

        let m = self.lookup("gpkg_geometry_columns", "table_name", name, "m").as_ref().and_then(int).unwrap_or(0);
        if (m == 0 && enc.has_m) || (m == 1 && enc.missing_m) {
            self.set("gpkg_geometry_columns", "table_name", name, "m", w::Value::Int(2));
        }

        // The extent and the feature count.
        if let Some(b) = enc.bounds {
            let get = |d: &Database, c: &str| d.lookup("gpkg_contents", "table_name", name, c).as_ref().and_then(real);
            let merged = [
                get(self, "min_x").map_or(b[0], |v| v.min(b[0])),
                get(self, "min_y").map_or(b[1], |v| v.min(b[1])),
                get(self, "max_x").map_or(b[2], |v| v.max(b[2])),
                get(self, "max_y").map_or(b[3], |v| v.max(b[3])),
            ];
            for (c, v) in ["min_x", "min_y", "max_x", "max_y"].iter().zip(merged) {
                self.set("gpkg_contents", "table_name", name, c, w::Value::Real(v));
            }
        }
        if enc.extended_types != 0
            && let Some((geom_col, _, _)) = self.geometry_column(name)
        {
            for ext_name in super::profile::extended_geom_names(enc.extended_types) {
                super::gpkg_edit::add_column_extension(self, name, &geom_col, &format!("gpkg_geom_{ext_name}"), gw::GEOM_TYPES_EXTENSION);
            }
        }
        self.set("gpkg_contents", "table_name", name, "last_change", w::Value::Text(gw::now()));
        self.set("gpkg_ogr_contents", "table_name", name, "feature_count", w::Value::Int(total));
    }

    pub(super) fn finish(mut self) -> Result<Vec<u8>> {
        for t in &mut self.tables {
            t.rows.sort_by_key(|(id, _)| *id);
        }
        // `sqlite_sequence` last, as SQLite creates it after the first AUTOINCREMENT table.
        if let Some(i) = self.tables.iter().position(|t| t.name == "sqlite_sequence") {
            let t = self.tables.remove(i);
            self.tables.push(t);
        }
        w::write_database_with_indexes(&self.tables, &self.indexes, &self.objects, self.user_version, self.application_id)
    }
}

/// Features encoded as rows of an existing feature table.
pub(super) struct Encoded {
    /// `(rowid, values)`, by increasing rowid; the rowid alias column holds NULL.
    pub rows: Vec<(i64, Vec<w::Value>)>,
    /// The geometry column's index.
    pub geom_col: Option<usize>,
    /// The extent of the geometries: `[min_x, min_y, max_x, max_y]`.
    pub bounds: Option<[f64; 4]>,
    /// Whether a geometry has z values.
    pub has_z: bool,
    /// Some non-null encoded geometry has no Z values.
    pub missing_z: bool,
    /// Some encoded geometry has M values.
    pub has_m: bool,
    /// Some non-null encoded geometry has no M values.
    pub missing_m: bool,
    /// Bitmask of GeoPackage extended curve geometry types present in the appended features.
    pub extended_types: u8,
}

pub(super) fn existing_fid(layer: &str, id: i64) -> Error {
    Error::InvalidArgument(format!("GeoPackage layer '{layer}': feature ID {id} already exists"))
}

/// Encodes the features of `layer` as rows of the feature table created by `sql`, with IDs
/// preserved or assigned above the destination maximum: fields matched by name (ignoring case; others dropped), column defaults for
/// the others, geometries in the layer's SRS id (`geometry` is the table's geometry column,
/// SRS id and `z` flag).
pub(super) fn encode_append(
    sql: &str,
    geometry: Option<&(String, i64, i64)>,
    layer: &Layer,
    preserve_fid: bool,
    max_rowid: impl FnOnce() -> Result<i64>,
) -> Result<Encoded> {
    let decls = r::column_types(sql);
    let defaults = r::column_defaults(sql);
    let ipk = crate::gpkg_validation::rowid_alias(sql)?;
    let first = if preserve_fid {
        let column = ipk.and_then(|i| decls.get(i)).ok_or_else(|| {
            Error::Unsupported(format!("GeoPackage layer '{}': preserve_fid needs an INTEGER PRIMARY KEY rowid column", layer.name))
        })?;
        gw::validate_fids(layer, &column.0)?;
        0
    } else if layer.features.is_empty() {
        0
    } else {
        let max = max_rowid()?;
        if max.checked_add(layer.len() as i64).is_none() {
            return Err(Error::InvalidArgument(format!(
                "GeoPackage layer '{}': automatic feature IDs exceed SQLite's integer limit",
                layer.name
            )));
        }
        max + 1
    };
    let geom_col = geometry.and_then(|(g, ..)| decls.iter().position(|(n, _)| n.eq_ignore_ascii_case(g)));
    let srs_id = geometry.map_or(0, |(_, s, _)| *s);
    let fields = layer.schema.fields();
    let map: Vec<Option<usize>> = decls
        .iter()
        .enumerate()
        .map(|(i, (n, _))| {
            if Some(i) == ipk || Some(i) == geom_col {
                return None;
            }
            fields.iter().position(|f| f.name.eq_ignore_ascii_case(n))
        })
        .collect();
    let encoded = crate::par::map_range(layer.len(), |k| {
        let f = &layer.features[k];
        let mut values: Vec<w::Value> = defaults.iter().map(|d| d.clone().map_or(w::Value::Null, to_w)).collect();
        values.resize(decls.len(), w::Value::Null);
        if let Some(ipk) = ipk {
            values[ipk] = w::Value::Null;
        }
        let mut bbox = None;
        let mut z = false;
        let mut missing_z = false;
        let mut m = false;
        let mut missing_m = false;
        let mut ext_mask = 0u8;
        if let Some(gi) = geom_col {
            values[gi] = match &f.geometry {
                Some(g) => {
                    bbox = g.bbox().filter(|b| b.min_x.is_finite() && b.min_y.is_finite());
                    (z, m) = crate::vector::geometry_dims(g);
                    missing_z = !z;
                    missing_m = !m;
                    ext_mask = super::profile::extended_geom_mask(g);
                    w::Value::Blob(gw::gpkg_geometry(g, srs_id as i32))
                }
                None => w::Value::Null,
            };
        }
        for (i, m) in map.iter().enumerate() {
            if let Some(fi) = m
                && let Some(v) = f.attributes.get(*fi)
                && !v.is_null()
            {
                values[i] = convert(v, &decls[i].1);
            }
        }
        let id = if preserve_fid { crate::signed_fid(f) } else { first + k as i64 };
        (id, values, bbox, z, missing_z, m, missing_m, ext_mask)
    });
    let mut bounds: Option<[f64; 4]> = None;
    let mut has_z = false;
    let mut missing_z = false;
    let mut has_m = false;
    let mut missing_m = false;
    let mut extended_types = 0u8;
    let mut rows = Vec::with_capacity(encoded.len());
    for (id, values, bbox, z, no_z, m, no_m, ext_mask) in encoded {
        if let Some(b) = bbox {
            bounds = Some(match bounds {
                None => [b.min_x, b.min_y, b.max_x, b.max_y],
                Some(a) => [a[0].min(b.min_x), a[1].min(b.min_y), a[2].max(b.max_x), a[3].max(b.max_y)],
            });
        }
        has_z |= z;
        missing_z |= no_z;
        has_m |= m;
        missing_m |= no_m;
        extended_types |= ext_mask;
        rows.push((id, values));
    }
    if preserve_fid {
        rows.sort_by_key(|(id, _)| *id);
    }
    Ok(Encoded { rows, geom_col, bounds, has_z, missing_z, has_m, missing_m, extended_types })
}

/// An envelope `[min_x, max_x, min_y, max_y]` as SQLite's R-tree stores it, rounded outwards to
/// floats.
pub(super) fn rtree_box(e: [f64; 4]) -> [f32; 4] {
    [gw::f32_down(e[0]), gw::f32_up(e[1]), gw::f32_down(e[2]), gw::f32_up(e[3])]
}

/// The column names of a `CREATE TABLE` statement.
pub(super) fn columns(sql: &str) -> Vec<String> {
    r::column_types(sql).into_iter().map(|(n, _)| n).collect()
}

/// Whether a statement contains a keyword sequence outside quotes and parentheses.
pub(super) fn keywords_contain(sql: &str, words: &str) -> bool {
    sql.to_ascii_uppercase().split_whitespace().collect::<Vec<_>>().join(" ").contains(words)
}

/// An attribute value stored in a column of the declared type, with SQLite's type affinity and
/// GDAL's conversions (date-times with a `T`).
pub(super) fn convert(v: &FieldValue, decl: &str) -> w::Value {
    let upper = decl.to_ascii_uppercase();
    let base = upper.split('(').next().unwrap_or_default().trim().to_string();
    let integer =
        matches!(base.as_str(), "INTEGER" | "INT" | "MEDIUMINT" | "SMALLINT" | "TINYINT" | "BIGINT" | "INT8" | "INT2" | "BOOLEAN");
    let real = matches!(base.as_str(), "REAL" | "DOUBLE" | "FLOAT" | "NUMERIC" | "DECIMAL");
    match v {
        FieldValue::Null => w::Value::Null,
        FieldValue::Blob(b) => w::Value::Blob(b.clone()),
        FieldValue::Boolean(b) if integer || real => w::Value::Int(i64::from(*b)),
        FieldValue::Boolean(b) => w::Value::Text(if *b { "1" } else { "0" }.into()),
        FieldValue::Integer(i) if real => w::Value::Real(*i as f64),
        FieldValue::Integer(i) if integer => w::Value::Int(*i),
        FieldValue::Float(f) if integer => w::Value::Int(*f as i64),
        FieldValue::Float(f) if real => w::Value::Real(*f),
        FieldValue::Integer(i) => w::Value::Text(i.to_string()),
        FieldValue::Float(f) => w::Value::Text(f.to_string()),
        FieldValue::Text(s) | FieldValue::Date(s) | FieldValue::DateTime(s) => {
            if integer && let Ok(i) = s.trim().parse::<i64>() {
                return w::Value::Int(i);
            }
            if (integer || real)
                && let Ok(f) = s.trim().parse::<f64>()
            {
                return w::Value::Real(f);
            }
            if base == "DATETIME" && s.len() > 10 && s.as_bytes()[10] == b' ' {
                return w::Value::Text(s.replacen(' ', "T", 1));
            }
            w::Value::Text(s.clone())
        }
    }
}

/// The envelope `[min_x, max_x, min_y, max_y]` of a GeoPackage geometry blob: from its header,
/// or else its geometry. `None` for empty geometries.
pub(super) fn envelope(b: &[u8]) -> Option<[f64; 4]> {
    if b.len() >= 8 && &b[..2] == b"GP" {
        let flags = b[3];
        if flags & 0x10 != 0 {
            return None;
        }
        let little = flags & 1 == 1;
        if (flags >> 1) & 0x07 != 0 {
            let f = |i: usize| -> Option<f64> {
                let bytes: [u8; 8] = b.get(8 + 8 * i..16 + 8 * i)?.try_into().ok()?;
                Some(if little { f64::from_le_bytes(bytes) } else { f64::from_be_bytes(bytes) })
            };
            let e = [f(0)?, f(1)?, f(2)?, f(3)?];
            return e.iter().all(|v| v.is_finite()).then_some(e);
        }
    }
    let g = super::gpkg_read::decode_geometry(b)?;
    let bb = g.bbox()?;
    let e = [bb.min_x, bb.max_x, bb.min_y, bb.max_y];
    e.iter().all(|v| v.is_finite()).then_some(e)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vector::{Coord, Feature, FieldDef, FieldType, Geometry};

    fn update(path: &str, layers: &[Layer], mode: UpdateMode) -> Result<()> {
        update_with_options(path, layers, mode, &Default::default())
    }

    fn update_bytes(bytes: Vec<u8>, layers: &[Layer], mode: UpdateMode) -> Result<Vec<u8>> {
        update_bytes_with_options(bytes, layers, mode, &Default::default())
    }

    fn layer(name: &str, n: u64, x0: f64) -> Layer {
        let mut l = Layer::new(name).with_epsg(32633);
        l.add_field(FieldDef::new("name", FieldType::Text));
        l.add_field(FieldDef::new("v", FieldType::Integer));
        for i in 0..n {
            let x = x0 + i as f64;
            let g = Geometry::polygon(vec![Coord::xy(x, 0.0), Coord::xy(x + 1.0, 0.0), Coord::xy(x, 1.0)], vec![]);
            l.push(Feature {
                fid: i,
                geometry: Some(g),
                attributes: vec![FieldValue::Text(format!("f{i}")), FieldValue::Integer(i as i64)],
            });
        }
        l
    }

    #[test]
    fn rewrite_append_preserves_ids_and_checks_the_destination_key_column() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("custom.gpkg");
        let path = path.to_str().unwrap();
        gw::write_with_fid(&[layer("custom", 2, 0.0)], path, "feature_key").unwrap();
        let bytes = std::fs::read(path).unwrap();
        let mut add = layer("custom", 2, 20.0);
        add.add_field(FieldDef::new("FEATURE_KEY", FieldType::Integer));
        add.features[0].fid = 100;
        add.features[0].attributes.push(FieldValue::Integer(100));
        add.features[1].fid = (-10_i64) as u64;
        let options = crate::VectorWriteOptions { preserve_fid: true, ..Default::default() };
        let updated = update_bytes_with_options(bytes.clone(), std::slice::from_ref(&add), UpdateMode::Append, &options).unwrap();
        let table = Db::new(updated).unwrap().table("custom").unwrap();
        assert_eq!(table.rows.iter().map(|r| int(&to_w(r[0].clone())).unwrap()).collect::<Vec<_>>(), [-10, 1, 2, 100]);

        add.features[1].fid = 2;
        let err = update_bytes_with_options(bytes.clone(), std::slice::from_ref(&add), UpdateMode::Append, &options).unwrap_err();
        assert!(err.to_string().contains("feature ID 2 already exists"));
        add.features[0].attributes[2] = FieldValue::Integer(900);
        let err = update_bytes_with_options(bytes, &[add], UpdateMode::Append, &options).unwrap_err();
        assert!(err.to_string().contains("'FEATURE_KEY' value 900 conflicts with feature ID 100"));
    }

    #[test]
    fn append_uses_the_parsed_rowid_alias_with_sql_whitespace() {
        let mut add = layer("points", 1, 0.0);
        add.features[0].fid = 91;
        add.add_field(FieldDef::new("FID", FieldType::Integer));
        add.features[0].attributes.push(FieldValue::Integer(91));
        for primary in ["PRIMARY  KEY", "PRIMARY\nKEY"] {
            let sql = format!("CREATE TABLE points (name TEXT, fid INTEGER {primary}, v INTEGER)");
            for preserve in [false, true] {
                let encoded = encode_append(&sql, None, &add, preserve, || Ok(100)).unwrap();
                assert_eq!(encoded.rows[0].0, if preserve { 91 } else { 101 });
                assert!(matches!(encoded.rows[0].1[1], w::Value::Null));
                assert!(matches!(&encoded.rows[0].1[0], w::Value::Text(value) if value == "f0"));
            }
        }
    }

    #[test]
    fn preserved_append_requires_a_real_rowid_alias() {
        let add = layer("points", 1, 0.0);
        for sql in [
            "CREATE TABLE points (fid INTEGER PRIMARY KEY DESC)",
            "CREATE TABLE points (fid INTEGER CHECK ('PRIMARY KEY' <> ''))",
            "CREATE TABLE points (fid INTEGER PRIMARY KEY) WITHOUT ROWID",
        ] {
            assert!(matches!(encode_append(sql, None, &add, true, || unreachable!()), Err(Error::Unsupported(_))), "{sql}");
        }
    }

    #[test]
    fn rewrite_guard_uses_effective_header_encoding() {
        use crate::drivers::sqlite as reader;
        mod fixtures {
            include!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/sqlite_encodings/fixtures.rs"));
        }
        for (name, bytes) in fixtures::DATABASES.iter().filter(|(name, _)| ["UTF-8", "UTF-16le", "UTF-16be"].contains(name)) {
            let native = match *name {
                "UTF-8" => 1u32,
                "UTF-16le" => 2,
                _ => 3,
            };
            let fields = if native == 1 { vec![0, 1, 4, 5, 8, 256, 257] } else { vec![native, native + 4, native + 256] };
            for raw in fields {
                let mut bytes = bytes.to_vec();
                bytes[56..60].copy_from_slice(&raw.to_be_bytes());
                let db = reader::Db::new(bytes).unwrap();
                let result = Database::load(&db);
                if native == 1 {
                    assert!(result.is_ok(), "{name} header {raw}");
                } else {
                    assert!(result.err().unwrap().to_string().contains("UTF-16 databases cannot be rewritten"), "{name} header {raw}");
                }
            }
        }
    }

    #[test]
    fn rewrite_now_rejects_invalid_utf8_instead_of_reencoding_replacement_text() {
        mod fixtures {
            include!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/sqlite_encodings/fixtures.rs"));
        }
        let (_, bytes) = fixtures::DATABASES.iter().find(|(name, _)| *name == "UTF-8-invalid").unwrap();
        let db = crate::drivers::sqlite::Db::new(bytes.to_vec()).unwrap();
        assert!(Database::load(&db).err().unwrap().to_string().contains("invalid UTF-8 record text"));
    }

    #[test]
    fn append_promotes_measure_flags_without_changing_existing_geometry_types() {
        let point = |m| Some(crate::vector::Geometry::Point(crate::vector::Coord { m, ..crate::vector::Coord::xy(1., 2.) }));
        for (first, second, expected) in
            [(point(Some(3.)), point(None), 2), (point(None), point(Some(3.)), 2), (point(Some(3.)), None, 1), (point(None), None, 0)]
        {
            let make = |geometry| {
                let mut l = Layer::new("points").with_epsg(4326);
                l.features.push(Feature { fid: 1, geometry, attributes: vec![] });
                l
            };
            let a = make(first);
            let b = make(second);
            let initial = gw::to_bytes(std::slice::from_ref(&a)).unwrap();
            let check = |bytes: Vec<u8>| {
                let db = crate::drivers::sqlite::Db::new(bytes.clone()).unwrap();
                let table = db.table("gpkg_geometry_columns").unwrap();
                assert_eq!(table.get(&table.rows[0], "m").unwrap().as_i64(), Some(expected));
                assert_eq!(table.get(&table.rows[0], "geometry_type_name").unwrap().as_str(), Some("POINT"));
                let back = crate::memory::open_vector_bytes(bytes, "points.gpkg", &Default::default()).unwrap();
                assert_eq!(back.layers[0].features[0].geometry, a.features[0].geometry);
                assert_eq!(back.layers[0].features[1].geometry, b.features[0].geometry);
            };
            check(update_bytes(initial.clone(), std::slice::from_ref(&b), UpdateMode::Append).unwrap());
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("points.gpkg");
            std::fs::write(&path, &initial).unwrap();
            update(path.to_str().unwrap(), std::slice::from_ref(&b), UpdateMode::Append).unwrap();
            check(std::fs::read(path).unwrap());
        }
    }

    #[test]
    fn append_promotes_height_flags_without_changing_existing_geometry_types() {
        let point = |z| Some(crate::vector::Geometry::Point(crate::vector::Coord { z, ..crate::vector::Coord::xy(1., 2.) }));
        for (first, second, expected) in
            [(point(Some(3.)), point(None), 2), (point(None), point(Some(3.)), 2), (point(Some(3.)), None, 1), (point(None), None, 0)]
        {
            let make = |geometry| {
                let mut l = Layer::new("points").with_epsg(4326);
                l.features.push(Feature { fid: 1, geometry, attributes: vec![] });
                l
            };
            let a = make(first);
            let b = make(second);
            let initial = gw::to_bytes(std::slice::from_ref(&a)).unwrap();
            let check = |bytes: Vec<u8>| {
                let db = crate::drivers::sqlite::Db::new(bytes.clone()).unwrap();
                let table = db.table("gpkg_geometry_columns").unwrap();
                assert_eq!(table.get(&table.rows[0], "z").unwrap().as_i64(), Some(expected));
                assert_eq!(table.get(&table.rows[0], "geometry_type_name").unwrap().as_str(), Some("POINT"));
                let back = crate::memory::open_vector_bytes(bytes, "points.gpkg", &Default::default()).unwrap();
                assert_eq!(back.layers[0].features[0].geometry, a.features[0].geometry);
                assert_eq!(back.layers[0].features[1].geometry, b.features[0].geometry);
            };
            check(update_bytes(initial.clone(), std::slice::from_ref(&b), UpdateMode::Append).unwrap());
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("points.gpkg");
            std::fs::write(&path, &initial).unwrap();
            update(path.to_str().unwrap(), std::slice::from_ref(&b), UpdateMode::Append).unwrap();
            check(std::fs::read(path).unwrap());
        }
    }

    #[test]
    fn append_keeps_typed_empty_geometries_without_indexing_them() {
        let mut empty = layer("a", 0, 0.);
        for (i, geometry) in [Some(Geometry::polygon(vec![], vec![])), Some(Geometry::MultiPolygon(vec![])), None].into_iter().enumerate() {
            empty.push(Feature { fid: i as u64 + 1, geometry, attributes: vec![] });
        }
        let mut base = layer("a", 1, 0.);
        base.push(Feature { fid: 2, geometry: Some(Geometry::point(20., 20.)), attributes: vec![] });
        let bytes = super::super::geopackage::to_bytes(&[base]).unwrap();
        let updated = update_bytes(bytes, &[empty], UpdateMode::Append).unwrap();
        let db = Db::new(updated).unwrap();
        let all = super::super::gpkg_read::read_db(&db, &["a".into()], None).unwrap();
        assert_eq!(all[0].features.len(), 5);
        assert!(matches!(&all[0].features[2].geometry, Some(Geometry::Polygon { exterior, .. }) if exterior.0.is_empty()));
        assert!(matches!(&all[0].features[3].geometry, Some(Geometry::MultiPolygon(parts)) if parts.is_empty()));
        assert!(all[0].features[4].geometry.is_none());
        let selected = super::super::gpkg_read::read_db(&db, &["a".into()], Some((-1., -1., 2., 2.))).unwrap();
        assert_eq!(selected[0].features.len(), 1);
        assert!(selected[0].features[0].geometry.as_ref().unwrap().bbox().is_some());
    }

    #[test]
    fn appends_overwrites_and_adds() {
        let base = super::super::geopackage::to_bytes(&[layer("a", 300, 0.0), layer("b", 5, 0.0)]).unwrap();
        // Append: fields matched ignoring case, extra fields dropped.
        let mut extra = layer("A", 200, 1000.0);
        extra.add_field(FieldDef::new("other", FieldType::Text));
        for f in &mut extra.features {
            f.attributes.push(FieldValue::Text("x".into()));
        }
        let out = update_bytes(base.clone(), &[extra], UpdateMode::Append).unwrap();
        let db = Db::new(out.clone()).unwrap();
        let layers = super::super::gpkg_read::read_db(&db, &[], None).unwrap();
        assert_eq!(layers.len(), 2);
        assert_eq!(layers[0].len(), 500);
        assert_eq!(layers[0].features[499].fid, 500);
        assert_eq!(layers[0].features[499].attributes, [FieldValue::Text("f199".into()), FieldValue::Integer(199)]);
        assert_eq!(layers[1].len(), 5);
        // The extent, count and sequence follow.
        let contents = db.table("gpkg_contents").unwrap();
        let row = &contents.rows[0];
        assert_eq!(contents.get(row, "max_x").and_then(r::Value::as_f64), Some(1200.0));
        let counts = db.table("gpkg_ogr_contents").unwrap();
        assert_eq!(counts.get(&counts.rows[0], "feature_count").and_then(r::Value::as_i64), Some(500));
        let seq = db.table("sqlite_sequence").unwrap();
        assert!(seq.rows.iter().any(|r| r[0] == r::Value::Text("a".into()) && r[1] == r::Value::Int(500)));
        // The R-tree finds the new features.
        let hits = super::super::gpkg_read::read_db(&db, &["a".into()], Some((1100.0, 0.1, 1100.4, 0.2))).unwrap();
        assert_eq!(hits[0].features.iter().map(|f| f.fid).collect::<Vec<_>>(), [400, 401]);

        // Overwrite and add.
        let out = update_bytes(out, &[layer("b", 2, 50.0), layer("c", 3, 0.0).with_epsg(4326)], UpdateMode::Overwrite).unwrap();
        let db = Db::new(out).unwrap();
        let layers = super::super::gpkg_read::read_db(&db, &[], None).unwrap();
        assert_eq!(layers.iter().map(|l| (l.name.as_str(), l.len())).collect::<Vec<_>>(), [("a", 500), ("b", 2), ("c", 3)]);
        assert_eq!(layers[1].features[0].fid, 1);
        assert_eq!(layers[2].crs_epsg(), Some(4326));
    }

    #[test]
    #[cfg(unix)]
    fn symlinked_append_rewrite_preserves_the_link_and_updates_its_target() {
        #[allow(unused_mut)] // The invalid-byte case is added only outside macOS.
        let mut target_names = vec![std::ffi::OsString::from("target.gpkg"), std::ffi::OsString::from("café.gpkg")];
        // APFS rejects invalid UTF-8 filenames before Terrio can open them.
        #[cfg(not(target_os = "macos"))]
        {
            use std::os::unix::ffi::OsStringExt;
            target_names.push(std::ffi::OsString::from_vec(b"caf\xe9.gpkg".to_vec()));
        }
        for target_name in target_names {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(&target_name);
            let link = dir.path().join("alias.gpkg");
            let source = Db::new(gw::to_bytes(&[layer("a", 1, 0.)]).unwrap()).unwrap();
            let mut database = Database::load(&source).unwrap();
            database.objects.push(SchemaObject {
                kind: "trigger",
                name: "custom_after_insert".into(),
                table: "a".into(),
                sql: "CREATE TRIGGER custom_after_insert AFTER INSERT ON a BEGIN SELECT 1; END".into(),
            });
            let original = database.finish().unwrap();
            std::fs::write(&path, &original).unwrap();
            std::os::unix::fs::symlink(&target_name, &link).unwrap();
            let victim = dir.path().join("unrelated.bin");
            std::fs::write(&victim, b"keep unrelated bytes").unwrap();
            let mut staged_name = path.as_os_str().to_os_string();
            staged_name.push(".terrio-update");
            let staged = std::path::PathBuf::from(staged_name);
            std::os::unix::fs::symlink(&victim, &staged).unwrap();
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
            let appended = [layer("a", 1, 10.)];
            assert!(!super::super::gpkg_inplace::update_in_place(&path, &appended, UpdateMode::Append).unwrap());
            let mut wal = path.as_os_str().to_os_string();
            wal.push("-wal");
            let wal = std::path::PathBuf::from(wal);
            std::fs::write(&wal, b"pending frames").unwrap();
            assert!(update(link.to_str().unwrap(), &appended, UpdateMode::Append).is_err());
            assert_eq!(std::fs::read(&path).unwrap(), original);
            std::fs::remove_file(&wal).unwrap();
            update(link.to_str().unwrap(), &appended, UpdateMode::Append).unwrap();
            assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
            assert_eq!(std::fs::read(&victim).unwrap(), b"keep unrelated bytes");
            assert_eq!(std::fs::read_link(&staged).unwrap(), victim);
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o640);
            assert_eq!(std::fs::read_link(&link).unwrap(), std::path::Path::new(&target_name));
            let database = Db::new(std::fs::read(&path).unwrap()).unwrap();
            assert_eq!(super::super::gpkg_read::read_db(&database, &[], None).unwrap()[0].len(), 2);
        }
    }

    #[test]
    fn rewrite_refuses_pending_wal_without_touching_either_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wal.gpkg");
        let base = super::super::geopackage::to_bytes(&[layer("a", 3, 0.0)]).unwrap();
        std::fs::write(&path, &base).unwrap();
        let wal = dir.path().join("wal.gpkg-wal");
        std::fs::write(&wal, b"pending committed frames").unwrap();
        assert!(rewrite(path.to_str().unwrap(), &[layer("a", 2, 10.0)], UpdateMode::Append).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), base);
        assert_eq!(std::fs::read(&wal).unwrap(), b"pending committed frames");
        std::fs::write(&wal, []).unwrap();
        rewrite(path.to_str().unwrap(), &[layer("a", 2, 10.0)], UpdateMode::Append).unwrap();
    }

    #[test]
    fn rewrite_refuses_a_hot_journal() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.gpkg");
        let base = super::super::geopackage::to_bytes(&[layer("a", 3, 0.0)]).unwrap();
        std::fs::write(&path, &base).unwrap();
        // A journal header (magic, no records, 1 page originally, 512-byte sectors and pages).
        let mut journal = vec![0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7, 0, 0, 0, 0, 0, 0, 0, 0];
        journal.extend([1u32, 512, 512].iter().flat_map(|v| v.to_be_bytes()));
        journal.resize(512, 0);
        let journal_path = dir.path().join("a.gpkg-journal");
        std::fs::write(&journal_path, &journal).unwrap();
        let p = path.to_str().unwrap();
        assert!(rewrite(p, &[layer("a", 2, 10.0)], UpdateMode::Append).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), base);
        assert!(journal_path.exists());
        // An empty journal is not hot.
        std::fs::write(&journal_path, []).unwrap();
        rewrite(p, &[layer("a", 2, 10.0)], UpdateMode::Append).unwrap();
        let db = Db::new(std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(super::super::gpkg_read::read_db(&db, &[], None).unwrap()[0].len(), 5);
    }

    #[test]
    fn refuses_to_replace_other_tables() {
        let base = super::super::geopackage::to_bytes(&[layer("a", 3, 0.0)]).unwrap();
        assert!(update_bytes(base, &[layer("gpkg_contents", 1, 0.0)], UpdateMode::Overwrite).is_err());
    }
}
