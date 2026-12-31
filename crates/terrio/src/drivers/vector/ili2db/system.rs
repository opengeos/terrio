// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! The database around the tables of the classes: the GeoPackage tables as `ili2gpkg` declares
//! them, its `T_ILI2DB_*` system tables with the rows that describe the mapping, and
//! `T_KEY_OBJECT`. The rows of a system table are in the order of the model, where `ili2gpkg`
//! writes them in no fixed order.

use super::super::geopackage::{now, now_ms};
use super::super::ili::EnumValues;
use super::super::sqlite::{Index, Table, Value, write_database_parts};
use super::tables::{BASKET_INDEX, BASKET_INDEX_NAME, Declared, GEOPACKAGE, SENDER, SETTINGS, SYSTEM};
use crate::Result;

/// The names and the authority codes of the reference systems `ili2gpkg` puts in every file, with
/// their definitions, from the EPSG dataset (see `NOTICE`).
const SPATIAL_REF_SYS: &str = include_str!("spatial_ref_sys.tsv");

/// The table of a class.
pub(super) struct ClassTable {
    pub name: String,
    /// The index of its `T_basket` column.
    pub index: String,
    pub sql: String,
    pub description: Option<String>,
    pub display_name: Option<String>,
    pub columns: Vec<Column>,
    /// With a `T_Type` column: the tables of the classes that share this one, itself included.
    pub types: Option<Vec<String>>,
    /// With a `T_Ili_Tid TEXT(36)` column from `OID AS INTERLIS.UUIDOID` in the topic.
    pub oid: bool,
    /// `tableKind`: `CLASS`, `ASSOCIATION` or `STRUCTURE`.
    pub kind: &'static str,
    /// The columns that refer to another table: the roles of an association, the associations embedded in a class, or the
    /// attributes that a structure is the type of.
    pub foreign_keys: Vec<ForeignKey>,
    /// The columns that come before `T_Id`.
    pub lead: usize,
    /// The columns, by position, of the constraints that SQLite gives an index to.
    pub autoindexes: Vec<Vec<usize>>,
    /// A table of a second geometry column, which a GeoPackage table cannot have.
    pub side: Option<Side>,
    /// The table that its `T_Id` refers to: the class above the abstract ones that have no table.
    pub base: Option<String>,
}

/// The table that holds a geometry column of a class beyond the first one, and refers to the table of the class.
pub(super) struct Side {
    /// The table of the class.
    pub parent: String,
    /// `Model.Topic.Class.attribute(Model.Topic.Root)`, the name of the table in `T_ILI2DB_CLASSNAME`.
    pub ili: String,
    /// The same with the code of the reference system: `Model.Topic.Class.attribute:code(Model.Topic.Root)`.
    pub trafo: String,
}

/// A column that refers to the table of another class.
pub(super) struct ForeignKey {
    /// The qualified name of the role, `Model.Topic.Association.role`.
    pub ili: String,
    pub column: String,
    pub target: String,
    pub index: String,
    /// The position of the column in its table.
    pub position: usize,
}

/// A class of a model, with the table it is named after (which an abstract class or a `superClass` does not have).
pub(super) struct Member {
    pub ili: String,
    pub name: String,
    pub parent: Option<String>,
    pub kind: &'static str,
}

/// The table of the values of an enumeration: a domain, or an attribute with an enumeration of its own.
pub(super) struct EnumTable {
    /// The qualified name in the model: that of the domain, or `Model.Topic.Class.attribute`.
    pub ili: String,
    pub name: String,
    pub values: EnumValues,
}

/// What a column holds.
pub(super) enum ColumnKind {
    /// `TEXT` or `MTEXT`.
    Text {
        multiline: bool,
    },
    /// A numeric type, with the short name of its unit.
    Numeric {
        unit: Option<String>,
    },
    /// The domain it is typed by: `INTERLIS.BOOLEAN` or a domain of the models.
    Boolean(String),
    Date,
    DateTime,
    Time,
    /// An attribute that extends one of a class above it, with the enumeration it narrows to: the column is that of the base,
    /// and only its domain for the tables of the extension is written.
    Extension(String),
    /// An enumeration, with the qualified name of the domain that defines it.
    Enumeration {
        domain: Option<String>,
        /// `ALL OF` a domain.
        tree: bool,
    },
    Geometry(GeometryColumn),
}

/// A geometry column, and what its metadata records.
#[derive(Clone)]
pub(super) struct GeometryColumn {
    /// The type of the column: `POINT`, `COMPOUNDCURVE` or `CURVEPOLYGON`.
    pub geom_type: &'static str,
    /// `COORD`, `POLYLINE`, `SURFACE` or `AREA`.
    pub type_kind: &'static str,
    /// The `min .. max` of each axis, as the model writes them: two or three.
    pub axes: Vec<(String, String)>,
    pub srid: u32,
}

impl GeometryColumn {
    /// The bounds of the first two axes, which are numbers: a box of `gpkg_contents`.
    fn bounds(&self) -> Vec<Value> {
        let number = |s: &str| s.parse::<f64>().map_or(Value::Null, Value::Real);
        vec![number(&self.axes[0].0), number(&self.axes[1].0), number(&self.axes[0].1), number(&self.axes[1].1)]
    }
}

/// Whether the file holds the `EPSG` reference system `code` (excluding the GeoPackage `NONE`
/// undefined placeholder rows `-1` and `0`).
pub(super) fn has_srs(code: u32) -> bool {
    SPATIAL_REF_SYS.lines().any(|line| {
        let mut fields = line.split('\t');
        fields.nth(1).and_then(|c| c.parse::<i64>().ok()) == Some(i64::from(code)) && fields.next() == Some("EPSG")
    })
}

/// A column of an attribute.
pub(super) struct Column {
    /// The name of the attribute.
    pub ili: String,
    /// The qualified name of the class that declares it (`Model.Topic.Class`).
    pub owner: String,
    /// The table of the `superClass` that declares it, if it does.
    pub subtype: Option<String>,
    /// The tables of the classes that have it, which each have a row of the domain of a boolean or an enumeration.
    pub tables: Vec<String>,
    pub name: String,
    pub kind: ColumnKind,
    pub display_name: Option<String>,
}

/// A model the tables come from, or that one of them imports.
pub(super) struct Source<'a> {
    pub name: &'a str,
    pub file_name: &'a str,
    pub content: &'a str,
}

/// The table of the values of `INTERLIS.BOOLEAN`.
const BOOLEAN_TABLE: &str = "aboolean";

const ENUM_SQL: &str = "(\n  itfCode INTEGER NOT NULL PRIMARY KEY\n  ,iliCode TEXT(1024) NOT NULL\n  ,seq INTEGER NULL\n  ,inactive BOOLEAN NOT NULL\n  ,dispName TEXT(250) NOT NULL\n  ,description TEXT NULL\n)";

/// A table of values, `itfCode` being the rowid; `rows` are (`iliCode`, `seq`, `dispName`, `description`).
fn enum_table(name: &str, rows: Vec<(String, Value, String, Value)>) -> Table {
    let rows = (0..).zip(rows).map(|(code, (ili, seq, display, description))| {
        (code, vec![Value::Null, Value::Text(ili), seq, Value::Int(0), Value::Text(display), description])
    });
    Table { name: name.into(), sql: format!("CREATE TABLE {name} {ENUM_SQL}"), rows: rows.collect(), autoindexes: Vec::new() }
}

fn boolean_table() -> Table {
    enum_table(
        BOOLEAN_TABLE,
        ["false", "true"].into_iter().zip(0..).map(|(n, i)| (n.into(), Value::Int(i), n.into(), Value::Null)).collect(),
    )
}

fn values_table(e: &EnumTable) -> Table {
    let rows = (0..).zip(&e.values.values).map(|(i, v)| {
        let seq = if e.values.ordered { Value::Int(i) } else { Value::Null };
        (
            v.path.clone(),
            seq,
            v.display_name.clone().unwrap_or_else(|| v.path.clone()),
            v.description.clone().map_or(Value::Null, Value::Text),
        )
    });
    enum_table(&e.name, rows.collect())
}

/// The names that the schema takes besides those of the classes.
pub(super) fn taken_names() -> impl Iterator<Item = String> {
    GEOPACKAGE.iter().chain(SYSTEM).map(|t| t.0.to_ascii_lowercase()).chain([BASKET_INDEX_NAME.to_ascii_lowercase(), BOOLEAN_TABLE.into()])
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
pub(super) fn database(
    sources: &[Source],
    classes: Vec<ClassTable>,
    members: Vec<Member>,
    enums: Vec<EnumTable>,
    epsg: Option<u32>,
) -> Result<Vec<u8>> {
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

    let boolean = classes.iter().flat_map(|c| &c.columns).any(|c| matches!(&c.kind, ColumnKind::Boolean(d) if d == "INTERLIS.BOOLEAN"));
    let geometry_of = |c: &ClassTable| {
        c.columns.iter().find_map(|column| match &column.kind {
            ColumnKind::Geometry(g) => Some((column.name.clone(), g.clone())),
            _ => None,
        })
    };
    let mut geometry_columns = Vec::new();
    let contents = classes
        .iter()
        .map(|c| (c.name.as_str(), c.description.as_deref(), geometry_of(c)))
        .chain(SYSTEM.iter().map(|t| (t.0, None, None)))
        .chain(boolean.then_some((BOOLEAN_TABLE, None, None)))
        .chain(enums.iter().map(|e| (e.name.as_str(), None, None)))
        .map(|(name, description, geometry)| {
            let kind = if geometry.is_some() { "features" } else { "attributes" };
            let mut row = vec![text(name), text(kind), text(name), description.map_or(Value::Null, text), text(changed.clone())];
            match geometry {
                Some((column, g)) => {
                    row.extend(g.bounds());
                    row.push(Value::Int(i64::from(g.srid)));
                    let z = i64::from(g.axes.len() == 3);
                    geometry_columns.push(vec![
                        text(name),
                        text(column),
                        text(g.geom_type),
                        Value::Int(i64::from(g.srid)),
                        Value::Int(z),
                        Value::Int(0),
                    ]);
                }
                None => row.resize(10, Value::Null),
            }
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
    for m in &members {
        inheritance.push(vec![text(m.ili.as_str()), m.parent.as_deref().map_or(Value::Null, text)]);
        trafo.push(vec![text(m.ili.as_str()), text("ch.ehi.ili2db.inheritance"), text(m.kind)]);
        class_names.push(vec![text(m.ili.as_str()), text(m.name.as_str())]);
    }
    for class in &classes {
        let table = class.name.as_str();
        if let Some(types) = &class.types {
            let list = types.iter().map(|t| format!("\"{t}\"")).collect::<Vec<_>>().join(",");
            column_props.push(vec![text(table), Value::Null, text("T_Type"), text("ch.ehi.ili2db.types"), text(format!("[{list}]"))]);
        }
        if class.oid {
            column_props.push(vec![text(table), Value::Null, text("T_Ili_Tid"), text("ch.ehi.ili2db.oidDomain"), text("INTERLIS.UUIDOID")]);
        }
        if let Some(side) = &class.side {
            class_names.push(vec![text(side.ili.as_str()), text(table)]);
            trafo.push(vec![text(side.trafo.as_str()), text("ch.ehi.ili2db.secondaryTable"), text(table)]);
            column_props.push(vec![text(table), Value::Null, text("T_Id"), text("ch.ehi.ili2db.foreignKey"), text(side.parent.as_str())]);
        } else if class.base.is_none() {
            table_props.push(vec![text(table), text("ch.ehi.ili2db.tableKind"), text(class.kind)]);
        }
        if let Some(base) = &class.base {
            column_props.push(vec![text(table), Value::Null, text("T_Id"), text("ch.ehi.ili2db.foreignKey"), text(base.as_str())]);
        }
        if let Some(name) = &class.display_name {
            table_props.push(vec![text(table), text("ch.ehi.ili2db.dispName"), text(name.as_str())]);
        }
        for key in &class.foreign_keys {
            attribute_names.push(vec![text(key.ili.as_str()), text(key.column.as_str()), text(table), text(key.target.as_str())]);
            column_props.push(vec![
                text(table),
                Value::Null,
                text(key.column.as_str()),
                text("ch.ehi.ili2db.foreignKey"),
                text(key.target.as_str()),
            ]);
        }
        for column in &class.columns {
            if !matches!(column.kind, ColumnKind::Extension(_)) {
                attribute_names.push(vec![
                    text(format!("{}.{}", column.owner, column.ili)),
                    text(column.name.as_str()),
                    text(table),
                    Value::Null,
                ]);
            }
            let own = column.subtype.as_deref().map_or(Value::Null, text);
            // `None` is the subtype of the column: that of the `superClass` that declares it, if it does.
            let mut prop = |subtype: Option<&str>, tag: &str, setting: &str| {
                column_props.push(vec![
                    text(table),
                    subtype.map_or(own.clone(), text),
                    text(column.name.as_str()),
                    text(format!("ch.ehi.ili2db.{tag}")),
                    text(setting),
                ]);
            };
            match &column.kind {
                ColumnKind::Text { multiline } => {
                    let kind = if *multiline { "MTEXT" } else { "TEXT" };
                    if *multiline {
                        prop(None, "textKind", kind);
                    }
                    prop(None, "typeKind", kind);
                }
                ColumnKind::Numeric { unit } => {
                    prop(None, "typeKind", "NUMERIC");
                    if let Some(unit) = unit {
                        prop(None, "unit", unit);
                    }
                }
                ColumnKind::Boolean(domain) => {
                    prop(None, "typeKind", "BOOLEAN");
                    // The subtype is the table of each class that has the column, as `ili2gpkg` writes it.
                    for t in &column.tables {
                        prop(Some(t), "enumDomain", domain);
                    }
                }
                ColumnKind::Geometry(g) => {
                    prop(None, "coordDimension", &g.axes.len().to_string());
                    for (i, (min, max)) in g.axes.iter().enumerate() {
                        prop(None, &format!("c{}Min", i + 1), min);
                        prop(None, &format!("c{}Max", i + 1), max);
                    }
                    prop(None, "geomType", g.geom_type);
                    prop(None, "typeKind", g.type_kind);
                    prop(None, "srid", &g.srid.to_string());
                }
                ColumnKind::Extension(domain) => {
                    for t in &column.tables {
                        prop(Some(t), "enumDomain", domain);
                    }
                    continue;
                }
                ColumnKind::Date => prop(None, "typeKind", "DATE"),
                ColumnKind::DateTime => prop(None, "typeKind", "DATETIME"),
                ColumnKind::Time => prop(None, "typeKind", "TIMEOFDAY"),
                ColumnKind::Enumeration { domain, tree } => {
                    if let Some(domain) = domain.as_ref().filter(|_| !tree) {
                        for t in &column.tables {
                            prop(Some(t), "enumDomain", domain);
                        }
                    }
                    prop(None, "typeKind", if *tree { "ENUMTREE" } else { "ENUM" });
                }
            }
            if let Some(name) = &column.display_name {
                prop(None, "dispName", name);
            }
        }
    }
    if boolean {
        class_names.push(vec![text("INTERLIS.BOOLEAN"), text(BOOLEAN_TABLE)]);
        table_props.push(vec![text(BOOLEAN_TABLE), text("ch.ehi.ili2db.tableKind"), text("ENUM")]);
    }
    for e in &enums {
        class_names.push(vec![text(e.ili.as_str()), text(e.name.as_str())]);
        table_props.push(vec![text(e.name.as_str()), text("ch.ehi.ili2db.tableKind"), text("ENUM")]);
    }
    let settings = SETTINGS
        .iter()
        .map(|&(tag, value)| {
            let value = if tag == SENDER { format!("terrio-{}", env!("CARGO_PKG_VERSION")) } else { value.to_string() };
            vec![text(tag), text(value)]
        })
        // `ili2gpkg` records the code it was given for the reference system of the geometries.
        .chain(epsg.map(|code| vec![text("ch.ehi.ili2db.defaultSrsCode"), text(code.to_string())]))
        .collect();
    // `importDate` is an integer (epoch milliseconds), as ili2gpkg 5.3.1 stores it, unlike the ISO
    // text of `gpkg_contents.last_change`.
    let at = now_ms();
    let model: Vec<_> =
        sources.iter().map(|s| vec![text(s.file_name), text("2.3"), text(s.name), text(s.content), Value::Int(at)]).collect();

    // One entry per table: a different count does not compile.
    let gpkg_rows: [_; GEOPACKAGE.len()] = [srs, numbered(contents), numbered(geometry_columns), numbered(extensions), vec![], vec![]];
    let system_rows: [_; SYSTEM.len()] =
        [vec![], vec![], inheritance, settings, trafo, model, class_names, attribute_names, column_props, table_props, vec![]];
    let mut tables: Vec<Table> = GEOPACKAGE.iter().zip(gpkg_rows).map(|(t, rows)| declared(t, rows)).collect();
    let mut indexes = Vec::new();
    for class in classes {
        let index = class.index;
        let sql = format!("CREATE INDEX {index} ON {} ( t_basket )", class.name);
        indexes.push(Index { name: index, table: class.name.clone(), sql, columns: vec![1 + class.lead] });
        for key in class.foreign_keys {
            let sql = format!("CREATE INDEX {} ON {} ( {} )", key.index, class.name, key.column);
            indexes.push(Index { name: key.index, table: class.name.clone(), sql, columns: vec![key.position] });
        }
        tables.push(Table { name: class.name, sql: class.sql, rows: Vec::new(), autoindexes: class.autoindexes });
    }
    indexes.push(Index { name: BASKET_INDEX_NAME.into(), table: "T_ILI2DB_BASKET".into(), sql: BASKET_INDEX.into(), columns: vec![1] });
    let mut system: Vec<Table> = SYSTEM.iter().zip(system_rows).map(|(t, rows)| declared(t, numbered(rows))).collect();
    // `ili2gpkg` creates them after `T_ILI2DB_MODEL`, in no fixed order; here by name.
    let mut values: Vec<Table> = enums.iter().map(values_table).chain(boolean.then(boolean_table)).collect();
    values.sort_by_key(|t| t.name.to_ascii_lowercase());
    let at = system.iter().position(|t| t.name == "T_ILI2DB_MODEL").map_or(system.len(), |i| i + 1);
    system.splice(at..at, values);
    tables.extend(system);
    // As `ili2gpkg`: the application id `GP10` and no user version.
    let (first, rest) = write_database_parts(&tables, &[], &indexes, &[], 0, 0x4750_3130, 2)?;
    Ok([first, rest].concat())
}
