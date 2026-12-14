// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! The GeoPackage that `ili2gpkg` writes, made from the INTERLIS models.
//!
//! Written to match the output of `ili2gpkg` 5.3.1 with `--nameByTopic --createBasketCol
//! --createFk --createFkIdx`, without translating its code. So far it writes the tables of classes
//! with text attributes, empty; anything else is an error, never a partial mapping.

use super::geopackage::Builder;
use super::ili::{Catalog, Class, Topic, Type};
use super::interlis;
use super::interlis_gpkg::InterlisImport;
use super::sqlite::Index;
use crate::{Error, Result};

/// The names that `ili2gpkg` does not give to a column as they are, in lowercase.
// shortcut: found by giving ili2gpkg the SQL keywords, so a word outside them may be missing; the
// naming rules replace this list.
const RESERVED: &str = "\
    abort abs absolute access action ada add admin after aggregate all allocate alter always analyse analyze and any are array as \
    asc asensitive assertion asymmetric at atomic attach audit authorization autoincrement avg before begin between bigint binary \
    bit blob boolean both breadth by c call called cardinality cascade cascaded case cast catalog catalog_name ceil ceiling char \
    char_length character character_length character_set_catalog character_set_name character_set_schema check class_origin clob \
    close cluster coalesce cobol code collate collation collation_catalog collation_name collation_schema collect column \
    column_name command_function comment commit committed completion compress concurrently condition condition_number conflict \
    connect connection connection_name constraint constraint_catalog constraint_name constraint_schema constraints constructor \
    continue convert corr corresponding count covar_pop covar_samp create cross cube cume_dist current current_date \
    current_default_transform_group current_path current_role current_time current_timestamp current_transform_group_for_type \
    current_user cursor cursor_name cycle data database date datetime_interval_code datetime_interval_precision day deallocate dec \
    decimal declare default deferrable deferred delete dense_rank depth deref desc describe descriptor detach deterministic \
    diagnostics disconnect distinct do domain double drop dynamic dynamic_function each element else elseif end equals escape every \
    except exception exclude exclusive exec execute exists exit exp explain external extract fail false fetch file filter first \
    float floor following for foreign fortran found free freeze from full function fusion general generated geometry get glob \
    global go goto grant group grouping handler having hold host hour identified identity if ignore ilike immediate in increment \
    index indexed indicator initial initially inner inout input insensitive insert instead int integer intersect intersection \
    interval into is isnull isolation iterate join key language large last lateral leading leave left length less level like limit \
    list ln local localtime localtimestamp locator lock long loop lower map match max maxextents member merge message_length \
    message_octet_length message_text method min minus minute mod mode modifies modify module month more multiset mumps name names \
    national natural nchar nclob new next no noaudit nocompress none normalize not nothing notnull nowait null nullable nullif \
    nulls number numeric object octet_length of off offline offset old on online only open option or order ordinality others out \
    outer output over overlaps overlay pad parameter partial partition pascal path pctfree percent_rank percentile_cont \
    percentile_disc placing plan pli point position power pragma preceding precision prepare preserve primary prior privileges \
    procedure public query raise range rank raw read reads real recursive ref references referencing regr_avgx regr_avgy regr_count \
    regr_intercept regr_r2 regr_slope regr_sxx regr_sxy regr_syy reindex relative release rename repeat repeatable replace resignal \
    resource restrict result return returned_length returned_octet_length returned_sqlstate returning returns revoke right role \
    rollback rollup routine row row_count row_number rowid rownum rows savepoint scale schema schema_name scope scroll search \
    second section select sensitive sequence serializable server_name session session_user set sets share signal similar size \
    smallint some source space specific specifictype sql sqlexception sqlstate sqlwarning sqrt stacked start state statement static \
    status stddev_pop stddev_samp structure subclass_origin submultiset substring successful sum symmetric synonym sysdate \
    system_user table table_name tablesample temp temporary text than then ties time timestamp timezone_hour timezone_minute to \
    trailing transaction translate translation treat trigger trim true type uescape uid unbounded uncommitted under union unique \
    unknown unnamed unnest until update upper usage user using vacuum validate value values var_pop var_samp varchar variadic \
    varying verbose view virtual when whenever where while width_bucket window with within without work write xml year zone";

/// The longest topic name and table name that are not shortened, the latter in the names of keys
/// and indexes.
const MAX_TOPIC: usize = 17;
const MAX_TABLE: usize = 26;
const MAX_COLUMN: usize = 60;

/// Writes the XTF file at `src` as the GeoPackage `dst` in the layout of `ili2gpkg`, replaced only
/// on success. `models` are INTERLIS model files (`.ili`) or directories of them. The layout does
/// not yet hold objects, geometries (`epsg`) or the `T_ILI2DB_*` system tables, and covers only
/// classes with text attributes: anything else is an error.
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
pub fn import_interlis_ili2db(src: &str, dst: &str, epsg: Option<u32>, models: &[String]) -> Result<InterlisImport> {
    use crate::formats::VectorDriver;
    use std::io::Write;

    crate::formats::check_allowed(src, Some(crate::formats::Kind::Vector))?;
    check_request(epsg, models.is_empty())?;
    if crate::stream::same_dataset(src, dst, VectorDriver::GPKG) {
        return Err(Error::InvalidArgument("the source and the output are the same file".into()));
    }
    let catalog = Catalog::load(models)?;
    let (streams, index) = interlis::open_indexed(src)?;
    let (bytes, report) = schema(&catalog, &index.models, streams.is_empty())?;

    let target = std::path::Path::new(dst);
    let existing = std::fs::canonicalize(target).unwrap_or_else(|_| target.into());
    if crate::drivers::sqlite_edit::has_hot_journal(&existing)? {
        return Err(Error::Unsupported(format!("'{dst}' has a hot rollback journal; open it with SQLite to recover it first")));
    }
    crate::drivers::sqlite_edit::ensure_no_wal(&existing)?;
    crate::drivers::gtiff_update::replace_file(target, |file| Ok(file.write_all(&bytes)?))?;
    Ok(report)
}

/// [`import_interlis_ili2db`] in memory, as [`crate::import_interlis_gpkg_bytes`] takes its input.
pub fn import_interlis_ili2db_bytes(bytes: &[u8], epsg: Option<u32>, models: &[(String, Vec<u8>)]) -> Result<(Vec<u8>, InterlisImport)> {
    check_request(epsg, models.is_empty())?;
    crate::formats::check_allowed_bytes("upload.xtf", bytes, Some(crate::formats::Kind::Vector))?;
    let catalog = Catalog::from_files(models)?;
    let (layers, index) = interlis::read_indexed(bytes)?;
    schema(&catalog, &index.models, layers.is_empty())
}

fn check_request(epsg: Option<u32>, no_models: bool) -> Result<()> {
    if no_models {
        return Err(Error::InvalidArgument("the ili2db layout needs the INTERLIS models".into()));
    }
    match epsg {
        Some(_) => Err(unsupported("an EPSG code, as geometries are not written")),
        None => Ok(()),
    }
}

fn unsupported(what: impl std::fmt::Display) -> Error {
    Error::Unsupported(format!("ili2db layout: not supported yet: {what}"))
}

/// The GeoPackage of the tables of the model the file names, and what was written.
fn schema(catalog: &Catalog, header: &[String], empty: bool) -> Result<(Vec<u8>, InterlisImport)> {
    if !empty {
        return Err(unsupported("the objects of a file"));
    }
    let [name] = header else {
        return Err(unsupported("a file that does not name exactly one model"));
    };
    let model = catalog.model(name).ok_or_else(|| Error::InvalidArgument(format!("the model '{name}' was not given")))?;
    if model.imports.iter().any(|i| i.model != "INTERLIS") {
        return Err(unsupported("IMPORTS"));
    }
    if !model.domains.is_empty() || !model.classes.is_empty() {
        return Err(unsupported("domains, classes and structures outside a topic"));
    }
    if model.has_constraints {
        return Err(unsupported("CONSTRAINTS OF"));
    }
    let mut builder = Builder::new();
    let mut report = InterlisImport::default();
    for topic in &model.topics {
        check_topic(topic)?;
        for class in &topic.classes {
            add_table(&mut builder, topic, class)?;
            report.tables += 1;
        }
    }
    report.empty_tables = report.tables;
    Ok((builder.finish()?, report))
}

fn check_topic(topic: &Topic) -> Result<()> {
    let what = if topic.is_view_topic {
        "VIEW TOPIC"
    } else if topic.is_abstract || topic.extends.is_some() {
        "topic inheritance"
    } else if topic.has_oid {
        "OID AS"
    } else if topic.has_constraints {
        "CONSTRAINTS OF"
    } else if !topic.domains.is_empty() {
        "domains"
    } else if !topic.associations.is_empty() {
        "associations"
    } else {
        return Ok(());
    };
    Err(unsupported(format_args!("{what} (topic {})", topic.name)))
}

fn add_table(builder: &mut Builder, topic: &Topic, class: &Class) -> Result<()> {
    let of = &class.name;
    if class.is_structure || class.is_abstract || class.extended || class.extends.is_some() || class.has_oid {
        return Err(unsupported(format_args!("structures, inheritance and OID AS ({of})")));
    }
    if class.has_constraints {
        return Err(unsupported(format_args!("class constraints ({of})")));
    }
    let table = format!("{}_{of}", topic.name).to_ascii_lowercase();
    // `t_ili2db_` names the system tables of ili2gpkg.
    if ["gpkg_", "gpkgext_", "sqlite_", "rtree_", "t_ili2db_"].iter().any(|p| table.starts_with(p)) {
        return Err(unsupported(format_args!("the table name '{table}', which is reserved by GeoPackage, SQLite or ili2gpkg")));
    }
    if topic.name.len() > MAX_TOPIC || table.len() > MAX_TABLE || !is_plain(&table) {
        return Err(unsupported(format_args!("the table name '{table}', which would be shortened or changed")));
    }
    let mut columns: Vec<String> = Vec::new();
    let mut declarations = String::new();
    for attribute in &class.attributes {
        if attribute.transient {
            return Err(unsupported(format_args!("TRANSIENT attributes ({of}.{})", attribute.name)));
        }
        let column = attribute.name.to_ascii_lowercase();
        let taken = column == "t_id" || column == "t_basket" || columns.contains(&column);
        let reserved = RESERVED.split_ascii_whitespace().any(|w| w == column);
        if taken || reserved || column.len() > MAX_COLUMN || !is_plain(&column) {
            return Err(unsupported(format_args!("the column name '{column}' ({of}), which would be changed")));
        }
        let of = format!("{of}.{}", attribute.name);
        let length = match attribute.ty {
            _ if attribute.extended || attribute.only_mandatory => {
                return Err(unsupported(format_args!("an attribute that extends another ({of})")));
            }
            Type::String(length) => length.map(|n| format!("({n})")),
            Type::Named(_) => return Err(unsupported(format_args!("an attribute typed by a domain or a structure ({of})"))),
            _ => return Err(unsupported(format_args!("an attribute that is not TEXT or MTEXT ({of})"))),
        };
        let null = if attribute.mandatory { "NOT NULL" } else { "NULL" };
        declarations.push_str(&format!("\n  ,{column} TEXT{} {null}", length.unwrap_or_default()));
        columns.push(column);
    }
    let sql = format!(
        "CREATE TABLE {table} (\n  T_Id INTEGER NOT NULL PRIMARY KEY\n  ,T_basket INTEGER NOT NULL CONSTRAINT {table}_T_basket_fkey \
         REFERENCES T_ILI2DB_BASKET DEFERRABLE INITIALLY DEFERRED{declarations}\n)"
    );
    let index = format!("{table}_t_basket_idx");
    let index = Index { sql: format!("CREATE INDEX {index} ON {table} ( t_basket )"), name: index, table, columns: vec![1] };
    builder.add_declared_table(sql, index)
}

/// Whether a name can be written in a statement as it is.
fn is_plain(name: &str) -> bool {
    name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drivers::sqlite::Db;

    const EMPTY: &str = r#"<TRANSFER xmlns="http://www.interlis.ch/INTERLIS2.3"><HEADERSECTION VERSION="2.3" SENDER="s"><MODELS><MODEL NAME="M" VERSION="1" URI="u"/></MODELS></HEADERSECTION><DATASECTION><M.T BID="b"/></DATASECTION></TRANSFER>"#;

    fn import(topic: &str) -> Result<(Vec<u8>, InterlisImport)> {
        let ili = format!("INTERLIS 2.3; MODEL M (en) AT \"u\" VERSION \"1\" = TOPIC T = {topic} END T; END M.");
        import_interlis_ili2db_bytes(EMPTY.as_bytes(), None, &[("m.ili".into(), ili.into_bytes())])
    }

    #[test]
    fn ili2db_declares_the_table_of_a_text_class_as_ili2gpkg() {
        let (bytes, report) = import("CLASS C = Nota : MANDATORY TEXT*20; Largo : TEXT; M : MTEXT*300; END C;").unwrap();
        assert_eq!(report.tables, 1);
        // The statements `ili2gpkg` 5.3.1 writes for this class.
        let table = "CREATE TABLE t_c (\n  T_Id INTEGER NOT NULL PRIMARY KEY\n  ,T_basket INTEGER NOT NULL CONSTRAINT \
                     t_c_T_basket_fkey REFERENCES T_ILI2DB_BASKET DEFERRABLE INITIALLY DEFERRED\n  ,nota TEXT(20) NOT NULL\n  \
                     ,largo TEXT NULL\n  ,m TEXT(300) NULL\n)";
        let schema = Db::new(bytes).unwrap().schema().unwrap();
        let sql = |name: &str| schema.iter().find(|(_, n, ..)| n == name).map(|r| r.4.clone()).unwrap();
        assert_eq!(sql("t_c"), table);
        assert_eq!(sql("t_c_t_basket_idx"), "CREATE INDEX t_c_t_basket_idx ON t_c ( t_basket )");
    }

    #[test]
    fn ili2db_refuses_what_it_does_not_write() {
        for topic in [
            "CLASS C = n : 0 .. 9; END C;",
            "CLASS C = Name : TEXT; END C;",
            "CLASS C = C : TEXT; END C;",
            "CLASS C (ABSTRACT) = x : TEXT; END C;",
            "CLASS C = x (TRANSIENT) : TEXT := \"x\"; END C;",
            "CLASS C = x : TEXT; UNIQUE x; END C;",
            "CLASS K = x : TEXT; END K; CONSTRAINTS OF K = MANDATORY CONSTRAINT x == \"a\"; END;",
            "BASKET OID AS INTERLIS.UUIDOID; CLASS C = x : TEXT; END C;",
            "STRUCTURE S = x : TEXT; END S;",
            "DOMAIN D = TEXT*5;",
            "OID AS INTERLIS.UUIDOID; CLASS C = x : TEXT; END C;",
            "CLASS AVeryLongClassNameThatIsShortened = END AVeryLongClassNameThatIsShortened;",
        ] {
            let e = import(topic).err().unwrap().to_string();
            assert!(e.contains("not supported yet"), "{topic}: {e}");
        }
        for (attribute, why) in [
            ("x (EXTENDED) : TEXT", "extends another"),
            ("x : INTERLIS.XMLDate", "domain or a structure"),
            ("x : 0 .. 9", "not TEXT or MTEXT"),
        ] {
            let e = import(&format!("CLASS C = {attribute}; END C;")).err().unwrap().to_string();
            assert!(e.contains(why), "{attribute}: {e}");
        }
        // `NO OID` is not a constraint.
        assert_eq!(import("CLASS C = NO OID; x : TEXT; END C;").unwrap().1.tables, 1);
        // Reserved GeoPackage metadata table name.
        let reserved_gpkg =
            b"INTERLIS 2.3; MODEL M (en) AT \"u\" VERSION \"1\" = TOPIC Gpkg = CLASS Contents = END Contents; END Gpkg; END M.";
        let e = import_interlis_ili2db_bytes(EMPTY.as_bytes(), None, &[("m.ili".into(), reserved_gpkg.to_vec())]).err().unwrap();
        assert!(e.to_string().contains("reserved"), "{e}");
        let system = import("CLASS ILI2DB_BASKET = END ILI2DB_BASKET;").err().unwrap().to_string();
        assert!(system.contains("reserved"), "{system}");
        // VIEW TOPIC is rejected rather than silently dropping views.
        let view_topic = b"INTERLIS 2.3; MODEL M (en) AT \"u\" VERSION \"1\" = TOPIC T = CLASS C = x : TEXT; END C; END T; VIEW TOPIC Vt = VIEW V PROJECTION OF T.C; = ALL OF C; END V; END Vt; END M.";
        let e = import_interlis_ili2db_bytes(EMPTY.as_bytes(), None, &[("m.ili".into(), view_topic.to_vec())]).err().unwrap();
        assert!(e.to_string().contains("VIEW TOPIC"), "{e}");
        // Index name colliding with another class's table name.
        let index_collision = import("CLASS C = END C; CLASS C_t_basket_idx = END C_t_basket_idx;").err().unwrap();
        assert!(index_collision.to_string().contains("collides"), "{index_collision}");
        let ili = b"INTERLIS 2.3; MODEL M (en) AT \"u\" VERSION \"1\" = TOPIC T = CLASS C = END C; END T; END M.";
        let with_object = EMPTY.replace(r#"<M.T BID="b"/>"#, r#"<M.T BID="b"><M.T.C TID="1"/></M.T>"#);
        let e = import_interlis_ili2db_bytes(with_object.as_bytes(), None, &[("m.ili".into(), ili.to_vec())]).err().unwrap();
        assert!(e.to_string().contains("objects"), "{e}");
    }
}
