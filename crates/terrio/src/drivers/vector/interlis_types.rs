// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! The columns of an XTF import typed by the INTERLIS models (`.ili`).
//!
//! The reader gives every value as text. With the model of a class, each attribute becomes a
//! column of the type the model declares: integer, real, boolean, date, date and time, text, or
//! JSON for structures and lists. A value is never changed or dropped for the type: when one value
//! of a column does not fit the type (an `x` where the model says integer, a real that a double
//! cannot hold digit for digit, a date that is not one), the whole column is text, as the CSV,
//! GeoJSON and GML readers do, and the report lists the column with the value. `MANDATORY` is
//! counted, not enforced: a value that is missing is not an error, as the file is written as it is
//! read.

use super::ili::{Attribute, Catalog, ClassRef, Kind, Scope, Why};
use super::interlis::ClassName;
use super::interlis_gpkg::{ColumnType, InterlisImport, TextColumn, UnknownField};
use crate::vector::{Feature, FieldDef, FieldType, FieldValue, Layer};
use crate::{Error, Result};

/// A column of a table.
struct Column {
    name: String,
    /// What the model declares.
    wanted: Kind,
    /// The field of the file that holds its values; `None` when the file has none.
    source: Option<usize>,
    /// Whether the values in the file are JSON texts, which a structure or a reference with more
    /// than its identifier is.
    json: bool,
    mandatory: bool,
    /// The first value that does not fit, and how many values are missing.
    misfit: Option<String>,
    missing: usize,
    /// A field of the file named as the geometry of the class: the objects with a coordinate in it
    /// have it as geometry, the others (`<G/>`) leave an empty text here.
    geometry_field: bool,
    /// Whether any value of the field is not empty.
    seen: bool,
    /// The column holds a reference (a role), which the file may write as a structure with its basket.
    reference: bool,
    /// The name is not the attribute's: an attribute called `TID` is written to `TID_1`.
    renamed: bool,
}

impl Column {
    fn new(name: impl Into<String>, wanted: Kind, mandatory: bool) -> Self {
        Self {
            name: name.into(),
            wanted,
            source: None,
            json: false,
            mandatory,
            misfit: None,
            missing: 0,
            geometry_field: false,
            seen: false,
            reference: false,
            renamed: false,
        }
    }

    /// The type the column is written with: the model's, or text when a value does not fit.
    fn kind(&self) -> Kind {
        match (&self.misfit, self.json) {
            (None, _) => self.wanted,
            (Some(_), true) => Kind::Json,
            (Some(_), false) => Kind::Text,
        }
    }
}

/// The columns of the class of a table, and where the fields of the file go.
pub(crate) struct Typing {
    columns: Vec<Column>,
    /// Whether the class has a geometry, in the file or in the model.
    pub geometry: bool,
    /// Whether the model says the geometry is `MANDATORY`, and how many objects have none.
    geometry_mandatory: bool,
    missing_geometry: usize,
    /// The geometry attribute of the model that the file has no coordinates for (an empty `<G/>` is undefined, 3.3.11.1):
    /// a field of that name is not unknown.
    model_geometry: Option<String>,
    /// The table, for the report.
    table: String,
}

fn invalid(message: impl std::fmt::Display) -> Error {
    Error::InvalidData(format!("INTERLIS model: {message}"))
}

fn expected(kind: Kind) -> ColumnType {
    match kind {
        Kind::Integer => ColumnType::Integer,
        Kind::Float => ColumnType::Real,
        Kind::Boolean => ColumnType::Boolean,
        Kind::Date => ColumnType::Date,
        Kind::DateTime => ColumnType::DateTime,
        Kind::Json => ColumnType::Structure,
        Kind::Text | Kind::Geometry => ColumnType::Text,
    }
}

impl Typing {
    /// The columns the model gives a class: `TID`, its attributes (those of its base classes
    /// first) and the references of the associations embedded in it. The first geometry attribute
    /// is the geometry of the objects, not a column, unless the file puts the geometry elsewhere.
    fn of_class(catalog: &Catalog, class: ClassRef<'_>, table: &str, geometry: Option<&str>, report: &mut InterlisImport) -> Result<Self> {
        let mut columns = vec![Column::new("TID", Kind::Text, false)];
        let mut spatial = geometry.is_some();
        let mut geometry_mandatory = false;
        let mut model_geometry = None;
        for r in catalog.attributes(class)? {
            let scope = Scope { model: r.model, topic: r.topic };
            let mandatory = r.mandatory || catalog.mandatory_domain(scope, &r.attribute.ty);
            let kind = match resolve(catalog, scope, r.attribute, &class.class.name, report)? {
                Kind::Geometry if geometry == Some(r.attribute.name.as_str()) => {
                    geometry_mandatory = mandatory;
                    continue;
                }
                // Without geometry in the file, the first one is the geometry of the class.
                Kind::Geometry if !spatial => {
                    spatial = true;
                    geometry_mandatory = mandatory;
                    model_geometry = Some(r.attribute.name.clone());
                    continue;
                }
                Kind::Geometry => Kind::Json,
                kind => kind,
            };
            push_column(&mut columns, &class.class.name, &r.attribute.name, kind, mandatory, false)?;
        }
        for name in catalog.embedded_roles(class)? {
            push_column(&mut columns, &class.class.name, &name, Kind::Text, false, true)?;
        }
        add_missing(report, catalog.missing_bases(class));
        Ok(Self { columns, geometry: spatial, geometry_mandatory, missing_geometry: 0, model_geometry, table: table.to_string() })
    }

    /// The columns of a table of the file, or `None` when the models do not describe its class.
    pub(crate) fn of_layer(catalog: &Catalog, schema: &Layer, class: &ClassName, report: &mut InterlisImport) -> Result<Option<Self>> {
        let table = schema.name.as_str();
        let Some(qualified) = &class.qualified else {
            report.unknown_classes.push(table.to_string());
            return Ok(None);
        };
        let model = class.model().unwrap_or_default();
        if catalog.model(model).is_none() {
            add_missing(report, vec![model.to_string()]);
            return Ok(None);
        }
        let mut typing = if let Some(c) = catalog.class(qualified) {
            let mut typing = Self::of_class(catalog, c, table, class.geometry.as_deref(), report)?;
            // As for an association: objects the file gives no `TID` have none (a class may be `NO OID`, 2.5.3); `TID` comes first.
            if !schema.schema.fields().iter().any(|f| f.name == "TID") {
                typing.columns.remove(0);
            }
            typing
        } else if let Some((model, topic, association)) = catalog.association(qualified) {
            let parts = catalog.association_parts(model, topic, association)?;
            // The objects of an association have a `TID` only when the file gives one; it comes first, as in the reader.
            let mut columns: Vec<Column> =
                schema.schema.fields().iter().filter(|f| f.name == "TID").map(|f| Column::new(&f.name, Kind::Text, false)).collect();
            for (_, r) in &parts.roles {
                push_column(&mut columns, &association.name, &r.name, Kind::Text, false, true)?;
            }
            for r in &parts.attributes {
                let scope = Scope { model: r.model, topic: r.topic };
                let kind = match resolve(catalog, scope, r.attribute, &association.name, report)? {
                    Kind::Geometry => Kind::Json,
                    kind => kind,
                };
                let mandatory = r.mandatory || catalog.mandatory_domain(scope, &r.attribute.ty);
                push_column(&mut columns, &association.name, &r.attribute.name, kind, mandatory, false)?;
            }
            Self {
                columns,
                geometry: class.geometry.is_some(),
                geometry_mandatory: false,
                missing_geometry: 0,
                model_geometry: None,
                table: table.to_string(),
            }
        } else {
            report.unknown_classes.push(table.to_string());
            return Ok(None);
        };
        for (i, field) in schema.schema.fields().iter().enumerate() {
            let at = match typing.columns.iter().position(|c| c.name == field.name) {
                Some(at) => at,
                None => {
                    // The identifier is an XML attribute, not an attribute of the model.
                    let geometry_field = class.geometry.as_deref() == Some(field.name.as_str())
                        || typing.model_geometry.as_deref() == Some(field.name.as_str());
                    if field.name != "TID" && !geometry_field {
                        report.unknown_fields.push(UnknownField { table: table.to_string(), field: field.name.clone() });
                    }
                    let kind = if field.field_type == FieldType::Json { Kind::Json } else { Kind::Text };
                    let mut column = Column::new(&field.name, kind, false);
                    column.geometry_field = geometry_field;
                    typing.columns.push(column);
                    typing.columns.len() - 1
                }
            };
            typing.columns[at].source = Some(i);
            typing.columns[at].json = field.field_type == FieldType::Json;
        }
        Ok(Some(typing))
    }

    /// The columns of a class of the models that the file has no object of.
    pub(crate) fn of_empty_class(catalog: &Catalog, class: ClassRef<'_>, table: &str, report: &mut InterlisImport) -> Result<Self> {
        Self::of_class(catalog, class, table, None, report)
    }

    /// Looks at the values of a batch of features of the file: which fit the type of their column,
    /// and which are missing.
    pub(crate) fn observe(&mut self, features: &[Feature]) {
        if self.geometry_mandatory {
            self.missing_geometry += features.iter().filter(|f| f.geometry.is_none()).count();
        }
        for column in &mut self.columns {
            for feature in features {
                match column.source.and_then(|i| feature.attributes.get(i)) {
                    // A string of length zero is undefined (manual 2.8.1, 3.3.11.1), as an attribute that is not transferred: it
                    // is missing, and not a value that fails to fit the type.
                    Some(FieldValue::Text(s)) if undefined(column, s) => column.missing += usize::from(column.mandatory),
                    Some(FieldValue::Text(s)) => {
                        column.seen = true;
                        if column.misfit.is_none() && !fits(column.wanted, column.json, s) {
                            column.misfit = Some(s.clone());
                        }
                    }
                    _ => column.missing += usize::from(column.mandatory),
                }
            }
        }
    }

    /// The columns once every value has been seen: the report gets those that are text and the
    /// values missing.
    pub(crate) fn finish(&mut self, report: &mut InterlisImport) {
        // The geometry field of the class holds only what the reader could not read as geometry:
        // nothing for the empty ones, which are an undefined geometry, and a column to list otherwise.
        for column in self.columns.iter().filter(|c| c.geometry_field && c.seen) {
            report.unknown_fields.push(UnknownField { table: self.table.clone(), field: column.name.clone() });
        }
        self.columns.retain(|c| !c.geometry_field || c.seen);
        report.missing_mandatory += self.missing_geometry;
        for column in &self.columns {
            report.missing_mandatory += column.missing;
            // A column of the file's structures is JSON, not text. It is listed unless it is a reference, which
            // the file writes as a structure when it has a basket, or the model says it is a structure.
            if let Some(example) = &column.misfit
                && (column.kind() == Kind::Text || (column.json && !column.reference && column.wanted != Kind::Json))
            {
                report.text_columns.push(TextColumn {
                    table: self.table.clone(),
                    column: column.name.clone(),
                    expected: expected(column.wanted),
                    written: if column.json { ColumnType::Structure } else { ColumnType::Text },
                    example: example.chars().take(80).collect(),
                });
            }
        }
    }

    /// The table without features.
    pub(crate) fn schema(&self, name: &str) -> Layer {
        let mut layer = Layer::new(name);
        for column in &self.columns {
            let field_type = match column.kind() {
                Kind::Integer => FieldType::Integer,
                Kind::Float => FieldType::Float,
                Kind::Boolean => FieldType::Boolean,
                Kind::Date => FieldType::Date,
                Kind::DateTime => FieldType::DateTime,
                Kind::Json => FieldType::Json,
                Kind::Text | Kind::Geometry => FieldType::Text,
            };
            layer.add_field(FieldDef::new(&column.name, field_type));
        }
        layer
    }

    /// The values of a feature of the file (all text) as the columns have them.
    pub(crate) fn convert(&self, feature: &mut Feature) {
        let mut old = std::mem::take(&mut feature.attributes);
        feature.attributes = self
            .columns
            .iter()
            .map(|c| match c.source.and_then(|i| old.get_mut(i)) {
                // Undefined is NULL in a typed column; a text column keeps the empty text of the file, as the import without models does.
                Some(FieldValue::Text(s)) if undefined(c, s) && !matches!(c.kind(), Kind::Text | Kind::Geometry) => FieldValue::Null,
                Some(FieldValue::Text(s)) => value(c.kind(), std::mem::take(s)),
                _ => FieldValue::Null,
            })
            .collect();
    }
}

/// The kind of an attribute. A type whose model was not given makes the column text; one that no
/// model defines is an error naming the attribute.
fn resolve(catalog: &Catalog, scope: Scope<'_>, attribute: &Attribute, owner: &str, report: &mut InterlisImport) -> Result<Kind> {
    match catalog.kind(scope, &attribute.ty) {
        Ok(kind) => Ok(kind),
        // A structure of the type that is not valid: its own error.
        Err(e) => match e.why {
            Why::Invalid(error) => Err(error),
            Why::Undefined { missing } if !missing.is_empty() => {
                add_missing(report, missing);
                Ok(Kind::Text)
            }
            Why::Limit => Err(invalid(format!("the type of {owner}.{} is {}", attribute.name, e.name))),
            Why::Undefined { .. } => {
                Err(invalid(format!("the type {} of {owner}.{} is not defined by the models given", e.name, attribute.name)))
            }
        },
    }
}

/// Adds the column of an attribute of the model. Names are case-sensitive (manual 2.2.2), so `Name`
/// and `name` are two attributes and two columns, each typed as the model says (the GeoPackage writer
/// numbers the second, as it does for a field of the file). A name that is already a column is an
/// error: within the domain of a name each name has one definition (manual, glossary «Domain of a
/// name»), and an embedded role is written like an attribute of its class (3.3.9.1). That covers
/// `TID_1`, where the rename of an attribute called `TID` made the clash, as `Collected::claim`
/// refuses it for the file. `fid` is the key of the table, not a column.
fn push_column(columns: &mut Vec<Column>, owner: &str, attribute: &str, kind: Kind, mandatory: bool, reference: bool) -> Result<()> {
    let name = super::interlis::attribute_column(attribute);
    if name.eq_ignore_ascii_case("fid") {
        return Err(invalid(format!("{owner}.{attribute} is called fid, which is the key of the GeoPackage table")));
    }
    // `Name` and `name` are two attributes; but a column that a rename made may not clash in any case, as in `Collected::claim`.
    let renamed = name != attribute;
    if columns.iter().any(|c| c.name == name || ((renamed || c.renamed) && c.name.eq_ignore_ascii_case(&name))) {
        return Err(invalid(format!("two attributes of {owner} are both written to the column {name}")));
    }
    let mut column = Column::new(name, kind, mandatory);
    column.reference = reference;
    column.renamed = renamed;
    columns.push(column);
    Ok(())
}

fn add_missing(report: &mut InterlisImport, models: Vec<String>) {
    for model in models {
        if !report.missing_models.contains(&model) {
            report.missing_models.push(model);
        }
    }
    report.missing_models.sort();
}

/// Whether a value of the file is undefined: an empty text, or the JSON text of one in a column of
/// structures (the reader writes a text as JSON when another object of the class has a structure).
fn undefined(column: &Column, s: &str) -> bool {
    s.is_empty() || (column.json && s == "\"\"")
}

/// Whether a value written in the file can be a value of `kind`, for a column whose values are
/// JSON texts when `json`.
fn fits(kind: Kind, json: bool, s: &str) -> bool {
    match kind {
        // The file holds structures as JSON; a plain text is not one.
        Kind::Json => json,
        _ if json => false,
        Kind::Text | Kind::Geometry => true,
        Kind::Integer => integer(s).is_some(),
        Kind::Float => real(s).is_some(),
        Kind::Boolean => matches!(s, "true" | "false"),
        Kind::Date => date(s),
        Kind::DateTime => s.split_once('T').is_some_and(|(d, t)| date(d) && time(t)),
    }
}

/// The value of a text that [`fits`] `kind`.
fn value(kind: Kind, s: String) -> FieldValue {
    match kind {
        Kind::Integer => integer(&s).map_or_else(|| FieldValue::Text(s), FieldValue::Integer),
        Kind::Float => real(&s).map_or_else(|| FieldValue::Text(s), FieldValue::Float),
        Kind::Boolean => FieldValue::Boolean(s == "true"),
        Kind::Date => FieldValue::Date(s),
        Kind::DateTime => FieldValue::DateTime(s),
        Kind::Text | Kind::Json | Kind::Geometry => FieldValue::Text(s),
    }
}

/// A whole number as the manual writes it (3.3.11.4: no leading zeros; 2.2.4 for the digits): an optional sign and digits,
/// without leading zeros.
fn integer(s: &str) -> Option<i64> {
    let digits = s.strip_prefix(['+', '-']).unwrap_or(s);
    let plain = !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) && (digits.len() == 1 || !digits.starts_with('0'));
    if plain { s.parse().ok() } else { None }
}

/// A decimal or float number as the manual writes it (3.3.11.4; the digits are 2.2.4): `[+-]int[.digits][e[+-]digits]`, with
/// at most one leading zero. It must be finite and survive the double digit for digit: a value
/// that would be rounded is not one, and the column stays text.
fn real(s: &str) -> Option<f64> {
    let (mantissa, exponent) = match s.split_once(['e', 'E']) {
        Some((m, e)) => (m, Some(e)),
        None => (s, None),
    };
    let unsigned = mantissa.strip_prefix(['+', '-']).unwrap_or(mantissa);
    let (whole, fraction) = match unsigned.split_once('.') {
        Some((w, f)) => (w, Some(f)),
        None => (unsigned, None),
    };
    let digits = |d: &str| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit());
    let ok = digits(whole)
        && (whole.len() == 1 || !whole.starts_with('0'))
        && fraction.is_none_or(digits)
        && exponent.is_none_or(|e| digits(e.strip_prefix(['+', '-']).unwrap_or(e)));
    let v: f64 = s.parse().ok().filter(|v: &f64| ok && v.is_finite())?;
    (canonical(s) == canonical(&format!("{v:e}"))).then_some(v)
}

/// The exponent of a number, which saturates when it does not fit an `i64` (it is not zero).
fn exponent(e: &str) -> i64 {
    e.parse().unwrap_or(if e.starts_with('-') { i64::MIN } else { i64::MAX })
}

/// A decimal number as sign, significant digits and the power of ten of the last one, so that two
/// writings of one value are equal.
fn canonical(s: &str) -> (bool, String, i64) {
    let negative = s.starts_with('-');
    let s = s.trim_start_matches(['+', '-']);
    let (mantissa, exponent) = s.split_once(['e', 'E']).map_or((s, 0i64), |(m, e)| (m, exponent(e)));
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let mut digits = format!("{whole}{fraction}").trim_start_matches('0').to_string();
    // Saturating, as an exponent may be as large as a number written in the file can make it: no such value equals a double.
    let mut power = exponent.saturating_sub(fraction.len() as i64);
    while digits.ends_with('0') {
        digits.pop();
        power = power.saturating_add(1);
    }
    if digits.is_empty() { (false, digits, 0) } else { (negative, digits, power) }
}

/// `YYYY-MM-DD` of the Gregorian calendar, the format `INTERLIS.XMLDate` defines (manual 2.8.7),
/// whose year goes from 1582 to 2999.
fn date(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return false;
    }
    let part = |r: std::ops::Range<usize>| -> Option<u32> {
        s.get(r).filter(|t| t.bytes().all(|c| c.is_ascii_digit())).and_then(|t| t.parse().ok())
    };
    let (Some(year), Some(month), Some(day)) = (part(0..4), part(5..7), part(8..10)) else { return false };
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => 28 + u32::from(leap),
        _ => return false,
    };
    (1582..=2999).contains(&year) && (1..=days).contains(&day)
}

/// `hh:mm:ss` with optional decimals of the second. `INTERLIS.XMLDateTime` is `YYYY-MM-DD"T"hh:mm:ss` (manual
/// 2.8.7: `Hours/2 ":" Minutes ":" Seconds`, hours in UTC): it has no zone designator, so `Z` or `+hh:mm` is not a value.
fn time(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() < 8 || b[2] != b':' || b[5] != b':' {
        return false;
    }
    let part = |r: std::ops::Range<usize>| -> Option<u32> {
        s.get(r).filter(|t| t.bytes().all(|c| c.is_ascii_digit())).and_then(|t| t.parse().ok())
    };
    let (Some(hours), Some(minutes), Some(seconds)) = (part(0..2), part(3..5), part(6..8)) else { return false };
    let Some(fraction) = s.get(8..) else { return false };
    let decimals = |f: &str| !f.is_empty() && f.bytes().all(|c| c.is_ascii_digit());
    hours < 24 && minutes < 60 && seconds < 60 && (fraction.is_empty() || fraction.strip_prefix('.').is_some_and(decimals))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_text_makes_a_fit_rule_crash() {
        let long = "9".repeat(10_000);
        let odd = [
            "",
            " ",
            "+",
            "-",
            "e",
            "1e",
            "e1",
            ".",
            "1.",
            ".1",
            "1..2",
            "\u{0661}",
            "2020-0\u{e9}-01",
            "2020-01-01T",
            "T",
            "2020-01-01T\u{e9}:00:00",
            "1e+",
            "--1",
            &long,
            "9223372036854775808",
            "-9223372036854775809",
        ];
        for s in odd {
            for kind in [Kind::Integer, Kind::Float, Kind::Boolean, Kind::Date, Kind::DateTime, Kind::Text, Kind::Json] {
                for json in [false, true] {
                    let _ = fits(kind, json, s);
                }
            }
        }
        assert!(!fits(Kind::Integer, false, "9223372036854775808") && fits(Kind::Integer, false, "-9223372036854775808"));
    }

    #[test]
    fn a_number_with_an_exponent_beyond_i64_is_text_and_never_a_crash() {
        for s in [
            "0.5e-9223372036854775808",
            "0.5e-99999999999999999999999",
            "1e99999999999999999999999",
            "1e-99999999999999999999999",
            "0e99999999999999999999999",
            "10e9223372036854775807",
            "1.5e9223372036854775807",
        ] {
            // Whether it fits is not the point: it must be decided without overflowing.
            let _ = fits(Kind::Float, false, s);
        }
        assert!(!fits(Kind::Float, false, "0.5e-9223372036854775808"));
        assert!(!fits(Kind::Float, false, "1e-99999999999999999999999"));
        assert!(fits(Kind::Float, false, "1.5e3") && fits(Kind::Float, false, "0.1"));
    }
}
