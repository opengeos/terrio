// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! How `ili2gpkg` 5.3.1 maps a class hierarchy with its default strategy (`smart1`), deduced from
//! its output: an abstract class has no table (`subClass`); a class with no base class, or with an
//! abstract one, has a table of its own (`newClass`); a class with a concrete base class has none
//! (`superClass`) and its attributes are columns of the table of the `newClass` above it. An abstract
//! class that a role of an association points to has a table too, so the roles can refer to it: it is a
//! `newClass` and the classes under it are `superClass`. A structure follows the same rules, and an attribute that has it as its
//! type does not make it referenced.

use std::collections::HashMap;

use super::foreign::Base;
use super::{Result, unsupported};
use crate::Error;
use crate::drivers::vector::ili::Topic;

#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) enum Kind {
    New,
    Super,
    Sub,
}

impl Kind {
    pub(super) fn setting(self) -> &'static str {
        match self {
            Kind::New => "newClass",
            Kind::Super => "superClass",
            Kind::Sub => "subClass",
        }
    }
}

/// The kind and the base class (an index of the classes of the topic) of each class of a topic.
pub(super) struct Plan {
    pub kinds: Vec<Kind>,
    pub parents: Vec<Option<usize>>,
    /// For a `newClass` that sits under abstract classes that have no table, below one that has: the class with that table. Its `T_Id` refers to it.
    pub links: Vec<Option<usize>>,
    /// For a class that extends one of another topic or model: that base as `Model.Topic.Class`, and its table.
    pub foreign: Vec<Option<(String, String)>>,
}

/// The classes whose attributes are columns of the table of the `newClass` at `root`: the abstract
/// ones above it, nearest first, and those below it, in the order they are declared.
pub(super) struct Group {
    pub abstracts: Vec<usize>,
    pub merged: Vec<usize>,
    /// The classes held in tables that refer to this one (see `Plan::links`).
    pub linked: Vec<usize>,
}

impl Plan {
    /// `referenced[i]` tells whether a role of an association points to the class `i` of the topic.
    pub(super) fn of(topic: &Topic, model: &str, referenced: &[bool], bases: &HashMap<String, &Base>) -> Result<Plan> {
        let classes = &topic.classes;
        let mut parents = Vec::new();
        let mut foreign = Vec::new();
        for class in classes {
            if class.extended || class.has_oid {
                return Err(unsupported(format_args!("EXTENDED classes and OID AS ({})", class.name)));
            }
            let parent = match &class.extends {
                None => None,
                Some(base) => {
                    // The class of the same topic, written plain or qualified.
                    let name = [format!("{model}.{}.", topic.name), format!("{}.", topic.name)]
                        .iter()
                        .find_map(|p| base.strip_prefix(p.as_str()))
                        .unwrap_or(base);
                    let found = classes.iter().position(|c| c.name == name);
                    // The class of another topic or model that it extends has the table: it is the root, with no class above it here.
                    if let (None, Some(b)) = (found, bases.get(&class.name)) {
                        foreign.push(Some((b.ili.clone(), b.table.clone())));
                        parents.push(None);
                        continue;
                    }
                    let found = found.ok_or_else(|| unsupported(format_args!("a base class outside its topic ({base})")))?;
                    if classes[found].is_structure != class.is_structure {
                        let (of, kind) = if class.is_structure { ("structure", "class") } else { ("class", "structure") };
                        return Err(Error::InvalidData(format!("INTERLIS model: the {of} {} extends the {kind} {base}", class.name)));
                    }
                    Some(found)
                }
            };
            parents.push(parent);
            foreign.push(None);
        }
        // A cycle would make the walks below go on forever, and nothing else on this path refuses one.
        if (0..classes.len()).any(|i| std::iter::successors(Some(i), |&c| parents[c]).take(classes.len() + 1).count() > classes.len()) {
            return Err(unsupported("an inheritance cycle"));
        }
        // An attribute that repeats one of a base class has to say it extends it (`ili2c` refuses it otherwise).
        for (i, class) in classes.iter().enumerate() {
            let above = std::iter::successors(parents[i], |&c| parents[c]).flat_map(|c| &classes[c].attributes);
            let repeated = above.map(|a| &a.name).find(|n| class.attributes.iter().any(|a| a.name == **n && !a.extended));
            if let Some(name) = repeated {
                return Err(unsupported(format_args!("an attribute that extends another ({}.{name})", class.name)));
            }
        }
        // The class above `i` (or `i` itself) that has the table of the abstract classes: the highest one that a role points to.
        let table_of_chain =
            |i: usize| std::iter::successors(Some(i), |&c| parents[c]).filter(|&c| classes[c].is_abstract && referenced[c]).last();
        let mut kinds = Vec::new();
        let mut links = Vec::new();
        for (i, class) in classes.iter().enumerate() {
            let concrete_above = std::iter::successors(parents[i], |&p| parents[p]).any(|p| !classes[p].is_abstract);
            let mut link = None;
            kinds.push(match parents[i] {
                // `ili2gpkg` writes a table without the columns of the classes above it when a concrete one is
                // under an abstract one that extends a concrete one; this does not copy that.
                _ if class.is_abstract && concrete_above => {
                    return Err(unsupported(format_args!("an abstract class that extends a concrete one ({})", class.name)));
                }
                // An abstract class under the one that has the table has none.
                Some(p) if class.is_abstract && table_of_chain(p).is_some() => Kind::Sub,
                _ if class.is_abstract && referenced[i] => Kind::New,
                _ if class.is_abstract => Kind::Sub,
                None if foreign[i].is_some() => Kind::Super,
                None => Kind::New,
                Some(p) if classes[p].is_abstract => match table_of_chain(p) {
                    None => Kind::New,
                    Some(t) if t == p => Kind::Super,
                    // Under abstract classes with no table, below one that has: a table of its own that refers to that one.
                    Some(t) => {
                        link = Some(t);
                        Kind::New
                    }
                },
                Some(_) => Kind::Super,
            });
            links.push(link);
        }
        let plan = Plan { kinds, parents, links, foreign };
        // `ili2c` refuses an abstract class that nothing concrete extends, in a topic that is not abstract.
        for (i, class) in classes.iter().enumerate().filter(|(_, c)| c.is_abstract && !topic.is_abstract) {
            if !(0..classes.len()).any(|j| !classes[j].is_abstract && plan.descends(j, i)) {
                return Err(unsupported(format_args!("an abstract class that no concrete class extends ({})", class.name)));
            }
        }
        Ok(plan)
    }

    /// The group of the table of the `newClass` at `root`.
    pub(super) fn group(&self, root: usize) -> Group {
        let abstracts =
            std::iter::successors(self.parents[root], |&p| self.parents[p]).take_while(|&p| self.kinds[p] == Kind::Sub).collect();
        let merged = (0..self.kinds.len()).filter(|&j| self.kinds[j] == Kind::Super && self.root_of(j) == root).collect();
        let linked = (0..self.kinds.len()).filter(|&j| self.links[self.root_of(j)] == Some(root)).collect();
        Group { abstracts, merged, linked }
    }

    /// The table that holds the objects of `class`, given the names of the tables of the classes of the topic.
    pub(super) fn table_of(&self, class: usize, tables: &[String]) -> String {
        let root = self.root_of(class);
        self.foreign[root].as_ref().map_or_else(|| tables[root].clone(), |f| f.1.clone())
    }

    /// The class whose table holds `class`: itself, or the first above it that has one, or whose base is of another topic.
    pub(super) fn root_of(&self, mut class: usize) -> usize {
        while self.kinds[class] == Kind::Super && self.parents[class].is_some() {
            class = self.parents[class].expect("a class that has a concrete base class");
        }
        class
    }

    /// The tables that hold the objects of `class`: its own, or those of the classes under it when it has none.
    pub(super) fn tables_holding(&self, class: usize) -> Vec<usize> {
        (0..self.kinds.len())
            .filter(|&j| self.kinds[j] == Kind::New)
            .filter(|&j| {
                let group = self.group(j);
                j == class || group.abstracts.contains(&class) || group.merged.contains(&class)
            })
            .collect()
    }

    /// Whether `class` is `ancestor` or has it above.
    pub(super) fn descends(&self, class: usize, ancestor: usize) -> bool {
        std::iter::successors(Some(class), |&c| self.parents[c]).any(|c| c == ancestor)
    }
}
