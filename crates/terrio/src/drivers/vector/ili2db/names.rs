// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! The names `ili2gpkg` 5.3.1 gives to tables, columns, keys and indexes with `--nameByTopic`,
//! deduced from its output.

use super::{Result, unsupported};

/// The longest name of a table or a column.
pub(super) const MAX_NAME: usize = 60;
/// The longest topic in the name of a table, and the longest table and column in the name of a key or an index.
const MAX_TOPIC: usize = 17;
const MAX_PART: usize = 26;

/// `name` cut to `limit` letters by removing vowels from right to left, never the first three letters
/// nor the last three; if that is not enough, the first half of the limit and the end are kept.
pub(super) fn shorten(name: &str, limit: usize) -> Result<String> {
    if !name.is_ascii() {
        return Err(unsupported(format_args!("the name '{name}', which has letters that are not ASCII")));
    }
    let mut bytes = name.as_bytes().to_vec();
    let mut i = bytes.len() as isize - 4;
    while bytes.len() > limit && i >= 3 {
        if b"aeiouAEIOU".contains(&bytes[i as usize]) {
            bytes.remove(i as usize);
        }
        i -= 1;
    }
    if bytes.len() > limit {
        bytes = [&bytes[..limit / 2], &bytes[bytes.len() - (limit - limit / 2)..]].concat();
    }
    Ok(String::from_utf8(bytes).expect("ASCII"))
}

/// `prefix_name` with `name` cut to what is left of `limit`.
/// A class or domain name that is too long and has no vowel to remove is refused: `ili2gpkg` does not return from it.
fn check_removable(name: &str, room: usize) -> Result<()> {
    let removable = name.bytes().enumerate().any(|(i, b)| i >= 3 && i + 4 <= name.len() && b"aeiouAEIOU".contains(&b));
    if name.len() > room && !removable {
        return Err(unsupported(format_args!("the name '{name}', which is too long and has no vowel to remove")));
    }
    Ok(())
}

/// `prefix_name` with `name` cut to what is left of `limit`.
pub(super) fn after(prefix: &str, name: &str, limit: usize) -> Result<String> {
    let room = limit.saturating_sub(prefix.len() + 1);
    check_removable(name, room)?;
    Ok(format!("{prefix}_{}", shorten(name, room)?))
}

/// The name of the table of a domain of the model, in lowercase.
pub(super) fn model_table(name: &str) -> Result<String> {
    check_removable(name, MAX_NAME)?;
    shorten(&name.to_ascii_lowercase(), MAX_NAME)
}

/// The name of the table of a class (or of a domain) of a topic, in lowercase.
pub(super) fn table(topic: &str, name: &str) -> Result<String> {
    after(&shorten(&topic.to_ascii_lowercase(), MAX_TOPIC)?, &name.to_ascii_lowercase(), MAX_NAME)
}

/// The name of the table of a class whose own is taken: the model and the topic go before it.
pub(super) fn table_of_model(model: &str, topic: &str, name: &str) -> Result<String> {
    let prefix = format!("{}{}", model.to_ascii_lowercase(), topic.to_ascii_lowercase());
    if prefix.len() > MAX_TOPIC {
        return Err(unsupported(format_args!("the name of the table '{name}', which repeats another and has a long model and topic")));
    }
    after(&prefix, &name.to_ascii_lowercase(), MAX_NAME)
}

/// The name of the table of an enumeration written in an attribute.
pub(super) fn enumeration_table(topic: &str, class: &str, attribute: &str) -> Result<String> {
    let prefix = after(&shorten(&topic.to_ascii_lowercase(), 15)?, &class.to_ascii_lowercase(), 55)?;
    // The attribute is cut to what is left, in half if it has no vowel to remove.
    let room = MAX_NAME.saturating_sub(prefix.len() + 1);
    Ok(format!("{prefix}_{}", shorten(&attribute.to_ascii_lowercase(), room)?))
}

/// The name of that table when another has its own: the model and the topic go before it. Only when
/// nothing has to be cut, which has not been compared with `ili2gpkg`.
pub(super) fn enumeration_table_of_model(ili: &str) -> Result<String> {
    // `Model.Topic.Class.attribute` is `modeltopic_class_attribute`.
    if let [model, topic, class, attribute] = ili.split('.').collect::<Vec<_>>()[..] {
        let name = format!("{model}{topic}_{class}_{attribute}").to_ascii_lowercase();
        if model.len() + topic.len() <= MAX_TOPIC && name.len() <= MAX_NAME {
            return Ok(name);
        }
    }
    Err(unsupported(format_args!("the name of the table '{ili}', which repeats another and would be cut")))
}

/// The table in the name of a key or an index.
pub(super) fn key_table(table: &str) -> Result<String> {
    shorten(table, MAX_PART)
}

/// `name` if it is free and else with the first number that makes it free, as `ili2gpkg` numbers a name that repeats.
pub(super) fn free(name: &str, taken: &mut std::collections::HashSet<String>) -> String {
    let mut out = name.to_string();
    let mut n = 0;
    while !taken.insert(out.to_ascii_lowercase()) {
        n += 1;
        out = format!("{name}{n}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_cut_by_removing_vowels_from_the_right_as_ili2gpkg() {
        assert_eq!(shorten("short", 60).unwrap(), "short");
        // A table of 61 letters; the last three and the first three are kept.
        let class = format!("{}{}", "Abcd", "Territorialregistral".repeat(3));
        assert_eq!(table("Tema", &class).unwrap().len(), 60);
        assert_eq!(shorten("administrativo", 11).unwrap(), "admnstrtivo");
        assert_eq!(key_table("tema_consolidacionterritorialterritorialterritorialxa").unwrap(), "tem_cnsldcntrrrtrltrrtrlxa");
        // No vowel to remove: a column is cut in half as `ili2gpkg` does, a table is refused as it does not return.
        let long = format!("Cl{}", "Bcd".repeat(20));
        assert_eq!(shorten(&long, 10).unwrap().len(), 10);
        assert!(table("Tema", &long).is_err());
    }

    #[test]
    fn a_repeated_name_takes_the_first_free_number_as_ili2gpkg() {
        let mut taken = ["ab".to_string(), "ab1".to_string(), "ab2".to_string()].into();
        assert_eq!(free("ab", &mut taken), "ab3");
        assert_eq!(free("ab1", &mut taken), "ab11");
        assert_eq!(free("x", &mut taken), "x");
    }
}
