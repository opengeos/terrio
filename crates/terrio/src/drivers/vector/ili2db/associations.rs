// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! How `ili2gpkg` 5.3.1 maps an association, deduced from its output. An association with two roles and
//! no attributes where one role admits a single object is *embedded*: a column of the table of the class
//! on the other side refers to the class of the role, and the association has no table. Any other
//! association has a table of its own with one column per role, `NOT NULL`, and its attributes; when it
//! has attributes and one role admits several objects, that role's column is `UNIQUE`.

use std::collections::{HashMap, HashSet};

use super::foreign::Foreign;
use super::inheritance::Plan;
use super::system::{ClassTable, Column, ColumnKind, ForeignKey};
use super::{Result, TakenNames, column_name, column_type, names, unsupported};
use crate::Error;
use crate::drivers::vector::ili::{Association, Catalog, Model, Role, Scope, Topic, Type};

/// Where the next thing declared in a topic goes: `ili2gpkg` writes the tables in the order the classes and
/// the associations are declared.
#[derive(Clone, Copy)]
pub(super) enum Step {
    Class(usize),
    Association(usize),
}

pub(super) fn declared(topic: &Topic) -> Vec<Step> {
    let mut steps = Vec::new();
    for at in 0..=topic.classes.len() {
        steps.extend(
            (0..topic.associations.len()).filter(|&j| topic.associations[j].after.min(topic.classes.len()) == at).map(Step::Association),
        );
        if at < topic.classes.len() {
            steps.push(Step::Class(at));
        }
    }
    steps
}

/// What an association becomes.
pub(super) enum Place {
    /// `EXTENDS` an embedded association and adds nothing: it is a row of the class names, no more.
    Extension { base: String },
    /// A column in the table of the class on the other side.
    Embedded,
    /// A table of its own, whose roles refer to `targets`, the tables of each role: several when the class is abstract and has none
    /// (a column for each, none of them required); `unique` is the role whose column is `UNIQUE`.
    Own { targets: Vec<Vec<String>>, unique: Option<usize> },
}

/// A column that an embedded association adds to a table.
#[derive(Clone)]
pub(super) struct Key {
    /// The class of the topic whose attributes the column follows.
    pub holder: usize,
    /// `Model.Topic.Association.role`.
    pub ili: String,
    pub role: String,
    pub target: String,
    pub not_null: bool,
    /// A column of a structure that follows all its attributes, and not those of one class.
    pub last: bool,
    /// A column that goes before `T_Id`: the table of a class of an earlier model that holds the structure writes it first.
    pub first: bool,
}

/// The associations of a topic: what each becomes, and the columns they add to the tables of the classes.
pub(super) struct Layout {
    pub places: Vec<Place>,
    /// By class of the topic: the columns embedded in its table.
    pub keys: Vec<Vec<Key>>,
    /// The columns that the table of a class of another topic or model gets, by the name of that class (`Model.Topic.Class`).
    pub cross: Vec<(String, Key)>,
}

/// The class and the topic (as positions in the model) that a role points to.
fn resolve(model: &Model, at: usize, target: &str) -> Result<(usize, usize)> {
    let parts: Vec<&str> = target.split('.').collect();
    let (topic, class) = match parts.as_slice() {
        [class] => (model.topics[at].name.as_str(), *class),
        [topic, class] => (*topic, *class),
        [m, topic, class] if *m == model.name => (*topic, *class),
        _ => return Err(unsupported(format_args!("a role that points to a class outside the topics of its model ({target})"))),
    };
    let found = model.topics.iter().position(|t| t.name == topic).and_then(|t| {
        let c = model.topics[t].classes.iter().position(|c| c.name == class)?;
        Some((t, c))
    });
    found.ok_or_else(|| unsupported(format_args!("a role that points to a class outside the topics of its model ({target})")))
}

/// The single class a role points to.
fn target_of(model: &Model, at: usize, role: &Role) -> Result<(usize, usize)> {
    match role.targets.as_slice() {
        [one] => resolve(model, at, one),
        _ => Err(unsupported(format_args!("a role that points to no class or to several ({})", role.name))),
    }
}

/// The table of the class of another model that a role points to.
fn other<'a>(model: &Model, at: usize, association: &Association, role: &Role, outside: &'a Foreign) -> Option<&'a str> {
    let key = (model.name.clone(), model.topics[at].name.clone(), association.name.clone(), role.name.clone());
    outside.roles.get(&key).map(|b| b.table.as_str())
}

/// By topic and class: whether a role of an association points to it.
pub(super) fn referenced(model: &Model, outside: &Foreign) -> Result<Vec<Vec<bool>>> {
    let mut out: Vec<Vec<bool>> = model.topics.iter().map(|t| vec![false; t.classes.len()]).collect();
    for (t, topic) in model.topics.iter().enumerate() {
        for association in topic.associations.iter().filter(|a| a.extends.is_none()) {
            // The class that holds an embedded column is not referred to, the other one is.
            let holder = embedded_in(model, t, association, outside).map(|(holder, _)| holder);
            for role in association.roles.iter().enumerate().filter(|(n, _)| Some(*n) != holder).map(|(_, r)| r) {
                if other(model, t, association, role, outside).is_some() {
                    continue;
                }
                let (tt, c) = target_of(model, t, role)?;
                out[tt][c] = true;
            }
        }
    }
    Ok(out)
}

/// The name in `topic` of an association or class, written plain or qualified.
fn local_name<'a>(model: &str, topic: &str, name: &'a str) -> &'a str {
    [format!("{model}.{topic}."), format!("{topic}.")].iter().find_map(|p| name.strip_prefix(p.as_str())).unwrap_or(name)
}

fn many(role: &Role) -> bool {
    role.max.is_none_or(|m| m > 1)
}

/// For an association that is embedded: the position of the role whose class holds the column, and of the role that names it
/// and gives the class it refers to. With two roles and no attributes, the class of the role that admits several holds it; if
/// neither does, the class of the second.
fn embedding(association: &Association) -> Option<(usize, usize)> {
    let [first, second] = association.roles.as_slice() else { return None };
    match (many(first), many(second)) {
        _ if !association.attributes.is_empty() => None,
        (true, true) => None,
        (true, false) => Some((0, 1)),
        _ => Some((1, 0)),
    }
}

/// For an association that is embedded in this model (a column cannot go into a table of another model, so
/// `ili2gpkg` writes a table for the association when the holder is foreign): the holder and naming roles.
fn embedded_in(model: &Model, at: usize, association: &Association, outside: &Foreign) -> Option<(usize, usize)> {
    embedding(association).filter(|&(holder, _)| other(model, at, association, &association.roles[holder], outside).is_none())
}

/// What each association of the topic at `at` becomes. `roots` has, for each topic up to this one, the table that holds
/// the objects of each class (none for an abstract class without a table).
pub(super) fn layout(model: &Model, at: usize, plan: &Plan, roots: &[Vec<Option<String>>], outside: &Foreign) -> Result<Layout> {
    let topic = &model.topics[at];
    let mut places = Vec::new();
    let mut cross = Vec::new();
    let mut keys: Vec<Vec<Key>> = topic.classes.iter().map(|_| Vec::new()).collect();
    // By class (topic and position): the names that its roles and attributes take.
    let mut taken: HashMap<(usize, usize), Vec<String>> = HashMap::new();
    for association in &topic.associations {
        let name = &association.name;
        if association.has_oid || association.extended {
            return Err(unsupported(format_args!("an association with OID AS or EXTENDED ({name})")));
        }
        if let Some(base) = &association.extends {
            // `ili2gpkg` writes the same thing as for the association it extends, which was only seen when that one is embedded.
            let base = local_name(&model.name, &topic.name, base);
            let embedded = topic
                .associations
                .iter()
                .find(|a| a.name == base)
                .is_some_and(|b| !b.has_oid && !b.extended && b.extends.is_none() && embedded_in(model, at, b, outside).is_some());
            if !(association.roles.is_empty() && association.attributes.is_empty() && embedded) {
                return Err(unsupported(format_args!(
                    "an association that extends another and adds something, or extends one with a table ({name})"
                )));
            }
            places.push(Place::Extension { base: format!("{}.{}.{base}", model.name, topic.name) });
            continue;
        }
        check_roles(model, at, plan, association, outside, &mut taken)?;
        if association.roles.len() > 2 && !association.attributes.is_empty() {
            return Err(unsupported(format_args!("an association of more than two roles with attributes ({name})")));
        }
        if association.roles.iter().any(|r| r.ordered) {
            return Err(unsupported(format_args!("a role that is ORDERED ({name})")));
        }
        let Some((holder, naming)) = embedded_in(model, at, association, outside) else {
            places.push(own(model, at, plan, association, roots, outside)?);
            continue;
        };
        let (holder, naming) = (&association.roles[holder], &association.roles[naming]);
        // The class that holds the column, and the role that names it and gives the class it refers to.
        let (holder_topic, holder_class) = target_of(model, at, holder)?;
        if holder_topic != at {
            return Err(unsupported(format_args!("an association that is embedded in a class of another topic ({name})")));
        }
        let target = match other(model, at, association, naming, outside) {
            Some(table) => Some(table.to_owned()),
            None => {
                let (ref_topic, ref_class) = target_of(model, at, naming)?;
                roots.get(ref_topic).and_then(|t| t[ref_class].clone())
            }
        };
        let target = target
            .ok_or_else(|| unsupported(format_args!("a role that points to a class of a topic that comes later ({})", naming.name)))?;
        // The tables that have the classes: that of the class, or those of the classes under an abstract one.
        let tables = plan.tables_holding(holder_class);
        if tables.is_empty() {
            // A class that extends one of another topic or model has the table of its base, which that topic writes.
            let Some((base, _)) = &plan.foreign[holder_class] else {
                return Err(unsupported(format_args!("an association that is embedded in a class with no table ({name})")));
            };
            cross.push((
                base.clone(),
                Key {
                    holder: holder_class,
                    ili: format!("{}.{}.{name}.{}", model.name, topic.name, naming.name),
                    role: naming.name.clone(),
                    target: target.clone(),
                    not_null: false,
                    last: true,
                    first: false,
                },
            ));
            places.push(Place::Embedded);
            continue;
        }
        for j in tables {
            keys[j].push(Key {
                holder: holder_class,
                ili: format!("{}.{}.{name}.{}", model.name, topic.name, naming.name),
                role: naming.name.clone(),
                target: target.clone(),
                not_null: naming.min >= 1 && j == holder_class,
                last: false,
                first: false,
            });
        }
        places.push(Place::Embedded);
    }
    // `ili2gpkg` writes the columns of the embedded associations of a class in the order of the names of their roles, by byte.
    keys.iter_mut().for_each(|k| k.sort_by(|a, b| a.role.cmp(&b.role)));
    Ok(Layout { places, keys, cross })
}

/// An association that has a table of its own.
fn own(
    model: &Model,
    at: usize,
    plan: &Plan,
    association: &Association,
    roots: &[Vec<Option<String>>],
    outside: &Foreign,
) -> Result<Place> {
    if association.roles.len() < 2 {
        return Err(unsupported(format_args!("an association of less than two roles ({})", association.name)));
    }
    if association.roles.iter().any(|r| r.ordered) {
        return Err(unsupported(format_args!("a role that is ORDERED ({})", association.name)));
    }
    let mut targets = Vec::new();
    for role in &association.roles {
        if let Some(table) = other(model, at, association, role, outside) {
            targets.push(vec![table.to_owned()]);
            continue;
        }
        let (t, c) = target_of(model, at, role)?;
        let mut tables: Vec<String> = roots.get(t).and_then(|r| r[c].clone()).into_iter().collect();
        // An abstract class with no table: the tables of the classes under it.
        if tables.is_empty() && t == at {
            tables = plan.tables_holding(c).into_iter().filter_map(|j| roots[at][j].clone()).collect();
        }
        if tables.is_empty() {
            return Err(unsupported(format_args!("a role that points to a class of a topic that comes later ({})", role.name)));
        }
        targets.push(tables);
    }
    let unique = match association.roles.as_slice() {
        [first, second] if !association.attributes.is_empty() && many(first) != many(second) => {
            let n = if many(first) { 0 } else { 1 };
            // `ili2gpkg` writes it only when the class of that role is in the topic of the association.
            let local = other(model, at, association, &association.roles[n], outside).is_none()
                && target_of(model, at, &association.roles[n]).is_ok_and(|(t, _)| t == at);
            local.then_some(n)
        }
        _ => None,
    };
    Ok(Place::Own { targets, unique })
}

/// The table of an association that has one: a column for each role, then its attributes.
pub(super) fn table(
    catalog: &Catalog,
    at: Scope<'_>,
    association: &Association,
    place: &Place,
    table: String,
    interlis_unqualified: bool,
    used: &mut TakenNames,
) -> Result<ClassTable> {
    let Place::Own { targets, unique } = place else { unreachable!("a table of an association that has one") };
    let (model, topic) = (at.model.name.as_str(), at.topic.expect("an association of a topic").name.as_str());
    let key = names::key_table(&table)?;
    let (fkey, index) = (
        names::first_free(&format!("{key}_T_basket_fkey"), &mut used.keys),
        names::first_free(&format!("{key}_t_basket_idx"), &mut used.indexes),
    );
    let mut seen: HashSet<String> = ["t_id".into(), "t_basket".into()].into();
    let mut declarations = String::new();
    let mut foreign_keys = Vec::new();
    let mut unique_columns = Vec::new();
    // After `T_Id` and `T_basket`.
    let mut position = 2;
    for (n, (role, tables)) in association.roles.iter().zip(targets).enumerate() {
        for target in tables {
            let many = tables.len() > 1;
            let wanted = if many { format!("{}_{target}", role.name) } else { role.name.clone() };
            let column = column_name(&wanted, &association.name, &mut seen, false)?;
            let (constraint, role_index) = (
                names::first_free(&format!("{key}_{}_fkey", names::key_table(&column)?), &mut used.keys),
                names::first_free(&format!("{key}_{}_idx", names::key_table(&column)?), &mut used.indexes),
            );
            let null = if many { "NULL" } else { "NOT NULL" };
            declarations.push_str(&format!(
                "\n  ,{column} INTEGER {null} CONSTRAINT {constraint} REFERENCES {target} DEFERRABLE INITIALLY DEFERRED"
            ));
            if *unique == Some(n) {
                unique_columns.push((column.clone(), position));
            }
            foreign_keys.push(ForeignKey {
                ili: format!("{model}.{topic}.{}.{}", association.name, role.name),
                column,
                target: target.clone(),
                index: role_index,
                position,
            });
            position += 1;
        }
    }
    let mut columns = Vec::new();
    for attribute in &association.attributes {
        let path = format!("{}.{}", association.name, attribute.name);
        if attribute.extended || attribute.only_mandatory || attribute.transient {
            return Err(unsupported(format_args!("an attribute of an association that is transient or extends another ({path})")));
        }
        // A structure is a column of its own table, which refers to this one.
        if catalog.structure_of(at, &attribute.ty).is_some() && !super::structures::is_geometry(catalog, at, attribute) {
            continue;
        }
        let column = column_name(&attribute.name, &association.name, &mut seen, false)?;
        let mut mandatory = false;
        let (sql_type, kind) = column_type(catalog, at, attribute, &path, interlis_unqualified, &mut mandatory)?;
        if mandatory
            || matches!(kind, ColumnKind::Boolean(_) | ColumnKind::Enumeration { .. })
            || matches!(attribute.ty, Type::Enumeration(_))
        {
            return Err(unsupported(format_args!("a boolean or an enumeration in an association ({path})")));
        }
        declarations.push_str(&format!("\n  ,{column} {sql_type} {}", if attribute.mandatory { "NOT NULL" } else { "NULL" }));
        columns.push(Column {
            ili: attribute.name.clone(),
            owner: format!("{model}.{topic}.{}", association.name),
            subtype: None,
            tables: vec![table.clone()],
            name: column,
            kind,
            display_name: attribute.display_name.clone(),
        });
    }
    let mut autoindexes = Vec::new();
    for (column, position) in unique_columns {
        let constraint = names::first_free(&format!("{key}_{}_key", names::key_table(&column)?), &mut used.keys);
        declarations.push_str(&format!("\n  ,CONSTRAINT {constraint} UNIQUE ({column})"));
        autoindexes.push(vec![position]);
    }
    let sql = format!(
        "CREATE TABLE {table} (\n  T_Id INTEGER NOT NULL PRIMARY KEY\n  ,T_basket INTEGER NOT NULL CONSTRAINT {fkey} \
         REFERENCES T_ILI2DB_BASKET DEFERRABLE INITIALLY DEFERRED{declarations}\n)"
    );
    Ok(ClassTable {
        name: table,
        index,
        sql,
        description: None,
        display_name: None,
        columns,
        types: None,
        oid: false,
        kind: "ASSOCIATION",
        foreign_keys,
        lead: 0,
        autoindexes,
        side: None,
        base: None,
    })
}

/// The errors of the model that `ili2c` finds in the roles and attributes of an association: a name that repeats in the
/// association, a reversed cardinality, a role named like an attribute or role of an opposing class (or of its ancestors or
/// descendants), and a role to another topic that is not `EXTERNAL`.
fn check_roles(
    model: &Model,
    at: usize,
    plan: &Plan,
    association: &Association,
    outside: &Foreign,
    taken: &mut HashMap<(usize, usize), Vec<String>>,
) -> Result<()> {
    let invalid = |m: String| Error::InvalidData(format!("INTERLIS model: association {}: {m}", association.name));
    for (n, role) in association.roles.iter().enumerate() {
        if association.roles[..n].iter().any(|r| r.name == role.name) {
            return Err(invalid(format!("there can not be a role {} twice", role.name)));
        }
        if let Some(max) = role.max
            && max < role.min
        {
            return Err(invalid(format!("the role {} has cardinality {}..{max}", role.name, role.min)));
        }
        if other(model, at, association, role, outside).is_some() {
            if !role.external {
                return Err(invalid(format!("the role {} points to another model and has to be EXTERNAL", role.name)));
            }
            continue;
        }
        let (t, c) = target_of(model, at, role)?;
        if model.topics[t].classes[c].is_structure {
            return Err(invalid(format!("the role {} points to the structure {}", role.name, model.topics[t].classes[c].name)));
        }
        if t != at && !role.external {
            return Err(invalid(format!("the role {} points to another topic and has to be EXTERNAL", role.name)));
        }
    }
    for (n, attribute) in association.attributes.iter().enumerate() {
        if association.attributes[..n].iter().any(|a| a.name == attribute.name) {
            return Err(invalid(format!("defines the attribute {} twice", attribute.name)));
        }
        if association.roles.iter().any(|r| r.name == attribute.name) {
            return Err(invalid(format!("the attribute {} is already a role", attribute.name)));
        }
    }
    for (n, role) in association.roles.iter().enumerate() {
        if other(model, at, association, role, outside).is_some() {
            continue;
        }
        let (t, c) = target_of(model, at, role)?;
        // `ili2c` checks role-name clashes only on target classes in the association's own topic.
        if t != at {
            continue;
        }
        let class = &model.topics[t].classes[c];
        // The attributes and roles of the class, its ancestors and its descendants.
        let related: Vec<usize> = (0..model.topics[t].classes.len()).filter(|&k| plan.descends(c, k) || plan.descends(k, c)).collect();
        for other in association.roles.iter().enumerate().filter(|(m, _)| *m != n).map(|(_, r)| r) {
            let clash = related.iter().any(|&k| {
                model.topics[t].classes[k].attributes.iter().any(|a| a.name == other.name)
                    || taken.get(&(t, k)).is_some_and(|names| names.contains(&other.name))
            });
            if clash {
                return Err(invalid(format!("the role {} is already an attribute or role of {}", other.name, class.name)));
            }
        }
    }
    for (n, role) in association.roles.iter().enumerate() {
        if other(model, at, association, role, outside).is_some() {
            continue;
        }
        let (t, c) = target_of(model, at, role)?;
        if t != at {
            continue;
        }
        for other in association.roles.iter().enumerate().filter(|(m, _)| *m != n).map(|(_, r)| r) {
            taken.entry((t, c)).or_default().push(other.name.clone());
        }
    }
    Ok(())
}
