// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! A class that extends a class of another topic or model. As in a topic (`smart1`), it has no table: its attributes are
//! columns of the table of the concrete class it extends, which is written because the class uses it. The table of the
//! base is written in the pass of the topic of the base, which takes the classes that extend it as if they were its own.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use super::{Result, names, unsupported};
use crate::Error;
use crate::drivers::vector::ili::{Catalog, Class, ClassRef, Kind, Scope, Type};

/// A class that has the table of the class it extends.
pub(super) struct Sub {
    /// The class, named `Model.Topic.Class` so it cannot be mistaken for one of the topic of the base, and extending that
    /// base (or the class above it, named the same way).
    pub class: Class,
    /// Its model and topic, as places in the catalog.
    pub at: (usize, usize),
    /// The table name its declaring topic gives it (used in metadata, though it shares the base table).
    pub table: String,
    /// An abstract class of another topic or model above a class of the topic that holds it: it has no table, and the topic
    /// that holds it writes its rows in the system tables.
    pub ancestor: bool,
}

/// The base of a class that extends one of another topic or model.
pub(super) struct Base {
    /// `Model.Topic.Class`.
    pub ili: String,
    /// The table of the base.
    pub table: String,
}

#[derive(Default)]
pub(super) struct Foreign {
    /// By model, topic and name of the class that extends: its base.
    pub bases: HashMap<(usize, String, String), Base>,
    /// By model and topic of the base: the classes that extend it, directly or through another.
    pub subs: BTreeMap<(usize, String), Vec<Sub>>,
    /// By model name and the names of topic, association and role: the class of another model that the role points to.
    pub roles: HashMap<(String, String, String, String), Base>,
    /// By model and topic of the base: the base classes that are used.
    pub used: BTreeMap<(usize, String), BTreeSet<String>>,
    /// The topics of other models that a main topic depends on or extends: `ili2gpkg` writes all their tables, used or not.
    pub whole: BTreeSet<(usize, String)>,
    /// By model, topic and name of a class that extends an abstract class of another topic or model: the name of that class
    /// as the topic that holds it calls it (`Model.Topic.Class`).
    pub renamed: HashMap<(usize, String, String), String>,
}

impl Foreign {
    /// The bases of the classes of a topic, by the name of the class that extends.
    pub(super) fn of_topic(&self, model: usize, topic: &str) -> HashMap<String, &Base> {
        self.bases.iter().filter(|((m, t, _), _)| *m == model && t == topic).map(|((_, _, c), b)| (c.clone(), b)).collect()
    }

    /// The models that have a base class that is used.
    pub(super) fn models(&self) -> BTreeSet<usize> {
        self.used.keys().map(|(m, _)| *m).collect()
    }

    /// The table that the real name of a class that is a base has to match.
    pub(super) fn base_table(&self, ili: &str) -> Option<&str> {
        self.bases.values().chain(self.roles.values()).find(|b| b.ili == ili).map(|b| b.table.as_str())
    }

    /// The table that the real name of a class that extends a foreign base (directly or through another) has to match.
    pub(super) fn sub_table(&self, ili: &str) -> Option<&str> {
        self.subs.values().flatten().find(|s| s.class.name == ili).map(|s| s.table.as_str())
    }
}

/// The attributes of a class of an imported model that the tables of another model use have to be of known types.
fn check_known(catalog: &Catalog, found: ClassRef<'_>, what: &str) -> Result<()> {
    let scope = Scope { model: found.model, topic: found.topic };
    for a in found.class.attributes.iter().filter(|a| !a.transient) {
        if !matches!(catalog.kind(scope, &a.ty), Ok(k) if k != Kind::Json) {
            return Err(unsupported(format_args!(
                "{what} that has a structure, a list or a type that is not known ({}.{})",
                found.class.name, a.name
            )));
        }
    }
    Ok(())
}

/// The structures that the attributes of a class of an imported model have as their types, if the other attributes are of known
/// types. A structure of a topic is added to what its topic writes (with the structures it extends or holds); one outside a
/// topic is found with the rest by `structures::used_foreign`.
fn check_attributes<'a>(catalog: &'a Catalog, found: ClassRef<'a>, what: &str) -> Result<Vec<ClassRef<'a>>> {
    let scope = Scope { model: found.model, topic: found.topic };
    let mut structures = Vec::new();
    for a in found.class.attributes.iter().filter(|a| !a.transient) {
        if let Some(s) = catalog.structure_of(scope, &a.ty) {
            structures.push(s);
        } else if !matches!(catalog.kind(scope, &a.ty), Ok(k) if k != Kind::Json) {
            return Err(unsupported(format_args!("{what} that has a list or a type that is not known ({}.{})", found.class.name, a.name)));
        }
    }
    Ok(structures)
}

fn bm_of(catalog: &Catalog, c: &ClassRef<'_>) -> usize {
    catalog.models.iter().position(|x| x.name == c.model.name).expect("a model of the catalog")
}

/// A structure of a topic that an abstract class uses is written by its topic, with the structures it extends and holds.
fn add_structure(catalog: &Catalog, first: ClassRef<'_>, out: &mut Foreign) -> Result<()> {
    let Some(topic) = first.topic else { return Ok(()) };
    super::check_topic(topic)?;
    let bm = bm_of(catalog, &first);
    let here = |c: &ClassRef<'_>| c.model.name == first.model.name && c.topic.map(|t| &t.name) == Some(&topic.name);
    let mut seen: BTreeSet<(usize, Option<&str>, &str)> = BTreeSet::new();
    let mut work = vec![first];
    while let Some(c) = work.pop() {
        if !seen.insert((bm_of(catalog, &c), c.topic.map(|t| t.name.as_str()), c.class.name.as_str())) {
            continue;
        }
        if here(&c) {
            out.used.entry((bm, topic.name.clone())).or_default().insert(c.class.name.clone());
        }
        let what = format!("a structure of another model that extends or holds one of another topic or model ({})", c.class.name);
        for base in catalog.chain(c)?.into_iter().skip(1) {
            if !here(&base) {
                return Err(unsupported(&what));
            }
            work.push(base);
        }
        for held in check_attributes(catalog, c, "a structure of another model")? {
            // A structure outside a topic is written by its own round.
            if held.topic.is_some() && !here(&held) {
                return Err(unsupported(&what));
            }
            work.push(held);
        }
    }
    Ok(())
}

/// A class that extends an abstract class of another model (or topic): `ili2gpkg` gives the abstract classes above it no table
/// and writes their attributes as columns of the table of the class, as it does inside a topic. The abstract classes are added
/// to the topic of the class, each extending the one above it, and each read where it is declared.
fn abstract_base(
    catalog: &Catalog,
    mains: &[usize],
    at: (usize, usize),
    class: &Class,
    found: ClassRef<'_>,
    entry_topic: &crate::drivers::vector::ili::Topic,
    out: &mut Foreign,
) -> Result<()> {
    let (m, t) = at;
    let topic = &catalog.models[m].topics[t];
    let base_topic = found.topic.expect("a class of a topic");
    let bm = bm_of(catalog, &found);
    let chain = catalog.chain(found)?;
    let what = format!(
        "a class that extends an abstract class of another topic or model that is not alone in its topic's hierarchy ({})",
        class.name
    );
    if mains.contains(&bm) || entry_topic.extends.is_some() || base_topic.extends.is_some() {
        return Err(unsupported(&what));
    }
    let mut structures = Vec::new();
    for c in &chain {
        let same_topic = c.model.name == found.model.name && c.topic.map(|x| &x.name) == Some(&base_topic.name);
        if !(c.class.is_abstract && !c.class.is_structure && !c.class.extended && !c.class.has_oid && same_topic) {
            return Err(unsupported(&what));
        }
        structures.extend(check_attributes(catalog, *c, "an abstract class of another model")?);
    }
    // `catalog.chain` stops without an error at a base that is not given; the attributes above it would be lost.
    if chain.last().is_some_and(|c| c.class.extends.is_some()) {
        return Err(unsupported(&what));
    }
    // An association of the base topic that points to one of these classes would be dropped.
    let named = |t: &str| chain.iter().any(|c| t.rsplit('.').next() == Some(c.class.name.as_str()));
    if base_topic.associations.iter().any(|a| a.roles.iter().any(|r| r.targets.iter().any(|t| named(t)))) {
        return Err(unsupported(&what));
    }
    for s in &structures {
        add_structure(catalog, *s, out)?;
    }
    let bt = catalog.models[bm].topics.iter().position(|x| x.name == base_topic.name).expect("a topic of the model");
    let held = out.subs.entry((m, topic.name.clone())).or_default();
    for (k, c) in chain.iter().enumerate().rev() {
        let ili = names::ili(&c.model.name, &base_topic.name, &c.class.name);
        if held.iter().any(|s| s.class.name == ili) {
            continue;
        }
        let mut copy = c.class.clone();
        copy.name = ili;
        copy.extends = chain.get(k + 1).map(|p| names::ili(&p.model.name, &base_topic.name, &p.class.name));
        held.push(Sub { class: copy, at: (bm, bt), table: names::table(&base_topic.name, &c.class.name)?, ancestor: true });
    }
    out.renamed.insert((m, topic.name.clone(), class.name.clone()), names::ili(&found.model.name, &base_topic.name, &found.class.name));
    Ok(())
}

/// The classes of the main models that extend a class of another topic or model.
pub(super) fn find(catalog: &Catalog, mains: &[usize], listed: &[usize]) -> Result<Foreign> {
    let mut out = Foreign::default();
    // The topics written whole are a property of the models, not of the order of their topics: the first pass finds them, the
    // second the classes that extend one of another topic.
    for pass in 0..2 {
        for &m in mains {
            let model = &catalog.models[m];
            for (t, topic) in model.topics.iter().enumerate() {
                let scope = Scope { model, topic: Some(topic) };
                if pass == 0 {
                    for dep in topic.depends.iter().chain(&topic.extends) {
                        let Some((dm, dt)) = dep.rsplit_once('.') else { continue };
                        if dm != model.name && !model.imports.iter().any(|i| i.model == dm) {
                            return Err(Error::InvalidData(format!(
                                "INTERLIS model: the topic {} refers to model {dm}, which {} does not import",
                                topic.name, model.name
                            )));
                        }
                        let Some(bm) = catalog.models.iter().position(|x| x.name == dm) else {
                            return Err(Error::InvalidData(format!("INTERLIS model: the topic {dep} was not found")));
                        };
                        let Some(base) = catalog.models[bm].topics.iter().find(|t| t.name == dt) else {
                            return Err(Error::InvalidData(format!("INTERLIS model: the topic {dep} was not found")));
                        };
                        if mains.contains(&bm) {
                            continue;
                        }
                        out.used.entry((bm, dt.to_owned())).or_default().extend(base.classes.iter().map(|c| c.name.clone()));
                        out.whole.insert((bm, dt.to_owned()));
                    }
                    continue;
                }
                for class in &topic.classes {
                    let Some(base) = class.extends.as_deref() else { continue };
                    let Some((found, entry_topic)) = catalog.topic_class(scope, base) else { continue };
                    super::check_topic(entry_topic)?;
                    let base_topic = found.topic.expect("a class of a topic");
                    if class.is_structure || found.class.is_structure || class.is_abstract {
                        return Err(unsupported(format_args!(
                            "an abstract class or a structure that extends one of another topic or model ({})",
                            class.name
                        )));
                    }
                    // The topic of the base is written whole, with its associations: the class joins it as one of the topic.
                    let whole = catalog
                        .models
                        .iter()
                        .position(|x| x.name == found.model.name)
                        .is_some_and(|bm| out.whole.contains(&(bm, base_topic.name.clone())));
                    if found.class.is_abstract && !whole {
                        abstract_base(catalog, mains, (m, t), class, found, entry_topic, &mut out)?;
                        continue;
                    }
                    if (found.class.extends.is_some() && !whole) || found.class.extended || found.class.has_oid {
                        return Err(unsupported(format_args!(
                            "a base class of another topic or model that itself extends another ({base})"
                        )));
                    }
                    let bm = catalog.models.iter().position(|x| x.name == found.model.name).expect("a model of the catalog");
                    if !mains.contains(&bm) {
                        if entry_topic.extends.is_some() {
                            return Err(unsupported(format_args!("topic inheritance (topic {})", entry_topic.name)));
                        }
                        // A topic written whole checks its own classes and writes its structures.
                        if !whole {
                            check_known(catalog, found, "a base class of an imported model")?;
                        }
                    }
                    let bt = (bm, base_topic.name.clone());
                    let base_ili = names::ili(&found.model.name, &base_topic.name, &found.class.name);
                    out.bases.insert(
                        (m, topic.name.clone(), class.name.clone()),
                        Base { ili: base_ili, table: names::table(&base_topic.name, &found.class.name)? },
                    );
                    out.used.entry(bt.clone()).or_default().insert(found.class.name.clone());
                    // The class and those of its topic under it, each extending the one above it.
                    let mut below: Vec<(&Class, String)> = vec![(class, found.class.name.clone())];
                    let local = |c: &Class| -> Option<String> {
                        let e = c.extends.as_deref()?;
                        [format!("{}.{}.", model.name, topic.name), format!("{}.", topic.name)]
                            .iter()
                            .find_map(|p| e.strip_prefix(p.as_str()))
                            .or(Some(e))
                            .map(str::to_owned)
                    };
                    let mut next = 0;
                    while next < below.len() {
                        let parent = below[next].0.name.clone();
                        let more: Vec<&Class> = topic
                            .classes
                            .iter()
                            .filter(|d| local(d).as_deref() == Some(parent.as_str()) && !below.iter().any(|(b, _)| b.name == d.name))
                            .collect();
                        below.extend(more.into_iter().map(|d| (d, names::ili(&model.name, &topic.name, &parent))));
                        next += 1;
                    }
                    for (d, above) in below {
                        for a in d.attributes.iter().filter(|a| !a.transient) {
                            // A structure, alone or in a list, is a column of the table of the structure, added by the topic that holds it.
                            if catalog.structure_of(scope, &a.ty).is_some() {
                                continue;
                            }
                            if !matches!(catalog.kind(scope, &a.ty), Ok(k) if k != Kind::Json) {
                                return Err(unsupported(format_args!(
                                    "a class that extends one of another topic or model and has a structure, a list or a type that is not known ({}.{})",
                                    d.name, a.name
                                )));
                            }
                        }
                        let mut sub = d.clone();
                        // Direct subclasses extend the bare base name in the base topic; chained local descendants extend
                        // their parent's qualified `Model.Topic.Class` name assigned here.
                        sub.name = names::ili(&model.name, &topic.name, &d.name);
                        sub.extends = Some(above);
                        let table = names::table(&topic.name, &d.name)?;
                        out.subs.entry(bt.clone()).or_default().push(Sub { class: sub, at: (m, t), table, ancestor: false });
                    }
                }
            }
        }
    }
    // The classes of other models that a role of a main model points to are written because the role uses them.
    for &m in mains {
        let model = &catalog.models[m];
        for topic in &model.topics {
            let scope = Scope { model, topic: Some(topic) };
            for association in &topic.associations {
                for role in &association.roles {
                    let [target] = role.targets.as_slice() else { continue };
                    let Some((found, entry_topic)) = catalog.topic_class(scope, target).filter(|(f, _)| f.model.name != model.name) else {
                        continue;
                    };
                    super::check_topic(entry_topic)?;
                    let class = found.class;
                    let base_topic = found.topic.expect("a class of a topic");
                    let bm = catalog.models.iter().position(|x| x.name == found.model.name).expect("a model of the catalog");
                    // A class of another main model that extends one keeps its own table, which the role refers to.
                    if class.is_structure
                        || class.is_abstract
                        || (class.extends.is_some() && !mains.contains(&bm))
                        || class.extended
                        || class.has_oid
                        || catalog.has_subclass(listed, found)
                    {
                        return Err(unsupported(format_args!(
                            "a role that points to a structure, an abstract class, an OID AS class or one in an inheritance of another model ({target})"
                        )));
                    }
                    if !mains.contains(&bm) {
                        if entry_topic.extends.is_some() {
                            return Err(unsupported(format_args!("topic inheritance (topic {})", entry_topic.name)));
                        }
                        check_known(catalog, found, "a class of an imported model referenced by a role")?;
                    }
                    out.used.entry((bm, base_topic.name.clone())).or_default().insert(class.name.clone());
                    let key = (model.name.clone(), topic.name.clone(), association.name.clone(), role.name.clone());
                    let ili = names::ili(&found.model.name, &base_topic.name, &class.name);
                    out.roles.insert(key, Base { ili, table: names::table(&base_topic.name, &class.name)? });
                }
            }
        }
    }
    // A structure that extends one of those used and is not used itself would be written by `ili2gpkg` too.
    for (&(bm, ref topic_name), used) in &out.used {
        if mains.contains(&bm) {
            continue;
        }
        let model = &catalog.models[bm];
        let Some(topic) = model.topics.iter().find(|t| t.name == *topic_name) else { continue };
        let scope = Scope { model, topic: Some(topic) };
        for c in topic.classes.iter().filter(|c| c.is_structure && !used.contains(&c.name)) {
            let Some(base) = &c.extends else { continue };
            if let Some(parent) = catalog.structure_of(scope, &Type::Named(base.clone()))
                && parent.model.name == model.name
                && parent.topic.map(|t| &t.name) == Some(topic_name)
                && used.contains(&parent.class.name)
            {
                return Err(unsupported(format_args!("a structure that another structure of its topic extends ({})", c.name)));
            }
        }
    }
    Ok(out)
}
