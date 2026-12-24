// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! The names `ili2gpkg` 5.3.1 gives to tables, columns, keys and indexes with `--nameByTopic`,
//! deduced from its output.

use std::collections::HashSet;

use super::{Result, unsupported};

/// The longest name of a table or a column.
pub(super) const MAX_NAME: usize = 60;
/// The longest topic in the name of a table.
const MAX_TOPIC: usize = 17;
/// The longest table in the name of a key or an index.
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

/// Whether `name` after a prefix of `prefix_len` letters is too long for removing vowels to be enough, so that it is cut in half.
pub(super) fn needs_half_cut(prefix_len: usize, name: &str) -> bool {
    let room = MAX_NAME.saturating_sub(prefix_len + 1);
    let removable = name.bytes().enumerate().filter(|&(i, b)| i >= 3 && i + 4 <= name.len() && b"aeiouAEIOU".contains(&b)).count();
    name.len() - removable > room
}

/// `prefix_name` with `name` cut to what is left of `limit`.
pub(super) fn prefixed(prefix: &str, name: &str, limit: usize) -> Result<String> {
    Ok(format!("{prefix}_{}", shorten(name, limit.saturating_sub(prefix.len() + 1))?))
}

/// The name of the table of a domain of the model, in lowercase.
pub(super) fn model_table(name: &str) -> Result<String> {
    shorten(&name.to_ascii_lowercase(), MAX_NAME)
}

/// The name of the table of a class (or of a domain) of a topic, in lowercase.
pub(super) fn table(topic: &str, name: &str) -> Result<String> {
    prefixed(&shorten(&topic.to_ascii_lowercase(), MAX_TOPIC)?, &name.to_ascii_lowercase(), MAX_NAME)
}

/// The name of the table of a class whose own is taken: the model and the topic go before it.
pub(super) fn table_of_model(model: &str, topic: &str, name: &str) -> Result<String> {
    let prefix = format!("{}{}", model.to_ascii_lowercase(), topic.to_ascii_lowercase());
    if prefix.len() > MAX_TOPIC {
        return Err(unsupported(format_args!("the name of the table '{name}', which repeats another and has a long model and topic")));
    }
    prefixed(&prefix, &name.to_ascii_lowercase(), MAX_NAME)
}

/// The name of the table of an enumeration written in an attribute.
pub(super) fn enumeration_table(topic: &str, class: &str, attribute: &str) -> Result<String> {
    // The topic is cut to 15 and the class to 55, so that the attribute has room.
    let prefix = prefixed(&shorten(&topic.to_ascii_lowercase(), 15)?, &class.to_ascii_lowercase(), 55)?;
    // The attribute is cut to what is left, in half if it has no vowel to remove.
    let room = MAX_NAME.saturating_sub(prefix.len() + 1);
    Ok(format!("{prefix}_{}", shorten(&attribute.to_ascii_lowercase(), room)?))
}

/// The name of the table of an enumeration when a class or another table has its own: `model_name` for a
/// domain of the model, `modeltopic_name` for one of a topic and `modeltopic_class_attribute` for an
/// attribute (where the model is cut to 12 letters). Refuses names that would need any further cut.
pub(super) fn enumeration_table_of_model(ili: &str) -> Result<String> {
    let parts: Vec<&str> = ili.split('.').collect();
    let name = match parts.as_slice() {
        [model, name] => Some(format!("{model}_{name}")),
        [model, topic, name] if model.len() + topic.len() <= MAX_TOPIC => Some(format!("{model}{topic}_{name}")),
        // The model is cut to 12 letters, which is not so in the other two.
        [model, topic, class, attribute] => {
            let model = shorten(&model.to_ascii_lowercase(), 12)?;
            (model.len() + topic.len() <= MAX_TOPIC).then(|| format!("{model}{topic}_{class}_{attribute}"))
        }
        _ => None,
    };
    name.map(|n| n.to_ascii_lowercase())
        .filter(|n| n.len() <= MAX_NAME)
        .ok_or_else(|| unsupported(format_args!("the name of the table '{ili}', which repeats another and would be cut")))
}

/// The name of the table of a geometry column of a class beyond the first: the table of the class, and the attribute cut to what is left.
pub(super) fn side_table(table: &str, attribute: &str) -> Result<String> {
    let Some(room) = MAX_NAME.checked_sub(table.len() + 1).filter(|&r| r > 0) else {
        return Err(unsupported(format_args!("a side geometry table for '{table}.{attribute}', whose class table leaves no room")));
    };
    Ok(format!("{table}_{}", shorten(&attribute.to_ascii_lowercase(), room)?))
}

/// The table in the name of a key or an index.
pub(super) fn key_table(table: &str) -> Result<String> {
    shorten(table, MAX_PART)
}

/// `name` if it is free and else with the first number that makes it free, as `ili2gpkg` numbers a name that repeats.
pub(super) fn first_free(name: &str, taken: &mut HashSet<String>) -> String {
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
        // No vowel to remove: the first half and the end are kept.
        let long = format!("Cl{}", "Bcd".repeat(20));
        assert_eq!(shorten(&long, 10).unwrap().len(), 10);
        assert_eq!(table("Tema", &long).unwrap().len(), 60);
        assert!(
            needs_half_cut(4, &long)
                && !needs_half_cut(4, "administrativo")
                && needs_half_cut(4, &format!("abc{}e{}", "c".repeat(30), "d".repeat(40)))
        );
    }

    #[test]
    fn the_table_of_an_enumeration_that_repeats_a_name_has_the_model_cut_to_12_letters_as_ili2gpkg() {
        assert_eq!(enumeration_table_of_model("Abcdefghijklmn.T.A_B.E").unwrap(), "abcdfghjklmnt_a_b_e");
        assert_eq!(enumeration_table_of_model("M.T.A_B.E").unwrap(), "mt_a_b_e");
        assert_eq!(enumeration_table_of_model("M.Dm").unwrap(), "m_dm");
        assert_eq!(enumeration_table_of_model("M.T.Dm").unwrap(), "mt_dm");
        // A model and a topic of more than 17 letters, or a name that would be cut, have not been compared.
        assert!(enumeration_table_of_model("Abcdefgh.Topicopicop.A_B.E").is_err());
        assert!(enumeration_table_of_model(&format!("M.T.{}.E", "Ab".repeat(30))).is_err());
    }

    #[test]
    fn a_repeated_name_takes_the_first_free_number_as_ili2gpkg() {
        let mut taken = ["ab".to_string(), "ab1".to_string(), "ab2".to_string()].into();
        assert_eq!(first_free("ab", &mut taken), "ab3");
        assert_eq!(first_free("ab1", &mut taken), "ab11");
        assert_eq!(first_free("x", &mut taken), "x");
    }

    #[test]
    fn side_table_refuses_a_class_table_that_leaves_no_room_for_the_attribute() {
        assert_eq!(side_table("t_c", "Geom").unwrap(), "t_c_geom");
        let full = "a".repeat(MAX_NAME);
        assert!(side_table(&full, "geom").is_err());
        let nearly_full = "a".repeat(MAX_NAME - 1);
        assert!(side_table(&nearly_full, "geom").is_err());
        let tight = "a".repeat(MAX_NAME - 2);
        assert_eq!(side_table(&tight, "geom").unwrap(), format!("{tight}_m"));
    }
}
