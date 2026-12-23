// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//! The comparison of a PROJJSON with PROJ 9.9.1's over the #1066 corpus, shared by
//! `tests/projjson_corpus.rs` (terrio's PROJJSON writer) and the CRS model's unit test
//! (`src/model/oracle_tests.rs`, #1058 step 2). See `projjson_corpus.rs` for what is compared.

use std::collections::{BTreeMap, HashSet};
use std::f64::consts::PI;
use std::fmt::Write as _;
use std::io::Read;

use serde_json::Value;

/// Keys left out of the comparison: where and when a CRS is used, not what it is.
const LEFT_OUT: [&str; 7] = ["$schema", "usages", "scope", "area", "bbox", "remarks", "remark"];

/// A leaf of a normalised PROJJSON tree.
#[derive(Debug, Clone, PartialEq)]
enum Leaf {
    Number(f64),
    /// A value given with its unit, in metres, degrees or unity, and the unit's kind.
    Quantity(f64, String),
    Text(String),
    Bool(bool),
    Null,
}

impl Leaf {
    fn same(&self, other: &Leaf) -> bool {
        match (self, other) {
            (Leaf::Number(a) | Leaf::Quantity(a, _), Leaf::Number(b) | Leaf::Quantity(b, _)) => {
                // A unit's kind when both sides give one (a bare number is in the implied unit).
                let kinds = match (self, other) {
                    (Leaf::Quantity(_, x), Leaf::Quantity(_, y)) => x == y,
                    _ => true,
                };
                kinds && (a == b || (a - b).abs() <= 1e-9 * a.abs().max(b.abs()))
            }
            _ => self == other,
        }
    }
}

/// The factor of a unit to metres, degrees or unity, and its kind.
fn unit(u: &Value) -> Option<(f64, String)> {
    match u {
        Value::String(name) => match name.as_str() {
            "metre" => Some((1.0, "length".into())),
            "degree" => Some((1.0, "angle".into())),
            "unity" => Some((1.0, "scale".into())),
            _ => None,
        },
        Value::Object(o) => {
            let factor = o.get("conversion_factor")?.as_f64()?;
            match o.get("type")?.as_str()? {
                "LinearUnit" => Some((factor, "length".into())),
                "AngularUnit" => Some((factor * 180.0 / PI, "angle".into())),
                "ScaleUnit" => Some((factor, "scale".into())),
                other => Some((factor, other.to_string())),
            }
        }
        _ => None,
    }
}

/// The key of an array element in a path: its EPSG-style ID or its name, else its index. Axes and
/// the components of a compound CRS are kept by index, since their order matters.
fn element_key(field: &str, i: usize, v: &Value) -> String {
    if field != "axis" && field != "components" {
        if let Some(code) = v.get("id").and_then(|id| id.get("code")) {
            return format!("[#{}]", code.to_string().trim_matches('"'));
        }
        if let Some(name) = v.get("name").and_then(Value::as_str) {
            return format!("[{name}]");
        }
    }
    format!("[{i}]")
}

/// The leaves of a PROJJSON value by path, values with a unit in metres, degrees or unity.
fn flatten(v: &Value, path: &str, field: &str, out: &mut BTreeMap<String, Vec<Leaf>>) {
    match v {
        Value::Object(o) => {
            // A value with its unit, `{"value": 3, "unit": "metre"}`, compared as the bare number in
            // metres, degrees or unity it is.
            if let (Some(value), Some(u)) = (o.get("value").and_then(Value::as_f64), o.get("unit"))
                && let Some((factor, kind)) = unit(u)
            {
                out.entry(path.to_string()).or_default().push(Leaf::Quantity(value * factor, kind));
                return;
            }
            let is_crs = o.get("type").and_then(Value::as_str).is_some_and(|t| t.ends_with("CRS"));
            for (k, x) in o {
                // Kept: the IDs of CRSs and methods; parameters are keyed by theirs. Left out: the
                // names of axes, conversions and parameters, axis abbreviations, ensemble members.
                let left_out = match k.as_str() {
                    "id" | "ids" => !is_crs && field != "method",
                    "name" => matches!(field, "axis" | "conversion" | "parameters"),
                    "abbreviation" | "members" | "accuracy" => true,
                    _ => LEFT_OUT.contains(&k.as_str()),
                };
                if left_out {
                    continue;
                }
                let p = if path.is_empty() { k.clone() } else { format!("{path}.{k}") };
                // A unit alone (an axis's): its kind, and its factor as a number.
                if k == "unit"
                    && let Some((factor, kind)) = unit(x)
                {
                    out.entry(format!("{p}.factor")).or_default().push(Leaf::Number(factor));
                    out.entry(p).or_default().push(Leaf::Text(kind));
                    continue;
                }
                flatten(x, &p, k, out);
            }
        }
        Value::Array(a) => {
            for (i, x) in a.iter().enumerate() {
                flatten(x, &format!("{path}{}", element_key(field, i, x)), field, out);
            }
        }
        Value::Number(n) => {
            out.entry(path.to_string()).or_default().push(Leaf::Number(n.as_f64().unwrap()));
        }
        Value::String(s) => {
            out.entry(path.to_string()).or_default().push(Leaf::Text(s.clone()));
        }
        Value::Bool(b) => {
            out.entry(path.to_string()).or_default().push(Leaf::Bool(*b));
        }
        Value::Null => {
            out.entry(path.to_string()).or_default().push(Leaf::Null);
        }
    }
}

/// The paths at which a PROJJSON differs from PROJ's, joined by commas (empty when none).
pub fn compare(ours: &Value, proj: &Value) -> String {
    let (mut a, mut b) = (BTreeMap::new(), BTreeMap::new());
    flatten(ours, "", "", &mut a);
    flatten(proj, "", "", &mut b);
    let mut paths: Vec<&str> = a.keys().chain(b.keys()).map(String::as_str).collect();
    paths.sort_unstable();
    paths.dedup();
    paths.retain(
        |p| !matches!((a.get(*p), b.get(*p)), (Some(xs), Some(ys)) if xs.len() == ys.len() && xs.iter().zip(ys).all(|(x, y)| x.same(y))),
    );
    // A path collision on terrio's side is surfaced explicitly (`*N`), and a single differing
    // number carries the decade of the difference (`~-3` for millimetres to centimetres).
    let decade = |p: &str| match (a.get(p).map(Vec::as_slice), b.get(p).map(Vec::as_slice)) {
        (Some(xs), _) if xs.len() > 1 => format!("{p}*{}", xs.len()),
        (Some([Leaf::Number(x) | Leaf::Quantity(x, _)]), Some([Leaf::Number(y) | Leaf::Quantity(y, _)])) if x != y => {
            format!("{p}~{}", (x - y).abs().log10().floor())
        }
        _ => p.to_string(),
    };
    paths.into_iter().map(decade).collect::<Vec<_>>().join(",")
}

/// The corpus cases, `(code, form, text, PROJ's PROJJSON)`, from its zstd-compressed JSON lines.
pub fn corpus(parts: &[&[u8]]) -> Vec<(String, String, String, Value)> {
    let mut text = String::new();
    for bytes in parts.iter().copied() {
        zrip::FrameDecoder::new(bytes).read_to_string(&mut text).unwrap();
    }
    text.lines()
        .map(|l| {
            let v: Value = serde_json::from_str(l).unwrap();
            (v[0].as_str().unwrap().to_string(), v[1].as_str().unwrap().to_string(), v[2].as_str().unwrap().to_string(), v[3].clone())
        })
        .collect()
}

/// The differences of every case (`differences(text, proj)`), grouped: one line per set of
/// differing paths and form, with the CRSs that have it.
pub fn grouped(corpus: &[(String, String, String, Value)], differences: fn(&str, &Value) -> String) -> String {
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get().min(4));
    let mut found: Vec<(usize, String, String, String)> = std::thread::scope(|s| {
        // Each thread takes one text in `threads`, as some kinds of CRS take longer than others.
        let handles: Vec<_> = (0..threads)
            .map(|t| {
                s.spawn(move || {
                    let part = corpus.iter().enumerate().skip(t).step_by(threads);
                    part.map(|(i, (code, form, text, proj))| (i, differences(text, proj), form.clone(), code.clone())).collect::<Vec<_>>()
                })
            })
            .collect();
        handles.into_iter().flat_map(|h| h.join().unwrap()).collect()
    });
    found.sort_unstable_by_key(|f| f.0);
    let mut groups: BTreeMap<(String, String), Vec<String>> = BTreeMap::new();
    for (_, d, form, code) in found {
        if !d.is_empty() {
            groups.entry((d, form)).or_default().push(code);
        }
    }
    let mut out = String::new();
    for ((d, form), codes) in groups {
        writeln!(out, "{form}\t{d}\t{}", codes.join(" ")).unwrap();
    }
    out
}

/// Compares the grouped differences with those recorded in `path`, or records them with
/// `TERRIO_RECORD=1`; on a change, panics with the CRSs it moves.
pub fn check_recorded(path: &str, found: &str) {
    if std::env::var("TERRIO_RECORD").as_deref() == Ok("1") {
        std::fs::write(path, found).unwrap();
        return;
    }
    // Line by line, as a checkout may end lines with CRLF.
    let recorded = std::fs::read_to_string(path).unwrap_or_default().replace("\r\n", "\n");
    if recorded != found {
        // Per CRS and form, so that a change shows which CRSs it moves.
        let split = |text: &str| -> HashSet<String> {
            text.lines()
                .flat_map(|l| {
                    let mut f = l.splitn(3, '\t');
                    let (form, d, codes) = (f.next().unwrap(), f.next().unwrap(), f.next().unwrap_or(""));
                    codes.split(' ').map(move |c| format!("{c}\t{form}\t{d}")).collect::<Vec<_>>()
                })
                .collect()
        };
        let (old, new) = (split(&recorded), split(found));
        let mut gone: Vec<_> = old.difference(&new).collect();
        let mut came: Vec<_> = new.difference(&old).collect();
        gone.sort_unstable();
        came.sort_unstable();
        panic!(
            "differences from PROJ 9.9.1 changed: {} recorded lines gone, {} new (record a deliberate change with TERRIO_RECORD=1)\nno longer:\n{}\nnew:\n{}",
            gone.len(),
            came.len(),
            gone.iter().take(20).map(|l| l.as_str()).collect::<Vec<_>>().join("\n"),
            came.iter().take(20).map(|l| l.as_str()).collect::<Vec<_>>().join("\n")
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Map, json};

    /// Rust copy of `scripts/gen_projjson_corpus.py::strip`, used to check that its filter rules
    /// agree with `flatten`.
    fn strip(value: &Value, field: &str) -> Value {
        match value {
            Value::Object(o) => {
                let is_crs = o.get("type").and_then(Value::as_str).is_some_and(|t| t.ends_with("CRS"));
                let kept = |k: &str| -> bool {
                    if matches!(k, "id" | "ids") {
                        return is_crs || matches!(field, "method" | "parameters");
                    }
                    if k == "name" {
                        return !matches!(field, "axis" | "conversion");
                    }
                    !LEFT_OUT.contains(&k) && !matches!(k, "abbreviation" | "members" | "accuracy")
                };
                let mut out = Map::new();
                for (k, v) in o {
                    if kept(k) {
                        out.insert(k.clone(), strip(v, k));
                    }
                }
                Value::Object(out)
            }
            Value::Array(a) => Value::Array(a.iter().map(|v| strip(v, field)).collect()),
            _ => value.clone(),
        }
    }

    #[test]
    fn path_collision_is_not_hidden_by_matching_second_leaf() {
        let ours = json!({
            "type": "ProjectedCRS",
            "conversion": {
                "parameters": [
                    { "name": "lat_1", "value": 10.0, "unit": "degree" },
                    { "name": "lat_1", "value": 20.0, "unit": "degree" }
                ]
            }
        });
        let proj = json!({
            "type": "ProjectedCRS",
            "conversion": {
                "parameters": [
                    { "name": "lat_1", "value": 20.0, "unit": "degree" }
                ]
            }
        });
        assert_eq!(compare(&ours, &proj), "conversion.parameters[lat_1]*2");
    }

    #[test]
    fn rust_strip_copy_and_flatten_agree_on_left_out_fields() {
        let raw = json!({
            "$schema": "https://proj.org/schemas/v0.7/projjson.schema.json",
            "type": "ProjectedCRS",
            "name": "Example CRS",
            "id": { "authority": "EPSG", "code": 9999 },
            "ids": [{ "authority": "EPSG", "code": 9999 }],
            "usages": [{ "scope": "Engineering", "area": "World", "bbox": [-90, -180, 90, 180] }],
            "scope": "Engineering",
            "area": "World",
            "bbox": { "south_latitude": -90 },
            "remarks": "CRS remark",
            "remark": "singular remark",
            "base_crs": {
                "type": "GeographicCRS",
                "name": "WGS 84",
                "id": { "authority": "EPSG", "code": 4326 },
                "datum_ensemble": {
                    "name": "WGS 84 ensemble",
                    "id": { "authority": "EPSG", "code": 6326 },
                    "members": [{ "name": "WGS 84 (G2139)" }],
                    "accuracy": "2.0"
                },
                "datum": {
                    "type": "GeodeticReferenceFrame",
                    "name": "World Geodetic System 1984",
                    "id": { "authority": "EPSG", "code": 6326 },
                    "ellipsoid": {
                        "name": "WGS 84",
                        "id": { "authority": "EPSG", "code": 7030 },
                        "semi_major_axis": 6378137,
                        "inverse_flattening": 298.257223563
                    }
                }
            },
            "conversion": {
                "name": "Ignored conversion name",
                "id": { "authority": "EPSG", "code": 16001 },
                "method": { "name": "Transverse Mercator", "id": { "authority": "EPSG", "code": 9807 } },
                "parameters": [
                    { "name": "Latitude of natural origin", "value": 0.0, "unit": "degree", "id": { "authority": "EPSG", "code": 8801 } }
                ]
            },
            "coordinate_system": {
                "subtype": "Cartesian",
                "axis": [
                    { "name": "Easting", "abbreviation": "E", "direction": "east", "unit": "metre", "id": { "authority": "EPSG", "code": 1 } }
                ]
            }
        });
        assert_eq!(compare(&raw, &strip(&raw, "")), "");
    }
}
