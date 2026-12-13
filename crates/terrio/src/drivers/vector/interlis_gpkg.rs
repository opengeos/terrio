// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! An INTERLIS 2.3 transfer file (XTF) written as a GeoPackage that keeps its relations.
//!
//! The tables of the classes are those of a conversion (see the XTF reader): references stay there
//! as `TID`s. Each reference also becomes a pair of `fid`s in a mapping table of OGC Related Tables
//! (18-000): one mapping table for each reference attribute or role of a class, and one for each
//! association, a class whose objects have no `TID` and refer to two others. A relation joins two
//! tables, so references to objects of several classes are split, one mapping table each.
//!
//! Without the model, a class without `TID` that refers to one object, or to more than two, says
//! nothing about what it joins: it is reported and not related.
//!
//! With the INTERLIS models (`.ili`), the columns take the types the model declares, the classes
//! without objects get empty tables, and what the models do not say is reported (see
//! `interlis_types`). Without them the output is that of a conversion.

use super::geopackage::Builder;
use super::ili::Catalog;
use super::interlis::{self, Index};
use super::interlis_types::Typing;
use crate::vector::Layer;
use crate::{Error, Result};
use std::collections::{BTreeMap, BTreeSet};

/// What an import wrote.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct InterlisImport {
    /// The tables of the classes.
    pub tables: usize,
    /// The relations registered in `gpkgext_relations`.
    pub relations: usize,
    /// References that resolve to no object: the file does not hold the `TID`, or not in the
    /// basket the `BID` names.
    pub dangling: usize,
    /// Objects of an association that lack one or both of its references, which join nothing.
    pub unpaired: usize,
    /// References inside structures, which stay in their JSON values only.
    pub nested: usize,
    /// Reference fields and associations that point to several classes, split into one relation
    /// for each.
    pub split: usize,
    /// Classes without `TID` whose references are not in exactly two fields, which are not related.
    pub unrelated: Vec<String>,
    /// With models: the models that the file or a model given names and that were not given. What
    /// depends on them is text, as without models.
    pub missing_models: Vec<String>,
    /// With models: the tables of classes that no model given types (one that none defines, or whose
    /// objects come from two models under the same `Topic.Class`), written as without models.
    pub unknown_classes: Vec<String>,
    /// With models: the fields of the file that the model of their class does not have, kept as
    /// text or JSON.
    pub unknown_fields: Vec<UnknownField>,
    /// With models: the columns where a value does not fit the type of the model, which are text
    /// (JSON for structures), with the first such value.
    pub text_columns: Vec<TextColumn>,
    /// With models: the tables of classes of the models that the file has no object of.
    pub empty_tables: usize,
    /// With models: the values of `MANDATORY` attributes that the file does not have. They are
    /// counted, not refused.
    pub missing_mandatory: usize,
}

/// A field of the file that is not a column of the model of its class: one the model does not have, or
/// the geometry field of the class when it held what the reader could not read as geometry.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct UnknownField {
    /// The table.
    pub table: String,
    /// The field.
    pub field: String,
}

impl std::fmt::Display for UnknownField {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}", self.table, self.field)
    }
}

/// A type of a column of the report. The JSON names are `integer`, `real`, `boolean`, `date`,
/// `date and time`, `structure` and `text`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(into = "&'static str")]
#[non_exhaustive]
pub enum ColumnType {
    /// An integer.
    Integer,
    /// A real number.
    Real,
    /// A boolean.
    Boolean,
    /// A date.
    Date,
    /// A date and time.
    DateTime,
    /// A structure, which the column holds as JSON.
    Structure,
    /// Text.
    Text,
}

impl ColumnType {
    /// The name the report uses.
    pub fn name(self) -> &'static str {
        match self {
            Self::Integer => "integer",
            Self::Real => "real",
            Self::Boolean => "boolean",
            Self::Date => "date",
            Self::DateTime => "date and time",
            Self::Structure => "structure",
            Self::Text => "text",
        }
    }
}

impl From<ColumnType> for &'static str {
    fn from(t: ColumnType) -> Self {
        t.name()
    }
}

/// A column that is not of the type of the model: `written` (text, or a structure as JSON) where
/// the model declares `expected`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct TextColumn {
    /// The table.
    pub table: String,
    /// The column.
    pub column: String,
    /// The type the model declares.
    pub expected: ColumnType,
    /// The type the column is written with: text when a value does not fit the model's type, a
    /// structure (JSON) when the file writes a structure there (manual 3.3.11.2: a text is a string).
    pub written: ColumnType,
    /// A value that does not fit it (up to 80 characters).
    pub example: String,
}

/// A mapping table to write.
struct Mapping {
    name: String,
    base: usize,
    related: usize,
    pairs: Pairs,
}

/// The `fid`s a mapping table joins, from the first.
type Pairs = Vec<(u32, u32)>;

/// The references of a field: the `fid` that holds each and what it points to.
type References = Vec<(u32, Option<interlis::Target>)>;

/// The relations of the layers `schemas`, from the references of `index`.
fn plan(schemas: &[Layer], index: &Index, report: &mut InterlisImport) -> Vec<Mapping> {
    let mut by_layer: Vec<BTreeMap<u32, References>> = schemas.iter().map(|_| BTreeMap::new()).collect();
    for r in &index.references {
        let target = index.target(r);
        report.dangling += usize::from(target.is_none());
        by_layer[r.layer as usize].entry(r.field).or_default().push((r.fid, target));
    }
    let short = |i: usize| schemas[i].name.rsplit('.').next().unwrap_or_default();
    let mut out = Vec::new();
    for (li, fields) in by_layer.iter().enumerate() {
        if index.identified.contains(&(li as u32)) {
            for (&field, references) in fields {
                let mut groups: BTreeMap<usize, Vec<(u32, u32)>> = BTreeMap::new();
                for &(fid, target) in references {
                    if let Some(t) = target {
                        groups.entry(t.layer as usize).or_default().push((fid + 1, t.fid + 1));
                    }
                }
                let name = format!("{}__{}", schemas[li].name, schemas[li].schema.fields()[field as usize].name);
                split(&mut out, report, &name, groups.into_iter().map(|(to, pairs)| ((li, to), pairs)).collect(), |(_, to)| {
                    (short(to).to_string(), schemas[to].name.clone())
                });
            }
        } else if fields.len() == 2 {
            // Per object, each end it has a reference in, resolved or not.
            let mut ends: BTreeMap<u32, [Option<Option<interlis::Target>>; 2]> = BTreeMap::new();
            for (side, references) in fields.values().enumerate() {
                for &(fid, target) in references {
                    ends.entry(fid).or_default()[side] = Some(target);
                }
            }
            // The objects with a reference at each end; one with a dangling end is counted above.
            let both = ends.values().filter(|e| e.iter().all(Option::is_some)).count();
            report.unpaired += index.objects_in(li as u32) - both;
            let mut groups: BTreeMap<(usize, usize), Vec<(u32, u32)>> = BTreeMap::new();
            for [a, b] in ends.into_values() {
                if let (Some(Some(a)), Some(Some(b))) = (a, b) {
                    groups.entry((a.layer as usize, b.layer as usize)).or_default().push((a.fid + 1, b.fid + 1));
                }
            }
            let name = format!("{}__link", schemas[li].name);
            split(&mut out, report, &name, groups.into_iter().collect(), |(a, b)| {
                (format!("{}__{}", short(a), short(b)), format!("{}__{}", schemas[a].name, schemas[b].name))
            });
        } else if !fields.is_empty() {
            report.unrelated.push(schemas[li].name.clone());
        }
    }
    report.relations = out.len();
    out
}

/// The mapping tables of one field or association: `name`, followed by the classes joined when
/// there are several. `class_names` gives the classes of a group as `(short, full)` names, the
/// latter for classes that share their short name.
fn split(
    out: &mut Vec<Mapping>,
    report: &mut InterlisImport,
    name: &str,
    groups: Vec<((usize, usize), Pairs)>,
    class_names: impl Fn((usize, usize)) -> (String, String),
) {
    let several = groups.len() > 1;
    report.split += usize::from(several);
    let suffixes: Vec<_> = groups.iter().map(|(classes, _)| class_names(*classes)).collect();
    let distinct = suffixes.iter().map(|(short, _)| short.to_ascii_lowercase()).collect::<BTreeSet<_>>().len() == suffixes.len();
    for (((base, related), pairs), (short, full)) in groups.into_iter().zip(suffixes) {
        let name = if several { format!("{name}__{}", if distinct { short } else { full }) } else { name.to_string() };
        out.push(Mapping { name, base, related, pairs });
    }
}

fn relate(builder: &mut Builder, schemas: &[Layer], spatial: &[bool], mappings: Vec<Mapping>) -> Result<()> {
    for m in mappings {
        let kind = if spatial[m.related] { "features" } else { "attributes" };
        builder.add_relation(&m.name, &schemas[m.base].name, &schemas[m.related].name, kind, &m.pairs)?;
    }
    Ok(())
}

/// The layer as it is written: with the CRS, when it has geometries.
fn located(layer: Layer, spatial: bool, epsg: Option<u32>) -> Layer {
    match epsg {
        Some(code) if spatial => layer.with_epsg(code),
        _ => layer,
    }
}

fn check_names(schemas: &[Layer]) -> Result<()> {
    let reserved = |n: &str| ["gpkg_", "gpkgext_", "sqlite_", "rtree_"].iter().any(|p| n.to_ascii_lowercase().starts_with(p));
    match schemas.iter().find(|s| reserved(&s.name)) {
        Some(s) => Err(Error::InvalidArgument(format!("'{}' is a reserved GeoPackage table name", s.name))),
        None => Ok(()),
    }
}

fn check_epsg(epsg: Option<u32>) -> Result<()> {
    match epsg {
        Some(code) => crate::crs::SpatialRef::from_epsg(code).map(drop),
        None => Ok(()),
    }
}

/// What the imports need once the file is read.
struct Begun {
    /// The models the header names.
    header: Vec<String>,
    /// The class of the objects of each table.
    classes: Vec<interlis::ClassName>,
    report: InterlisImport,
    mappings: Vec<Mapping>,
}

/// What both imports do once the file is read: refuse a file with nothing to import, take the
/// header and the classes of the objects out of the index, check the names, and plan the relations.
fn begin(mut index: Index, schemas: &[Layer], models: bool) -> Result<Begun> {
    if schemas.is_empty() && !models {
        return Err(Error::InvalidData("INTERLIS: no objects found".into()));
    }
    let (header, classes) = (std::mem::take(&mut index.models), std::mem::take(&mut index.classes));
    check_names(schemas)?;
    let mut report = InterlisImport { tables: schemas.len(), nested: index.nested, ..Default::default() };
    let mappings = plan(schemas, &index, &mut report);
    Ok(Begun { header, classes, report, mappings })
}

/// The table as it is declared to the writer: a table with a geometry has a geometry type, which
/// the writer takes as spatial whatever its field names, and the generic one leaves the type to the
/// values.
fn declared(table: &Layer, spatial: bool) -> Layer {
    let mut table = table.clone();
    if spatial {
        table.geom_type = Some(crate::vector::GeometryType::GeometryCollection);
    }
    table
}

/// The tables of the classes of the models the file names that it has no object of, with their
/// columns.
fn empty_tables(
    catalog: &Catalog,
    header: &[String],
    classes: &[interlis::ClassName],
    taken: &[Layer],
    report: &mut InterlisImport,
) -> Result<Vec<(Layer, Typing)>> {
    // SQLite names are not case sensitive, INTERLIS ones are (manual 2.2.2): two classes of one model
    // that differ only in case cannot both be a table. Between two models the table of a name is already
    // shared (the file does not say which model an object is of), and so is it when they differ in case.
    // A class of the models that differs in case from a table of the file only has no table: the
    // file's class is the one listed in `unknown_classes`.
    let mut names: BTreeSet<String> = taken.iter().map(|l| l.name.to_lowercase()).collect();
    let mut by_model: BTreeMap<(String, String), String> = BTreeMap::new();
    let mut out = Vec::new();
    // The models of the header, and those the objects name (a header may be left out).
    let used = classes.iter().filter_map(interlis::ClassName::model);
    for name in header.iter().map(String::as_str).chain(used).collect::<BTreeSet<_>>() {
        let Some(model) = catalog.model(name) else { continue };
        for topic in model.topics.iter().filter(|t| !t.is_abstract) {
            for class in catalog.concrete_classes(model, topic) {
                // The table is named after the topic that defines the class, as the objects' tables are.
                let owner = class.topic.map_or(topic.name.as_str(), |t| t.name.as_str());
                let table = format!("{owner}.{}", class.class.name);
                if let Some(other) = by_model.insert((name.to_string(), table.to_lowercase()), table.clone()).filter(|o| *o != table) {
                    return Err(Error::InvalidData(format!(
                        "INTERLIS model {name}: the tables '{other}' and '{table}' differ only in case, which a GeoPackage does not tell apart"
                    )));
                }
                if !names.insert(table.to_lowercase()) {
                    continue;
                }
                let mut typing = Typing::of_empty_class(catalog, class, &table, report)?;
                typing.finish(report);
                out.push((typing.schema(&table), typing));
                report.empty_tables += 1;
            }
        }
    }
    Ok(out)
}

/// The models that the file names (in its header) and the catalog lacks.
fn absent(catalog: &Catalog, header: &[String], report: &mut InterlisImport) {
    for model in header {
        if catalog.model(model).is_none() && !report.missing_models.contains(model) {
            report.missing_models.push(model.clone());
        }
    }
    report.missing_models.sort();
}

/// Imports the XTF file at `src` as the GeoPackage `dst`, which is replaced only on success.
/// `epsg` is the CRS of the geometries, which the file does not declare. `models` are INTERLIS
/// model files (`.ili`) or directories of them: with them the columns have the types of the
/// models (see [`InterlisImport`]), and without them every value is text or JSON. Memory grows with
/// the number of objects, not with the size of the file.
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
pub fn import_interlis_gpkg(src: &str, dst: &str, epsg: Option<u32>, models: &[String]) -> Result<InterlisImport> {
    use crate::formats::VectorDriver;
    use crate::stream::GpkgLayersSink;
    use std::path::Path;

    crate::formats::check_allowed(src, Some(crate::formats::Kind::Vector))?;
    check_epsg(epsg)?;
    if crate::stream::same_dataset(src, dst, VectorDriver::GPKG) {
        return Err(Error::InvalidArgument("the source and the output are the same file".into()));
    }
    // Read first: a model that cannot be read stops the import before the file is.
    let catalog = if models.is_empty() { None } else { Some(Catalog::load(models)?) };
    let (streams, index) = interlis::open_indexed(src)?;
    let spatial: Vec<bool> = streams.iter().map(|s| s.spatial).collect();
    let mut features = Vec::new();
    let mut schemas = Vec::new();
    for (stream, &spatial) in streams.into_iter().zip(&spatial) {
        let layer = located(crate::dataset::fix_layer(stream.layer, src, VectorDriver::Interlis), spatial, epsg);
        schemas.push(layer);
        features.push(stream.features);
    }
    let mut begun = begin(index, &schemas, catalog.is_some())?;

    // What the models say: a first pass over the values of every typed table, which the temporary
    // files of the reader allow without reading the XML again.
    let Typed { typings, tables: schemas, spatial } = type_tables(catalog.as_ref(), &mut begun, schemas, spatial, epsg, |i, typing| {
        let mut again = features[i].reopen();
        loop {
            let batch = again.next_features(65_536, 8 << 20)?;
            if batch.is_empty() {
                return Ok(());
            }
            typing.observe(&batch);
        }
    })?;

    let declared: Vec<Layer> = schemas.iter().zip(&spatial).map(|(layer, &spatial)| declared(layer, spatial)).collect();
    let aspatial: Vec<bool> = spatial.iter().map(|s| !s).collect();

    // A journal or write-ahead log beside the output, left by the database replaced or by one
    // since deleted, would be applied to the new one.
    let target = Path::new(dst);
    let existing = std::fs::canonicalize(target).unwrap_or_else(|_| target.into());
    if crate::drivers::sqlite_edit::has_hot_journal(&existing)? {
        return Err(Error::Unsupported(format!("'{dst}' has a hot rollback journal; open it with SQLite to recover it first")));
    }
    crate::drivers::sqlite_edit::ensure_no_wal(&existing)?;

    // Written beside the output and renamed over it, so that a failure leaves what was there.
    crate::drivers::gtiff_update::replace_file(target, |file| {
        let mut sink = GpkgLayersSink::create_with(|| file.try_clone(), &declared, false, "fid", &aspatial)?
            .ok_or_else(|| Error::Unsupported("a class has a field the GeoPackage cannot hold as an attribute".into()))?;
        for (i, mut rows) in features.into_iter().enumerate() {
            loop {
                let mut batch = rows.next_features(65_536, 8 << 20)?;
                if batch.is_empty() {
                    break;
                }
                if let Some(typing) = &typings[i] {
                    batch.iter_mut().for_each(|f| typing.convert(f));
                }
                let mut chunk = Layer::new(&schemas[i].name);
                chunk.schema = schemas[i].schema.clone();
                chunk.features = batch;
                sink.write(i, &chunk)?;
            }
        }
        sink.finish_with(|builder| relate(builder, &schemas, &spatial, begun.mappings))
    })?;
    Ok(begun.report)
}

/// The tables to write and how the models type them.
struct Typed {
    /// The typing of each table of the file, when a model describes its class.
    typings: Vec<Option<Typing>>,
    /// The tables as they are written: those of the file, then the empty ones of the models.
    tables: Vec<Layer>,
    /// Whether each table has a geometry.
    spatial: Vec<bool>,
}

/// What the models say about the tables of the file, for both imports: the report, the typing of
/// each table (`observe` shows it the values of table `i`) and the empty tables of the models.
fn type_tables(
    catalog: Option<&Catalog>,
    begun: &mut Begun,
    schemas: Vec<Layer>,
    spatial: Vec<bool>,
    epsg: Option<u32>,
    mut observe: impl FnMut(usize, &mut Typing) -> Result<()>,
) -> Result<Typed> {
    let Begun { header, classes, report, .. } = begun;
    let mut typings: Vec<Option<Typing>> = schemas.iter().map(|_| None).collect();
    let mut empty = Vec::new();
    if let Some(catalog) = catalog {
        absent(catalog, header, report);
        for (i, schema) in schemas.iter().enumerate() {
            let Some(mut typing) = Typing::of_layer(catalog, schema, &classes[i], report)? else { continue };
            observe(i, &mut typing)?;
            typing.finish(report);
            typings[i] = Some(typing);
        }
        empty = empty_tables(catalog, header, classes, &schemas, report)?;
    }
    report.tables += empty.len();
    let (tables, spatial) = typed_tables(schemas, spatial, &typings, empty, epsg);
    check_names(&tables)?;
    Ok(Typed { typings, tables, spatial })
}

/// The tables as they are written: those of the file, typed when a model describes them, then the
/// empty ones of the models; with whether each has a geometry.
fn typed_tables(
    schemas: Vec<Layer>,
    spatial: Vec<bool>,
    typings: &[Option<Typing>],
    empty: Vec<(Layer, Typing)>,
    epsg: Option<u32>,
) -> (Vec<Layer>, Vec<bool>) {
    let mut tables = Vec::new();
    let mut geometries = Vec::new();
    let from_file = schemas.into_iter().zip(spatial).zip(typings);
    for ((schema, has_geometry), typing) in from_file {
        let has_geometry = has_geometry || typing.as_ref().is_some_and(|t| t.geometry);
        let schema = match typing {
            Some(t) => t.schema(&schema.name),
            None => schema,
        };
        tables.push(located(schema, has_geometry, epsg));
        geometries.push(has_geometry);
    }
    for (schema, typing) in empty {
        tables.push(located(schema, typing.geometry, epsg));
        geometries.push(typing.geometry);
    }
    (tables, geometries)
}

/// [`import_interlis_gpkg`] in memory: the XTF `bytes` (up to 256 MiB) as the bytes of a
/// GeoPackage. `models` are the `.ili` files as (name, bytes), among which `IMPORTS` are resolved.
pub fn import_interlis_gpkg_bytes(bytes: &[u8], epsg: Option<u32>, models: &[(String, Vec<u8>)]) -> Result<(Vec<u8>, InterlisImport)> {
    check_epsg(epsg)?;
    crate::formats::check_allowed_bytes("upload.xtf", bytes, Some(crate::formats::Kind::Vector))?;
    let catalog = if models.is_empty() { None } else { Some(Catalog::from_files(models)?) };
    let (mut layers, index) = interlis::read_indexed(bytes)?;
    let spatial: Vec<bool> = layers.iter().map(|l| l.features.iter().any(|f| f.geometry.is_some())).collect();
    let mut begun = begin(index, &layers, catalog.is_some())?;
    let shapes = layers.iter().map(|l| {
        let mut shape = Layer::new(&l.name);
        shape.schema = l.schema.clone();
        shape
    });
    let Typed { typings, tables, spatial } = type_tables(catalog.as_ref(), &mut begun, shapes.collect(), spatial, epsg, |i, typing| {
        typing.observe(&layers[i].features);
        Ok(())
    })?;
    for (layer, typing) in layers.iter_mut().zip(&typings) {
        if let Some(typing) = typing {
            layer.features.iter_mut().for_each(|f| typing.convert(f));
        }
    }
    let mut builder = Builder::new();
    for (i, table) in tables.iter().enumerate() {
        // The features are those of the file, converted, in the table the typing gives; the tables
        // of the models that the file has no object of have none.
        let mut table = declared(table, spatial[i]);
        if let Some(layer) = layers.get_mut(i) {
            table.features = std::mem::take(&mut layer.features);
        }
        builder.add_layer(&table)?;
    }
    relate(&mut builder, &tables, &spatial, begun.mappings)?;
    Ok((builder.finish()?, begun.report))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drivers::sqlite::{Db, Value};

    fn transfer(topics: &str) -> String {
        format!(r#"<TRANSFER xmlns="http://www.interlis.ch/INTERLIS2.3"><DATASECTION>{topics}</DATASECTION></TRANSFER>"#)
    }

    /// A parcel with two owners through an embedded role, one dangling; a unit with a geometry;
    /// links without `TID`, one of them to a missing object; a reference inside a structure; and
    /// classes without `TID` with one and three references.
    fn cadastre() -> String {
        transfer(
            r#"<M.T BID="b1">
            <M.T.Person TID="p1"><geom>x</geom></M.T.Person>
            <M.T.Company TID="c1"/>
            <M.T.Parcel TID="a1"><Owner REF="p1"/><Extra><M.S><Note REF="p1"/></M.S></Extra></M.T.Parcel>
            <M.T.Parcel TID="a2"><Owner REF="c1" BID="b1"/></M.T.Parcel>
            <M.T.Parcel TID="a3"><Owner REF="nobody"/></M.T.Parcel>
            <M.T.Parcel TID="a4"><Owner REF="p1" BID="elsewhere"/></M.T.Parcel>
            <M.T.Unit TID="u1"><Shape><COORD><C1>1</C1><C2>2</C2></COORD></Shape></M.T.Unit>
            <M.T.UnitParcel><unit REF="u1"/><parcel REF="a1"/></M.T.UnitParcel>
            <M.T.UnitParcel><unit REF="u1"/><parcel REF="gone"/></M.T.UnitParcel>
            <M.T.UnitParcel><unit REF="u1"/></M.T.UnitParcel>
            <M.T.UnitParcel/>
            <M.T.One><a REF="p1"/></M.T.One>
            <M.T.Three><a REF="p1"/><b REF="a1"/><c REF="u1"/></M.T.Three>
            </M.T>"#,
        )
    }

    fn pairs(db: &Db, table: &str) -> Vec<(i64, i64)> {
        let int = |v: &Value| match v {
            Value::Int(i) => *i,
            _ => panic!("not an integer in {table}"),
        };
        db.table(table).unwrap().rows.iter().map(|r| (int(&r[1]), int(&r[2]))).collect()
    }

    fn texts(db: &Db, table: &str, columns: &[usize]) -> Vec<Vec<String>> {
        let text = |v: &Value| match v {
            Value::Text(s) => s.clone(),
            _ => String::new(),
        };
        db.table(table).unwrap().rows.iter().map(|r| columns.iter().map(|&c| text(&r[c])).collect()).collect()
    }

    fn check(db: &Db, report: &InterlisImport) {
        let unrelated = vec!["T.One".into(), "T.Three".into()];
        assert_eq!(
            *report,
            InterlisImport { tables: 7, relations: 3, dangling: 3, unpaired: 2, nested: 1, split: 1, unrelated, ..Default::default() }
        );
        assert_eq!(
            texts(db, "gpkgext_relations", &[1, 3, 5, 6]),
            [
                ["T.Parcel", "T.Person", "attributes", "T.Parcel__Owner__Person"],
                ["T.Parcel", "T.Company", "attributes", "T.Parcel__Owner__Company"],
                ["T.Unit", "T.Parcel", "attributes", "T.UnitParcel__link"],
            ]
        );
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn xtf_import_keeps_the_tables_of_a_conversion_and_adds_its_relations() {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
        std::fs::write(path("a.xtf"), cadastre()).unwrap();
        let report = import_interlis_gpkg(&path("a.xtf"), &path("a.gpkg"), None, &[]).unwrap();
        let db = Db::open(&dir.path().join("a.gpkg")).unwrap();
        assert_eq!(pairs(&db, "T.Parcel__Owner__Person"), [(1, 1)]);
        assert_eq!(pairs(&db, "T.Parcel__Owner__Company"), [(2, 1)]);
        assert_eq!(pairs(&db, "T.UnitParcel__link"), [(1, 1)]);
        let extensions = texts(&db, "gpkg_extensions", &[0, 2, 3]);
        assert!(extensions.contains(&vec!["gpkgext_relations".into(), "gpkg_related_tables".into(), "TBD".into()]));
        assert!(extensions.contains(&vec!["T.UnitParcel__link".into(), "gpkg_related_tables".into(), "TBD".into()]));
        check(&db, &report);

        crate::stream::convert(&path("a.xtf"), &path("c.gpkg"), &Default::default()).unwrap();
        let open = |name: &str| crate::open_vector(&path(name), &Default::default()).unwrap().layers;
        let (imported, converted) = (open("a.gpkg"), open("c.gpkg"));
        for expected in &converted {
            let got = imported.iter().find(|l| l.name == expected.name).unwrap();
            assert_eq!(format!("{:?}", got.schema.fields()), format!("{:?}", expected.schema.fields()));
            assert_eq!(format!("{:?}", got.features), format!("{:?}", expected.features), "{}", expected.name);
        }
        assert!(crate::validate_gpkg(dir.path().join("a.gpkg"), &Default::default()).unwrap().is_valid);
    }

    #[test]
    fn xtf_import_in_memory_adds_the_same_relations() {
        let (bytes, report) = import_interlis_gpkg_bytes(cadastre().as_bytes(), None, &[]).unwrap();
        let db = Db::new(bytes).unwrap();
        assert_eq!(pairs(&db, "T.Parcel__Owner__Person"), [(1, 1)]);
        assert_eq!(pairs(&db, "T.UnitParcel__link"), [(1, 1)]);
        check(&db, &report);
    }

    #[test]
    fn xtf_import_gives_the_epsg_to_the_tables_with_geometries_only() {
        let (bytes, _) = import_interlis_gpkg_bytes(cadastre().as_bytes(), Some(9377), &[]).unwrap();
        let db = Db::new(bytes).unwrap();
        let text = |v: &Value| match v {
            Value::Text(s) => s.clone(),
            Value::Int(i) => i.to_string(),
            _ => String::new(),
        };
        let columns = db.table("gpkg_geometry_columns").unwrap().rows;
        assert_eq!(columns.iter().map(|r| (text(&r[0]), text(&r[3]))).collect::<Vec<_>>(), [("T.Unit".into(), "9377".into())]);
        assert!(import_interlis_gpkg_bytes(cadastre().as_bytes(), Some(999_999), &[]).is_err());
    }

    #[test]
    fn xtf_import_without_references_declares_no_related_tables() {
        let xtf = transfer(r#"<M.T BID="b1"><M.T.A TID="1"/></M.T>"#);
        let (bytes, report) = import_interlis_gpkg_bytes(xtf.as_bytes(), None, &[]).unwrap();
        assert_eq!(report.relations, 0);
        assert!(Db::new(bytes).unwrap().table("gpkgext_relations").is_err());
    }

    #[test]
    fn xtf_import_splits_links_by_class_pair_and_names_homonyms_in_full() {
        let xtf = transfer(
            r#"<M.T BID="b"><M.T.A TID="a"/><M.T.B TID="b"/><M.T.L><x REF="a"/><y REF="a"/></M.T.L><M.T.L><x REF="a"/><y REF="b"/></M.T.L></M.T>
            <M.U BID="c"><M.U.A TID="u"/><M.U.R TID="r"><to REF="a"/></M.U.R><M.U.R TID="s"><to REF="u"/></M.U.R></M.U>"#,
        );
        let (bytes, report) = import_interlis_gpkg_bytes(xtf.as_bytes(), None, &[]).unwrap();
        assert_eq!((report.relations, report.split), (4, 2));
        let db = Db::new(bytes).unwrap();
        assert_eq!(texts(&db, "gpkgext_relations", &[6]), [["T.L__link__A__A"], ["T.L__link__A__B"], ["U.R__to__T.A"], ["U.R__to__U.A"]]);
    }

    /// TIDs are unique along the whole transfer (reference manual 3.3.7), whatever the basket.
    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn xtf_import_refuses_a_tid_repeated_in_two_baskets() {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
        let body = r#"<M.T BID="b1"><M.T.A TID="1"/></M.T><M.T BID="b2"><M.T.A TID="1"/></M.T>"#;
        std::fs::write(path("a.xtf"), transfer(body)).unwrap();
        let error = import_interlis_gpkg(&path("a.xtf"), &path("a.gpkg"), None, &[]).unwrap_err();
        assert!(error.to_string().contains("identifies two objects"), "{error}");
        assert!(!dir.path().join("a.gpkg").exists());
    }

    /// An object cannot hold two references in the same field: the reader refuses it, so that no
    /// reference is replaced by another.
    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn xtf_import_refuses_two_references_in_one_field() {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
        let body = r#"<M.T BID="b"><M.T.P TID="p1"/><M.T.P TID="p2"/><M.T.Q TID="q1"/><M.T.L><x REF="p1"/><x REF="p2"/><y REF="q1"/></M.T.L></M.T>"#;
        std::fs::write(path("a.xtf"), transfer(body)).unwrap();
        let error = import_interlis_gpkg(&path("a.xtf"), &path("a.gpkg"), None, &[]).unwrap_err();
        assert!(error.to_string().contains("x appears twice"), "{error}");
        assert!(!dir.path().join("a.gpkg").exists());
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn xtf_import_failure_leaves_the_output_as_it_was() {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
        std::fs::write(path("a.gpkg"), b"before").unwrap();
        // The second fails while the file is being written: `fid` is the key column.
        for (body, message) in
            [(r#"<M.T.A TID="1"/><M.T.B TID="1"/>"#, "identifies two objects"), (r#"<M.T.A TID="1"><fid>x</fid></M.T.A>"#, "primary key")]
        {
            std::fs::write(path("a.xtf"), transfer(&format!(r#"<M.T BID="b">{body}</M.T>"#))).unwrap();
            let error = import_interlis_gpkg(&path("a.xtf"), &path("a.gpkg"), None, &[]).unwrap_err();
            assert!(error.to_string().contains(message), "{error}");
            assert_eq!(std::fs::read(path("a.gpkg")).unwrap(), b"before");
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2, "no temporary file is left");
        }
        std::fs::write(path("a.xtf"), cadastre()).unwrap();
        let error = import_interlis_gpkg(&path("a.xtf"), &path("a.xtf"), None, &[]).unwrap_err();
        assert!(error.to_string().contains("same file"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn xtf_import_writes_through_a_link_and_refuses_a_pending_log_or_a_name_taken() {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
        std::fs::write(path("a.xtf"), cadastre()).unwrap();
        std::fs::write(path("real.gpkg"), b"before").unwrap();
        std::os::unix::fs::symlink(path("real.gpkg"), path("link.gpkg")).unwrap();
        import_interlis_gpkg(&path("a.xtf"), &path("link.gpkg"), None, &[]).unwrap();
        assert!(std::fs::symlink_metadata(path("link.gpkg")).unwrap().is_symlink());
        let written = std::fs::read(path("real.gpkg")).unwrap();
        assert!(written.starts_with(b"SQLite format 3"));

        std::fs::write(path("real.gpkg-wal"), [0u8; 64]).unwrap();
        assert!(import_interlis_gpkg(&path("a.xtf"), &path("real.gpkg"), None, &[]).is_err());
        std::fs::remove_file(path("real.gpkg-wal")).unwrap();
        // Also left beside an output that does not exist.
        std::fs::write(path("new.gpkg-wal"), [0u8; 64]).unwrap();
        assert!(import_interlis_gpkg(&path("a.xtf"), &path("new.gpkg"), None, &[]).is_err());
        assert!(!dir.path().join("new.gpkg").exists());

        // A class named as the mapping table of another one.
        let xtf = transfer(r#"<M.T BID="b"><M.T.A TID="a"><r REF="a"/></M.T.A><M.T.A__r TID="b"/></M.T>"#);
        std::fs::write(path("a.xtf"), xtf).unwrap();
        let error = import_interlis_gpkg(&path("a.xtf"), &path("real.gpkg"), None, &[]).unwrap_err();
        assert!(error.to_string().contains("two tables are named"), "{error}");
        assert_eq!(std::fs::read(path("real.gpkg")).unwrap(), written);
    }

    /// The tables of the classes come first, and a file that is replaced keeps its mode.
    #[cfg(unix)]
    #[test]
    fn xtf_import_lists_the_classes_first_and_keeps_the_mode_of_the_output() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
        std::fs::write(path("a.xtf"), cadastre()).unwrap();
        std::fs::write(path("a.gpkg"), b"before").unwrap();
        // A mode the umask would cut, and a read-only one.
        for mode in [0o666, 0o444] {
            std::fs::set_permissions(path("a.gpkg"), std::fs::Permissions::from_mode(mode)).unwrap();
            import_interlis_gpkg(&path("a.xtf"), &path("a.gpkg"), None, &[]).unwrap();
            assert_eq!(std::fs::metadata(path("a.gpkg")).unwrap().permissions().mode() & 0o777, mode);
        }
        let db = Db::open(&dir.path().join("a.gpkg")).unwrap();
        assert_eq!(texts(&db, "gpkg_contents", &[0])[0], ["T.Person"]);
    }

    // --- with the INTERLIS models ------------------------------------------------------------

    const MODEL: &str = r#"INTERLIS 2.3;
MODEL M (en) AT "u" VERSION "1" =
  IMPORTS Far;
  DOMAIN
    Kind = (a, b (b1, b2));
    Area = 0.00 .. 9999.99 [INTERLIS.m];
    Count = 0 .. 99999;
    Flag = BOOLEAN;
    Pt = COORD 0.0 .. 9.0, 0.0 .. 9.0;
  STRUCTURE Note = Text : TEXT; END Note;
  TOPIC T =
    CLASS Person = Name : MANDATORY TEXT*20; Age : Count; Mass : Area; Alive : Flag; Born : INTERLIS.XMLDate; Seen : INTERLIS.XMLDateTime;
      Notes : BAG {0..*} OF Note; Class : Kind; Where : Pt; Other : Far.Dom; END Person;
    CLASS Parcel = Code : TEXT; END Parcel;
    CLASS Empty = Label : TEXT; Shape : SURFACE WITH (STRAIGHTS) VERTEX Pt WITHOUT OVERLAPS > 0.001; END Empty;
    CLASS Abstract (ABSTRACT) = X : TEXT; END Abstract;
    ASSOCIATION Owns = parcel -- {0..1} Parcel; owner -- {0..*} Person; END Owns;
    ASSOCIATION Link = person -- {*} Person; parcel -- {*} Parcel; Share : 0 .. 100; END Link;
  END T;
END M.
"#;

    fn texts_of(rows: &[Vec<Value>], column: usize) -> Vec<String> {
        rows.iter().map(|r| if let Value::Text(s) = &r[column] { s.clone() } else { String::new() }).collect()
    }

    fn model_files() -> Vec<(String, Vec<u8>)> {
        vec![("m.ili".into(), MODEL.as_bytes().to_vec())]
    }

    fn typed(xtf: &str) -> (crate::VectorDataset, InterlisImport) {
        let (bytes, report) = import_interlis_gpkg_bytes(xtf.as_bytes(), None, &model_files()).unwrap();
        let file = tempfile::Builder::new().suffix(".gpkg").tempfile().unwrap();
        std::fs::write(file.path(), bytes).unwrap();
        (crate::open_vector(file.path().to_str().unwrap(), &Default::default()).unwrap(), report)
    }

    fn column(dataset: &crate::VectorDataset, table: &str) -> Vec<(String, crate::vector::FieldType)> {
        let layer = dataset.layers.iter().find(|l| l.name == table).unwrap_or_else(|| panic!("no table {table}"));
        layer.schema.fields().iter().map(|f| (f.name.clone(), f.field_type)).collect()
    }

    fn value(dataset: &crate::VectorDataset, table: &str, field: &str, row: usize) -> crate::vector::FieldValue {
        let layer = dataset.layers.iter().find(|l| l.name == table).unwrap();
        let at = layer.schema.fields().iter().position(|f| f.name == field).unwrap();
        layer.features[row].attributes[at].clone()
    }

    const PEOPLE: &str = r#"<M.T BID="b"><M.T.Parcel TID="p1"><Code>X-1</Code></M.T.Parcel>
        <M.T.Person TID="a"><Name>Ana</Name><Age>31</Age><Mass>12.5</Mass><Alive>true</Alive><Born>1990-02-28</Born><Seen>2020-01-15T17:03:31.892</Seen>
          <Notes><M.Note><Text>hi</Text></M.Note></Notes><Class>b.b1</Class><parcel REF="p1"/></M.T.Person>
        <M.T.Person TID="b"><Name>Bo</Name><Age>7</Age></M.T.Person></M.T>"#;

    #[test]
    fn xtf_import_with_models_types_the_columns_and_adds_empty_tables_for_the_other_classes() {
        let (data, report) = typed(&transfer(PEOPLE));
        use crate::vector::FieldType::{Boolean, Date, DateTime, Float, Integer, Json, Text};
        let person: Vec<_> = column(&data, "T.Person");
        let expected = [
            ("TID", Text),
            ("Name", Text),
            ("Age", Integer),
            ("Mass", Float),
            ("Alive", Boolean),
            ("Born", Date),
            ("Seen", DateTime),
            ("Notes", Json),
            ("Class", Text),
            ("Other", Text),
            ("parcel", Text),
        ];
        assert_eq!(person, expected.iter().map(|(n, t)| (n.to_string(), *t)).collect::<Vec<_>>());
        assert_eq!(value(&data, "T.Person", "Age", 0), crate::vector::FieldValue::Integer(31));
        assert_eq!(value(&data, "T.Person", "Mass", 0), crate::vector::FieldValue::Float(12.5));
        assert_eq!(value(&data, "T.Person", "Alive", 0), crate::vector::FieldValue::Boolean(true));
        assert_eq!(value(&data, "T.Person", "Born", 0), crate::vector::FieldValue::Date("1990-02-28".into()));
        assert_eq!(value(&data, "T.Person", "Age", 1), crate::vector::FieldValue::Integer(7));
        assert_eq!(value(&data, "T.Person", "Mass", 1), crate::vector::FieldValue::Null, "a value the file lacks stays absent");
        // The geometry of a class is not a column; the class without objects is an empty table, spatial.
        assert!(!column(&data, "T.Person").iter().any(|(n, _)| n == "Where"));
        let empty = data.layers.iter().find(|l| l.name == "T.Empty").unwrap();
        assert!(empty.features.is_empty());
        let (bytes, _) = import_interlis_gpkg_bytes(transfer(PEOPLE).as_bytes(), None, &model_files()).unwrap();
        let geometries = Db::new(bytes).unwrap().table("gpkg_geometry_columns").unwrap().rows;
        let mut spatial = texts_of(&geometries, 0);
        spatial.sort();
        assert_eq!(spatial, ["T.Empty", "T.Person"], "the classes with a geometry in the model, with objects or not");
        assert_eq!(column(&data, "T.Empty").len(), 2, "TID and Label");
        assert!(data.layers.iter().all(|l| l.name != "T.Abstract"), "no table for an abstract class");
        assert_eq!(report.empty_tables, 1);
        // The embedded role is the column `parcel` of Person, and the reference is related as without models.
        assert_eq!(report.relations, 1);
        assert_eq!(
            (report.missing_models.as_slice(), report.text_columns.len(), report.missing_mandatory),
            (["Far".to_string()].as_slice(), 0, 0)
        );
    }

    #[test]
    fn xtf_import_with_models_makes_a_column_text_when_one_value_does_not_fit() {
        let body = r#"<M.T BID="b"><M.T.Person TID="a"><Name>Ana</Name><Age>31</Age><Mass>1</Mass><Alive>true</Alive><Born>2020-02-30</Born></M.T.Person>
            <M.T.Person TID="b"><Age>x</Age><Mass>0.1234567890123456789</Mass><Alive>yes</Alive><Born>2020-02-29</Born></M.T.Person></M.T>"#;
        let (data, report) = typed(&transfer(body));
        use crate::vector::FieldType::Text;
        for field in ["Age", "Mass", "Alive", "Born"] {
            assert!(column(&data, "T.Person").contains(&(field.to_string(), Text)), "{field} is text");
        }
        // Nothing is dropped or changed: the values are as written.
        assert_eq!(value(&data, "T.Person", "Age", 0), crate::vector::FieldValue::Text("31".into()));
        assert_eq!(value(&data, "T.Person", "Mass", 1), crate::vector::FieldValue::Text("0.1234567890123456789".into()));
        assert!(report.text_columns.iter().all(|c| c.written == ColumnType::Text));
        let listed: Vec<_> = report.text_columns.iter().map(|c| (c.column.as_str(), c.expected.name(), c.example.as_str())).collect();
        assert_eq!(
            listed,
            [
                ("Age", "integer", "x"),
                ("Mass", "real", "0.1234567890123456789"),
                ("Alive", "boolean", "yes"),
                ("Born", "date", "2020-02-30")
            ]
        );
        assert_eq!(report.missing_mandatory, 1, "the second person has no Name");
    }

    #[test]
    fn xtf_import_with_models_reports_what_the_models_do_not_say_and_keeps_it() {
        let body = r#"<M.T BID="b"><M.T.Person TID="a"><Name>Ana</Name><Extra>1</Extra></M.T.Person><M.T.Stranger TID="s"><V>1</V></M.T.Stranger></M.T>
            <Z.U BID="c"><Z.U.Other TID="o"><V>2</V></Z.U.Other></Z.U>"#;
        let (data, report) = typed(&transfer(body));
        assert_eq!(report.unknown_fields.iter().map(ToString::to_string).collect::<Vec<_>>(), ["T.Person.Extra"]);
        assert_eq!(value(&data, "T.Person", "Extra", 0), crate::vector::FieldValue::Text("1".into()));
        assert_eq!(report.unknown_classes, ["T.Stranger"]);
        assert_eq!(
            column(&data, "T.Stranger"),
            [("TID".to_string(), crate::vector::FieldType::Text), ("V".to_string(), crate::vector::FieldType::Text)]
        );
        assert!(report.missing_models.contains(&"Z".to_string()));
        assert_eq!(value(&data, "U.Other", "V", 0), crate::vector::FieldValue::Text("2".into()));
    }

    #[test]
    fn xtf_import_with_models_names_a_type_no_model_defines() {
        let broken = MODEL.replace("Age : Count;", "Age : Counts;");
        let files = vec![("m.ili".to_string(), broken.into_bytes())];
        let e = import_interlis_gpkg_bytes(transfer(PEOPLE).as_bytes(), None, &files).unwrap_err().to_string();
        assert!(e.contains("Counts") && e.contains("Person.Age"), "{e}");
        let cut = vec![("m.ili".to_string(), MODEL.as_bytes()[..MODEL.len() - 9].to_vec())];
        assert!(
            import_interlis_gpkg_bytes(transfer(PEOPLE).as_bytes(), None, &cut)
                .unwrap_err()
                .to_string()
                .contains("m.ili: INTERLIS model: line")
        );
    }

    #[test]
    fn xtf_import_with_models_keeps_structured_references_as_json_columns() {
        let body = r#"<M.T BID="b"><M.T.Parcel TID="p1"/><M.T.Person TID="a"><Age>3</Age><parcel REF="p1" BID="b"/></M.T.Person>
            <M.T.Person TID="c"><parcel REF="p1"/></M.T.Person></M.T>"#;
        let (data, report) = typed(&transfer(body));
        assert!(column(&data, "T.Person").contains(&("parcel".to_string(), crate::vector::FieldType::Json)));
        assert_eq!(value(&data, "T.Person", "parcel", 1), crate::vector::FieldValue::Text(r#""p1""#.into()));
        assert!(report.text_columns.is_empty(), "a JSON column is not listed as text");
    }

    /// Without models the tables are those of a conversion, in memory and from a file.
    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn xtf_import_without_models_is_what_it_was() {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
        std::fs::write(path("a.xtf"), transfer(PEOPLE)).unwrap();
        std::fs::write(path("m.ili"), MODEL).unwrap();
        let plain = import_interlis_gpkg(&path("a.xtf"), &path("plain.gpkg"), None, &[]).unwrap();
        assert_eq!((plain.empty_tables, plain.text_columns.len(), plain.missing_models.len()), (0, 0, 0));
        let with = import_interlis_gpkg(&path("a.xtf"), &path("with.gpkg"), None, &[path("m.ili")]).unwrap();
        assert_eq!(with.empty_tables, 1);
        let open = |name: &str| crate::open_vector(&path(name), &Default::default()).unwrap();
        assert!(open("plain.gpkg").layers.iter().filter(|l| !l.name.contains("__")).all(|l| {
            l.schema.fields().iter().all(|f| matches!(f.field_type, crate::vector::FieldType::Text | crate::vector::FieldType::Json))
        }));
        assert_eq!(open("with.gpkg").layers.len(), open("plain.gpkg").layers.len() + 1);
        // A directory of models gives the same as the file; one that is not there is an error and writes nothing.
        let from_directory =
            import_interlis_gpkg(&path("a.xtf"), &path("dir.gpkg"), None, &[dir.path().to_str().unwrap().to_string()]).unwrap();
        assert_eq!(from_directory, with);
        assert!(import_interlis_gpkg(&path("a.xtf"), &path("none.gpkg"), None, &[path("nothing.ili")]).is_err());
        assert!(!dir.path().join("none.gpkg").exists());
    }

    #[test]
    fn xtf_import_with_models_keeps_the_value_of_an_attribute_named_like_the_identifier() {
        let model = MODEL.replace("CLASS Parcel = Code : TEXT;", "CLASS Parcel = TID : 0 .. 99; Code : TEXT*3;");
        let files = vec![("m.ili".to_string(), model.into_bytes())];
        let xtf = r#"<M.T BID="b"><M.T.Parcel TID="abc"><TID>42</TID><Code>x</Code></M.T.Parcel></M.T>"#;
        let (bytes, _) = import_interlis_gpkg_bytes(transfer(xtf).as_bytes(), None, &files).unwrap();
        let file = tempfile::Builder::new().suffix(".gpkg").tempfile().unwrap();
        std::fs::write(file.path(), bytes).unwrap();
        let data = crate::open_vector(file.path().to_str().unwrap(), &Default::default()).unwrap();
        assert_eq!(
            value(&data, "T.Parcel", "Code", 0),
            crate::vector::FieldValue::Text("x".into()),
            "the value after it is not shifted away"
        );
        // The identifier of the object stays in `TID`; the attribute of that name gets its own column.
        assert_eq!(value(&data, "T.Parcel", "TID", 0), crate::vector::FieldValue::Text("abc".into()));
        assert_eq!(value(&data, "T.Parcel", "TID_1", 0), crate::vector::FieldValue::Integer(42));
    }

    #[test]
    fn xtf_import_with_models_says_why_a_type_cannot_be_resolved() {
        let import = |domain: &str| {
            let model = format!(
                "INTERLIS 2.3;\nMODEL M (en) AT \"u\" VERSION \"1\" =\n  {domain}\n  TOPIC T = CLASS C = a : D; END C; END T;\nEND M.\n"
            );
            let files = vec![("m.ili".to_string(), model.into_bytes())];
            import_interlis_gpkg_bytes(transfer(r#"<M.T BID="b"><M.T.C TID="1"><a>x</a></M.T.C></M.T>"#).as_bytes(), None, &files)
                .err()
                .unwrap()
                .to_string()
        };
        let e = import("DOMAIN E = 1 .. 2;");
        assert!(e.contains("the type D of C.a is not defined by the models given"), "{e}");
        let e = import("DOMAIN D = D;");
        assert!(e.contains("the type of C.a is") && !e.contains("not defined"), "{e}");
    }

    #[test]
    fn xtf_import_with_models_reads_an_empty_element_as_undefined_in_a_typed_column() {
        // A string of length zero is undefined (manual 2.8.1): it does not make the column text.
        let body = r#"<M.T BID="b"><M.T.Person TID="a"><Name></Name><Age></Age></M.T.Person><M.T.Person TID="b"><Name>Bo</Name><Age>7</Age></M.T.Person></M.T>"#;
        let (data, report) = typed(&transfer(body));
        assert!(report.text_columns.is_empty(), "{:?}", report.text_columns);
        assert_eq!(value(&data, "T.Person", "Age", 0), crate::vector::FieldValue::Null);
        assert_eq!(value(&data, "T.Person", "Age", 1), crate::vector::FieldValue::Integer(7));
        // A text column keeps what the file has.
        assert_eq!(value(&data, "T.Person", "Name", 0), crate::vector::FieldValue::Text(String::new()));
    }

    #[test]
    fn xtf_import_with_models_names_an_inherited_class_after_the_topic_that_defines_it() {
        let model = r#"INTERLIS 2.3;
MODEL M (en) AT "u" VERSION "1" =
  TOPIC U = CLASS C = X : TEXT; END C; END U;
  TOPIC V EXTENDS U = END V;
END M.
"#;
        let files = vec![("m.ili".to_string(), model.as_bytes().to_vec())];
        let xtf = r#"<M.U BID="b"><M.U.C TID="1"><X>a</X></M.U.C></M.U>"#;
        let (bytes, report) = import_interlis_gpkg_bytes(transfer(xtf).as_bytes(), None, &files).unwrap();
        let file = tempfile::Builder::new().suffix(".gpkg").tempfile().unwrap();
        std::fs::write(file.path(), bytes).unwrap();
        let data = crate::open_vector(file.path().to_str().unwrap(), &Default::default()).unwrap();
        let names: Vec<_> = data.layers.iter().map(|l| l.name.as_str()).collect();
        assert!(names.contains(&"U.C") && !names.contains(&"V.C"), "{names:?}");
        assert_eq!(report.empty_tables, 0);
    }

    #[test]
    fn xtf_import_with_models_does_not_clash_tables_that_differ_by_case_and_lists_only_text_columns() {
        let model = MODEL.replace("CLASS Parcel", "CLASS parcel").replace("END Parcel", "END parcel");
        let files = vec![("m.ili".to_string(), model.into_bytes())];
        let (bytes, report) = import_interlis_gpkg_bytes(transfer(PEOPLE).as_bytes(), None, &files).unwrap();
        assert!(!bytes.is_empty());
        assert!(report.text_columns.is_empty(), "{:?}", report.text_columns);
        // A reference the file writes as a structure (REF and BID) is a JSON column, not a text one.
        let (_, report) =
            typed(&transfer(r#"<M.T BID="b"><M.T.Parcel TID="p1"/><M.T.Person TID="a"><parcel REF="p1" BID="b"/></M.T.Person></M.T>"#));
        assert!(report.text_columns.is_empty(), "{:?}", report.text_columns);
    }

    fn import_with(ili: &str, body: &str) -> Result<(crate::VectorDataset, InterlisImport)> {
        let files = vec![("m.ili".to_string(), ili.as_bytes().to_vec())];
        let (bytes, report) = import_interlis_gpkg_bytes(transfer(body).as_bytes(), None, &files)?;
        let file = tempfile::Builder::new().suffix(".gpkg").tempfile().unwrap();
        std::fs::write(file.path(), bytes).unwrap();
        Ok((crate::open_vector(file.path().to_str().unwrap(), &Default::default()).unwrap(), report))
    }

    #[test]
    fn xtf_import_with_models_binds_the_references_and_attributes_named_tid_to_their_renamed_column() {
        let ili = "INTERLIS 2.3; MODEL M (en) AT \"u\" VERSION \"1\" = TOPIC T = CLASS P = END P; CLASS A = END A; \
                   ASSOCIATION R = tid -- {0..1} P; a -- {0..*} A; END R; \
                   ASSOCIATION L = x -- {*} P; y -- {*} A; tid : 0 .. 99; END L; END T; END M.";
        let body = r#"<M.T BID="b"><M.T.P TID="1"/><M.T.A TID="a"><tid REF="1"/></M.T.A><M.T.L><x REF="1"/><y REF="a"/><tid>7</tid></M.T.L></M.T>"#;
        let (data, report) = import_with(ili, body).unwrap();
        assert!(report.unknown_fields.is_empty(), "{:?}", report.unknown_fields);
        // The reference reaches the relation table, and the association attribute is typed.
        let names: Vec<_> = data.layers.iter().map(|l| l.name.as_str()).collect();
        assert!(names.contains(&"T.A__tid_1"), "{names:?}");
        assert_eq!(value(&data, "T.L", "tid_1", 0), crate::vector::FieldValue::Integer(7));
    }

    #[test]
    fn xtf_import_with_models_refuses_an_attribute_called_fid_and_two_attributes_in_one_column() {
        let model = |attributes: &str| {
            format!("INTERLIS 2.3; MODEL M (en) AT \"u\" VERSION \"1\" = TOPIC T = CLASS A = {attributes} END A; END T; END M.")
        };
        let body = r#"<M.T BID="b"><M.T.A TID="a"/></M.T>"#;
        let e = import_with(&model("fid : 0 .. 100;"), body).err().unwrap().to_string();
        assert!(e.contains("T") && e.contains("fid") && e.contains("key"), "{e}");
        let e = import_with(&model("TID : TEXT; TID_1 : TEXT;"), body).err().unwrap().to_string();
        assert!(e.contains("TID_1") && e.contains("both"), "{e}");
        // As for a file: the column that a rename made clashes in any case; `Name` and `name` do not (2.2.2).
        let e = import_with(&model("TID : TEXT; tid_1 : TEXT;"), body).err().unwrap().to_string();
        assert!(e.contains("tid_1") && e.contains("both"), "{e}");
        assert!(import_with(&model("Name : TEXT; name : TEXT;"), body).is_ok());
        // Within a class a name has one definition: an attribute and an embedded role of one name are an error.
        let ili = "INTERLIS 2.3; MODEL M (en) AT \"u\" VERSION \"1\" = TOPIC T = CLASS P = END P; CLASS A = parcel : 0 .. 99; END A; \
                   ASSOCIATION R = parcel -- {0..1} P; a -- {0..*} A; END R; END T; END M.";
        let e = import_with(ili, r#"<M.T BID="b"><M.T.A TID="a"/></M.T>"#).err().unwrap().to_string();
        assert!(e.contains("parcel") && e.contains("both"), "{e}");
    }

    #[test]
    fn xtf_import_with_models_takes_a_file_of_empty_baskets_and_types_an_extended_association() {
        let ili = "INTERLIS 2.3; MODEL M (en) AT \"u\" VERSION \"1\" = TOPIC T = CLASS P = END P; CLASS A = END A; \
                   ASSOCIATION L = x -- {*} P; y -- {*} A; n : 0 .. 99; END L; \
                   ASSOCIATION L2 EXTENDS L = x (EXTENDED) -- {*} P; END L2; END T; END M.";
        // Manual 3.2.5: void baskets need not be transferred, so a file of them is valid; the header models give the tables.
        let empty = r#"<TRANSFER xmlns="http://www.interlis.ch/INTERLIS2.3"><HEADERSECTION VERSION="2.3" SENDER="s"><MODELS><MODEL NAME="M" VERSION="1" URI="u"/></MODELS></HEADERSECTION><DATASECTION><M.T BID="b"/></DATASECTION></TRANSFER>"#;
        let files = vec![("m.ili".to_string(), ili.as_bytes().to_vec())];
        let (bytes, report) = import_interlis_gpkg_bytes(empty.as_bytes(), None, &files).unwrap();
        assert_eq!(report.empty_tables, 2, "{report:?}");
        assert!(!bytes.is_empty());
        // Without models there is nothing to write, as before.
        let e = import_interlis_gpkg_bytes(empty.as_bytes(), None, &[]).err().unwrap().to_string();
        assert!(e.contains("no objects"), "{e}");
        // 2.7.1: the objects of the extension have the roles and the attributes of the association it extends.
        let body = r#"<M.T BID="b"><M.T.P TID="1"/><M.T.A TID="a"/><M.T.L2><x REF="1"/><y REF="a"/><n>7</n></M.T.L2></M.T>"#;
        let (data, report) = import_with(ili, body).unwrap();
        assert!(report.unknown_fields.is_empty(), "{:?}", report.unknown_fields);
        assert_eq!(value(&data, "T.L2", "n", 0), crate::vector::FieldValue::Integer(7));
    }

    #[test]
    fn xtf_import_with_models_refuses_a_structure_of_a_class_that_defines_an_attribute_twice() {
        let ili = "INTERLIS 2.3; MODEL M (en) AT \"u\" VERSION \"1\" = TOPIC T = STRUCTURE S = X : TEXT; X : TEXT; END S; \
                   CLASS C = s : S; END C; END T; END M.";
        let e = import_with(ili, r#"<M.T BID="b"><M.T.C TID="a"/></M.T>"#).err().unwrap().to_string();
        assert!(e.contains("twice") && e.contains('S'), "{e}");
    }

    #[test]
    fn xtf_import_with_models_puts_the_tid_of_an_association_first() {
        let ili = "INTERLIS 2.3; MODEL M (en) AT \"u\" VERSION \"1\" = TOPIC T = CLASS P = END P; CLASS A = END A; \
                   ASSOCIATION L = x -- {*} P; y -- {*} A; n : 0 .. 99; END L; END T; END M.";
        let body = r#"<M.T BID="b"><M.T.P TID="1"/><M.T.A TID="a"/><M.T.L TID="l"><x REF="1"/><y REF="a"/><n>7</n></M.T.L></M.T>"#;
        let (data, _) = import_with(ili, body).unwrap();
        let names: Vec<_> = column(&data, "T.L").into_iter().map(|(name, _)| name).collect();
        assert_eq!(names[0], "TID", "{names:?}");
    }

    #[test]
    fn xtf_import_with_models_reads_an_empty_geometry_and_an_empty_structure_as_undefined() {
        let ili = "INTERLIS 2.3; MODEL M (en) AT \"u\" VERSION \"1\" = DOMAIN Pt = COORD 0.0 .. 9.0, 0.0 .. 9.0; \
                   STRUCTURE Note = Text : TEXT; END Note; \
                   TOPIC T = CLASS A = G : Pt; Notes : BAG {0..*} OF Note; END A; END T; END M.";
        let body = r#"<M.T BID="b"><M.T.A TID="a"><G><COORD><C1>1</C1><C2>2</C2></COORD></G><Notes><M.Note><Text>hi</Text></M.Note></Notes></M.T.A>
            <M.T.A TID="b"><G/><Notes/></M.T.A></M.T>"#;
        let (data, report) = import_with(ili, body).unwrap();
        // `<G/>` is an undefined geometry: no column, nothing unknown. An empty list is NULL.
        assert!(report.unknown_fields.is_empty(), "{:?}", report.unknown_fields);
        assert!(column(&data, "T.A").iter().all(|(name, _)| name != "G"));
        assert_eq!(value(&data, "T.A", "Notes", 1), crate::vector::FieldValue::Null);
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn xtf_import_with_models_gives_the_same_tables_from_a_file_and_from_memory() {
        let ili = "INTERLIS 2.3; MODEL M (en) AT \"u\" VERSION \"1\" = DOMAIN Pt = COORD 0.0 .. 9.0, 0.0 .. 9.0; \
                   TOPIC T = CLASS P = N : 0 .. 99; B : BOOLEAN; D : INTERLIS.XMLDate; G : MANDATORY Pt; X : TEXT*5; END P; \
                   CLASS E = Z : 1 .. 9; END E; END T; END M.";
        let xtf = r#"<TRANSFER xmlns="http://www.interlis.ch/INTERLIS2.3"><HEADERSECTION VERSION="2.3" SENDER="s"><MODELS><MODEL NAME="M" VERSION="1" URI="u"/></MODELS></HEADERSECTION><DATASECTION><M.T BID="b">
            <M.T.P TID="1"><N>7</N><B>true</B><D>2020-05-01</D><G><COORD><C1>1</C1><C2>2</C2></COORD></G><X>a</X></M.T.P>
            <M.T.P TID="2"><N>x</N><B>false</B><G/></M.T.P></M.T></DATASECTION></TRANSFER>"#;
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
        std::fs::write(path("a.xtf"), xtf).unwrap();
        std::fs::write(path("m.ili"), ili).unwrap();
        let from_file = import_interlis_gpkg(&path("a.xtf"), &path("a.gpkg"), None, &[path("m.ili")]).unwrap();
        let (bytes, from_memory) =
            import_interlis_gpkg_bytes(xtf.as_bytes(), None, &[("m.ili".to_string(), ili.as_bytes().to_vec())]).unwrap();
        std::fs::write(path("b.gpkg"), bytes).unwrap();
        let open = |name: &str| crate::open_vector(&path(name), &Default::default()).unwrap();
        let (a, b) = (open("a.gpkg"), open("b.gpkg"));
        // The two paths drift if one is changed alone: the report, the tables, their columns and their values agree.
        assert_eq!(format!("{from_file:?}"), format!("{from_memory:?}"));
        let shape = |d: &crate::VectorDataset| {
            d.layers.iter().map(|l| format!("{} {:?} {:?} {:?}", l.name, l.geom_type, l.schema.fields(), l.features)).collect::<Vec<_>>()
        };
        assert_eq!(shape(&a), shape(&b));
        assert!(a.layers.iter().any(|l| l.name == "T.E") && from_file.text_columns.len() == 1 && from_file.missing_mandatory == 1);
    }

    /// The tables, their geometry types, columns and values from a file and from memory.
    #[cfg(not(target_family = "wasm"))]
    fn both_ways(xtf: &str, ili: Option<&str>) -> (Vec<String>, Vec<String>) {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
        std::fs::write(path("a.xtf"), xtf).unwrap();
        let (models, files) = match ili {
            Some(ili) => {
                std::fs::write(path("m.ili"), ili).unwrap();
                (vec![path("m.ili")], vec![("m.ili".to_string(), ili.as_bytes().to_vec())])
            }
            None => (vec![], vec![]),
        };
        let from_file = import_interlis_gpkg(&path("a.xtf"), &path("a.gpkg"), Some(2056), &models).unwrap();
        let (bytes, from_memory) = import_interlis_gpkg_bytes(xtf.as_bytes(), Some(2056), &files).unwrap();
        std::fs::write(path("b.gpkg"), bytes).unwrap();
        assert_eq!(format!("{from_file:?}"), format!("{from_memory:?}"));
        let shape = |name: &str| {
            let d = crate::open_vector(&path(name), &Default::default()).unwrap();
            d.layers
                .iter()
                .map(|l| format!("{} {:?} {:?} {:?} {:?}", l.name, l.geom_type, l.crs_epsg(), l.schema.fields(), l.features))
                .collect::<Vec<_>>()
        };
        (shape("a.gpkg"), shape("b.gpkg"))
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn xtf_import_gives_the_same_tables_from_a_file_and_from_memory_whatever_the_geometry() {
        let head = r#"<TRANSFER xmlns="http://www.interlis.ch/INTERLIS2.3"><HEADERSECTION VERSION="2.3" SENDER="s"><MODELS><MODEL NAME="M" VERSION="1" URI="u"/></MODELS></HEADERSECTION><DATASECTION>"#;
        let ili = "INTERLIS 2.3; MODEL M (en) AT \"u\" VERSION \"1\" = DOMAIN Pt = COORD 0.0 .. 9.0, 0.0 .. 9.0; \
                   TOPIC T = CLASS A = G : Pt; N : TEXT*5; END A; CLASS B = N : TEXT*5; END B; CLASS C = G : Pt; END C; \
                   CLASS D = G : Pt; END D; END T; END M.";
        // A has a geometry only in the model, in every object; B has none; C has coordinates; D has no object.
        let body = r#"<M.T BID="b"><M.T.A TID="a"><G/><N>x</N></M.T.A><M.T.B TID="b"><N>y</N></M.T.B>
            <M.T.C TID="c"><G><COORD><C1>1</C1><C2>2</C2></COORD></G></M.T.C></M.T>"#;
        let xtf = format!("{head}{body}</DATASECTION></TRANSFER>");
        for models in [Some(ili), None] {
            let (a, b) = both_ways(&xtf, models);
            assert_eq!(a, b, "models: {}", models.is_some());
            assert_eq!(a.len(), if models.is_some() { 4 } else { 3 });
        }
    }

    #[test]
    fn the_report_serializes_its_types_and_fields_as_documented() {
        use ColumnType::*;
        let names: Vec<_> =
            [Integer, Real, Boolean, Date, DateTime, Structure, Text].iter().map(|t| serde_json::to_value(t).unwrap()).collect();
        assert_eq!(names, ["integer", "real", "boolean", "date", "date and time", "structure", "text"]);
        let report = InterlisImport {
            text_columns: vec![TextColumn {
                table: "T".into(),
                column: "c".into(),
                expected: Integer,
                written: Structure,
                example: "x".into(),
            }],
            unknown_fields: vec![UnknownField { table: "T".into(), field: "f".into() }],
            ..Default::default()
        };
        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(
            json["text_columns"][0],
            serde_json::json!({"table": "T", "column": "c", "expected": "integer", "written": "structure", "example": "x"})
        );
        assert_eq!(json["unknown_fields"][0], serde_json::json!({"table": "T", "field": "f"}));
    }

    #[test]
    fn xtf_import_with_models_refuses_an_empty_class_named_like_a_relation_table() {
        let ili = "INTERLIS 2.3; MODEL M (en) AT \"u\" VERSION \"1\" = TOPIC T = CLASS P = END P; CLASS A = END A; \
                   ASSOCIATION L = x -- {*} P; y -- {*} A; END L; CLASS L__link = END L__link; END T; END M.";
        let xtf = r#"<TRANSFER xmlns="http://www.interlis.ch/INTERLIS2.3"><HEADERSECTION VERSION="2.3" SENDER="s"><MODELS><MODEL NAME="M" VERSION="1" URI="u"/></MODELS></HEADERSECTION><DATASECTION><M.T BID="b">
            <M.T.P TID="1"/><M.T.A TID="a"/><M.T.L><x REF="1"/><y REF="a"/></M.T.L></M.T></DATASECTION></TRANSFER>"#;
        let files = vec![("m.ili".to_string(), ili.as_bytes().to_vec())];
        let e = import_interlis_gpkg_bytes(xtf.as_bytes(), None, &files).err().map(|e| e.to_string());
        assert!(e.is_some_and(|e| e.contains("T.L__link")));
        // A file import writes nothing when it fails.
        #[cfg(not(target_family = "wasm"))]
        {
            let dir = tempfile::tempdir().unwrap();
            let path = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
            std::fs::write(path("a.xtf"), xtf).unwrap();
            std::fs::write(path("m.ili"), ili).unwrap();
            let e = import_interlis_gpkg(&path("a.xtf"), &path("a.gpkg"), None, &[path("m.ili")]).err().map(|e| e.to_string());
            assert!(e.is_some_and(|e| e.contains("T.L__link")));
            assert!(!dir.path().join("a.gpkg").exists());
        }
    }

    #[test]
    fn xtf_import_with_models_does_not_list_the_geometry_of_the_model_when_no_object_has_coordinates() {
        let ili = "INTERLIS 2.3; MODEL M (en) AT \"u\" VERSION \"1\" = DOMAIN Pt = COORD 0.0 .. 9.0, 0.0 .. 9.0; \
                   TOPIC T = CLASS A = G : Pt; N : TEXT*5; END A; END T; END M.";
        // The geometry is undefined in every object (manual 3.3.11.1), but the model declares it (2.6.1): it is not an unknown field.
        let (data, report) =
            import_with(ili, r#"<M.T BID="b"><M.T.A TID="a"><G/><N>x</N></M.T.A><M.T.A TID="b"><G/></M.T.A></M.T>"#).unwrap();
        assert!(report.unknown_fields.is_empty(), "{:?}", report.unknown_fields);
        assert!(column(&data, "T.A").iter().all(|(name, _)| name != "G"));
        assert_eq!(value(&data, "T.A", "N", 0), crate::vector::FieldValue::Text("x".into()));
    }

    #[test]
    fn xtf_import_with_models_counts_a_mandatory_domain_and_a_mandatory_geometry() {
        let ili = "INTERLIS 2.3; MODEL M (en) AT \"u\" VERSION \"1\" = DOMAIN Nm = MANDATORY TEXT*20; DOMAIN Nn EXTENDS Nm = MANDATORY; \
                   DOMAIN Pt = COORD 0.0 .. 9.0, 0.0 .. 9.0; \
                   TOPIC T = CLASS A = X : Nm; Y : Nn; G : MANDATORY Pt; END A; END T; END M.";
        let body = r#"<M.T BID="b"><M.T.A TID="a"><X>x</X><Y>y</Y><G><COORD><C1>1</C1><C2>2</C2></COORD></G></M.T.A>
            <M.T.A TID="b"/></M.T>"#;
        // The second object lacks the three.
        let (_, report) = import_with(ili, body).unwrap();
        assert_eq!(report.missing_mandatory, 3);
    }

    #[test]
    fn xtf_import_with_models_keeps_two_attributes_that_differ_only_in_case_each_typed_as_the_model_says() {
        // Names are case-sensitive (manual 2.2.2); SQLite columns are not, so the writer numbers the second.
        let ili =
            "INTERLIS 2.3; MODEL M (en) AT \"u\" VERSION \"1\" = TOPIC T = CLASS A = Name : 0 .. 99; name : TEXT; END A; END T; END M.";
        let (data, report) = import_with(ili, r#"<M.T BID="b"><M.T.A TID="a"><Name>7</Name><name>x</name></M.T.A></M.T>"#).unwrap();
        assert!(report.unknown_fields.is_empty() && report.text_columns.is_empty(), "{report:?}");
        use crate::vector::FieldType::{Integer, Text};
        let types: Vec<_> = column(&data, "T.A").into_iter().map(|(_, t)| t).collect();
        assert_eq!(types, [Text, Integer, Text]);
        assert_eq!(value(&data, "T.A", "Name", 0), crate::vector::FieldValue::Integer(7));
    }

    #[test]
    fn xtf_import_with_models_keeps_the_type_of_an_attribute_that_an_extension_only_makes_mandatory() {
        // Manual 2.6.1: in an extension `MANDATORY` alone demands the value and the type stays.
        let ili = "INTERLIS 2.3; MODEL M (en) AT \"u\" VERSION \"1\" = TOPIC T = CLASS A = X : 0 .. 99; END A; \
                   CLASS B EXTENDS A = X (EXTENDED) : MANDATORY; END B; END T; END M.";
        let (data, report) = import_with(ili, r#"<M.T BID="b"><M.T.B TID="a"><X>5</X></M.T.B><M.T.B TID="b"/></M.T>"#).unwrap();
        assert_eq!(column(&data, "T.B")[1], ("X".to_string(), crate::vector::FieldType::Integer));
        assert_eq!(report.missing_mandatory, 1);
    }

    #[test]
    fn xtf_import_with_models_lists_a_number_that_the_file_writes_as_a_structure_and_names_a_role_called_fid() {
        let ili = "INTERLIS 2.3; MODEL M (en) AT \"u\" VERSION \"1\" = TOPIC T = CLASS A = N : 0 .. 99; END A; CLASS B = END B; \
                   ASSOCIATION R = fid -- {0..1} A; b -- {0..*} B; END R; END T; END M.";
        let e = import_with(ili, r#"<M.T BID="b"><M.T.A TID="a"><N>1</N></M.T.A></M.T>"#).err().unwrap().to_string();
        assert!(e.contains("fid") && e.contains("key"), "{e}");
        let ili = ili.replace("fid --", "x --");
        let (_, report) =
            import_with(&ili, r#"<M.T BID="b"><M.T.A TID="a"><N><M.S><X>1</X></M.S></N></M.T.A><M.T.A TID="c"><N>2</N></M.T.A></M.T>"#)
                .unwrap();
        assert_eq!(report.text_columns.len(), 1, "{:?}", report.text_columns);
        assert_eq!((report.text_columns[0].table.as_str(), report.text_columns[0].column.as_str()), ("T.A", "N"));
        // The model says integer and the file writes a structure: the column is JSON, not text.
        assert_eq!((report.text_columns[0].expected, report.text_columns[0].written), (ColumnType::Integer, ColumnType::Structure));
    }

    #[test]
    fn xtf_import_with_models_lists_a_text_attribute_that_some_objects_write_as_a_structure() {
        let ili = "INTERLIS 2.3; MODEL M (en) AT \"u\" VERSION \"1\" = STRUCTURE S = X : TEXT; END S; TOPIC T = CLASS A = N : TEXT; END A; END T; END M.";
        let body = r#"<M.T BID="b"><M.T.A TID="a"><N>hi</N></M.T.A><M.T.A TID="c"><N><M.S><X>1</X></M.S></N></M.T.A></M.T>"#;
        let (data, report) = import_with(ili, body).unwrap();
        assert_eq!(report.text_columns.len(), 1, "{:?}", report.text_columns);
        assert_eq!((report.text_columns[0].expected, report.text_columns[0].written), (ColumnType::Text, ColumnType::Structure));
        // Every value of the column is JSON, the text too.
        assert_eq!(value(&data, "T.A", "N", 0), crate::vector::FieldValue::Text("\"hi\"".into()));
    }

    #[test]
    fn xtf_import_with_models_keeps_a_second_geometry_attribute_as_a_json_column() {
        // The first geometry of the class is its geometry; a second one is data, as the reader keeps it (JSON).
        let ili = "INTERLIS 2.3; MODEL M (en) AT \"u\" VERSION \"1\" = DOMAIN Pt = COORD 0.0 .. 9.0, 0.0 .. 9.0; \
                   TOPIC T = CLASS A = G1 : Pt; G2 : Pt; END A; END T; END M.";
        let body = r#"<M.T BID="b"><M.T.A TID="a"><G1><COORD><C1>1</C1><C2>2</C2></COORD></G1><G2><COORD><C1>3</C1><C2>4</C2></COORD></G2></M.T.A></M.T>"#;
        let (data, report) = import_with(ili, body).unwrap();
        assert!(report.unknown_fields.is_empty(), "{:?}", report.unknown_fields);
        assert!(column(&data, "T.A").contains(&("G2".to_string(), crate::vector::FieldType::Json)));
        assert_ne!(value(&data, "T.A", "G2", 0), crate::vector::FieldValue::Null);
        let layer = data.layers.iter().find(|l| l.name == "T.A").unwrap();
        assert!(layer.features[0].geometry.is_some());
    }

    #[test]
    fn xtf_import_with_models_gives_no_tid_column_to_objects_that_carry_none() {
        let ili =
            "INTERLIS 2.3; MODEL M (en) AT \"u\" VERSION \"1\" = TOPIC T = CLASS A = N : 0 .. 99; END A; CLASS E = END E; END T; END M.";
        let body = r#"<M.T BID="b"><M.T.A><N>7</N></M.T.A></M.T>"#;
        let (data, _) = import_with(ili, body).unwrap();
        assert!(!column(&data, "T.A").iter().any(|(n, _)| n == "TID"));
        assert_eq!(value(&data, "T.A", "N", 0), crate::vector::FieldValue::Integer(7));
        // A class with no object keeps the identifier the model gives it.
        assert!(column(&data, "T.E").iter().any(|(n, _)| n == "TID"));
    }

    #[test]
    fn xtf_import_reads_a_header_model_that_is_malformed_as_without_models() {
        let xtf = r#"<TRANSFER xmlns="http://www.interlis.ch/INTERLIS2.3"><HEADERSECTION VERSION="2.3" SENDER="x"><MODELS><MODEL NAME="M" NAME="M2" VERSION="1" URI="u"/></MODELS></HEADERSECTION><DATASECTION><M.T BID="b"><M.T.A TID="1"/></M.T></DATASECTION></TRANSFER>"#;
        assert!(import_interlis_gpkg_bytes(xtf.as_bytes(), None, &[]).is_ok());
    }

    #[test]
    fn xtf_import_with_models_reads_a_header_model_that_is_malformed_as_one_the_file_does_not_name() {
        let xtf = r#"<TRANSFER xmlns="http://www.interlis.ch/INTERLIS2.3"><HEADERSECTION VERSION="2.3" SENDER="x"><MODELS><MODEL NAME="M" NAME="M2" VERSION="1" URI="u"/></MODELS></HEADERSECTION><DATASECTION><M.T BID="b"><M.T.A TID="1"><N>7</N></M.T.A></M.T></DATASECTION></TRANSFER>"#;
        let ili =
            "INTERLIS 2.3; MODEL M (en) AT \"u\" VERSION \"1\" = TOPIC T = CLASS A = N : 0 .. 99; END A; CLASS E = END E; END T; END M.";
        let files = vec![("m.ili".to_string(), ili.as_bytes().to_vec())];
        let (bytes, report) = import_interlis_gpkg_bytes(xtf.as_bytes(), None, &files).unwrap();
        let file = tempfile::Builder::new().suffix(".gpkg").tempfile().unwrap();
        std::fs::write(file.path(), bytes).unwrap();
        let data = crate::open_vector(file.path().to_str().unwrap(), &Default::default()).unwrap();
        // The model of the objects types them, and its other class gets its empty table.
        assert_eq!(value(&data, "T.A", "N", 0), crate::vector::FieldValue::Integer(7));
        assert!(data.layers.iter().any(|l| l.name == "T.E") && report.empty_tables == 1 && report.missing_models.is_empty());
    }

    #[test]
    fn xtf_import_with_models_refuses_two_classes_whose_tables_differ_only_in_case() {
        let ili = "INTERLIS 2.3; MODEL M (en) AT \"u\" VERSION \"1\" = TOPIC T = CLASS Parcel = END Parcel; CLASS parcel = END parcel; END T; END M.";
        let files = vec![("m.ili".to_string(), ili.as_bytes().to_vec())];
        let header = r#"<HEADERSECTION VERSION="2.3" SENDER="x"><MODELS><MODEL NAME="M" VERSION="1" URI="u"/></MODELS></HEADERSECTION>"#;
        for body in [r#"<M.T BID="b"/>"#, r#"<M.T BID="b"><M.T.Parcel TID="1"/></M.T>"#] {
            let xtf =
                format!(r#"<TRANSFER xmlns="http://www.interlis.ch/INTERLIS2.3">{header}<DATASECTION>{body}</DATASECTION></TRANSFER>"#);
            let e = import_interlis_gpkg_bytes(xtf.as_bytes(), None, &files).err().map(|e| e.to_string());
            assert!(e.is_some_and(|e| e.contains("differ only in case")), "body: {body}");
        }
    }

    #[test]
    fn xtf_import_with_models_shares_the_table_of_two_models_that_differ_only_in_case() {
        let model = |name: &str, class: &str| {
            format!("INTERLIS 2.3; MODEL {name} (en) AT \"u\" VERSION \"1\" = TOPIC T = CLASS {class} = END {class}; END T; END {name}.")
                .into_bytes()
        };
        let files = vec![("m.ili".to_string(), model("M", "Parcel")), ("n.ili".to_string(), model("N", "parcel"))];
        let xtf = r#"<TRANSFER xmlns="http://www.interlis.ch/INTERLIS2.3"><HEADERSECTION VERSION="2.3" SENDER="x"><MODELS><MODEL NAME="M" VERSION="1" URI="u"/><MODEL NAME="N" VERSION="1" URI="u"/></MODELS></HEADERSECTION><DATASECTION><M.T BID="b"/></DATASECTION></TRANSFER>"#;
        // The file does not say which model an object is of, so the table is one, as for two models with the same name.
        let (_, report) = import_interlis_gpkg_bytes(xtf.as_bytes(), None, &files).unwrap();
        assert_eq!(report.empty_tables, 1);
    }

    #[test]
    fn xtf_import_refuses_a_reserved_table_name_and_writes_nothing() {
        let xtf = r#"<TRANSFER xmlns="http://www.interlis.ch/INTERLIS2.3"><DATASECTION><M.gpkg_x BID="b"><M.gpkg_x.A TID="1"/></M.gpkg_x></DATASECTION></TRANSFER>"#;
        let e = import_interlis_gpkg_bytes(xtf.as_bytes(), None, &[]).err().map(|e| e.to_string());
        assert!(e.is_some_and(|e| e.contains("reserved GeoPackage table name")));
        #[cfg(not(target_family = "wasm"))]
        {
            let dir = tempfile::tempdir().unwrap();
            let (src, dst) = (dir.path().join("a.xtf"), dir.path().join("a.gpkg"));
            std::fs::write(&src, xtf).unwrap();
            let e = import_interlis_gpkg(src.to_str().unwrap(), dst.to_str().unwrap(), None, &[]).err().map(|e| e.to_string());
            assert!(e.is_some_and(|e| e.contains("reserved GeoPackage table name")));
            assert!(!dst.exists());
        }
    }
}
