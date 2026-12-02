//! JSON declaration shared by native Python and CLI callers; payloads are submitted separately.
use super::*;
use std::collections::BTreeMap;

#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
struct GroupDefinition {
    name: String,
    attributes: serde_json::Map<String, Value>,
    attribute_types: BTreeMap<String, String>,
    dimensions: Vec<DimensionDefinition>,
    arrays: Vec<ArrayDefinition>,
    groups: Vec<GroupDefinition>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DimensionDefinition {
    name: String,
    size: usize,
    #[serde(default)]
    unlimited: bool,
    #[serde(default)]
    indexing_variable: Option<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ArrayDefinition {
    name: String,
    data_type: String,
    #[serde(default)]
    dimensions: Vec<String>,
    #[serde(default)]
    chunks: Option<Vec<usize>>,
    #[serde(default)]
    attributes: serde_json::Map<String, Value>,
    #[serde(default)]
    attribute_types: BTreeMap<String, String>,
    #[serde(default)]
    coordinates: Vec<String>,
}
fn local(name: &str) -> Result<()> {
    if name.is_empty() || matches!(name, "." | "..") || name.contains(['/', '\\', '\0']) {
        return Err(bad("schema names must be nonempty local names"));
    }
    Ok(())
}
fn build(definition: GroupDefinition, parent: &str, inherited: &[Dimension]) -> Result<Group> {
    let p = if parent.is_empty() {
        if !definition.name.is_empty() && definition.name != "/" {
            return Err(bad("root schema group must be named / or omitted"));
        }
        "/".into()
    } else {
        local(&definition.name)?;
        format!("{}/{}", parent.trim_end_matches('/'), definition.name)
    };
    let mut group = Group::new(&p);
    group.attributes = Value::Object(definition.attributes);
    for (name, kind) in definition.attribute_types {
        group.set_attribute_type(&name, crate::ops::parse_data_type(&kind)?)?;
    }
    let mut visible = inherited.to_vec();
    for d in definition.dimensions {
        local(&d.name)?;
        if group.dimensions.iter().any(|known| known.name == d.name) {
            return Err(bad("duplicate dimension declaration"));
        }
        let path = format!("{}/{}", p.trim_end_matches('/'), d.name);
        let indexing_variable =
            d.indexing_variable.map(|name| if name.starts_with('/') { name } else { format!("{}/{}", p.trim_end_matches('/'), name) });
        let dimension = Dimension { name: d.name, path, size: d.size, unlimited: d.unlimited, indexing_variable };
        visible.push(dimension.clone());
        group.dimensions.push(dimension);
    }
    for a in definition.arrays {
        local(&a.name)?;
        let dimensions = a
            .dimensions
            .iter()
            .map(|name| {
                visible
                    .iter()
                    .rev()
                    .find(|d| d.path == *name || (!name.starts_with('/') && d.name == *name))
                    .cloned()
                    .ok_or_else(|| bad(format!("unknown dimension '{name}'")))
            })
            .collect::<Result<Vec<_>>>()?;
        let mut array = Array::declare(ArrayInfo {
            path: format!("{}/{}", p.trim_end_matches('/'), a.name),
            name: a.name,
            data_type: crate::ops::parse_data_type(&a.data_type)?,
            dimensions,
            chunks: a.chunks,
            attributes: Value::Object(a.attributes),
            coordinates: a.coordinates,
        })?;
        for (name, kind) in a.attribute_types {
            array.set_attribute_type(&name, crate::ops::parse_data_type(&kind)?)?;
        }
        group.arrays.push(array);
    }
    for child in definition.groups {
        group.groups.push(build(child, &p, &visible)?);
    }
    Ok(group)
}
pub(super) fn parse(json: &str) -> Result<Dataset> {
    let definition = serde_json::from_str(json).map_err(|e| bad(format!("invalid schema JSON: {e}")))?;
    let dataset = Dataset { driver: "Memory".into(), root: build(definition, "", &[])? };
    write::validate(&dataset)?;
    Ok(dataset)
}
