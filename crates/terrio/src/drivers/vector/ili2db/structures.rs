// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! How `ili2gpkg` 5.3.1 maps a structure, deduced from its output. A structure has a table like a class, with a `T_Seq`
//! column, and an attribute that has it as its type (alone, or in a `BAG` or a `LIST`) is no column of the class: the table of
//! the structure gets a column that refers to the table of the class. The cardinality changes nothing.

use std::collections::{BTreeSet, HashMap};

use super::associations::Key;
use super::foreign::{Foreign, Sub};
use super::inheritance::Plan;
use super::{Result, names, unsupported};
use crate::Error;
use crate::drivers::vector::ili::{Attribute, Catalog, Class, Model, Scope, Topic, Type};

/// The longest table, and the longest column, in the name of the column that refers to a class.
const MAX_TABLE: usize = 22;
const MAX_COLUMN: usize = 54;

/// The name an attribute has as its type, alone or in a `BAG` or a `LIST`.
fn named(attribute: &Attribute) -> Option<&String> {
    match &attribute.ty {
        Type::Named(name) => Some(name),
        Type::Collection(of) => match &**of {
            Type::Named(name) => Some(name),
            _ => None,
        },
        _ => None,
    }
}

/// Whether an attribute is a geometry column, however the model wraps it. The list inside the wrapper itself is a structure that
/// refers to it.
pub(super) fn is_geometry(catalog: &Catalog, at: Scope<'_>, attribute: &Attribute) -> bool {
    !matches!(attribute.ty, Type::Collection(_)) && matches!(catalog.geometry(at, &attribute.ty), Ok(Some(_)))
}

/// Whether an attribute is held by a structure that refers to the class: its type is a structure, alone or in a list, that is not
/// a geometry (the structures of ISO 19107 that wrap one are written, but the attribute is a geometry column).
pub(super) fn holds_structure(catalog: &Catalog, at: Scope<'_>, topic: &Topic, attribute: &Attribute) -> bool {
    !is_geometry(catalog, at, attribute)
        && (target(topic, &at.model.name, attribute).is_some()
            || outside_of(at.model, topic, attribute).is_some()
            || foreign(catalog, at, attribute).is_some()
            || catalog.structure_of(at, &attribute.ty).is_some())
}

/// The structure of the topic that an attribute has as its type, alone or in a `BAG` or a `LIST`.
pub(super) fn target(topic: &Topic, model: &str, attribute: &Attribute) -> Option<usize> {
    let name = named(attribute)?;
    // The classes outside a topic are those of a topic with no name, written plain or with the model.
    let local = if topic.name.is_empty() {
        name.strip_prefix(&format!("{model}.")).unwrap_or(name)
    } else {
        [format!("{model}.{}.", topic.name), format!("{}.", topic.name)].iter().find_map(|p| name.strip_prefix(p.as_str())).unwrap_or(name)
    };
    topic.classes.iter().position(|c| c.is_structure && c.name == local)
}

/// The structure outside a topic, of the model, that an attribute of a class of `topic` has as its type: its place among the
/// classes of the model. A structure of the topic with the same name hides it.
pub(super) fn outside_of(model: &Model, topic: &Topic, attribute: &Attribute) -> Option<usize> {
    if target(topic, &model.name, attribute).is_some() {
        return None;
    }
    let name = named(attribute)?;
    let local = name.strip_prefix(&format!("{}.", model.name)).unwrap_or(name);
    // A class of the topic with the same name, written plain, is the one the name stands for. A domain is not: `ili2gpkg` types
    // the attribute by the structure of the model.
    if local == name && topic.classes.iter().any(|c| c.name == local) {
        return None;
    }
    model.classes.iter().position(|c| c.is_structure && c.name == local)
}

/// The structure outside a topic, of another model, that an attribute has as its type: the model and its place among the
/// classes of that model. A class of the topic or of the model with the same name hides it.
pub(super) fn foreign(catalog: &Catalog, at: Scope<'_>, attribute: &Attribute) -> Option<(String, usize)> {
    let found = catalog.model_structure(at, named(attribute)?)?;
    if found.model.name == at.model.name {
        return None;
    }
    Some((found.model.name.clone(), found.model.classes.iter().position(|c| c.name == found.class.name)?))
}

/// The structures outside a topic of the models the main ones import, that the attributes of the main models use, alone or
/// through each other: (model, place among its classes), in the order of the catalog.
/// Refuses a structure of an imported model that uses a structure of a third model, and a structure of a main model used by
/// another main model, regardless of file or header order.
pub(super) fn used_foreign(catalog: &Catalog, mains: &[usize], foreign: &Foreign) -> Result<BTreeSet<(usize, usize)>> {
    let foreign_used = &foreign.used;
    let mut used = BTreeSet::new();
    // The last is whether the class is an abstract one of an imported model, whose attributes are columns of a main class.
    let mut work: Vec<(usize, Option<&Topic>, &Class, bool)> = Vec::new();
    for &m in mains {
        let model = &catalog.models[m];
        work.extend(model.classes.iter().map(|c| (m, None, c, false)));
        work.extend(model.topics.iter().flat_map(|t| t.classes.iter().map(move |c| (m, Some(t), c, false))));
    }
    for (&(m, ref topic_name), class_names) in foreign_used {
        if mains.contains(&m) {
            continue;
        }
        let Some(topic) = catalog.models[m].topics.iter().find(|t| t.name == *topic_name) else { continue };
        work.extend(topic.classes.iter().filter(|c| class_names.contains(&c.name)).map(|c| (m, Some(topic), c, false)));
    }
    for sub in foreign.subs.values().flatten().filter(|s| s.ancestor) {
        let (bm, bt) = sub.at;
        work.push((bm, Some(&catalog.models[bm].topics[bt]), &sub.class, true));
    }
    while let Some((m, topic, class, ancestor)) = work.pop() {
        let at = Scope { model: &catalog.models[m], topic };
        for attribute in class.attributes.iter().filter(|a| !a.transient && !a.extended) {
            let Some(found) = named(attribute).and_then(|n| catalog.model_structure(at, n)) else { continue };
            // A structure of the main model is no foreign one, but one of an imported model may hold it.
            if found.model.name == at.model.name && mains.contains(&m) {
                continue;
            }
            let Some(fm) = catalog.models.iter().position(|x| x.name == found.model.name) else { continue };
            if fm != m {
                // A class of an imported topic written whole holds structures of the models it imports (the geometries of ISO 19107).
                if !mains.contains(&m) && !ancestor && !(topic.is_some() && !mains.contains(&fm)) {
                    return Err(unsupported(if topic.is_some() {
                        format!("a class of an imported model that uses a structure of another model ({}.{})", class.name, attribute.name)
                    } else if mains.contains(&fm) {
                        "a structure of an imported model that uses a structure of a main model".to_owned()
                    } else {
                        "a structure of another model that uses a structure of a third".to_owned()
                    }));
                }
                if mains.contains(&fm) {
                    return Err(unsupported("a structure of a main model used by another main model"));
                }
            }
            let Some(c) = catalog.models[fm].classes.iter().position(|c| c.name == found.class.name) else { continue };
            if used.insert((fm, c)) {
                work.push((fm, None, &catalog.models[fm].classes[c], false));
            }
        }
    }
    Ok(used)
}

/// Output sinks for structure keys pointing to structures outside the current topic.
pub(super) struct ExternalKeys<'a> {
    pub outside: &'a mut [Vec<Key>],
    pub foreign: &'a mut HashMap<(String, usize), Vec<Key>>,
    /// The columns of the structures of the topics of other models, by model, topic and name of the structure.
    pub topics: &'a mut HashMap<(String, String, String), Vec<Key>>,
}

/// The classes of a topic that are its own, and those of other topics and models added after them.
pub(super) struct Classes<'a> {
    pub own: usize,
    pub subs: &'a [Sub],
    /// The table of each association that has one, by its place among those of the topic.
    pub associations: &'a [Option<String>],
}

/// For each structure table of the topic: the columns that refer to the tables of the classes that use it, in the order the
/// classes and their attributes are declared. `named` has the table of each class.
/// The columns of the structures outside a topic go to `external.outside`, by their place among the classes of the model; those of a
/// structure of another model go to `external.foreign`, by the model and the place.
pub(super) fn keys(
    catalog: &Catalog,
    scope: Scope<'_>,
    model: &Model,
    plan: &Plan,
    named: &[String],
    classes: Classes<'_>,
    external: &mut ExternalKeys<'_>,
) -> Result<Vec<Vec<Key>>> {
    let topic = scope.topic.expect("a topic");
    let Classes { own: own_classes, subs, associations } = classes;
    let n = topic.classes.len();
    let model_name = model.name.as_str();
    let mut keys: Vec<Vec<Key>> = (0..n).map(|_| Vec::new()).collect();
    check_cycles(topic, model_name, plan)?;
    // Appended subclasses from other topics/models cannot hold structure attributes (refused in `foreign::find`)
    // and belong to another topic's scope, so skip them here.
    for (i, class) in topic.classes.iter().enumerate().take(own_classes) {
        // A transient attribute is no column, and `ili2gpkg` writes no reference for it either.
        for attribute in class.attributes.iter().filter(|a| !a.transient && !a.extended && !is_geometry(catalog, scope, a)) {
            let local = target(topic, model_name, attribute);
            let other =
                if local.is_none() && outside_of(model, topic, attribute).is_none() { foreign(catalog, scope, attribute) } else { None };
            let Some(structure) = local.or_else(|| outside_of(model, topic, attribute)).or(other.as_ref().map(|f| f.1)) else {
                let Some(found) = catalog.structure_of(scope, &attribute.ty) else { continue };
                // A structure of a topic of another model is written by that topic, with the column that refers to this class.
                let Some(t) = found.topic else {
                    return Err(unsupported(format_args!(
                        "an attribute typed by a structure of another topic or model ({}.{})",
                        class.name, attribute.name
                    )));
                };
                for table in holders(plan, named, i) {
                    let key = column(&class.name, attribute, i, &table, model_name, &topic.name, false)?;
                    external.topics.entry((found.model.name.clone(), t.name.clone(), found.class.name.clone())).or_default().push(key);
                }
                continue;
            };
            let structures = if local.is_some() { plan.tables_holding(structure) } else { vec![structure] };
            for k in structures {
                for table in holders(plan, named, i) {
                    let key = column(&class.name, attribute, i, &table, model_name, &topic.name, false)?;
                    match &other {
                        _ if local.is_some() => keys[k].push(key),
                        Some(f) => external.foreign.entry(f.clone()).or_default().push(key),
                        None => external.outside[k].push(key),
                    }
                }
            }
        }
    }
    // The structures that the attributes of an association with a table have as their types.
    for (association, table) in topic.associations.iter().zip(associations) {
        let Some(table) = table else { continue };
        for attribute in association.attributes.iter().filter(|a| !a.transient && !a.extended && !is_geometry(catalog, scope, a)) {
            let Some(structure) = target(topic, model_name, attribute) else {
                if catalog.structure_of(scope, &attribute.ty).is_some() {
                    return Err(unsupported(format_args!(
                        "an attribute of an association typed by a structure of another topic or model ({}.{})",
                        association.name, attribute.name
                    )));
                }
                continue;
            };
            for k in plan.tables_holding(structure) {
                keys[k].push(column(&association.name, attribute, 0, table, model_name, &topic.name, false)?);
            }
        }
    }
    // An abstract class of another model has no table: each class that has its attributes gets a column in the table of the structure.
    for (k, sub) in subs.iter().enumerate() {
        let i = own_classes + k;
        let (bm, bt) = sub.at;
        let at = Scope { model: &catalog.models[bm], topic: Some(&catalog.models[bm].topics[bt]) };
        for attribute in sub.class.attributes.iter().filter(|a| !a.transient && !a.extended && !is_geometry(catalog, at, a)) {
            let Some(found) = catalog.structure_of(at, &attribute.ty) else { continue };
            for j in plan.tables_holding(i) {
                let table = names::shorten(&named[j], MAX_TABLE)?;
                let role = format!("{table}_{}", names::shorten(&attribute.name.to_ascii_lowercase(), MAX_COLUMN - table.len() - 1)?);
                let key = Key {
                    holder: i,
                    ili: format!("{}.{}", sub.class.name, attribute.name),
                    role,
                    target: named[j].clone(),
                    not_null: false,
                    last: true,
                    // The table of the base is written before the one of a structure of the topic that extends it.
                    first: !sub.ancestor
                        && plan.kinds[i] == super::inheritance::Kind::Super
                        && found.topic.is_some_and(|t| t.name != topic.name || found.model.name != model_name),
                };
                match found.topic {
                    Some(t) => {
                        external.topics.entry((found.model.name.clone(), t.name.clone(), found.class.name.clone())).or_default().push(key)
                    }
                    None => {
                        let place = found.model.classes.iter().position(|c| c.name == found.class.name).expect("a class of its model");
                        external.foreign.entry((found.model.name.clone(), place)).or_default().push(key);
                    }
                }
            }
        }
    }
    Ok(keys)
}

/// The names of the tables that hold the objects of a class: its own (a class that extends one of another topic has none here).
fn holders(plan: &Plan, named: &[String], class: usize) -> Vec<String> {
    plan.tables_holding(class).into_iter().map(|j| named[j].clone()).collect()
}

/// The column of the table of a structure that refers to the table `table` of the class `class`, by the attribute.
fn column(owner: &str, attribute: &Attribute, holder: usize, table: &str, model: &str, topic: &str, first: bool) -> Result<Key> {
    // The table is cut to 22 letters and the whole to 54, by the attribute.
    let table_cut = names::shorten(table, MAX_TABLE)?;
    let attr = names::shorten(&attribute.name.to_ascii_lowercase(), MAX_COLUMN - table_cut.len() - 1)?;
    Ok(Key {
        holder,
        ili: names::ili(model, topic, &format!("{owner}.{}", attribute.name)),
        role: format!("{table_cut}_{attr}"),
        target: table.to_owned(),
        not_null: false,
        last: true,
        first,
    })
}

/// `ili2c` refuses a structure that holds itself, through its attributes or those of the structures it extends.
fn check_cycles(topic: &Topic, model: &str, plan: &Plan) -> Result<()> {
    let classes: &[Class] = &topic.classes;
    let held = |s: usize| -> Vec<usize> {
        std::iter::successors(Some(s), |&c| plan.parents[c])
            .flat_map(|c| classes[c].attributes.iter().filter_map(|a| target(topic, model, a)))
            .collect()
    };
    for start in (0..classes.len()).filter(|&i| classes[i].is_structure) {
        let (mut seen, mut stack) = (vec![false; classes.len()], held(start));
        while let Some(s) = stack.pop() {
            if s == start {
                return Err(Error::InvalidData(format!("INTERLIS model: the structure {} holds itself", classes[start].name)));
            }
            if !std::mem::replace(&mut seen[s], true) {
                stack.extend(held(s));
            }
        }
    }
    Ok(())
}
