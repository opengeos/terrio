// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! How `ili2gpkg` 5.3.1 maps a structure, deduced from its output. A structure has a table like a class, with a `T_Seq`
//! column, and an attribute that has it as its type (alone, or in a `BAG` or a `LIST`) is no column of the class: the table of
//! the structure gets a column that refers to the table of the class. The cardinality changes nothing.

use super::associations::Key;
use super::inheritance::Plan;
use super::{Result, names};
use crate::Error;
use crate::drivers::vector::ili::{Attribute, Class, Topic, Type};

/// The longest table, and the longest column, in the name of the column that refers to a class.
const MAX_TABLE: usize = 22;
const MAX_COLUMN: usize = 54;

/// The structure of the topic that an attribute has as its type, alone or in a `BAG` or a `LIST`.
pub(super) fn target(topic: &Topic, model: &str, attribute: &Attribute) -> Option<usize> {
    let name = match &attribute.ty {
        Type::Named(name) => name,
        Type::Collection(of) => match &**of {
            Type::Named(name) => name,
            _ => return None,
        },
        _ => return None,
    };
    let local =
        [format!("{model}.{}.", topic.name), format!("{}.", topic.name)].iter().find_map(|p| name.strip_prefix(p.as_str())).unwrap_or(name);
    topic.classes.iter().position(|c| c.is_structure && c.name == local)
}

/// For each structure table of the topic: the columns that refer to the tables of the classes that use it, in the order the
/// classes and their attributes are declared. `named` has the table of each class.
pub(super) fn keys(topic: &Topic, model: &str, plan: &Plan, named: &[String]) -> Result<Vec<Vec<Key>>> {
    let n = topic.classes.len();
    let mut keys: Vec<Vec<Key>> = (0..n).map(|_| Vec::new()).collect();
    check_cycles(topic, model, plan)?;
    for (i, class) in topic.classes.iter().enumerate() {
        // A transient attribute is no column, and `ili2gpkg` writes no reference for it either.
        for attribute in class.attributes.iter().filter(|a| !a.transient) {
            let Some(structure) = target(topic, model, attribute) else { continue };
            for k in plan.tables_holding(structure) {
                for j in plan.tables_holding(i) {
                    // The table is cut to 22 letters and the whole to 54, by the attribute.
                    let table = names::shorten(&named[j], MAX_TABLE)?;
                    let role = format!("{table}_{}", names::shorten(&attribute.name.to_ascii_lowercase(), MAX_COLUMN - table.len() - 1)?);
                    keys[k].push(Key {
                        holder: i,
                        ili: format!("{model}.{}.{}.{}", topic.name, class.name, attribute.name),
                        role,
                        target: named[j].clone(),
                        not_null: false,
                        last: true,
                    });
                }
            }
        }
    }
    Ok(keys)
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
