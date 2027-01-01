// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! The GeoPackage that `ili2gpkg` writes, made from the INTERLIS models.
//!
//! Written to match the output of `ili2gpkg` 5.3.1 with `--nameByTopic --createBasketCol
//! --createFk --createFkIdx --createEnumTabs --schemaimport`, without translating its code. So far
//! it writes the system tables and the tables of classes with scalar attributes (text, numbers,
//! booleans, dates, times and enumerations), of associations and of structures, empty; other classes, types and topics are errors. Constraints, and
//! the definitions the model reader takes as not describing data, have their syntax checked, but
//! their meaning is not.

mod associations;
mod foreign;
mod inheritance;
mod names;
mod structures;
mod system;
mod tables;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use self::associations::Step;
use self::inheritance::{Kind, Plan};
use self::system::{ClassTable, Column, ColumnKind, EnumTable, ForeignKey, GeometryColumn, Member, Side, Source};
use super::ili::{self, Attribute, Catalog, Class, Domain, GeometryKind, Origin, Scope, Topic, Type};
use super::interlis;
use super::interlis_gpkg::InterlisImport;
use crate::{Error, Result};

/// The names that `ili2gpkg` does not give to a column as they are, in lowercase.
// shortcut: found by giving ili2gpkg the SQL keywords, so a word outside them may be missing; the
// naming rules replace this list.
const RESERVED: &str = "\
    abort abs absolute access action ada add admin after aggregate all allocate alter always analyse analyze and any are array as \
    asc asensitive assertion asymmetric at atomic attach audit authorization autoincrement avg before begin between bigint binary \
    bit blob boolean both breadth by c call called cardinality cascade cascaded case cast catalog catalog_name ceil ceiling char \
    char_length character character_length character_set_catalog character_set_name character_set_schema check class_origin clob \
    close cluster coalesce cobol code collate collation collation_catalog collation_name collation_schema collect column \
    column_name command_function comment commit committed completion compress concurrently condition condition_number conflict \
    connect connection connection_name constraint constraint_catalog constraint_name constraint_schema constraints constructor \
    continue convert corr corresponding count covar_pop covar_samp create cross cube cume_dist current current_date \
    current_default_transform_group current_path current_role current_time current_timestamp current_transform_group_for_type \
    current_user cursor cursor_name cycle data database date datetime_interval_code datetime_interval_precision day deallocate dec \
    decimal declare default deferrable deferred delete dense_rank depth deref desc describe descriptor detach deterministic \
    diagnostics disconnect distinct do domain double drop dynamic dynamic_function each element else elseif end equals escape every \
    except exception exclude exclusive exec execute exists exit exp explain external extract fail false fetch file filter first \
    float floor following for foreign fortran found free freeze from full function fusion general generated geometry get glob \
    global go goto grant group grouping handler having hold host hour identified identity if ignore ilike immediate in increment \
    index indexed indicator initial initially inner inout input insensitive insert instead int integer intersect intersection \
    interval into is isnull isolation iterate join key language large last lateral leading leave left length less level like limit \
    list ln local localtime localtimestamp locator lock long loop lower map match max maxextents member merge message_length \
    message_octet_length message_text method min minus minute mod mode modifies modify module month more multiset mumps name names \
    national natural nchar nclob new next no noaudit nocompress none normalize not nothing notnull nowait null nullable nullif \
    nulls number numeric object octet_length of off offline offset old on online only open option or order ordinality others out \
    outer output over overlaps overlay pad parameter partial partition pascal path pctfree percent_rank percentile_cont \
    percentile_disc placing plan pli point position power pragma preceding precision prepare preserve primary prior privileges \
    procedure public query raise range rank raw read reads real recursive ref references referencing regr_avgx regr_avgy regr_count \
    regr_intercept regr_r2 regr_slope regr_sxx regr_sxy regr_syy reindex relative release rename repeat repeatable replace resignal \
    resource restrict result return returned_length returned_octet_length returned_sqlstate returning returns revoke right role \
    rollback rollup routine row row_count row_number rowid rownum rows savepoint scale schema schema_name scope scroll search \
    second section select sensitive sequence serializable server_name session session_user set sets share signal similar size \
    smallint some source space specific specifictype sql sqlexception sqlstate sqlwarning sqrt stacked start state statement static \
    status stddev_pop stddev_samp structure subclass_origin submultiset substring successful sum symmetric synonym sysdate \
    system_user table table_name tablesample temp temporary text than then ties time timestamp timezone_hour timezone_minute to \
    trailing transaction translate translation treat trigger trim true type uescape uid unbounded uncommitted under union unique \
    unknown unnamed unnest until update upper usage user using vacuum validate value values var_pop var_samp varchar variadic \
    varying verbose view virtual when whenever where while width_bucket window with within without work write xml year zone";

/// The names taken by the class tables, and by the keys and the indexes of their `T_basket` column, which `ili2gpkg` numbers when they repeat.
#[derive(Default)]
struct TakenNames {
    tables: HashSet<String>,
    keys: HashSet<String>,
    indexes: HashSet<String>,
}

/// Writes the XTF file at `src` as the GeoPackage `dst` in the layout of `ili2gpkg`, replaced only
/// on success. `models` are INTERLIS model files (`.ili`) or directories of them. The layout does
/// not yet hold objects and covers only classes with text, numeric, boolean, date, time, enumeration
/// and geometry attributes (which need `epsg`, one of the reference systems the layout holds): anything else is an error.
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
pub fn import_interlis_ili2db(src: &str, dst: &str, epsg: Option<u32>, models: &[String]) -> Result<InterlisImport> {
    use crate::formats::VectorDriver;
    use std::io::Write;

    crate::formats::check_allowed(src, Some(crate::formats::Kind::Vector))?;
    check_request(epsg, models.is_empty())?;
    if crate::stream::same_dataset(src, dst, VectorDriver::GPKG) {
        return Err(Error::InvalidArgument("the source and the output are the same file".into()));
    }
    let files = Catalog::read_files(models, ili::MAX_MODELS_BYTES)?;
    let (streams, index) = interlis::open_indexed(src)?;
    let (bytes, report) = schema(&files, &index.models, streams.is_empty(), epsg)?;

    let target = std::path::Path::new(dst);
    let existing = std::fs::canonicalize(target).unwrap_or_else(|_| target.into());
    if crate::drivers::sqlite_edit::has_hot_journal(&existing)? {
        return Err(Error::Unsupported(format!("'{dst}' has a hot rollback journal; open it with SQLite to recover it first")));
    }
    crate::drivers::sqlite_edit::ensure_no_wal(&existing)?;
    crate::drivers::gtiff_update::replace_file(target, |file| Ok(file.write_all(&bytes)?))?;
    Ok(report)
}

/// [`import_interlis_ili2db`] in memory, as [`crate::import_interlis_gpkg_bytes`] takes its input.
pub fn import_interlis_ili2db_bytes(bytes: &[u8], epsg: Option<u32>, models: &[(String, Vec<u8>)]) -> Result<(Vec<u8>, InterlisImport)> {
    check_request(epsg, models.is_empty())?;
    crate::formats::check_allowed_bytes("upload.xtf", bytes, Some(crate::formats::Kind::Vector))?;
    let (layers, index) = interlis::read_indexed(bytes)?;
    schema(models, &index.models, layers.is_empty(), epsg)
}

fn check_request(epsg: Option<u32>, no_models: bool) -> Result<()> {
    if no_models {
        return Err(Error::InvalidArgument("the ili2db layout needs the INTERLIS models".into()));
    }
    // `ili2gpkg` knows the reference systems it writes and no other.
    match epsg {
        Some(code) if !system::has_srs(code) => {
            Err(Error::InvalidArgument(format!("the ili2db layout has no reference system EPSG/{code}")))
        }
        _ => Ok(()),
    }
}

fn unsupported(what: impl std::fmt::Display) -> Error {
    Error::Unsupported(format!("ili2db layout: not supported yet: {what}"))
}

/// The columns that classes written in a later round add to the tables of structures written in an earlier one.
#[derive(Clone, Default)]
struct CrossKeys {
    /// By model, topic and name of a structure of a topic.
    topics: HashMap<(String, String, String), Vec<associations::Key>>,
    /// By model and place among the classes, a structure outside a topic.
    outside: HashMap<(String, usize), Vec<associations::Key>>,
    /// The classes (`Model.Topic.Class`) that extend one of another topic and have a table of their own, which the topic of the
    /// base writes: the roles that point to them refer to that table, and not to the one of the base.
    own_tables: BTreeSet<String>,
    /// The classes that a role of another model points to and that the topic of the base may merge into its table: the second
    /// pass knows whether it does.
    role_targets: BTreeSet<String>,
    /// By `Model.Topic.Class`, the columns that an embedded association of a later round adds to the table of a class.
    classes: HashMap<String, Vec<associations::Key>>,
}

impl CrossKeys {
    fn is_empty(&self) -> bool {
        self.topics.is_empty()
            && self.outside.is_empty()
            && self.classes.is_empty()
            && self.own_tables.is_empty()
            && self.role_targets.is_empty()
    }

    /// Whether `other` holds as many columns for each structure.
    fn same_count(&self, other: &Self) -> bool {
        let count = |m: &HashMap<_, Vec<associations::Key>>| m.iter().map(|(k, v)| (format!("{k:?}"), v.len())).collect::<BTreeMap<_, _>>();
        count(&self.topics) == count(&other.topics)
            && {
                let by_name =
                    |m: &HashMap<String, Vec<associations::Key>>| m.iter().map(|(k, v)| (k.clone(), v.len())).collect::<BTreeMap<_, _>>();
                by_name(&self.classes) == by_name(&other.classes)
            }
            && {
                let outside = |m: &HashMap<(String, usize), Vec<associations::Key>>| {
                    m.iter().map(|(k, v)| (k.clone(), v.len())).collect::<BTreeMap<_, _>>()
                };
                outside(&self.outside) == outside(&other.outside)
            }
    }
}

/// The GeoPackage of the tables of the model the file names, and what was written.
///
/// A structure written in one round can be held by a class that another round writes (a class of a topic that extends
/// another, held by the base; a geometry of ISO 19107 held by a class of an earlier model): its table needs a column that
/// only the later round knows. The first pass collects those columns, and the second writes them where the structure is.
fn schema(files: &[(String, Vec<u8>)], header: &[String], empty: bool, epsg: Option<u32>) -> Result<(Vec<u8>, InterlisImport)> {
    let (first, left) = build(files, header, empty, epsg, &CrossKeys::default())?;
    if left.is_empty() {
        return Ok(first);
    }
    let (second, again) = build(files, header, empty, epsg, &left)?;
    // A column that no structure took stays in both passes, and is then twice as many in the second.
    if !left.same_count(&again) {
        return Err(unsupported("a structure of another model used by a structure of a third, or by a main model"));
    }
    Ok(second)
}

fn build(
    files: &[(String, Vec<u8>)],
    header: &[String],
    empty: bool,
    epsg: Option<u32>,
    carried: &CrossKeys,
) -> Result<((Vec<u8>, InterlisImport), CrossKeys)> {
    let catalog = Catalog::from_files(files)?;
    if !empty {
        return Err(unsupported("the objects of a file"));
    }
    if header.is_empty() {
        return Err(unsupported("a file that names no model"));
    }
    let mut mains: Vec<usize> = Vec::new();
    for name in header {
        let found = catalog.models.iter().position(|m| &m.name == name);
        let at = found.ok_or_else(|| Error::InvalidArgument(format!("the model '{name}' was not given")))?;
        if !mains.contains(&at) {
            mains.push(at);
        }
    }
    // The models the main ones import, and those they import, as `ili2gpkg` records them in `T_ILI2DB_MODEL`.
    let mut listed = mains.clone();
    let mut next = 0;
    while next < listed.len() {
        for import in catalog.models[listed[next]].imports.iter().filter(|i| i.model != "INTERLIS") {
            let found = catalog.models.iter().position(|m| m.name == import.model);
            let at = found.ok_or_else(|| Error::InvalidArgument(format!("the model '{}' was not given", import.model)))?;
            if !listed.contains(&at) {
                listed.push(at);
            }
        }
        next += 1;
    }
    let mut sources = Vec::new();
    for &at in &listed {
        let model = &catalog.models[at];
        let Origin { file, models_in_file, different_copy } = model.origin;
        // ili2gpkg refuses to compile an annotation it cannot parse, in the model it imports and not in
        // the other files it is given; the other imports ignore it.
        if let Some(m) = model.malformed.as_ref().filter(|_| mains.contains(&at)) {
            return Err(Error::InvalidData(format!("{}: INTERLIS model: {m}", files[file].0)));
        }
        if models_in_file != 1 {
            return Err(unsupported("a model file that holds several models"));
        }
        let (path, bytes) = &files[file];
        // The catalog keeps one of two copies that differ in comments, which the system tables record.
        if different_copy {
            return Err(Error::InvalidData(format!("the model {} is in two model files that differ", model.name)));
        }
        // `ili2gpkg` keeps the text of the file, and reads neither other encodings nor a byte order mark.
        let Some(content) = std::str::from_utf8(bytes).ok().filter(|c| !c.starts_with('\u{feff}')) else {
            return Err(unsupported("a model file that is not UTF-8 without a byte order mark"));
        };
        // `M{ I1 I2}`: the models it imports, in the order of their names (not the order it declares them).
        let mut imports: Vec<&str> = Vec::new();
        for import in &model.imports {
            if !imports.contains(&import.model.as_str()) {
                imports.push(&import.model);
            }
        }
        imports.sort_unstable();
        let name = if imports.is_empty() { model.name.clone() } else { format!("{}{{ {}}}", model.name, imports.join(" ")) };
        let file_name = std::path::Path::new(path).file_name().and_then(|n| n.to_str()).unwrap_or(path);
        sources.push((name, file_name, content));
    }
    for &at in &mains {
        if catalog.models[at].classes.iter().any(|c| !c.is_structure) {
            return Err(unsupported("classes outside a topic"));
        }
    }
    let mut names: HashSet<String> = system::taken_names().collect();
    let mut tables = Vec::new();
    let mut members = Vec::new();
    let mut enums = Vec::new();
    let mut used = TakenNames::default();
    // SQLite keeps tables and indexes in one namespace.
    let mut take = |name: &str| {
        if names.insert(name.to_ascii_lowercase()) {
            Ok(())
        } else {
            Err(Error::InvalidArgument(format!("the table or index '{name}' collides with another schema name")))
        }
    };
    // The tables of the enumerations, of domains and of attributes, are named after those of the classes.
    let mut deferred = Vec::new();
    let mut ili_names: HashSet<String> = HashSet::new();
    let mut ancestors: Vec<String> = Vec::new();
    let mut no_table: HashSet<String> = HashSet::new();
    // The structures of the imported models that the main ones or selected imported classes use are written after them, as the last topic of their model.
    let foreign = foreign::find(&catalog, &mains, &listed)?;
    let used_foreign = structures::used_foreign(&catalog, &mains, &foreign)?;
    let mut foreign_keys = carried.outside.clone();
    let mut topic_keys = carried.topics.clone();
    let mut class_keys: HashMap<String, Vec<associations::Key>> = carried.classes.clone();
    let mut own_tables: BTreeSet<String> = BTreeSet::new();
    let mut role_targets: BTreeSet<String> = BTreeSet::new();
    let rounds: Vec<(usize, bool)> = mains
        .iter()
        .map(|&at| (at, false))
        .chain(
            used_foreign
                .iter()
                .map(|&(m, _)| m)
                .chain(foreign.models())
                .filter(|m| !mains.contains(m))
                .collect::<BTreeSet<_>>()
                .into_iter()
                .map(|m| (m, true)),
        )
        .collect();
    for (at, imported) in rounds {
        // The structures outside a topic are handled as those of a topic with no name, the last: the classes of the other
        // topics that use them have named their tables by then.
        let orig = &catalog.models[at];
        let kept: Vec<usize> = if imported {
            (0..orig.classes.len()).filter(|&i| used_foreign.contains(&(at, i))).collect()
        } else {
            (0..orig.classes.len()).collect()
        };
        let has_inheritance = if imported {
            let scope = Scope { model: orig, topic: None };
            orig.classes.iter().enumerate().any(|(i, c)| {
                let Some(base) = &c.extends else { return false };
                used_foreign.contains(&(at, i))
                    || catalog.model_structure(scope, base).is_some_and(|b| {
                        b.model.name == orig.name
                            && orig.classes.iter().position(|x| x.name == b.class.name).is_some_and(|bi| used_foreign.contains(&(at, bi)))
                    })
            })
        } else {
            orig.classes.iter().any(|c| c.extends.is_some())
        };
        if has_inheritance {
            return Err(unsupported("a structure outside a topic in an inheritance"));
        }
        // The topics that hold a class that others extend keep only the classes used, and take those that extend them.
        let mut with = orig.clone();
        if imported {
            with.classes = kept.iter().map(|&i| orig.classes[i].clone()).collect();
            let used = &foreign.used;
            for topic in &with.topics {
                let Some(names) = used.get(&(at, topic.name.clone())) else { continue };
                if !foreign.whole.contains(&(at, topic.name.clone()))
                    && let Some(a) = topic.associations.iter().find(|a| {
                        a.roles.iter().flat_map(|r| &r.targets).any(|target| {
                            let local = [format!("{}.{}.", orig.name, topic.name), format!("{}.", topic.name)]
                                .iter()
                                .find_map(|p| target.strip_prefix(p.as_str()))
                                .unwrap_or(target);
                            names.contains(local)
                        })
                    })
                {
                    return Err(unsupported(format_args!("an association on a base class of an imported model ({})", a.name)));
                }
            }
            with.topics.retain_mut(|topic| {
                let Some(names) = used.get(&(at, topic.name.clone())) else { return false };
                topic.classes.retain(|c| names.contains(&c.name));
                if !foreign.whole.contains(&(at, topic.name.clone())) {
                    topic.associations.clear();
                }
                true
            });
        }
        let mut appended: Vec<usize> = Vec::new();
        for topic in &mut with.topics {
            // A class that extends an abstract class of another model extends it as that model's topic calls it.
            for class in &mut topic.classes {
                if let Some(base) = foreign.renamed.get(&(at, topic.name.clone(), class.name.clone())) {
                    class.extends = Some(base.clone());
                }
            }
            let subs = foreign.subs.get(&(at, topic.name.clone())).map_or(&[][..], Vec::as_slice);
            topic.classes.extend(subs.iter().map(|s| s.class.clone()));
            appended.push(subs.len());
        }
        if !with.classes.is_empty() {
            with.topics.push(Topic { name: String::new(), classes: with.classes.clone(), ..Topic::default() });
            appended.push(0);
        }
        let model = &with;
        // The domains of an imported model that the tables use get a table below.
        if !imported {
            for domain in &model.domains {
                let scope = Scope { model, topic: None };
                let name = names::model_table(&domain.name)?;
                if let Some(table) = domain_table(&catalog, scope, domain, name, None, &model.name)? {
                    enums.push(table);
                    deferred.push(enums.len() - 1);
                }
            }
        }
        let referenced = associations::referenced(model, &foreign)?;
        let mut outside: Vec<Vec<associations::Key>> =
            kept.iter().map(|&i| foreign_keys.remove(&(model.name.clone(), i)).unwrap_or_default()).collect();
        // By topic and class, the table that holds its objects: the associations of a later topic refer to it.
        let mut roots: Vec<Vec<Option<String>>> = Vec::new();
        for (t, topic) in model.topics.iter().enumerate() {
            check_topic(topic)?;
            let in_main = topic
                .extends
                .as_deref()
                .and_then(|b| b.rsplit_once('.'))
                .is_some_and(|(m, _)| mains.iter().any(|&x| catalog.models[x].name == m));
            if (!imported && (topic.is_abstract || in_main)) || (imported && topic.extends.is_some()) {
                return Err(unsupported(format_args!("topic inheritance (topic {})", topic.name)));
            }
            // Lookups use `orig` so two-part topic-qualified names (`LT.D`) still resolve in imported rounds.
            let scope = Scope { model: orig, topic: Some(topic) };
            // The domains of an imported model that the tables use get a table below.
            for domain in topic.domains.iter().filter(|_| !imported) {
                let name = names::table(&topic.name, &domain.name)?;
                if let Some(table) = domain_table(&catalog, scope, domain, name, Some(&topic.name), &model.name)? {
                    enums.push(table);
                    deferred.push(enums.len() - 1);
                }
            }
            let own_classes = topic.classes.len() - appended[t];
            let subs = foreign.subs.get(&(at, topic.name.clone())).map_or(&[][..], Vec::as_slice);
            let bases = foreign.of_topic(at, &topic.name);
            let plan = Plan::of(topic, &model.name, &referenced[t], &bases)?;
            // Every class and association has a name for its table, also those that have none: it is not free for another.
            let steps = associations::declared(topic);
            // An abstract class of another model has no table, but its name is taken before the classes of the topic are named.
            for s in subs.iter().filter(|s| s.ancestor) {
                let (bm, bt) = s.at;
                if !foreign.whole.contains(&(bm, catalog.models[bm].topics[bt].name.clone())) {
                    used.tables.insert(s.table.clone());
                }
            }
            let mut named = vec![String::new(); topic.classes.len()];
            let mut association_names = vec![String::new(); topic.associations.len()];
            for step in &steps {
                match *step {
                    Step::Class(i) if i >= own_classes => named[i] = subs[i - own_classes].table.clone(),
                    Step::Class(i) => {
                        named[i] = table_name(&model.name, &topic.name, &topic.classes[i].name, &mut used)?;
                        // The table of a base, and of every class that extends one (directly or locally), was named before the topics were walked.
                        let class_ili = names::ili(&model.name, &topic.name, &topic.classes[i].name);
                        let base = foreign.base_table(&class_ili);
                        let own = foreign.sub_table(&class_ili);
                        if base.is_some_and(|b| b != named[i]) || own.is_some_and(|o| o != named[i]) {
                            return Err(unsupported(format_args!(
                                "a class that extends one of another topic or model whose table name repeats ({})",
                                topic.classes[i].name
                            )));
                        }
                    }
                    Step::Association(j) => {
                        association_names[j] = table_name(&model.name, &topic.name, &topic.associations[j].name, &mut used)?
                    }
                }
            }
            // The classes of the topic that extend one of another topic that the topic of the base writes with a table of their own.
            for (i, class) in topic.classes.iter().enumerate().skip(own_classes) {
                if plan.kinds[i] == Kind::New {
                    own_tables.insert(class.name.clone());
                }
            }
            let own =
                |i: usize| i < own_classes && carried.own_tables.contains(&names::ili(&model.name, &topic.name, &topic.classes[i].name));
            roots.push(
                (0..named.len())
                    .map(|i| (plan.kinds[i] != Kind::Sub).then(|| if own(i) { named[i].clone() } else { plan.table_of(i, &named) }))
                    .collect(),
            );
            // A role of another model points to the table of its class: not to a class that is merged into the table of another.
            for (i, class) in topic.classes.iter().enumerate().take(own_classes) {
                let ili = names::ili(&model.name, &topic.name, &class.name);
                let actual = if own(i) { named[i].clone() } else { plan.table_of(i, &named) };
                if actual != named[i] && foreign.roles.values().any(|b| b.ili == ili) {
                    // Whether the topic of the base gives it a table of its own is known in the second pass.
                    if plan.foreign[plan.root_of(i)].is_some() && !carried.role_targets.contains(&ili) {
                        role_targets.insert(ili);
                    } else {
                        return Err(unsupported(format_args!(
                            "a role of another model that points to a class merged into the table of another ({ili})"
                        )));
                    }
                }
            }
            let mut layout = associations::layout(model, t, &plan, &roots, &foreign)?;
            for (base, key) in layout.cross.drain(..) {
                class_keys.entry(base).or_default().push(key);
            }
            // The columns that the classes of the topics that extend this one add to its tables.
            for (c, class) in topic.classes.iter().enumerate() {
                if let Some(keys) = class_keys.remove(&names::ili(&model.name, &topic.name, &class.name)) {
                    for k in plan.tables_holding(c) {
                        layout.keys[k].extend(keys.iter().cloned());
                    }
                }
            }
            let tables_of: Vec<Option<String>> = layout
                .places
                .iter()
                .zip(&association_names)
                .map(|(p, n)| matches!(p, associations::Place::Own { .. }).then(|| n.clone()))
                .collect();
            let mut external = structures::ExternalKeys { outside: &mut outside, foreign: &mut foreign_keys, topics: &mut topic_keys };
            for (k, own) in structures::keys(
                &catalog,
                scope,
                model,
                &plan,
                &named,
                structures::Classes { own: own_classes, subs, associations: &tables_of },
                &mut external,
            )?
            .into_iter()
            .enumerate()
            {
                layout.keys[k].extend(own);
            }
            // The columns that the abstract classes of another model add to the structures of this topic.
            for (c, class) in topic.classes.iter().enumerate() {
                if let Some(keys) = topic_keys.remove(&(model.name.clone(), topic.name.clone(), class.name.clone())) {
                    let holding = plan.tables_holding(c);
                    if holding.is_empty() {
                        return Err(unsupported(format_args!("a structure without a table ({})", class.name)));
                    }
                    for k in holding {
                        layout.keys[k].extend(keys.iter().cloned());
                    }
                }
            }
            if topic.name.is_empty() {
                for (k, own) in outside.drain(..).enumerate() {
                    layout.keys[k].extend(own);
                }
            }
            // The columns of a structure that refer to the classes follow the order of their tables.
            for keys in &mut layout.keys {
                keys.sort_by_key(|k| if k.last { named.iter().position(|n| *n == k.target).map_or(usize::MAX, |p| p + 1) } else { 0 });
            }
            // The classes added to the topic are already named `Model.Topic.Class`.
            let ili = |i: usize| {
                if i >= own_classes { topic.classes[i].name.clone() } else { names::ili(&model.name, &topic.name, &topic.classes[i].name) }
            };
            for (i, name) in named.iter().enumerate().take(own_classes) {
                let qualified = ili(i);
                if !ili_names.insert(qualified.clone()) {
                    return Err(Error::InvalidData(format!("INTERLIS model: {qualified} is defined twice")));
                }
                let parent = plan.parents[i].map(ili).or_else(|| plan.foreign[i].as_ref().map(|f| f.0.clone()));
                members.push(Member { ili: qualified, name: name.clone(), parent, kind: plan.kinds[i].setting() });
            }
            // The abstract classes of other models that the classes of the topic extend have no table, but a name.
            for (k, s) in subs.iter().enumerate().filter(|(_, s)| s.ancestor) {
                let i = own_classes + k;
                // The topic that is written whole writes them in its own round.
                let (bm, bt) = s.at;
                if !foreign.whole.contains(&(bm, catalog.models[bm].topics[bt].name.clone())) && ili_names.insert(s.class.name.clone()) {
                    members.push(Member {
                        ili: s.class.name.clone(),
                        name: s.table.clone(),
                        parent: plan.parents[i].map(ili),
                        kind: plan.kinds[i].setting(),
                    });
                }
            }
            for (j, association) in topic.associations.iter().enumerate() {
                let (parent, kind) = match &layout.places[j] {
                    associations::Place::Extension { base } => (Some(base.clone()), "embedded"),
                    associations::Place::Embedded => (None, "embedded"),
                    associations::Place::Own { .. } => (None, "newClass"),
                };
                let qualified = format!("{}.{}.{}", model.name, topic.name, association.name);
                if !ili_names.insert(qualified.clone()) {
                    return Err(Error::InvalidData(format!("INTERLIS model: {qualified} is defined twice")));
                }
                members.push(Member { ili: qualified, name: association_names[j].clone(), parent, kind });
            }
            // The names of the classes and associations that have no table are taken too: `ili2gpkg` renames an enumeration table that repeats one.
            for (name, _) in named.iter().zip(&plan.kinds).take(own_classes).filter(|(_, k)| **k != Kind::New) {
                take(name)?;
                no_table.insert(name.to_ascii_lowercase());
            }
            for (name, _) in association_names.iter().zip(&layout.places).filter(|(_, p)| !matches!(p, associations::Place::Own { .. })) {
                take(name)?;
            }
            let unqualified = model.imports.iter().any(|i| i.unqualified && i.model == "INTERLIS");
            for step in steps {
                // A class of this topic that extends one of another topic has no table here, and the topic of its base may give it one.
                let sub_class = matches!(step, Step::Class(i) if i >= own_classes);
                let table = match step {
                    Step::Class(i) if plan.kinds[i] == Kind::New => {
                        let owners: Vec<Scope<'_>> = (0..topic.classes.len())
                            .map(|c| match c.checked_sub(own_classes) {
                                Some(k) => {
                                    let (m, tt) = subs[k].at;
                                    Scope { model: &catalog.models[m], topic: Some(&catalog.models[m].topics[tt]) }
                                }
                                None => scope,
                            })
                            .collect();
                        let group = Hierarchy {
                            plan: &plan,
                            root: i,
                            classes: &topic.classes,
                            tables: &named,
                            keys: &layout.keys[i],
                            owners: &owners,
                        };
                        let (table, sides, own) = class_table(&catalog, scope, &topic.classes[i], group, epsg, &mut used)?;
                        for side in sides {
                            take(&side.name)?;
                            take(&side.index)?;
                            tables.push(side);
                        }
                        // An abstract class that several tables inherit from writes the table of an enumeration once.
                        let own: Vec<_> = own.into_iter().filter(|e| !enums.iter().any(|x: &EnumTable| x.ili == e.ili)).collect();
                        deferred.extend(enums.len()..enums.len() + own.len());
                        enums.extend(own);
                        table
                    }
                    Step::Association(j) if matches!(layout.places[j], associations::Place::Own { .. }) => {
                        let (association, name) = (&topic.associations[j], association_names[j].clone());
                        associations::table(&catalog, scope, association, &layout.places[j], name, unqualified, &mut used)?
                    }
                    _ => continue,
                };
                if !(sub_class && no_table.remove(&table.name.to_ascii_lowercase())) {
                    take(&table.name)?;
                }
                take(&table.index)?;
                for key in &table.foreign_keys {
                    take(&key.index)?;
                }
                tables.push(table);
            }
            // An abstract class of another model has no table, but its name is taken unless a table of the topic already has it:
            // `ili2gpkg` renames an enumeration table that repeats it.
            ancestors.extend(subs.iter().filter(|s| s.ancestor).map(|s| s.table.clone()));
        }
    }
    for name in &ancestors {
        let _ = take(name);
    }
    // The domains of the imported models that the tables use get a table too; the others do not.
    let used_domains: HashSet<&str> = tables
        .iter()
        .flat_map(|t| &t.columns)
        .filter_map(|c| match &c.kind {
            ColumnKind::Enumeration { domain: Some(d), .. } | ColumnKind::Extension(d) => Some(d.as_str()),
            _ => None,
        })
        .collect();
    for &at in listed.iter().filter(|at| !mains.contains(at)) {
        let model = &catalog.models[at];
        let qualified = |topic: Option<&Topic>, domain: &Domain| match topic {
            Some(t) => format!("{}.{}.{}", model.name, t.name, domain.name),
            None => format!("{}.{}", model.name, domain.name),
        };
        for domain in model.domains.iter().filter(|d| used_domains.contains(qualified(None, d).as_str())) {
            let scope = Scope { model, topic: None };
            let name = names::model_table(&domain.name)?;
            if let Some(table) = domain_table(&catalog, scope, domain, name, None, &model.name)? {
                enums.push(table);
                deferred.push(enums.len() - 1);
            }
        }
        for topic in &model.topics {
            let scope = Scope { model, topic: Some(topic) };
            let whole = foreign.whole.contains(&(at, topic.name.clone()));
            for domain in topic.domains.iter().filter(|d| whole || used_domains.contains(qualified(Some(topic), d).as_str())) {
                check_topic(topic)?;
                if topic.extends.is_some() {
                    return Err(unsupported(format_args!("topic inheritance (topic {})", topic.name)));
                }
                let name = names::table(&topic.name, &domain.name)?;
                if let Some(table) = domain_table(&catalog, scope, domain, name, Some(&topic.name), &model.name)? {
                    enums.push(table);
                    deferred.push(enums.len() - 1);
                }
            }
        }
    }
    let mut enum_tables = HashSet::new();
    for i in deferred {
        if !ili_names.insert(enums[i].ili.clone()) {
            return Err(Error::InvalidData(format!("INTERLIS model: {} is defined twice", enums[i].ili)));
        }
        if let Err(err) = take(&enums[i].name) {
            let lower = enums[i].name.to_ascii_lowercase();
            // `ili2gpkg` gives the model and the topic to one of two enumerations that repeat a name, whichever, so it cannot be matched.
            if enum_tables.contains(&lower) {
                return Err(unsupported(format_args!("two enumerations with the same table name ({})", enums[i].name)));
            }
            if !used.tables.contains(&lower) {
                return Err(err);
            }
            enums[i].name = names::enumeration_table_of_model(&enums[i].ili)?;
            check_table(&enums[i].name)?;
            take(&enums[i].name)?;
        }
        enum_tables.insert(enums[i].name.to_ascii_lowercase());
    }
    if let Some(what) = listed.iter().find_map(|&at| catalog.models[at].unmapped) {
        return Err(unsupported(what));
    }
    let report = InterlisImport { tables: tables.len(), empty_tables: tables.len(), ..Default::default() };
    let sources: Vec<Source> = sources.iter().map(|(name, file_name, content)| Source { name, file_name, content }).collect();
    Ok((
        (system::database(&sources, tables, members, enums, epsg)?, report),
        CrossKeys { topics: topic_keys, outside: foreign_keys, own_tables, role_targets, classes: class_keys },
    ))
}

fn check_topic(topic: &Topic) -> Result<()> {
    let what = if topic.is_view_topic {
        "VIEW TOPIC"
    } else if topic.extends.as_deref().is_some_and(|base| base.rsplit_once('.').is_none_or(|(_, name)| name == topic.name)) {
        // Only a topic of another model with another name: the same name would repeat the prefix of its tables.
        "topic inheritance"
    } else if topic.has_oid {
        "OID AS"
    } else {
        return Ok(());
    };
    Err(unsupported(format_args!("{what} (topic {})", topic.name)))
}

/// The table of the values of a domain, which has to be an enumeration or a geometry (which has none).
fn domain_table(
    catalog: &Catalog,
    at: Scope<'_>,
    domain: &Domain,
    name: String,
    topic: Option<&str>,
    model: &str,
) -> Result<Option<EnumTable>> {
    if catalog.geometry_domain(at, domain)?.is_some() {
        return Ok(None);
    }
    // A domain of numbers, text or dates has no table: its columns say what they hold.
    let Some((values, topics)) = catalog.enum_values(at, domain)? else { return Ok(None) };
    check_table(&name)?;
    // `ili2gpkg` writes `a` before a name of the model that is a reserved word.
    if topic.is_none() && RESERVED.split_ascii_whitespace().any(|w| w == name) {
        return Err(unsupported(format_args!("the table name '{name}', which would be changed")));
    }
    for topic in topics {
        check_topic(topic)?;
    }
    let ili = match topic {
        Some(t) => format!("{model}.{t}.{}", domain.name),
        None => format!("{model}.{}", domain.name),
    };
    Ok(Some(EnumTable { ili, name, values }))
}

/// A table name that `ili2gpkg` would refuse.
fn check_table(table: &str) -> Result<()> {
    // `t_ili2db_` names the system tables of ili2gpkg.
    if ["gpkg_", "gpkgext_", "sqlite_", "rtree_", "t_ili2db_"].iter().any(|p| table.starts_with(p)) {
        return Err(unsupported(format_args!("the table name '{table}', which is reserved by GeoPackage, SQLite or ili2gpkg")));
    }
    if !is_plain(table) {
        return Err(unsupported(format_args!("the table name '{table}', which would be changed")));
    }
    Ok(())
}

/// The name of the table of a class: where it is taken, the model and the topic go before it.
fn table_name(model: &str, topic: &str, of: &str, used: &mut TakenNames) -> Result<String> {
    let mut table = if topic.is_empty() { names::model_table(of)? } else { names::table(topic, of)? };
    // `ili2gpkg` writes `a` before the name of a table of the model that is a reserved word; the SQL is not quoted here either.
    if topic.is_empty() && RESERVED.split_ascii_whitespace().any(|w| w == table) {
        return Err(unsupported(format_args!("the table name '{table}', which would be changed")));
    }
    if used.tables.contains(&table) {
        if topic.is_empty() {
            return Err(unsupported(format_args!("a structure outside a topic whose table name repeats ({of})")));
        }
        table = names::table_of_model(model, topic, of)?;
        // A third class is numbered unless its name is cut in half, which `ili2gpkg` does not return from.
        if used.tables.contains(&table) {
            if names::needs_half_cut(model.len() + topic.len(), &of.to_ascii_lowercase()) {
                return Err(unsupported(format_args!("a third class whose table name repeats ({of}) and is cut in half")));
            }
            table = names::first_free(&table, &mut used.tables);
        }
    }
    check_table(&table)?;
    used.tables.insert(table.clone());
    Ok(table)
}

/// The classes whose attributes are columns of the table of the class at `root`.
struct Hierarchy<'a> {
    plan: &'a Plan,
    root: usize,
    classes: &'a [Class],
    /// The name of the table of each class of the topic.
    tables: &'a [String],
    /// The columns of the associations embedded in the table.
    keys: &'a [associations::Key],
    /// The place the names in the attributes of each class are read from: the class that extends one of another topic or model
    /// is read where it is declared.
    owners: &'a [Scope<'a>],
}

/// What follows in the columns of a table: an attribute, or the column of an association embedded in the class.
enum Item<'a> {
    Attribute(usize, &'a Attribute),
    Key(&'a associations::Key),
}

/// The table of a class and the tables of the enumerations written in its attributes.
fn class_table(
    catalog: &Catalog,
    at: Scope<'_>,
    class: &Class,
    hierarchy: Hierarchy<'_>,
    epsg: Option<u32>,
    used: &mut TakenNames,
) -> Result<(ClassTable, Vec<ClassTable>, Vec<EnumTable>)> {
    let (model, topic) = (at.model.name.as_str(), at.topic.expect("a class of a topic"));
    let Hierarchy { plan, root, classes, tables, keys, owners } = hierarchy;
    let table = tables[root].clone();
    let group = plan.group(root);
    // Its own attributes, those of the abstract classes above it and those of the classes below it that have no table.
    let order: Vec<usize> = std::iter::once(root).chain(group.abstracts.iter().copied()).chain(group.merged.iter().copied()).collect();
    // An abstract class that has a table holds no objects of its own: the tables of the classes under it are the types.
    let shared: Vec<usize> = std::iter::once(root).filter(|_| !classes[root].is_abstract).chain(group.merged.iter().copied()).collect();
    // Linked tables use the type discriminator of the table they refer to.
    let typed = plan.links[root].is_none() && (!group.merged.is_empty() || !group.linked.is_empty());
    let mut columns: Vec<Column> = Vec::new();
    // The name that each attribute got in the table, to name the column an extension narrows, and those extensions.
    let mut declared: HashMap<(usize, String), String> = HashMap::new();
    let mut extensions: Vec<(usize, usize, String)> = Vec::new();
    let mut enums = Vec::new();
    // A GeoPackage table has one geometry column: the first one, and a table for each of the others.
    let (mut sides, mut has_geometry) = (Vec::<ClassTable>::new(), false);
    let mut seen: HashSet<String> = ["t_id".into(), "t_basket".into()].into();
    // `OID AS INTERLIS.UUIDOID` in the topic of a class that the table holds: `T_Ili_Tid` after `T_Type`. When the topic of the
    // table has none and a class below it from another topic does, the table of a concrete class has the wide column that its
    // own objects need (`TEXT(200)`, no domain); that of an abstract one has the identifiers of the classes below it.
    let oid_here = plan.links[root].is_none() && (topic.uuid_oid || order.iter().any(|&j| owners[j].topic.is_some_and(|t| t.uuid_oid)));
    let wide = oid_here && !owners[root].topic.is_some_and(|t| t.uuid_oid) && !classes[root].is_abstract;
    let uuid = oid_here && !wide;
    if oid_here {
        seen.insert("t_ili_tid".into());
    }
    if typed {
        seen.insert("t_type".into());
    }
    // A structure has a `T_Seq` column, the one that orders the structures of a list.
    let structure = classes[root].is_structure;
    let mut declarations = String::new();
    if structure {
        seen.insert("t_seq".into());
        declarations.push_str("\n  ,T_Seq INTEGER NULL");
    }
    // The position of the next column: after `T_Id`, `T_basket` and, in a hierarchy, `T_Type` and, in a structure, `T_Seq`.
    let mut width = 2 + usize::from(typed) + usize::from(oid_here) + usize::from(structure);
    let key = names::key_table(&table)?;
    // The columns of the associations embedded in the table follow the attributes of the class they are embedded in.
    let mut foreign_keys = Vec::new();
    let mut leading = String::new();
    let (mut leads, mut firsts) = (0, Vec::<bool>::new());
    // The class, from `j` up, that narrows the enumeration of the attribute `name`: it has the domain of the extension.
    let nearest = |j: usize, name: &str| {
        std::iter::successors(Some(j), |&c| plan.parents[c]).find(|&c| {
            classes[c].attributes.iter().any(|a| {
                let at = owners[c];
                let unqualified = at.model.imports.iter().any(|i| i.unqualified && i.model == "INTERLIS");
                a.extended
                    && a.name == name
                    && matches!(
                        column_type(catalog, at, a, "", unqualified, &mut false),
                        Ok((_, ColumnKind::Enumeration { domain: Some(_), tree: false }))
                    )
            })
        })
    };
    let items = order.iter().flat_map(|&i| {
        let attributes = classes[i].attributes.iter().map(move |a| Item::Attribute(i, a));
        attributes.chain(keys.iter().filter(move |k| !k.last && k.holder == i).map(Item::Key))
    });
    // The columns that refer to the classes that use a structure come after all its attributes.
    let items = items.chain(keys.iter().filter(|k| k.last).map(Item::Key));
    for item in items {
        let (owner_at, attribute) = match item {
            Item::Attribute(i, a) => (i, a),
            Item::Key(embedded) => {
                let column = column_name(&embedded.role, &classes[root].name, &mut seen, typed)?;
                let constraint = names::first_free(&format!("{key}_{}_fkey", names::key_table(&column)?), &mut used.keys);
                let key_index = names::first_free(&format!("{key}_{}_idx", names::key_table(&column)?), &mut used.indexes);
                let null = if embedded.not_null { "NOT NULL" } else { "NULL" };
                let declared =
                    format!("{column} INTEGER {null} CONSTRAINT {constraint} REFERENCES {} DEFERRABLE INITIALLY DEFERRED", embedded.target);
                // A leading column is the first of the table: the others are one position further.
                let position = if embedded.first {
                    leading.push_str(&format!("{declared}\n  ,"));
                    leads += 1;
                    leads - 1
                } else {
                    declarations.push_str(&format!("\n  ,{declared}"));
                    width += 1;
                    width - 1
                };
                firsts.push(embedded.first);
                foreign_keys.push(ForeignKey {
                    ili: embedded.ili.clone(),
                    column,
                    target: embedded.target.clone(),
                    index: key_index,
                    position,
                });
                continue;
            }
        };
        let of = &classes[owner_at].name;
        let bare = of.rsplit('.').next().unwrap_or(of);
        // Where the class is declared: that is where its types are read, and the topic and model its names are written with.
        let at = owners[owner_at];
        let (omodel, otopic) = (at.model.name.as_str(), at.topic.expect("a class of a topic"));
        let owner = names::ili(omodel, &otopic.name, bare);
        let owner_unqualified = at.model.imports.iter().any(|i| i.unqualified && i.model == "INTERLIS");
        let path = format!("{of}.{}", attribute.name);
        // An extension needs an attribute of a class above it to extend, and a transient one is not written yet.
        let above = || {
            std::iter::successors(plan.parents[owner_at], |&c| plan.parents[c])
                .any(|c| classes[c].attributes.iter().any(|a| a.name == attribute.name))
        };
        if attribute.only_mandatory || (attribute.extended && (attribute.transient || !above())) {
            return Err(unsupported(format_args!("an attribute that extends another ({path})")));
        }
        if let Type::Enumeration(e) = &attribute.ty {
            if topic.name.is_empty() {
                return Err(unsupported(format_args!("an enumeration in a structure outside a topic ({path})")));
            }
            let name = names::enumeration_table(&otopic.name, bare, &attribute.name)?;
            check_table(&name)?;
            ili::check_elements(&e.elements).map_err(|m| Error::InvalidData(format!("INTERLIS model: the attribute {path}: {m}")))?;
            let values = ili::EnumValues::of(&e.elements, false, e.ordered);
            enums.push(EnumTable { ili: format!("{owner}.{}", attribute.name), name, values });
        }
        // `ili2gpkg` writes no column for it, but the table of its enumeration.
        if attribute.transient {
            continue;
        }
        // `ili2gpkg` writes the column of an attribute of an abstract class with no table as the extension of the class that has
        // the table, or of an abstract one between, defines it (type, `NOT NULL`, place and name of the attribute).
        if attribute.extended
            && !group.merged.contains(&owner_at)
            && std::iter::successors(plan.parents[owner_at], |&c| plan.parents[c])
                .any(|c| group.abstracts.contains(&c) && classes[c].attributes.iter().any(|a| a.name == attribute.name))
        {
            return Err(unsupported(format_args!("an attribute that extends one of an abstract class with no table ({path})")));
        }
        // An attribute typed by a structure is a column of the structure's table, not of this one.
        if structures::holds_structure(catalog, at, otopic, attribute) {
            continue;
        }
        if structure && attribute.name.eq_ignore_ascii_case("t_seq") {
            return Err(unsupported(format_args!("the column name 't_seq' ({path}), which would be changed")));
        }
        // An extension has the column of the attribute it extends: only the domain of an enumeration it narrows is written.
        if attribute.extended {
            if structures::is_geometry(catalog, at, attribute) {
                continue;
            }
            let mut mandatory = false;
            if let (_, ColumnKind::Enumeration { domain: Some(domain), tree: false }) =
                column_type(catalog, at, attribute, &path, owner_unqualified, &mut mandatory)?
            {
                extensions.push((columns.len(), owner_at, attribute.name.clone()));
                columns.push(Column {
                    ili: attribute.name.clone(),
                    owner,
                    subtype: None,
                    tables: Vec::new(),
                    name: String::new(),
                    kind: ColumnKind::Extension(domain),
                    display_name: None,
                });
            }
            continue;
        }
        let geometry = geometry_column(catalog, at, attribute, &path, epsg)?;
        let mut mandatory = attribute.mandatory || (geometry.is_some() && catalog.mandatory_domain(at, &attribute.ty));
        let subtype = group.merged.contains(&owner_at).then(|| tables[owner_at].clone());
        if let Some(geometry) = geometry.clone().filter(|_| has_geometry) {
            let name = names::side_table(&table, &attribute.name)?;
            check_table(&name)?;
            let (ili, root_ili) = (format!("{owner}.{}", attribute.name), names::ili(model, &topic.name, &classes[root].name));
            let side_key = names::key_table(&name)?;
            let id_key = names::first_free(&format!("{side_key}_T_Id_fkey"), &mut used.keys);
            let basket_key = names::first_free(&format!("{side_key}_T_basket_fkey"), &mut used.keys);
            let index = names::first_free(&format!("{side_key}_t_basket_idx"), &mut used.indexes);
            used.tables.insert(name.to_ascii_lowercase());
            let mut local: HashSet<String> = ["t_id".into(), "t_basket".into()].into();
            let column = column_name(&attribute.name, of, &mut local, false)?;
            let null = if mandatory && plan.descends(root, owner_at) { "NOT NULL" } else { "NULL" };
            let sql = format!(
                "CREATE TABLE {name} (\n  T_Id INTEGER NOT NULL PRIMARY KEY CONSTRAINT {id_key} REFERENCES {table} DEFERRABLE INITIALLY DEFERRED\n  \
                 ,T_basket INTEGER NOT NULL CONSTRAINT {basket_key} REFERENCES T_ILI2DB_BASKET DEFERRABLE INITIALLY DEFERRED\n  \
                 ,{column} {} {null}\n)",
                geometry.geom_type
            );
            let srid = geometry.srid;
            let column = Column {
                ili: attribute.name.clone(),
                owner,
                subtype,
                tables: vec![name.clone()],
                name: column,
                kind: ColumnKind::Geometry(geometry),
                display_name: attribute.display_name.clone(),
            };
            sides.push(ClassTable {
                name,
                index,
                sql,
                description: None,
                display_name: None,
                columns: vec![column],
                types: None,
                oid: false,
                kind: "",
                foreign_keys: Vec::new(),
                lead: 0,
                autoindexes: Vec::new(),
                base: None,
                side: Some(Side { parent: table.clone(), trafo: format!("{ili}:{srid}({root_ili})"), ili: format!("{ili}({root_ili})") }),
            });
            continue;
        }
        let column = column_name(&attribute.name, of, &mut seen, typed)?;
        let (sql_type, kind) = match geometry {
            Some(g) => {
                has_geometry = true;
                (g.geom_type.to_string(), ColumnKind::Geometry(g))
            }
            None => column_type(catalog, at, attribute, &path, owner_unqualified, &mut mandatory)?,
        };
        if topic.name.is_empty() && matches!(kind, ColumnKind::Enumeration { .. }) {
            return Err(unsupported(format_args!("an enumeration in a structure outside a topic ({path})")));
        }
        // Columns of merged subclasses must be nullable so rows of the base or sibling classes fit in the shared table.
        let null = if mandatory && plan.descends(root, owner_at) { "NOT NULL" } else { "NULL" };
        declarations.push_str(&format!("\n  ,{column} {sql_type} {null}"));
        width += 1;
        // The classes with a table that have the column: the declaring one and those below it.
        // A class that extends the attribute narrows it: its table has the domain of the extension.
        let tables_with = shared
            .iter()
            .filter(|&&j| plan.descends(j, owner_at) && nearest(j, &attribute.name).is_none())
            .map(|&j| tables[j].clone())
            .collect();
        declared.insert((owner_at, attribute.name.clone()), column.clone());
        columns.push(Column {
            ili: attribute.name.clone(),
            owner,
            subtype,
            tables: tables_with,
            name: column,
            kind,
            display_name: attribute.display_name.clone(),
        });
    }
    for (key, first) in foreign_keys.iter_mut().zip(&firsts) {
        if !first {
            key.position += leads;
        }
    }
    // The column that an extension narrows is the one of the attribute it extends, in the tables that have no class between.
    // `ili2gpkg` writes nothing for one whose column is in the table that this one refers to.
    for (i, owner_at, name) in extensions.into_iter().rev() {
        let base = std::iter::successors(plan.parents[owner_at], |&c| plan.parents[c]).find_map(|c| declared.get(&(c, name.clone())));
        let Some(base) = base.cloned() else {
            columns.remove(i);
            continue;
        };
        let own: Vec<String> = shared
            .iter()
            .filter(|&&j| plan.descends(j, owner_at) && nearest(j, &name) == Some(owner_at))
            .map(|&j| tables[j].clone())
            .collect();
        columns[i].name = base;
        columns[i].tables = if own.is_empty() { vec![tables[owner_at].clone()] } else { own };
    }
    let (fkey, index) = (
        names::first_free(&format!("{key}_T_basket_fkey"), &mut used.keys),
        names::first_free(&format!("{key}_t_basket_idx"), &mut used.indexes),
    );
    let types = typed.then(|| {
        let mut types: Vec<String> = shared.iter().chain(&group.linked).map(|&j| tables[j].clone()).collect();
        types.sort();
        types
    });
    let type_column = if types.is_some() { "\n  ,T_Type TEXT(60) NOT NULL" } else { "" };
    let oid_column = if uuid {
        "\n  ,T_Ili_Tid TEXT(36) NULL"
    } else if wide {
        "\n  ,T_Ili_Tid TEXT(200) NULL"
    } else {
        ""
    };
    // A class under abstract ones that have no table refers to the table of the one above them.
    let base = plan.links[root].map(|t| tables[t].clone());
    let id_key = base.as_ref().map_or_else(String::new, |b| {
        format!(
            " CONSTRAINT {} REFERENCES {b} DEFERRABLE INITIALLY DEFERRED",
            names::first_free(&format!("{key}_T_Id_fkey"), &mut used.keys)
        )
    });
    let sql = format!(
        "CREATE TABLE {table} (\n  {leading}T_Id INTEGER NOT NULL PRIMARY KEY{id_key}\n  ,T_basket INTEGER NOT NULL CONSTRAINT {fkey} \
         REFERENCES T_ILI2DB_BASKET DEFERRABLE INITIALLY DEFERRED{type_column}{oid_column}{declarations}\n)"
    );
    let (description, display_name) = (class.description.clone(), class.display_name.clone());
    Ok((
        ClassTable {
            name: table,
            index,
            sql,
            description,
            display_name,
            columns,
            types,
            oid: uuid,
            kind: if class.is_structure { "STRUCTURE" } else { "CLASS" },
            foreign_keys,
            lead: leads,
            autoindexes: Vec::new(),
            side: None,
            base,
        },
        sides,
        enums,
    ))
}

/// The geometry column of an attribute that ends in a geometry type, written in the reference system `epsg`.
fn geometry_column(
    catalog: &Catalog,
    at: Scope<'_>,
    attribute: &Attribute,
    path: &str,
    epsg: Option<u32>,
) -> Result<Option<GeometryColumn>> {
    let Some(shape) = catalog.geometry(at, &attribute.ty)? else { return Ok(None) };
    // The coordinate, or the line, comes from a model that the model does not import: `ili2c` refuses it.
    if shape.foreign {
        return Err(unsupported(format_args!("a domain of another model ({path})")));
    }
    let srid = epsg.ok_or_else(|| {
        Error::InvalidArgument(format!("the model has geometry ({path}): the ili2db layout needs the EPSG code of its coordinates"))
    })?;
    // The box of the coordinate is the one of the file: without numeric bounds on every axis (e.g. `NUMERIC` or `PI`), there is none to write.
    let axes: Option<Vec<_>> = shape.axes.into_iter().collect();
    let Some(axes) = axes.filter(|axes| {
        (2..=3).contains(&axes.len())
            && axes.iter().all(|(min, max)| min.parse::<f64>().is_ok_and(f64::is_finite) && max.parse::<f64>().is_ok_and(f64::is_finite))
    }) else {
        return Err(unsupported(format_args!("a geometry without the numeric bounds of two or three axes in its coordinate ({path})")));
    };
    let (geom_type, type_kind) = match shape.kind {
        GeometryKind::Coord => ("POINT", "COORD"),
        GeometryKind::Polyline => ("COMPOUNDCURVE", "POLYLINE"),
        GeometryKind::Surface => ("CURVEPOLYGON", "SURFACE"),
        GeometryKind::Area => ("CURVEPOLYGON", "AREA"),
        GeometryKind::MultiSurface => ("MULTISURFACE", "MULTISURFACE"),
        GeometryKind::MultiPolyline => ("MULTICURVE", "MULTIPOLYLINE"),
    };
    Ok(Some(GeometryColumn { geom_type, type_kind, axes, srid }))
}

/// The name of the column of an attribute or a role in the table of `of`: a reserved word gets an `a` before it, a long name is
/// cut and a repeated one is numbered. `with_type` is whether the table has a `T_Type` column.
fn column_name(name: &str, of: &str, seen: &mut HashSet<String>, with_type: bool) -> Result<String> {
    // `ili2gpkg` fails on an attribute with the name of one of the columns it adds.
    let wanted = name.to_ascii_lowercase();
    let added = wanted == "t_id" || wanted == "t_basket" || (wanted == "t_type" && with_type);
    if !is_plain(&wanted) || added {
        return Err(unsupported(format_args!("the column name '{wanted}' ({of}), which would be changed")));
    }
    let reserved = RESERVED.split_ascii_whitespace().any(|w| w == wanted);
    let wanted = if reserved { format!("a{wanted}") } else { wanted };
    Ok(names::first_free(&names::shorten(&wanted, names::MAX_NAME)?, seen))
}

/// The SQL type and the kind of the column of an attribute; a domain that is `MANDATORY` makes `mandatory` true.
fn column_type(
    catalog: &Catalog,
    at: Scope<'_>,
    attribute: &Attribute,
    path: &str,
    interlis_unqualified: bool,
    mandatory: &mut bool,
) -> Result<(String, ColumnKind)> {
    Ok(match &attribute.ty {
        Type::String { max, multiline } => {
            (format!("TEXT{}", max.map(|n| format!("({n})")).unwrap_or_default()), ColumnKind::Text { multiline: *multiline })
        }
        // Whole bounds give an integer, as `ili2gpkg` does, however large.
        Type::Numeric { integer, unit } => (if *integer { "INTEGER" } else { "DOUBLE" }.into(), ColumnKind::Numeric { unit: unit.clone() }),
        Type::Boolean => ("BOOLEAN".into(), ColumnKind::Boolean("INTERLIS.BOOLEAN".into())),
        Type::Enumeration(_) => ("TEXT(255)".into(), ColumnKind::Enumeration { domain: None, tree: false }),
        // Only the types of the predefined model, which `ili2gpkg` maps as the types they are, and the
        // enumeration domains of the model.
        Type::Named(name) => {
            // A definition of the model hides the predefined one of the same name.
            let predefined = interlis_unqualified && !name.contains('.') && !catalog.defines(at, name);
            match (if predefined { format!("INTERLIS.{name}") } else { name.clone() }).as_str() {
                "INTERLIS.BOOLEAN" => ("BOOLEAN".into(), ColumnKind::Boolean("INTERLIS.BOOLEAN".into())),
                "INTERLIS.XMLDate" => ("DATE".into(), ColumnKind::Date),
                "INTERLIS.XMLDateTime" => ("DATETIME".into(), ColumnKind::DateTime),
                "INTERLIS.XMLTime" => ("TIME".into(), ColumnKind::Time),
                _ => match catalog.enumeration_domain(at, name)? {
                    Some((domain, values, topics)) => {
                        let owner = domain.split('.').next().unwrap_or("");
                        if owner != at.model.name && !at.model.imports.iter().any(|i| i.model == owner) {
                            return Err(unsupported(format_args!("a domain of another model ({path})")));
                        }
                        for topic in topics {
                            check_topic(topic)?;
                        }
                        *mandatory |= catalog.mandatory_domain(at, &attribute.ty);
                        ("TEXT(255)".into(), ColumnKind::Enumeration { domain: Some(domain), tree: values.tree })
                    }
                    // A domain that is a number, a text or a boolean is a column of that type.
                    None => {
                        if let Some((scope, ty, qualified)) = catalog.domain_type(at, name)
                            && matches!(ty, Type::Numeric { .. } | Type::String { .. } | Type::Boolean)
                        {
                            let mut typed = attribute.clone();
                            typed.ty = ty.clone();
                            *mandatory |= catalog.mandatory_domain(at, &attribute.ty);
                            let (sql, kind) = column_type(catalog, scope, &typed, path, interlis_unqualified, mandatory)?;
                            let kind = if let ColumnKind::Boolean(_) = kind { ColumnKind::Boolean(qualified) } else { kind };
                            return Ok((sql, kind));
                        }
                        return Err(unsupported(format_args!(
                            "an attribute typed by a domain or a structure that is not an enumeration ({path})"
                        )));
                    }
                },
            }
        }
        _ => {
            return Err(unsupported(format_args!(
                "an attribute that is not text, a number, a boolean, a date, a time or an enumeration ({path})"
            )));
        }
    })
}

/// Whether a name can be written in a statement as it is.
fn is_plain(name: &str) -> bool {
    name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drivers::sqlite::{Db, Value};

    const EMPTY: &str = r#"<TRANSFER xmlns="http://www.interlis.ch/INTERLIS2.3"><HEADERSECTION VERSION="2.3" SENDER="s"><MODELS><MODEL NAME="M" VERSION="1" URI="u"/></MODELS></HEADERSECTION><DATASECTION><M.T BID="b"/></DATASECTION></TRANSFER>"#;

    fn import(topic: &str) -> Result<(Vec<u8>, InterlisImport)> {
        let ili = format!("INTERLIS 2.3; MODEL M (en) AT \"u\" VERSION \"1\" = TOPIC T = {topic} END T; END M.");
        import_interlis_ili2db_bytes(EMPTY.as_bytes(), None, &[("m.ili".into(), ili.into_bytes())])
    }

    #[test]
    fn ili2db_places_the_extension_of_an_attribute_by_the_table_of_its_base() {
        // Compared with `ili2gpkg` 5.3.1: the column of `X` is in `t_c0`, and the table of `CX`, which refers to it, says nothing
        // of the domain that `CX` narrows it to.
        let domains = "DOMAIN K = (a, b); DOMAIN K2 EXTENDS K = (a (a1, a2)); CLASS R = r : TEXT*5; END R;";
        let bytes = import(&format!(
            "{domains} CLASS C0 (ABSTRACT) = x : TEXT*3; X : K; END C0; CLASS C1 (ABSTRACT) EXTENDS C0 = b : TEXT*5; END C1; \
             CLASS CX EXTENDS C1 = X (EXTENDED) : K2; END CX; CLASS CY EXTENDS C0 = y : TEXT*5; END CY; \
             ASSOCIATION g = r -- {{0..*}} R; tt -- {{0..*}} C0; END g;"
        ))
        .unwrap()
        .0;
        let text = |s: &str| Value::Text(s.into());
        let found: Vec<_> = rows(&bytes, "T_ILI2DB_COLUMN_PROP").into_iter().filter(|r| r[3] == text("ch.ehi.ili2db.enumDomain")).collect();
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0][..3], [text("t_c0"), text("t_cy"), text("x1")]);
        assert_eq!(found[0][4], text("M.T.K"));
        // With no table for the abstract class, `ili2gpkg` writes the column as the extension defines it: not written yet.
        for (base, extension) in [("TEXT*10", "MANDATORY TEXT*5"), ("K", "K2"), ("0 .. 99", "MANDATORY 0 .. 9")] {
            let e = import(&format!(
                "{domains} CLASS C0 (ABSTRACT) = x : {base}; END C0; CLASS CX EXTENDS C0 = x (EXTENDED) : {extension}; END CX;"
            ))
            .err()
            .unwrap()
            .to_string();
            assert!(e.contains("not supported yet") && e.contains("CX.x"), "{e}");
        }
    }

    #[test]
    fn ili2db_declares_the_table_of_a_text_class_as_ili2gpkg() {
        let (bytes, report) = import("CLASS C = Nota : MANDATORY TEXT*20; Largo : TEXT; M : MTEXT*300; END C;").unwrap();
        assert_eq!(report.tables, 1);
        // The statements `ili2gpkg` 5.3.1 writes for this class.
        let table = "CREATE TABLE t_c (\n  T_Id INTEGER NOT NULL PRIMARY KEY\n  ,T_basket INTEGER NOT NULL CONSTRAINT \
                     t_c_T_basket_fkey REFERENCES T_ILI2DB_BASKET DEFERRABLE INITIALLY DEFERRED\n  ,nota TEXT(20) NOT NULL\n  \
                     ,largo TEXT NULL\n  ,m TEXT(300) NULL\n)";
        let schema = Db::new(bytes).unwrap().schema().unwrap();
        let sql = |name: &str| schema.iter().find(|(_, n, ..)| n == name).map(|r| r.4.clone()).unwrap();
        assert_eq!(sql("t_c"), table);
        assert_eq!(sql("t_c_t_basket_idx"), "CREATE INDEX t_c_t_basket_idx ON t_c ( t_basket )");
    }

    #[test]
    fn ili2db_reads_the_predefined_types_unqualified_when_the_model_imports_them_so() {
        let write = |imports: &str, ty: &str| {
            let ili = format!(
                "INTERLIS 2.3; MODEL M (en) AT \"u\" VERSION \"1\" = {imports} TOPIC T = CLASS C = x1 : {ty}; END C; END T; END M."
            );
            import_interlis_ili2db_bytes(EMPTY.as_bytes(), None, &[("m.ili".into(), ili.into_bytes())]).map(|(bytes, _)| bytes)
        };
        for (ty, sql) in [("XMLDate", "x1 DATE NULL"), ("XMLDateTime", "x1 DATETIME NULL"), ("XMLTime", "x1 TIME NULL")] {
            let bytes = write("IMPORTS UNQUALIFIED INTERLIS;", ty).unwrap();
            let schema = Db::new(bytes).unwrap().schema().unwrap();
            let table = schema.iter().find(|(_, n, ..)| n == "t_c").map(|r| r.4.clone()).unwrap();
            assert!(table.ends_with(&format!(",{sql}\n)")), "{ty}: {table}");
        }
        // Without the import the name is not the predefined type, and it is refused.
        assert!(write("", "XMLDate").is_err());
    }

    #[test]
    fn ili2db_writes_one_boolean_table_for_every_boolean() {
        let ili = "INTERLIS 2.3; MODEL M (en) AT \"u\" VERSION \"1\" = \
            TOPIC T = CLASS C = x1 : BOOLEAN; x2 : BOOLEAN; END C; CLASS D = x3 : BOOLEAN; END D; END T; \
            TOPIC U = CLASS E = x4 : INTERLIS.BOOLEAN; END E; END U; END M.";
        let (bytes, _) = import_interlis_ili2db_bytes(EMPTY.as_bytes(), None, &[("m.ili".into(), ili.as_bytes().to_vec())]).unwrap();
        let schema = Db::new(bytes.clone()).unwrap().schema().unwrap();
        assert_eq!(schema.iter().filter(|(_, n, ..)| n == "aboolean").count(), 1);
        let of = |table: &str, row: &Vec<Value>| row[0] == Value::Text(table.into());
        assert_eq!(rows(&bytes, "gpkg_contents").iter().filter(|r| of("aboolean", r)).count(), 1);
        assert_eq!(rows(&bytes, "T_ILI2DB_CLASSNAME").iter().filter(|r| of("INTERLIS.BOOLEAN", r)).count(), 1);
        assert_eq!(rows(&bytes, "T_ILI2DB_TABLE_PROP").iter().filter(|r| of("aboolean", r)).count(), 1);
        assert_eq!(rows(&bytes, "aboolean").len(), 2);
    }

    #[test]
    fn ili2db_writes_the_tables_of_enumerations_as_ili2gpkg() {
        // The model and the tables are those that `ili2gpkg` 5.3.1 reads and writes.
        let ili = "INTERLIS 2.3; MODEL M (en) AT \"u\" VERSION \"1\" = DOMAIN Base = (a, b (b1, b2), c); \
            Ext EXTENDS Base = (b.b1 (x), d); Ord = (/** first */ p, q) ORDERED; Tree = ALL OF Base; \
            TOPIC T = CLASS C = A : MANDATORY Ext; B : (u, v); D : Ord; E : Tree; END C; END T; END M.";
        let (bytes, _) = import_interlis_ili2db_bytes(EMPTY.as_bytes(), None, &[("m.ili".into(), ili.as_bytes().to_vec())]).unwrap();
        let values = |table: &str| -> Vec<(Value, Value, Value)> {
            rows(&bytes, table).iter().map(|r| (r[1].clone(), r[2].clone(), r[5].clone())).collect()
        };
        let text = |s: &str| Value::Text(s.into());
        let leaves: Vec<_> = values("ext").into_iter().map(|r| r.0).collect();
        assert_eq!(leaves, [text("a"), text("b.b1.x"), text("b.b2"), text("c"), text("d")]);
        assert_eq!(values("ord"), [(text("p"), Value::Int(0), text("first")), (text("q"), Value::Int(1), Value::Null)]);
        assert_eq!(values("t_c_b")[0].1, Value::Null);
        assert_eq!(values("tree").len(), 5);
        let schema = Db::new(bytes.clone()).unwrap().schema().unwrap();
        let sql = |name: &str| schema.iter().find(|(_, n, ..)| n == name).map(|r| r.4.clone()).unwrap();
        assert!(sql("t_c").ends_with("\n  ,a TEXT(255) NOT NULL\n  ,b TEXT(255) NULL\n  ,d TEXT(255) NULL\n  ,e TEXT(255) NULL\n)"));
        let tag = |t: &str| text(&format!("ch.ehi.ili2db.{t}"));
        let props = rows(&bytes, "T_ILI2DB_COLUMN_PROP");
        let has =
            |column: &str, t: &str, setting: &str| props.iter().any(|r| r[2] == text(column) && r[3] == tag(t) && r[4] == text(setting));
        assert!(has("a", "enumDomain", "M.Ext") && has("a", "typeKind", "ENUM") && has("b", "typeKind", "ENUM"));
        assert!(has("e", "typeKind", "ENUMTREE") && !props.iter().any(|r| r[2] == text("e") && r[3] == tag("enumDomain")));
        assert!(!props.iter().any(|r| r[2] == text("b") && r[3] == tag("enumDomain")));
        let classes = rows(&bytes, "T_ILI2DB_CLASSNAME");
        assert!(classes.contains(&vec![text("M.T.C.B"), text("t_c_b")]) && classes.contains(&vec![text("M.Ext"), text("ext")]));
    }

    #[test]
    fn ili2db_refuses_the_domains_and_enumerations_it_does_not_write() {
        for ili in [
            "DOMAIN Base = (a, b); Plain EXTENDS Base = MANDATORY; TOPIC T = CLASS C = x : Plain; END C; END T;",
            "DOMAIN All = (a, b); TOPIC T = CLASS C = x : All; END C; END T;",
        ] {
            let ili = format!("INTERLIS 2.3; MODEL M (en) AT \"u\" VERSION \"1\" = {ili} END M.");
            let e = import_interlis_ili2db_bytes(EMPTY.as_bytes(), None, &[("m.ili".into(), ili.clone().into_bytes())]).err().unwrap();
            assert!(e.to_string().contains("not supported yet"), "{ili}: {e}");
        }
    }

    /// The GeoPackage of a model with the definitions `body`, after the imports `imports`.
    fn import_model(imports: &str, body: &str) -> Result<Vec<u8>> {
        let ili = format!("INTERLIS 2.3; MODEL M (en) AT \"u\" VERSION \"1\" = {imports} {body} END M.");
        Ok(import_interlis_ili2db_bytes(EMPTY.as_bytes(), None, &[("m.ili".into(), ili.into_bytes())])?.0)
    }

    #[test]
    fn ili2db_writes_the_domains_extensions_and_association_attributes_that_ili2gpkg_writes_with_no_new_table() {
        // Cases J1 to J6 of the probe (`ili2gpkg` 5.3.1): a domain of numbers or text is the type of its column and has no
        // table; an attribute that extends another adds no column; a mandatory attribute of an association is `NOT NULL`; a
        // structure that an association holds refers to the table of the association.
        let sql = |bytes: &[u8], name: &str| {
            Db::new(bytes.to_vec()).unwrap().schema().unwrap().iter().find(|r| r.1 == name).map(|r| r.4.clone()).unwrap()
        };
        let bytes = import_model("DOMAIN Num = 0 .. 9;", "TOPIC T = CLASS C = x : Num; END C; END T;").unwrap();
        assert!(sql(&bytes, "t_c").ends_with("\n  ,x INTEGER NULL\n)"));
        let bytes = import("DOMAIN D = TEXT*5; DOMAIN Num = 0 .. 9; CLASS C = x : D; END C;").unwrap().0;
        assert!(sql(&bytes, "t_c").ends_with("\n  ,x TEXT(5) NULL\n)"));
        let bytes = import("CLASS A = x : TEXT*10; END A; CLASS B EXTENDS A = x (EXTENDED) : TEXT*5; END B;").unwrap().0;
        assert!(sql(&bytes, "t_a").ends_with("\n  ,T_Type TEXT(60) NOT NULL\n  ,x TEXT(10) NULL\n)"));
        let bytes = import(
            "CLASS A = a : TEXT*10; END A; CLASS B = b : TEXT*10; END B; \
             ASSOCIATION ab = a -- {0..1} A; b -- {0..*} B; x : MANDATORY TEXT*3; END ab;",
        )
        .unwrap()
        .0;
        assert!(sql(&bytes, "t_ab").contains("\n  ,x TEXT(3) NOT NULL\n"));
        let bytes = import(
            "STRUCTURE S = x : TEXT; END S; CLASS C = c : S; END C; CLASS D = d : TEXT; END D; \
             ASSOCIATION a = c -- {0..1} C; d -- {0..*} D; q : S; END a;",
        )
        .unwrap()
        .0;
        assert!(
            sql(&bytes, "t_s")
                .ends_with("\n  ,t_a_q INTEGER NULL CONSTRAINT t_s_t_a_q_fkey REFERENCES t_a DEFERRABLE INITIALLY DEFERRED\n)")
        );
    }

    #[test]
    fn ili2db_writes_a_topic_that_extends_another_with_its_associations_as_ili2gpkg() {
        // Probe M1 (`ili2gpkg` 5.3.1): the topic that extends writes the whole base topic, its classes fused into those they
        // extend, but for the one under an abstract class that a role points to, which has a table that refers to the base.
        let xtf = r#"<TRANSFER xmlns="http://www.interlis.ch/INTERLIS2.3"><HEADERSECTION VERSION="2.3" SENDER="s"><MODELS><MODEL NAME="M1" VERSION="1" URI="u"/></MODELS></HEADERSECTION><DATASECTION><M1.MT BID="b"/></DATASECTION></TRANSFER>"#;
        let files = vec![
            ("N1.ili".to_string(), b"INTERLIS 2.3; MODEL N1 (en) AT \"mailto:x@y.z\" VERSION \"1\" = DOMAIN Peso = 0.0 .. 999999.0; TOPIC NT (ABSTRACT) = DOMAIN Kind = (a, b); STRUCTURE Dir = d : TEXT*20; END Dir; CLASS Interesado (ABSTRACT) = nombre : TEXT*20; tipo : Kind; dirs : BAG {0..*} OF Dir; END Interesado; CLASS Agrupacion (ABSTRACT) EXTENDS Interesado = grupo : MANDATORY Kind; END Agrupacion; CLASS Unidad = u : TEXT*5; END Unidad; ASSOCIATION miembros = interesado -- {2..*} Interesado; agrupacion -<> {0..*} Agrupacion; participacion : 0.0 .. 1.0; END miembros; END NT; END N1. ".to_vec()),
            ("M1.ili".to_string(), b"INTERLIS 2.3; MODEL M1 (en) AT \"mailto:x@y.z\" VERSION \"1\" = IMPORTS N1; DOMAIN Kind2 EXTENDS N1.NT.Kind = (a (a1, a2)); TOPIC MT EXTENDS N1.NT = OID AS INTERLIS.UUIDOID; DEPENDS ON N1.NT; STRUCTURE Aval = v : MANDATORY N1.Peso; END Aval; CLASS CrAgrupacion EXTENDS N1.NT.Agrupacion = END CrAgrupacion; CLASS CrInteresado EXTENDS N1.NT.Interesado = tipo (EXTENDED) : MANDATORY Kind2; avalu : BAG {0..*} OF Aval; END CrInteresado; CLASS CrUnidad EXTENDS N1.NT.Unidad = w : TEXT*3; END CrUnidad; ASSOCIATION cru = unidad -- {0..1} CrUnidad; inte -- {0..*} CrInteresado; END cru; END MT; END M1. ".to_vec()),
        ];
        let bytes = import_interlis_ili2db_bytes(xtf.as_bytes(), None, &files).unwrap().0;
        let schema = Db::new(bytes.clone()).unwrap().schema().unwrap();
        let sql = |name: &str| schema.iter().find(|r| r.1 == name).map(|r| r.4.clone()).unwrap();
        // A concrete class gets the wide identifier its own objects need; an abstract one, that of the classes below it.
        assert!(sql("nt_unidad").contains("\n  ,T_Ili_Tid TEXT(200) NULL"));
        assert!(sql("nt_interesado").contains("\n  ,T_Ili_Tid TEXT(36) NULL"));
        // The association of the topic that extends has its column in the table of the class it extends.
        assert!(sql("nt_interesado").ends_with(
            "\n  ,unidad INTEGER NULL CONSTRAINT nt_interesado_unidad_fkey REFERENCES nt_unidad DEFERRABLE INITIALLY DEFERRED\n)"
        ));
        assert!(sql("mt_cragrupacion").contains("T_Id INTEGER NOT NULL PRIMARY KEY CONSTRAINT"));
        assert!(sql("mt_cragrupacion").contains("REFERENCES nt_interesado"));
        assert!(
            sql("nt_miembros").contains("agrupacion INTEGER NOT NULL CONSTRAINT nt_miembros_agrupacion_fkey REFERENCES mt_cragrupacion")
        );
        // The structure of the topic that extends has its column before `T_Id`: the table of the class that holds it is written first. The extension of an
        // enumeration only adds its domain for the table of the class that narrows it.
        assert!(sql("mt_aval").starts_with("CREATE TABLE mt_aval (\n  nt_interesado_avalu INTEGER NULL CONSTRAINT mt_aval_nt_interesado_avalu_fkey REFERENCES nt_interesado"));
        let text = |s: &str| Value::Text(s.into());
        let props = rows(&bytes, "T_ILI2DB_COLUMN_PROP");
        assert!(
            props.iter().any(|r| r[0] == text("nt_interesado")
                && r[1] == text("mt_crinteresado")
                && r[2] == text("tipo")
                && r[4] == text("M1.Kind2"))
        );
    }

    #[test]
    fn ili2db_narrows_domains_and_keeps_mandatory_ones_as_ili2gpkg() {
        // Probes Q1, Q3, Q9 and Q10 (`ili2gpkg` 5.3.1).
        let text = |s: &str| Value::Text(s.into());
        let props = |bytes: &[u8]| -> Vec<(String, String, String, String)> {
            rows(bytes, "T_ILI2DB_COLUMN_PROP")
                .iter()
                .filter(|r| r[3] == text("ch.ehi.ili2db.enumDomain"))
                .map(|r| {
                    let s = |v: &Value| if let Value::Text(t) = v { t.clone() } else { String::new() };
                    (s(&r[0]), s(&r[1]), s(&r[2]), s(&r[4]))
                })
                .collect()
        };
        let t = |a: &str, b: &str, c: &str, d: &str| (a.to_string(), b.to_string(), c.to_string(), d.to_string());
        // A domain that is mandatory makes its column `NOT NULL`; a boolean one is its own domain, with no table of booleans.
        let bytes = import_model(
            "DOMAIN D = MANDATORY TEXT*5; DOMAIN B = MANDATORY BOOLEAN; DOMAIN N = MANDATORY 0 .. 9;",
            "TOPIC T = CLASS C = x : D; y : B; z : N; END C; END T;",
        )
        .unwrap();
        let sql = Db::new(bytes.clone()).unwrap().schema().unwrap().iter().find(|r| r.1 == "t_c").map(|r| r.4.clone()).unwrap();
        assert!(sql.ends_with("\n  ,x TEXT(5) NOT NULL\n  ,y BOOLEAN NOT NULL\n  ,z INTEGER NOT NULL\n)"), "{sql}");
        assert_eq!(props(&bytes), [t("t_c", "t_c", "y", "M.B")]);
        // The class under the one that narrows an enumeration has the narrowed domain too, and the base column does not list them.
        let bytes = import_model(
            "",
            "TOPIC T = DOMAIN K = (a, b); DOMAIN K2 EXTENDS K = (a (a1, a2)); CLASS A = x : K; END A; \
             CLASS B EXTENDS A = x (EXTENDED) : K2; END B; CLASS C EXTENDS B = c : TEXT*3; END C; END T;",
        )
        .unwrap();
        let mut found = props(&bytes);
        found.sort();
        assert_eq!(found, [t("t_a", "t_a", "x", "M.T.K"), t("t_a", "t_b", "x", "M.T.K2"), t("t_a", "t_c", "x", "M.T.K2")]);
        // The narrowed column is the one the attribute has in the table, also when it is the second of two names that differ in case.
        let bytes = import_model(
            "",
            "TOPIC T = DOMAIN K = (a, b); DOMAIN K2 EXTENDS K = (a (a1, a2)); CLASS A = x : TEXT*3; X : K; END A; \
             CLASS B EXTENDS A = X (EXTENDED) : K2; END B; END T;",
        )
        .unwrap();
        let mut found = props(&bytes);
        found.sort();
        assert_eq!(found, [t("t_a", "t_a", "x1", "M.T.K"), t("t_a", "t_b", "x1", "M.T.K2")]);
        // A boolean that is extended keeps the domain for every table.
        let bytes =
            import_model("", "TOPIC T = CLASS A = f : BOOLEAN; END A; CLASS B EXTENDS A = f (EXTENDED) : MANDATORY BOOLEAN; END B; END T;")
                .unwrap();
        let mut found = props(&bytes);
        found.sort();
        assert_eq!(found, [t("t_a", "t_a", "f", "INTERLIS.BOOLEAN"), t("t_a", "t_b", "f", "INTERLIS.BOOLEAN")]);
        // A structure that an attribute extends with itself has one column that refers to the table, not two.
        let bytes = import_model(
            "",
            "TOPIC T = STRUCTURE S = s1 : TEXT*5; END S; CLASS A = s : S; END A; CLASS B EXTENDS A = s (EXTENDED) : S; END B; END T;",
        )
        .unwrap();
        let sql = Db::new(bytes).unwrap().schema().unwrap().iter().find(|r| r.1 == "t_s").map(|r| r.4.clone()).unwrap();
        assert_eq!(sql.matches("REFERENCES t_a").count(), 1, "{sql}");
    }

    #[test]
    fn ili2db_writes_the_same_whatever_the_order_of_the_topics_and_no_oid_in_a_linked_table() {
        // Probes U1 and U2 (`ili2gpkg` 5.3.1): a topic that extends a class of another topic is written whole as the one that only
        // depends on it, whichever of the two comes first.
        let lib = ("U0.ili".to_string(), b"INTERLIS 2.3; MODEL U0 (en) AT \"u\" VERSION \"1\" = TOPIC X = CLASS A = a : TEXT*5; END A; CLASS B = b : TEXT*5; END B; ASSOCIATION ab = a -- {0..*} A; b -- {0..1} B; END ab; END X; END U0.".to_vec());
        let extends = "TOPIC T1 = DEPENDS ON U0.X; CLASS C EXTENDS U0.X.A = c : TEXT*5; END C; END T1;";
        let depends = "TOPIC T2 = DEPENDS ON U0.X; CLASS D = d : TEXT*5; END D; END T2;";
        let mut tables = Vec::new();
        for (name, body) in [("U1", format!("{extends} {depends}")), ("U2", format!("{depends} {extends}"))] {
            let xtf = format!(
                r#"<TRANSFER xmlns="http://www.interlis.ch/INTERLIS2.3"><HEADERSECTION VERSION="2.3" SENDER="s"><MODELS><MODEL NAME="{name}" VERSION="1" URI="u"/></MODELS></HEADERSECTION><DATASECTION><{name}.T1 BID="a"/><{name}.T2 BID="b"/></DATASECTION></TRANSFER>"#
            );
            let ili = format!("INTERLIS 2.3; MODEL {name} (en) AT \"u\" VERSION \"1\" = IMPORTS U0; {body} END {name}.");
            let files = vec![(format!("{name}.ili"), ili.into_bytes()), lib.clone()];
            let bytes = import_interlis_ili2db_bytes(xtf.as_bytes(), None, &files).unwrap().0;
            let mut names: Vec<String> = Db::new(bytes).unwrap().schema().unwrap().iter().map(|r| r.1.clone()).collect();
            names.sort();
            tables.push(names);
        }
        assert_eq!(tables[0], tables[1]);
        // Probe S1: the table of a class that refers to the one above it has no `T_Ili_Tid`, though the topic has `OID AS`.
        let bytes = import_model(
            "",
            "TOPIC T = OID AS INTERLIS.UUIDOID; CLASS R = r : TEXT*5; END R; CLASS C0 (ABSTRACT) = a : TEXT*5; END C0; \
             CLASS C1 (ABSTRACT) EXTENDS C0 = b : TEXT*5; END C1; CLASS CX EXTENDS C1 = x : TEXT*5; END CX; \
             CLASS CY EXTENDS C0 = y : TEXT*5; END CY; ASSOCIATION g = r -- {0..*} R; tt -- {0..*} C1; END g; \
             ASSOCIATION h = r2 -- {0..*} R; tz -- {0..*} C0; END h; END T;",
        )
        .unwrap();
        let schema = Db::new(bytes).unwrap().schema().unwrap();
        let sql = |name: &str| schema.iter().find(|r| r.1 == name).map(|r| r.4.clone()).unwrap();
        assert!(sql("t_c0").contains("T_Ili_Tid") && !sql("t_cx").contains("T_Ili_Tid"));
    }

    #[test]
    fn ili2db_refuses_a_role_of_another_model_to_a_class_merged_into_another_table() {
        // `ili2gpkg` refers the role to the table of the class above, which terrio does not write for the role yet.
        let xtf = r#"<TRANSFER xmlns="http://www.interlis.ch/INTERLIS2.3"><HEADERSECTION VERSION="2.3" SENDER="s"><MODELS><MODEL NAME="R1" VERSION="1" URI="u"/><MODEL NAME="R2" VERSION="1" URI="u"/></MODELS></HEADERSECTION><DATASECTION><R1.U BID="b"/><R2.T BID="c"/></DATASECTION></TRANSFER>"#;
        let files = vec![
            (
                "R1.ili".to_string(),
                b"INTERLIS 2.3; MODEL R1 (en) AT \"u\" VERSION \"1\" = IMPORTS R2; TOPIC U = DEPENDS ON R2.T; CLASS K = k : TEXT*5; END K; \
                  ASSOCIATION kc = k -- {0..*} K; ch (EXTERNAL) -- {0..1} R2.T.Child; END kc; END U; END R1."
                    .to_vec(),
            ),
            (
                "R2.ili".to_string(),
                b"INTERLIS 2.3; MODEL R2 (en) AT \"u\" VERSION \"1\" = TOPIC T = CLASS Parent = p : TEXT*5; END Parent; \
                  CLASS Child EXTENDS Parent = c : TEXT*5; END Child; END T; END R2."
                    .to_vec(),
            ),
        ];
        let e = import_interlis_ili2db_bytes(xtf.as_bytes(), None, &files).unwrap_err().to_string();
        assert!(e.contains("not supported yet") && e.contains("R2.T.Child"), "{e}");
    }

    #[test]
    fn ili2db_writes_a_structure_outside_a_topic_as_ili2gpkg() {
        let body = "STRUCTURE Est = e1 : TEXT*5; END Est; TOPIC T = CLASS C = a : BAG {0..*} OF Est; b : LIST {0..*} OF Est; END C; END T;";
        let bytes = import_model("", body).unwrap();
        let schema = Db::new(bytes.clone()).unwrap().schema().unwrap();
        let sql = |name: &str| schema.iter().find(|(_, n, ..)| n == name).map(|r| r.4.clone()).unwrap();
        // The statement `ili2gpkg` 5.3.1 writes: no topic in the name, a column for each attribute that holds it.
        assert_eq!(
            sql("est"),
            "CREATE TABLE est (\n  T_Id INTEGER NOT NULL PRIMARY KEY\n  ,T_basket INTEGER NOT NULL CONSTRAINT est_T_basket_fkey REFERENCES \
             T_ILI2DB_BASKET DEFERRABLE INITIALLY DEFERRED\n  ,T_Seq INTEGER NULL\n  ,e1 TEXT(5) NULL\n  ,t_c_a INTEGER NULL CONSTRAINT \
             est_t_c_a_fkey REFERENCES t_c DEFERRABLE INITIALLY DEFERRED\n  ,t_c_b INTEGER NULL CONSTRAINT est_t_c_b_fkey REFERENCES t_c \
             DEFERRABLE INITIALLY DEFERRED\n)"
        );
        // A structure of the topic with the same name takes the topic and hides plain references; `M.Est` names the model's.
        let both = "STRUCTURE Est = e1 : TEXT*5; END Est; TOPIC T = STRUCTURE Est = e2 : TEXT*5; END Est; CLASS C = a : Est; b : M.Est; END C; END T;";
        let schema = Db::new(import_model("", both).unwrap()).unwrap().schema().unwrap();
        let sql_of = |name: &str| schema.iter().find(|(_, t, ..)| t == name).map(|r| r.4.clone()).unwrap();
        assert!(sql_of("t_est").contains(",t_c_a INTEGER NULL") && !sql_of("t_est").contains(",t_c_b "));
        assert!(sql_of("est").contains(",t_c_b INTEGER NULL") && !sql_of("est").contains(",t_c_a "));
        // A structure of the model wins over a domain of the topic with the same name, as in `ili2gpkg`: both attributes are columns of its table.
        let hidden =
            "STRUCTURE Est = x : TEXT; END Est; TOPIC T = DOMAIN Est = (a, b); CLASS C = value : Est; other : M.Est; END C; END T;";
        let schema = Db::new(import_model("", hidden).unwrap()).unwrap().schema().unwrap();
        let sql_of = |name: &str| schema.iter().find(|(_, t, ..)| t == name).map(|r| r.4.clone()).unwrap();
        assert!(!sql_of("t_c").contains(",avalue ") && !sql_of("t_c").contains(",other "));
        assert!(sql_of("est").contains(",t_c_other INTEGER NULL") && sql_of("est").contains(",t_c_value INTEGER NULL"));
        // A structure outside a topic holding another structure outside a topic.
        let nested = "STRUCTURE Leaf = x : TEXT*5; END Leaf; STRUCTURE Holder = leaf : Leaf; END Holder; TOPIC T = CLASS C = h : Holder; END C; END T;";
        let schema = Db::new(import_model("", nested).unwrap()).unwrap().schema().unwrap();
        let sql_of = |name: &str| schema.iter().find(|(_, t, ..)| t == name).map(|r| r.4.clone()).unwrap();
        assert!(sql_of("leaf").contains(",holder_leaf INTEGER NULL CONSTRAINT leaf_holder_leaf_fkey REFERENCES holder"));
        assert!(sql_of("holder").contains(",t_c_h INTEGER NULL CONSTRAINT holder_t_c_h_fkey REFERENCES t_c"));
        // Not written yet: a class outside a topic, an enumeration (written in it, or named) and an inheritance in the structures
        // outside a topic, and a table name that is an SQL keyword.
        for body in [
            "CLASS C = x : TEXT; END C;",
            "STRUCTURE Est = e : (a, b); END Est; TOPIC T = CLASS C = a : Est; END C; END T;",
            "DOMAIN D = (a, b); STRUCTURE Est = e : D; END Est; TOPIC T = CLASS C = a : Est; END C; END T;",
            "STRUCTURE A = x : TEXT; END A; STRUCTURE B EXTENDS A = y : TEXT; END B; TOPIC T = CLASS C = x : TEXT; END C; END T;",
            "STRUCTURE A = x : TEXT; END A; STRUCTURE B EXTENDS A = y : TEXT; END B; TOPIC T = CLASS C = a : B; END C; END T;",
            "STRUCTURE Order = x : TEXT; END Order; TOPIC T = CLASS C = a : Order; END C; END T;",
            "STRUCTURE Est = x : TEXT; END Est; TOPIC T = CLASS Est = x : TEXT; END Est; CLASS C = a : Est; END C; END T;",
        ] {
            let e = import_model("", body).err().unwrap().to_string();
            assert!(e.contains("not supported yet"), "{body}: {e}");
        }
        // Two models in the header with the same model-level structure table name are refused.
        let repeated_xtf = r#"<TRANSFER xmlns="http://www.interlis.ch/INTERLIS2.3"><HEADERSECTION VERSION="2.3" SENDER="s"><MODELS><MODEL NAME="A" VERSION="1" URI="u"/><MODEL NAME="B" VERSION="1" URI="u"/></MODELS></HEADERSECTION><DATASECTION><A.T BID="b"/></DATASECTION></TRANSFER>"#;
        let model_a = (
            "A.ili".into(),
            b"INTERLIS 2.3; MODEL A (en) AT \"u\" VERSION \"1\" = STRUCTURE Est = x : TEXT; END Est; TOPIC T = END T; END A.".to_vec(),
        );
        let model_b = (
            "B.ili".into(),
            b"INTERLIS 2.3; MODEL B (en) AT \"u\" VERSION \"1\" = STRUCTURE Est = y : TEXT; END Est; TOPIC U = END U; END B.".to_vec(),
        );
        let e = import_interlis_ili2db_bytes(repeated_xtf.as_bytes(), None, &[model_a, model_b]).err().unwrap().to_string();
        assert!(e.contains("not supported yet"), "repeated model-level structure: {e}");
    }

    #[test]
    fn ili2db_writes_the_structures_of_another_model_as_ili2gpkg() {
        let lib = (
            "Lib.ili".to_string(),
            b"INTERLIS 2.3; MODEL Lib (en) AT \"u\" VERSION \"1\" = DOMAIN C2 = COORD 2000000.000 .. 3000000.000, 1000000.000 .. 2000000.000; \
              STRUCTURE Leaf = p : C2; q : LT.C3; END Leaf; STRUCTURE Holder = leaf : Lib.Leaf; END Holder; STRUCTURE Unused = u : TEXT*5; END Unused; \
              STRUCTURE UnusedBase = a : TEXT*5; END UnusedBase; STRUCTURE UnusedChild EXTENDS UnusedBase = b : TEXT*5; END UnusedChild; \
              TOPIC LT = DOMAIN C3 = COORD 2000000.000 .. 3000000.000, 1000000.000 .. 2000000.000; CLASS K = k : TEXT*5; END K; STRUCTURE LS = s : TEXT*5; END LS; END LT; END Lib."
                .to_vec(),
        );
        let main = |imports: &str, ty: &str| {
            let ili =
                format!("INTERLIS 2.3; MODEL M (en) AT \"u\" VERSION \"1\" = {imports} TOPIC T = CLASS C = a : {ty}; END C; END T; END M.");
            let xtf = r#"<TRANSFER xmlns="http://www.interlis.ch/INTERLIS2.3"><HEADERSECTION VERSION="2.3" SENDER="s"><MODELS><MODEL NAME="M" VERSION="1" URI="u"/></MODELS></HEADERSECTION><DATASECTION><M.T BID="b"/></DATASECTION></TRANSFER>"#;
            import_interlis_ili2db_bytes(xtf.as_bytes(), Some(9377), &[("M.ili".into(), ili.into_bytes()), lib.clone()]).map(|r| r.0)
        };
        // Written with the model, in a `BAG`, or after `IMPORTS UNQUALIFIED`: only the structures that are used get a table.
        for (imports, ty) in [("IMPORTS Lib;", "Lib.Holder"), ("IMPORTS Lib;", "BAG OF Lib.Holder"), ("IMPORTS UNQUALIFIED Lib;", "Holder")]
        {
            let bytes = main(imports, ty).unwrap();
            let schema = Db::new(bytes.clone()).unwrap().schema().unwrap();
            let sql_of = |name: &str| schema.iter().find(|(_, t, ..)| t == name).map(|r| r.4.clone());
            assert!(sql_of("holder").unwrap().contains(",t_c_a INTEGER NULL CONSTRAINT holder_t_c_a_fkey REFERENCES t_c"), "{imports}");
            assert!(
                sql_of("leaf").unwrap().contains(",holder_leaf INTEGER NULL") && sql_of("leaf").unwrap().contains(",p POINT NULL"),
                "{imports}"
            );
            assert!(sql_of("leaf_q").unwrap().contains(",q POINT NULL"), "{imports}");
            let geoms = rows(&bytes, "gpkg_geometry_columns");
            for (table, col) in [("leaf", "p"), ("leaf_q", "q")] {
                assert!(
                    geoms.contains(&vec![
                        Value::Text(table.into()),
                        Value::Text(col.into()),
                        Value::Text("POINT".into()),
                        Value::Int(9377),
                        Value::Int(0),
                        Value::Int(0),
                    ]),
                    "{imports}: {table}.{col}"
                );
            }
            assert!(
                sql_of("unused").is_none()
                    && sql_of("lt_k").is_none()
                    && sql_of("lt_ls").is_none()
                    && sql_of("unusedbase").is_none()
                    && sql_of("unusedchild").is_none(),
                "{imports}"
            );
        }
        // A structure of a model that was not imported, or a class or structure of a topic of another model, is refused.
        for (imports, ty) in [("", "Lib.Holder"), ("IMPORTS Lib;", "Lib.LT.K"), ("IMPORTS Lib;", "Lib.LT.LS")] {
            let e = main(imports, ty).unwrap_err().to_string();
            assert!(e.contains("not supported yet"), "{ty}: {e}");
        }
        // A structure of an imported model involved in inheritance is refused even when only the base structure is used.
        let e = main("IMPORTS Lib;", "Lib.UnusedBase").unwrap_err().to_string();
        assert!(e.contains("not supported yet"), "inherited base: {e}");
        // A structure of an imported model that uses a structure of a third model is refused regardless of file order.
        let third_m = (
            "M.ili".to_string(),
            b"INTERLIS 2.3; MODEL M (en) AT \"u\" VERSION \"1\" = IMPORTS Lib; TOPIC T = CLASS C = a : Lib.Holder; END C; END T; END M."
                .to_vec(),
        );
        let third_lib = (
            "Lib.ili".to_string(),
            b"INTERLIS 2.3; MODEL Lib (en) AT \"u\" VERSION \"1\" = IMPORTS Other; STRUCTURE Holder = leaf : Other.Leaf; END Holder; END Lib."
                .to_vec(),
        );
        let third_other = (
            "Other.ili".to_string(),
            b"INTERLIS 2.3; MODEL Other (en) AT \"u\" VERSION \"1\" = STRUCTURE Leaf = x : TEXT*5; END Leaf; END Other.".to_vec(),
        );
        let xtf_m = r#"<TRANSFER xmlns="http://www.interlis.ch/INTERLIS2.3"><HEADERSECTION VERSION="2.3" SENDER="s"><MODELS><MODEL NAME="M" VERSION="1" URI="u"/></MODELS></HEADERSECTION><DATASECTION><M.T BID="b"/></DATASECTION></TRANSFER>"#;
        for files in [[third_m.clone(), third_lib.clone(), third_other.clone()], [third_m, third_other, third_lib]] {
            let e = import_interlis_ili2db_bytes(xtf_m.as_bytes(), None, &files).unwrap_err().to_string();
            assert!(e.contains("not supported yet"), "third model: {e}");
        }
        // A structure of a main model used by another main model is refused regardless of header order.
        let main_a = (
            "A.ili".to_string(),
            b"INTERLIS 2.3; MODEL A (en) AT \"u\" VERSION \"1\" = IMPORTS B; TOPIC T = CLASS C = a : B.Est; END C; END T; END A.".to_vec(),
        );
        let main_b = (
            "B.ili".to_string(),
            b"INTERLIS 2.3; MODEL B (en) AT \"u\" VERSION \"1\" = STRUCTURE Est = x : TEXT*5; END Est; TOPIC U = CLASS D = y : TEXT*5; END D; END U; END B."
                .to_vec(),
        );
        for models in [["A", "B"], ["B", "A"]] {
            let xtf = format!(
                r#"<TRANSFER xmlns="http://www.interlis.ch/INTERLIS2.3"><HEADERSECTION VERSION="2.3" SENDER="s"><MODELS><MODEL NAME="{}" VERSION="1" URI="u"/><MODEL NAME="{}" VERSION="1" URI="u"/></MODELS></HEADERSECTION><DATASECTION><A.T BID="b"/></DATASECTION></TRANSFER>"#,
                models[0], models[1]
            );
            let e = import_interlis_ili2db_bytes(xtf.as_bytes(), None, &[main_a.clone(), main_b.clone()]).unwrap_err().to_string();
            assert!(e.contains("not supported yet"), "main-to-main {models:?}: {e}");
        }
    }

    #[test]
    fn ili2db_writes_several_models_and_the_domains_they_import_as_ili2gpkg() {
        let model = |name: &str, imports: &str, body: &str| {
            (
                format!("{name}.ili"),
                format!("INTERLIS 2.3; MODEL {name} (en) AT \"u\" VERSION \"1\" = {imports} {body} END {name}.").into_bytes(),
            )
        };
        let xtf = |models: &[&str]| {
            let list: String = models.iter().map(|m| format!(r#"<MODEL NAME="{m}" VERSION="1" URI="u"/>"#)).collect();
            format!(
                r#"<TRANSFER xmlns="http://www.interlis.ch/INTERLIS2.3"><HEADERSECTION VERSION="2.3" SENDER="s"><MODELS>{list}</MODELS></HEADERSECTION><DATASECTION><A.T BID="b"/></DATASECTION></TRANSFER>"#
            )
        };
        let a = model("A", "IMPORTS C; IMPORTS B;", "TOPIC T = CLASS X = c : C.Color; END X; END T;");
        let b = model("B", "", "TOPIC T = CLASS X = y : TEXT*5; END X; END T;");
        let c = model("C", "", "DOMAIN Color = (red, green); DOMAIN Unused = (u1);");
        // Two models in the header: the imported ones are recorded in the order of their names, and the repeated topic name takes the model.
        let (bytes, _) = import_interlis_ili2db_bytes(xtf(&["A", "B"]).as_bytes(), None, &[a.clone(), b.clone(), c.clone()]).unwrap();
        let recorded: Vec<_> = rows(&bytes, "T_ILI2DB_MODEL").into_iter().map(|r| r[2].clone()).collect();
        let mut recorded: Vec<_> = recorded.iter().map(|v| format!("{v:?}")).collect();
        recorded.sort();
        assert_eq!(recorded, ["Text(\"A{ B C}\")", "Text(\"B\")", "Text(\"C\")"]);
        // Only the domain that a class uses gets a table.
        assert_eq!(rows(&bytes, "color").len(), 2);
        assert!(Db::new(bytes.clone()).unwrap().table("unused").is_err());
        assert!(Db::new(bytes.clone()).unwrap().table("t_x").is_ok() && Db::new(bytes).unwrap().table("bt_x").is_ok());
        // A model of the header that was not given is an error.
        let e = import_interlis_ili2db_bytes(xtf(&["A", "Z"]).as_bytes(), None, &[a.clone(), b, c]).unwrap_err();
        assert!(e.to_string().contains("'Z' was not given"), "{e}");
        // An imported model that was not given is an error.
        let e = import_interlis_ili2db_bytes(xtf(&["A"]).as_bytes(), None, &[a]).unwrap_err();
        assert!(e.to_string().contains("was not given"), "{e}");
    }

    #[test]
    fn ili2db_enforces_import_closure_and_refusals_across_imported_models() {
        let model = |name: &str, head: &str, body: &str| {
            (
                format!("{name}.ili"),
                format!("INTERLIS 2.3; MODEL {name} (en) AT \"u\" VERSION \"1\" {head}= {body} END {name}.").into_bytes(),
            )
        };
        let xtf = r#"<TRANSFER xmlns="http://www.interlis.ch/INTERLIS2.3"><HEADERSECTION VERSION="2.3" SENDER="s"><MODELS><MODEL NAME="M" VERSION="1" URI="u"/></MODELS></HEADERSECTION><DATASECTION><M.T BID="b"/></DATASECTION></TRANSFER>"#;

        // Unused classes/structures in an imported model produce no tables (matching ili2gpkg),
        // while using a structure of an imported model is refused.
        let lib = model(
            "Lib",
            "",
            "DOMAIN Color = (red, green); TOPIC LT = CLASS Unused = n : TEXT*5; END Unused; STRUCTURE S = v : TEXT*5; END S; END LT;",
        );
        let m_ok = model("M", "", "IMPORTS Lib; TOPIC T = CLASS C = c : Lib.Color; END C; END T;");
        let (bytes, _) = import_interlis_ili2db_bytes(xtf.as_bytes(), None, &[m_ok, lib.clone()]).unwrap();
        assert_eq!(rows(&bytes, "color").len(), 2);
        assert!(Db::new(bytes.clone()).unwrap().table("lt_unused").is_err());
        assert!(Db::new(bytes).unwrap().table("lt_s").is_err());
        let body = "IMPORTS Lib; TOPIC T = CLASS C = s : Lib.LT.S; END C; END T;";
        let m = model("M", "", body);
        let e = import_interlis_ili2db_bytes(xtf.as_bytes(), None, &[m, lib.clone()]).unwrap_err();
        assert!(e.to_string().contains("not supported yet"), "{body}: {e}");

        // An enumeration domain from a supplied model not declared in IMPORTS is refused (both direct and via EXTENDS/ALL OF).
        let unimported = model("Other", "", "DOMAIN Color = (red, green);");
        for body in [
            "TOPIC T = CLASS C = x : Other.Color; END C; END T;",
            "DOMAIN Ext EXTENDS Other.Color = (blue); TOPIC T = CLASS C = x : Ext; END C; END T;",
            "DOMAIN Tree = ALL OF Other.Color; TOPIC T = CLASS C = x : Tree; END C; END T;",
        ] {
            let m = model("M", "", body);
            let e = import_interlis_ili2db_bytes(xtf.as_bytes(), None, &[m, unimported.clone()]).unwrap_err();
            assert!(e.to_string().contains("another model") || e.to_string().contains("does not import"), "{body}: {e}");
        }

        // TRANSLATION OF and VIEW definitions in imported models are refused, while unrelated supplied models are ignored.
        let orig = model("Orig", "", "DOMAIN Color = (red, green);");
        let trans = model("Trans", "TRANSLATION OF Orig [\"1\"] ", "DOMAIN Color = (rot, gruen);");
        let m_trans = model("M", "", "IMPORTS Trans; TOPIC T = CLASS C = x : Trans.Color; END C; END T;");
        let e = import_interlis_ili2db_bytes(xtf.as_bytes(), None, &[m_trans, trans.clone(), orig]).unwrap_err();
        assert!(e.to_string().contains("TRANSLATION OF"), "{e}");
        let view_imp = model(
            "WithView",
            "",
            "DOMAIN Color = (red, green); TOPIC VT = CLASS X = END X; VIEW V PROJECTION OF X; = ALL OF X; END V; END VT;",
        );
        let m_view = model("M", "", "IMPORTS WithView; TOPIC T = CLASS C = x : WithView.Color; END C; END T;");
        let e = import_interlis_ili2db_bytes(xtf.as_bytes(), None, &[m_view, view_imp]).unwrap_err();
        assert!(e.to_string().contains("VIEW"), "{e}");
        // Unrelated supplied model with TRANSLATION OF does not break an import that never references it.
        let m_plain = model("M", "", "TOPIC T = CLASS C = x : TEXT*5; END C; END T;");
        assert!(import_interlis_ili2db_bytes(xtf.as_bytes(), None, &[m_plain, trans]).is_ok());

        // Used imported domains from a TOPIC ... EXTENDS (declared, inherited, or through local EXTENDS / ALL OF) are refused.
        let ext_topic = model("ExtT", "", "TOPIC T1 = DOMAIN Base = (a, b); END T1; TOPIC T2 EXTENDS T1 = DOMAIN Extra = (x, y); END T2;");
        for body in [
            "IMPORTS ExtT; TOPIC T = CLASS C = x : ExtT.T2.Extra; END C; END T;",
            "IMPORTS ExtT; TOPIC T = CLASS C = x : ExtT.T2.Base; END C; END T;",
            "IMPORTS UNQUALIFIED ExtT; TOPIC T = CLASS C = x : T2.Extra; END C; END T;",
            "IMPORTS ExtT; DOMAIN Ext EXTENDS ExtT.T2.Base = (c); TOPIC T = CLASS C = x : Ext; END C; END T;",
            "IMPORTS ExtT; DOMAIN Tree = ALL OF ExtT.T2.Base; TOPIC T = CLASS C = x : Tree; END C; END T;",
        ] {
            let m = model("M", "", body);
            let e = import_interlis_ili2db_bytes(xtf.as_bytes(), None, &[m, ext_topic.clone()]).unwrap_err();
            assert!(e.to_string().contains("topic inheritance"), "{body}: {e}");
        }

        // Competing unqualified imported topic names validate the topic that actually defines the domain, not an earlier unrelated one.
        let a_abs = model("AbsShared", "", "TOPIC Shared (ABSTRACT) = END Shared;");
        let b_plain = model("PlainShared", "", "TOPIC Shared = DOMAIN Color = (red, green); END Shared;");
        let m_comp = model(
            "M",
            "",
            "IMPORTS UNQUALIFIED AbsShared; IMPORTS UNQUALIFIED PlainShared; TOPIC T = CLASS C = x : Shared.Color; END C; END T;",
        );
        let (bytes, _) = import_interlis_ili2db_bytes(xtf.as_bytes(), None, &[m_comp, a_abs, b_plain]).unwrap();
        assert_eq!(rows(&bytes, "shared_color").len(), 2);

        // Two supplied files defining the same listed model with comment-only differences are still rejected.
        let lib_comment = (
            "Lib2.ili".into(),
            b"!! different comment\nINTERLIS 2.3; MODEL Lib (en) AT \"u\" VERSION \"1\" = DOMAIN Color = (red, green); TOPIC LT = CLASS Unused = n : TEXT*5; END Unused; STRUCTURE S = v : TEXT*5; END S; END LT; END Lib.".to_vec(),
        );
        let m_dup = model("M", "", "IMPORTS Lib; TOPIC T = CLASS C = c : Lib.Color; END C; END T;");
        let e = import_interlis_ili2db_bytes(xtf.as_bytes(), None, &[m_dup, lib, lib_comment]).unwrap_err();
        assert!(e.to_string().contains("two model files that differ"), "{e}");
    }

    #[test]
    fn ili2db_writes_an_association_with_a_role_to_a_class_of_another_model_as_ili2gpkg() {
        let lib = (
            "Lib.ili".to_string(),
            b"INTERLIS 2.3; MODEL Lib (en) AT \"u\" VERSION \"1\" = DOMAIN Color = (red, green); TOPIC LT = \
              CLASS Base = a : TEXT*5; shade : Lib.Color; END Base; CLASS Unused = u : TEXT*5; END Unused; END LT; \
              TOPIC LU = CLASS Abs (ABSTRACT) = z : TEXT*5; END Abs; \
              CLASS Parent = p : TEXT*5; END Parent; CLASS Child EXTENDS Parent = ch : TEXT*5; END Child; \
              CLASS WithOid = OID AS INTERLIS.UUIDOID; w : TEXT*5; END WithOid; END LU; \
              TOPIC Derived EXTENDS LT = END Derived; END Lib."
                .to_vec(),
        );
        // `DEPENDS ON` a topic of another model writes all its tables (the topic it depends on is the one the role uses).
        let main_on = |depends: &str, body: &str| {
            let ili = format!(
                "INTERLIS 2.3; MODEL M (en) AT \"u\" VERSION \"1\" = IMPORTS Lib; TOPIC T = DEPENDS ON {depends}; \
                 CLASS C = c : TEXT*5; END C; {body} END T; END M."
            );
            let xtf = r#"<TRANSFER xmlns="http://www.interlis.ch/INTERLIS2.3"><HEADERSECTION VERSION="2.3" SENDER="s"><MODELS><MODEL NAME="M" VERSION="1" URI="u"/></MODELS></HEADERSECTION><DATASECTION><M.T BID="b"/></DATASECTION></TRANSFER>"#;
            import_interlis_ili2db_bytes(xtf.as_bytes(), None, &[("M.ili".into(), ili.into_bytes()), lib.clone()]).map(|r| r.0)
        };
        let main = |body: &str| main_on("Lib.LT", body);
        let sql_in =
            |bytes: Vec<u8>, name: &str| Db::new(bytes).unwrap().schema().unwrap().iter().find(|(_, t, ..)| t == name).map(|r| r.4.clone());
        // One role admits one object: a column of the table of the class, which refers to the table of the other model, written
        // because the role uses it (and what it uses), and the rest of its topic, which the topic depends on, but not Derived.
        let bytes = main("ASSOCIATION R = x -- {0..*} C; y (EXTERNAL) -- {0..1} Lib.LT.Base; END R;").unwrap();
        let sql = sql_in(bytes.clone(), "t_c").unwrap();
        assert!(sql.contains(",y INTEGER NULL CONSTRAINT t_c_y_fkey REFERENCES lt_base"), "{sql}");
        assert!(
            sql_in(bytes.clone(), "t_r").is_none()
                && sql_in(bytes.clone(), "lt_unused").is_some()
                && sql_in(bytes.clone(), "lu_parent").is_none()
                && sql_in(bytes, "color").is_some()
        );
        // The class of the other model would hold the column: the association has a table of its own.
        let bytes = main("ASSOCIATION R = x (EXTERNAL) -- {0..*} Lib.LT.Base; y -- {0..1} C; END R;").unwrap();
        assert!(sql_in(bytes, "t_r").unwrap().contains(",x INTEGER NOT NULL CONSTRAINT t_r_x_fkey REFERENCES lt_base"));
        // An empty extension of an association forced to its own table by a foreign holder is refused.
        let e = main(
            "ASSOCIATION R = x (EXTERNAL) -- {0..*} Lib.LT.Base; y -- {0..1} C; END R; \
             ASSOCIATION E EXTENDS R = END E;",
        )
        .unwrap_err()
        .to_string();
        assert!(e.contains("not supported yet"), "{e}");
        // With attributes, only a role of the topic that admits several is `UNIQUE`.
        let bytes = main("ASSOCIATION R = x -- {0..1} C; y (EXTERNAL) -- {0..*} Lib.LT.Base; n : TEXT*5; END R;").unwrap();
        assert!(!sql_in(bytes, "t_r").unwrap().contains("UNIQUE"));
        let bytes = main("ASSOCIATION R = x (EXTERNAL) -- {0..1} Lib.LT.Base; y -- {0..*} C; n : TEXT*5; END R;").unwrap();
        assert!(sql_in(bytes, "t_r").unwrap().contains("UNIQUE (y)"));
        // The same rule holds for a role to another topic of the same model: no `UNIQUE` on the cross-topic role.
        let two_topics = b"INTERLIS 2.3; MODEL M (en) AT \"u\" VERSION \"1\" = \
            TOPIC T1 = CLASS A = a : TEXT*5; END A; END T1; \
            TOPIC T2 = DEPENDS ON T1; CLASS B = b : TEXT*5; END B; \
            ASSOCIATION R = x -- {0..1} B; y (EXTERNAL) -- {0..*} T1.A; n : TEXT*5; END R; END T2; END M.";
        let xtf = r#"<TRANSFER xmlns="http://www.interlis.ch/INTERLIS2.3"><HEADERSECTION VERSION="2.3" SENDER="s"><MODELS><MODEL NAME="M" VERSION="1" URI="u"/></MODELS></HEADERSECTION><DATASECTION><M.T2 BID="b"/></DATASECTION></TRANSFER>"#;
        let bytes = import_interlis_ili2db_bytes(xtf.as_bytes(), None, &[("M.ili".into(), two_topics.to_vec())]).unwrap().0;
        assert!(!sql_in(bytes, "t2_r").unwrap().contains("UNIQUE"));
        // A role that is not external is refused with a model-level message; unsupported foreign targets are refused.
        let e = main("ASSOCIATION R = x -- {0..*} C; y -- {0..1} Lib.LT.Base; END R;").unwrap_err().to_string();
        assert!(e.contains("another model") && e.contains("EXTERNAL"), "{e}");
        for body in [
            "ASSOCIATION R = x -- {0..*} C; y (EXTERNAL) -- {0..1} Lib.LU.Abs; END R;",
            "ASSOCIATION R = x -- {0..*} C; y (EXTERNAL) -- {0..1} Lib.LU.Parent; END R;",
            "ASSOCIATION R = x -- {0..*} C; y (EXTERNAL) -- {0..1} Lib.LU.WithOid; END R;",
            "ASSOCIATION R = x -- {0..*} C; y (EXTERNAL) -- {0..1} Lib.Derived.Base; END R;",
            "CLASS Sub EXTENDS Lib.Derived.Base = END Sub;",
        ] {
            let e = main_on("Lib.LT", body).unwrap_err().to_string();
            assert!(e.contains("not supported yet"), "{body}: {e}");
        }
    }

    #[test]
    fn ili2db_merges_a_class_that_extends_one_of_another_model_into_its_table_as_ili2gpkg() {
        let lib = (
            "Lib.ili".to_string(),
            b"INTERLIS 2.3; MODEL Lib (en) AT \"u\" VERSION \"1\" = DOMAIN Color = (red, green); TOPIC LT = \
              CLASS Base = a : TEXT*5; shade : Lib.Color; END Base; CLASS Unused = u : TEXT*5; END Unused; END LT; END Lib."
                .to_vec(),
        );
        let main = |body: &str| {
            let ili = format!("INTERLIS 2.3; MODEL M (en) AT \"u\" VERSION \"1\" = IMPORTS Lib; TOPIC T = {body} END T; END M.");
            let xtf = r#"<TRANSFER xmlns="http://www.interlis.ch/INTERLIS2.3"><HEADERSECTION VERSION="2.3" SENDER="s"><MODELS><MODEL NAME="M" VERSION="1" URI="u"/></MODELS></HEADERSECTION><DATASECTION><M.T BID="b"/></DATASECTION></TRANSFER>"#;
            import_interlis_ili2db_bytes(xtf.as_bytes(), None, &[("M.ili".into(), ili.into_bytes()), lib.clone()]).map(|r| r.0)
        };
        let bytes =
            main("CLASS Sub EXTENDS Lib.LT.Base = b : TEXT*5; END Sub; CLASS Deeper EXTENDS Sub = d : TEXT*5; END Deeper;").unwrap();
        let schema = Db::new(bytes.clone()).unwrap().schema().unwrap();
        let sql_of = |name: &str| schema.iter().find(|(_, t, ..)| t == name).map(|r| r.4.clone());
        let sql = sql_of("lt_base").unwrap();
        assert!(
            sql.contains(",T_Type TEXT(60) NOT NULL")
                && sql.ends_with(",a TEXT(5) NULL\n  ,shade TEXT(255) NULL\n  ,b TEXT(5) NULL\n  ,d TEXT(5) NULL\n)"),
            "{sql}"
        );
        assert!(sql_of("t_sub").is_none() && sql_of("t_deeper").is_none() && sql_of("lt_unused").is_none() && sql_of("color").is_some());
        let inheritance = rows(&bytes, "T_ILI2DB_INHERITANCE");
        for (class, base) in [("M.T.Sub", "Lib.LT.Base"), ("M.T.Deeper", "M.T.Sub")] {
            assert!(inheritance.iter().any(|r| r[0] == Value::Text(class.into()) && r[1] == Value::Text(base.into())), "{class}");
        }
        // A list (or a structure) in a class that extends one of another model is refused.
        let e = main("CLASS Sub EXTENDS Lib.LT.Base = b : TEXT*5; q : BAG {0..*} OF Lib.LT.Base; END Sub;").unwrap_err().to_string();
        assert!(e.contains("not supported yet"), "{e}");

        // Inline enumerations on a foreign-extending subclass and its local descendant use their bare class names and single-qualified ILI names.
        let bytes = main(
            "CLASS Sub EXTENDS Lib.LT.Base = kind : (alpha, beta); END Sub; \
             CLASS Deeper EXTENDS Sub = state : (open, closed); END Deeper;",
        )
        .unwrap();
        let schema = Db::new(bytes.clone()).unwrap().schema().unwrap();
        let has_table = |name: &str| schema.iter().any(|(_, t, ..)| t == name);
        assert!(has_table("t_sub_kind") && has_table("t_deeper_state"));
        let classnames = rows(&bytes, "T_ILI2DB_CLASSNAME");
        for (ili, sql) in [("M.T.Sub.kind", "t_sub_kind"), ("M.T.Deeper.state", "t_deeper_state")] {
            assert!(
                classnames.iter().any(|r| r[0] == Value::Text(ili.into()) && r[1] == Value::Text(sql.into())),
                "missing {ili} -> {sql}"
            );
        }

        // Predefined-type visibility follows the attribute owner's `IMPORTS UNQUALIFIED INTERLIS`, not the base model's.
        let xtf = r#"<TRANSFER xmlns="http://www.interlis.ch/INTERLIS2.3"><HEADERSECTION VERSION="2.3" SENDER="s"><MODELS><MODEL NAME="M" VERSION="1" URI="u"/></MODELS></HEADERSECTION><DATASECTION><M.T BID="b"/></DATASECTION></TRANSFER>"#;
        let m_unqual = (
            "M.ili".into(),
            b"INTERLIS 2.3; MODEL M (en) AT \"u\" VERSION \"1\" = IMPORTS Lib; IMPORTS UNQUALIFIED INTERLIS; \
              TOPIC T = CLASS Sub EXTENDS Lib.LT.Base = d : XMLDate; END Sub; END T; END M."
                .to_vec(),
        );
        let bytes = import_interlis_ili2db_bytes(xtf.as_bytes(), None, &[m_unqual, lib.clone()]).unwrap().0;
        let schema = Db::new(bytes).unwrap().schema().unwrap();
        let sql = schema.iter().find(|(_, t, ..)| t == "lt_base").unwrap().4.clone();
        assert!(sql.contains(",d DATE NULL"), "{sql}");
        let lib_unqual = (
            "Lib.ili".into(),
            b"INTERLIS 2.3; MODEL Lib (en) AT \"u\" VERSION \"1\" = IMPORTS UNQUALIFIED INTERLIS; \
              TOPIC LT = CLASS Base = a : TEXT*5; END Base; END LT; END Lib."
                .to_vec(),
        );
        let m_qual = (
            "M.ili".into(),
            b"INTERLIS 2.3; MODEL M (en) AT \"u\" VERSION \"1\" = IMPORTS Lib; \
              TOPIC T = CLASS Sub EXTENDS Lib.LT.Base = d : XMLDate; END Sub; END T; END M."
                .to_vec(),
        );
        assert!(import_interlis_ili2db_bytes(xtf.as_bytes(), None, &[m_qual, lib_unqual]).is_err());

        // Structure dispatch and structure-key generation use the subclass's declaration scope, not the base topic's.
        let cross_topic = (
            "M.ili".into(),
            b"INTERLIS 2.3; MODEL M (en) AT \"u\" VERSION \"1\" = \
              TOPIC BT = STRUCTURE S = x : TEXT*5; END S; CLASS Base = a : TEXT*5; END Base; END BT; \
              TOPIC ST = DOMAIN S = (red, green); CLASS Sub EXTENDS BT.Base = v : S; END Sub; END ST; END M."
                .to_vec(),
        );
        let xtf_st = r#"<TRANSFER xmlns="http://www.interlis.ch/INTERLIS2.3"><HEADERSECTION VERSION="2.3" SENDER="s"><MODELS><MODEL NAME="M" VERSION="1" URI="u"/></MODELS></HEADERSECTION><DATASECTION><M.ST BID="b"/></DATASECTION></TRANSFER>"#;
        let bytes = import_interlis_ili2db_bytes(xtf_st.as_bytes(), None, &[cross_topic]).unwrap().0;
        let schema = Db::new(bytes).unwrap().schema().unwrap();
        let base_sql = schema.iter().find(|(_, t, ..)| t == "bt_base").unwrap().4.clone();
        let struct_sql = schema.iter().find(|(_, t, ..)| t == "bt_s").unwrap().4.clone();
        assert!(base_sql.contains(",v TEXT(255) NULL"), "{base_sql}");
        assert!(!struct_sql.contains("REFERENCES bt_base"), "{struct_sql}");

        // A repeated table name on a local descendant of a foreign-extending class is refused.
        let repeated_desc = (
            "M.ili".into(),
            b"INTERLIS 2.3; MODEL M (en) AT \"u\" VERSION \"1\" = IMPORTS Lib; \
              TOPIC T_D = CLASS Leaf = x : TEXT*5; END Leaf; END T_D; \
              TOPIC T = CLASS Sub EXTENDS Lib.LT.Base = b : TEXT*5; END Sub; CLASS D_Leaf EXTENDS Sub = d : TEXT*5; END D_Leaf; END T; END M."
                .to_vec(),
        );
        let e = import_interlis_ili2db_bytes(xtf.as_bytes(), None, &[repeated_desc, lib.clone()]).unwrap_err().to_string();
        assert!(e.contains("not supported yet"), "{e}");

        // An imported base class with a structure attribute or an association on it is refused (an association on unused classes is still ignored).
        let m_sub = (
            "M.ili".into(),
            b"INTERLIS 2.3; MODEL M (en) AT \"u\" VERSION \"1\" = IMPORTS Lib; \
              TOPIC T = CLASS Sub EXTENDS Lib.LT.Base = b : TEXT*5; END Sub; END T; END M."
                .to_vec(),
        );
        let lib_with_struct = (
            "Lib.ili".into(),
            b"INTERLIS 2.3; MODEL Lib (en) AT \"u\" VERSION \"1\" = STRUCTURE Est = x : TEXT*5; END Est; \
              TOPIC LT = CLASS Base = s : Est; END Base; END LT; END Lib."
                .to_vec(),
        );
        let e = import_interlis_ili2db_bytes(xtf.as_bytes(), None, &[m_sub.clone(), lib_with_struct]).unwrap_err().to_string();
        assert!(e.contains("not supported yet"), "{e}");

        let lib_with_assoc = (
            "Lib.ili".into(),
            b"INTERLIS 2.3; MODEL Lib (en) AT \"u\" VERSION \"1\" = TOPIC LT = \
              CLASS Base = a : TEXT*5; END Base; \
              ASSOCIATION SelfRef = parent -- {0..1} Base; children -- {0..*} Base; END SelfRef; END LT; END Lib."
                .to_vec(),
        );
        let e = import_interlis_ili2db_bytes(xtf.as_bytes(), None, &[m_sub.clone(), lib_with_assoc]).unwrap_err().to_string();
        assert!(e.contains("not supported yet"), "{e}");

        let lib_with_unused_assoc = (
            "Lib.ili".into(),
            b"INTERLIS 2.3; MODEL Lib (en) AT \"u\" VERSION \"1\" = TOPIC LT = \
              CLASS Base = a : TEXT*5; END Base; CLASS U1 = x : TEXT*5; END U1; CLASS U2 = y : TEXT*5; END U2; \
              ASSOCIATION Unrelated = u1 -- {0..1} U1; u2 -- {0..*} U2; END Unrelated; END LT; END Lib."
                .to_vec(),
        );
        assert!(import_interlis_ili2db_bytes(xtf.as_bytes(), None, &[m_sub, lib_with_unused_assoc]).is_ok());
    }

    #[test]
    fn ili2db_records_a_model_that_imports_interlis_as_ili2gpkg() {
        let topic = "TOPIC T = CLASS C = END C; END T;";
        for (imports, name) in [
            ("", "M"),
            ("IMPORTS INTERLIS;", "M{ INTERLIS}"),
            ("IMPORTS UNQUALIFIED INTERLIS;", "M{ INTERLIS}"),
            ("IMPORTS INTERLIS; IMPORTS UNQUALIFIED INTERLIS;", "M{ INTERLIS}"),
        ] {
            let bytes = import_model(imports, topic).unwrap();
            assert_eq!(rows(&bytes, "T_ILI2DB_MODEL")[0][..3], texts(&["m.ili", "2.3", name]), "{imports}");
        }
    }

    #[test]
    fn ili2db_a_domain_of_the_model_hides_the_predefined_type_of_its_name_as_ili2gpkg() {
        for (body, domain) in [
            ("DOMAIN XMLDate = (a, b); TOPIC T = CLASS C = x : XMLDate; y : INTERLIS.XMLDate; END C; END T;", "M.XMLDate"),
            ("TOPIC T = DOMAIN XMLDate = (a, b); CLASS C = x : XMLDate; y : INTERLIS.XMLDate; END C; END T;", "M.T.XMLDate"),
        ] {
            let bytes = import_model("IMPORTS UNQUALIFIED INTERLIS;", body).unwrap();
            let schema = Db::new(bytes.clone()).unwrap().schema().unwrap();
            let sql = schema.iter().find(|(_, n, ..)| n == "t_c").map(|r| r.4.clone()).unwrap();
            assert!(sql.ends_with("\n  ,x TEXT(255) NULL\n  ,y DATE NULL\n)"), "{sql}");
            assert!(rows(&bytes, "T_ILI2DB_COLUMN_PROP").iter().any(|r| r[4] == Value::Text(domain.into())), "{domain}");
        }
    }

    #[test]
    fn ili2db_writes_the_enumeration_of_a_transient_attribute_without_its_column_as_ili2gpkg() {
        let bytes = import_model("", "TOPIC T = CLASS C = x : TEXT*3; y (TRANSIENT) : (a, b) := \"a\"; END C; END T;").unwrap();
        assert_eq!(rows(&bytes, "t_c_y").len(), 2);
        let schema = Db::new(bytes).unwrap().schema().unwrap();
        let sql = schema.iter().find(|(_, n, ..)| n == "t_c").map(|r| r.4.clone()).unwrap();
        assert!(sql.ends_with("\n  ,x TEXT(3) NULL\n)"), "{sql}");
    }

    #[test]
    fn ili2db_numbers_the_leaves_of_an_ordered_enumeration_and_not_all_of_it_as_ili2gpkg() {
        let body = "DOMAIN Base = (a, b (b1, b2)) ORDERED; Tree = ALL OF Base; TOPIC T = CLASS C = x : Tree; END C; END T;";
        let bytes = import_model("", body).unwrap();
        let seq = |table: &str| rows(&bytes, table).iter().map(|r| r[2].clone()).collect::<Vec<_>>();
        assert_eq!(seq("base"), [Value::Int(0), Value::Int(1), Value::Int(2)]);
        assert_eq!(seq("tree"), vec![Value::Null; 4]);
    }

    #[test]
    fn ili2db_extends_enumerations_only_as_ili2gpkg_admits() {
        let extend = |base: &str, extension: &str| {
            import_model("", &format!("DOMAIN Base {base}; Ext EXTENDS Base = {extension}; TOPIC T = CLASS C = x : Ext; END C; END T;"))
        };
        for (base, extension, why) in [
            ("= (a, b : FINAL)", "(c)", "FINAL"),
            ("= (a (FINAL), b)", "(a (z))", "FINAL"),
            ("= (a (a1 : FINAL), b)", "(a (a2))", "FINAL"),
            ("= (a (a1 : FINAL), b)", "(a.a2 (x))", "FINAL"),
            ("(FINAL) = (a, b)", "(c)", "FINAL"),
            ("= (a, b)", "(a, c)", "defined again"),
            ("= (a, b)", "(c, c)", "extended twice"),
            ("= (a, b (b1))", "(b.b2)", "not in the base"),
            ("= (a, b)", "(d (x.y))", "is a path"),
            ("= (a, b, a)", "(c)", "defined twice"),
            ("= (a.b, c)", "(d)", "is a path"),
        ] {
            let e = extend(base, extension).err().unwrap_or_else(|| panic!("{base} {extension}")).to_string();
            assert!(e.contains(why), "{base} {extension}: {e}");
        }
        // A path may end in a new element that has elements of its own.
        let bytes = extend("= (a, b (b1))", "(b.b2 (x))").unwrap();
        let paths: Vec<_> = rows(&bytes, "ext").into_iter().map(|r| r[1].clone()).collect();
        assert_eq!(paths, ["a", "b.b1", "b.b2.x"].map(|p| Value::Text(p.into())));
        // `FINAL` still admits elements under those it has.
        let bytes = extend("= (a, b : FINAL)", "(a (x, y))").unwrap();
        let paths: Vec<_> = rows(&bytes, "ext").into_iter().map(|r| r[1].clone()).collect();
        assert_eq!(paths, ["a.x", "a.y", "b"].map(|p| Value::Text(p.into())));
        for attribute in ["(a, b, a)", "(a (p, p), b)", "(a.b, c)"] {
            let e = import(&format!("CLASS C = x : {attribute}; END C;")).err().unwrap().to_string();
            assert!(e.contains("the attribute C.x"), "{attribute}: {e}");
        }
    }

    #[test]
    fn ili2db_declares_scalar_attributes_as_ili2gpkg() {
        // The model and the statements are those that `ili2gpkg` 5.3.1 reads and writes.
        let ili = "INTERLIS 2.3; MODEL M (en) AT \"u\" VERSION \"1\" = UNIT Me [mt] = (INTERLIS.m); TOPIC T = \
            CLASS C = A : 0 .. 100; B : MANDATORY -5 .. 5; D : 0.00 .. 100.50; E : 0 .. 99999999999999999999; \
            F : 0.0 .. 5000.0 [INTERLIS.m]; G : 0.0 .. 9.0 [mt]; H : BOOLEAN; I : MANDATORY INTERLIS.BOOLEAN; \
            J : INTERLIS.XMLDate; K : FORMAT INTERLIS.XMLDateTime \"2000-1-1T00:00:00.000\" .. \"2100-12-31T23:59:59.999\"; \
            L : MANDATORY INTERLIS.XMLTime; END C; END T; END M.";
        let (bytes, _) = import_interlis_ili2db_bytes(EMPTY.as_bytes(), None, &[("m.ili".into(), ili.as_bytes().to_vec())]).unwrap();
        let schema = Db::new(bytes.clone()).unwrap().schema().unwrap();
        let sql = |name: &str| schema.iter().find(|(_, n, ..)| n == name).map(|r| r.4.clone()).unwrap();
        let columns = "\n  ,a INTEGER NULL\n  ,b INTEGER NOT NULL\n  ,d DOUBLE NULL\n  ,e INTEGER NULL\n  ,f DOUBLE NULL\n  ,g DOUBLE NULL\n  \
                       ,h BOOLEAN NULL\n  ,i BOOLEAN NOT NULL\n  ,j DATE NULL\n  ,k DATETIME NULL\n  ,l TIME NOT NULL\n)";
        assert!(sql("t_c").ends_with(columns), "{}", sql("t_c"));
        assert_eq!(
            sql("aboolean"),
            "CREATE TABLE aboolean (\n  itfCode INTEGER NOT NULL PRIMARY KEY\n  ,iliCode TEXT(1024) NOT NULL\n  ,seq INTEGER NULL\n  \
             ,inactive BOOLEAN NOT NULL\n  ,dispName TEXT(250) NOT NULL\n  ,description TEXT NULL\n)"
        );
        let values = rows(&bytes, "aboolean");
        assert_eq!(values.len(), 2);
        assert_eq!(values[1][1..], [Value::Text("true".into()), Value::Int(1), Value::Int(0), Value::Text("true".into()), Value::Null]);
        let names: Vec<_> = schema.iter().map(|r| r.1.as_str()).collect();
        let at = |n: &str| names.iter().position(|x| *x == n).unwrap();
        assert!(at("T_ILI2DB_MODEL") < at("aboolean") && at("aboolean") < at("T_ILI2DB_CLASSNAME"), "{names:?}");
        let tag = |t: &str| format!("ch.ehi.ili2db.{t}");
        let props = rows(&bytes, "T_ILI2DB_COLUMN_PROP");
        for (column, tag_name, setting) in [
            ("a", "typeKind", "NUMERIC"),
            ("f", "unit", "m"),
            ("g", "unit", "mt"),
            ("h", "typeKind", "BOOLEAN"),
            ("j", "typeKind", "DATE"),
            ("k", "typeKind", "DATETIME"),
            ("l", "typeKind", "TIMEOFDAY"),
        ] {
            assert!(props.contains(&texts(&["t_c", "", column, &tag(tag_name), setting])), "{column} {tag_name}: {props:?}");
        }
        for column in ["h", "i"] {
            assert!(props.contains(&texts(&["t_c", "t_c", column, &tag("enumDomain"), "INTERLIS.BOOLEAN"])), "{column}: {props:?}");
        }
        assert!(rows(&bytes, "T_ILI2DB_CLASSNAME").contains(&texts(&["INTERLIS.BOOLEAN", "aboolean"])));
        assert!(rows(&bytes, "T_ILI2DB_TABLE_PROP").contains(&texts(&["aboolean", &tag("tableKind"), "ENUM"])));
        assert_eq!(rows(&bytes, "gpkg_contents").len(), 13);
        // Without a boolean there is no table of its values.
        let (plain, _) = import("CLASS C = A : 0 .. 100; END C;").unwrap();
        assert!(Db::new(plain).unwrap().schema().unwrap().iter().all(|r| r.1 != "aboolean"));
    }

    fn rows(bytes: &[u8], name: &str) -> Vec<Vec<Value>> {
        Db::new(bytes.to_vec()).unwrap().table(name).unwrap().rows
    }

    fn texts(row: &[&str]) -> Vec<Value> {
        row.iter().map(|&v| if v.is_empty() { Value::Null } else { Value::Text(v.into()) }).collect()
    }

    /// The statements of the table `name` of the GeoPackage in `bytes`.
    fn statement(bytes: &[u8], name: &str) -> String {
        Db::new(bytes.to_vec()).unwrap().schema().unwrap().iter().find(|(_, n, ..)| n == name).map(|r| r.4.clone()).unwrap()
    }

    #[test]
    fn ili2db_embeds_an_association_with_a_single_role_in_the_table_of_the_other_class() {
        let bytes = import_model(
            "",
            "TOPIC T = CLASS A = a : TEXT*10; END A; CLASS B = b : TEXT*10; END B; \
             ASSOCIATION ab = a -- {1} A; b -- {0..*} B; END ab; END T;",
        )
        .unwrap();
        // The statements `ili2gpkg` 5.3.1 writes: no table for the association, a column after the attributes.
        let table = "CREATE TABLE t_b (\n  T_Id INTEGER NOT NULL PRIMARY KEY\n  ,T_basket INTEGER NOT NULL CONSTRAINT t_b_T_basket_fkey \
                     REFERENCES T_ILI2DB_BASKET DEFERRABLE INITIALLY DEFERRED\n  ,b TEXT(10) NULL\n  ,a INTEGER NOT NULL CONSTRAINT \
                     t_b_a_fkey REFERENCES t_a DEFERRABLE INITIALLY DEFERRED\n)";
        assert_eq!(statement(&bytes, "t_b"), table);
        assert_eq!(statement(&bytes, "t_b_a_idx"), "CREATE INDEX t_b_a_idx ON t_b ( a )");
        let schema = Db::new(bytes.clone()).unwrap().schema().unwrap();
        assert!(!schema.iter().any(|(_, n, ..)| n == "t_ab"));
        let text = |s: &str| Value::Text(s.into());
        assert!(rows(&bytes, "T_ILI2DB_TRAFO").contains(&vec![text("M.T.ab"), text("ch.ehi.ili2db.inheritance"), text("embedded")]));
        assert!(rows(&bytes, "T_ILI2DB_CLASSNAME").contains(&vec![text("M.T.ab"), text("t_ab")]));
        assert!(rows(&bytes, "T_ILI2DB_ATTRNAME").contains(&vec![text("M.T.ab.a"), text("a"), text("t_b"), text("t_a")]));
        assert!(rows(&bytes, "T_ILI2DB_COLUMN_PROP").contains(&vec![
            text("t_b"),
            Value::Null,
            text("a"),
            text("ch.ehi.ili2db.foreignKey"),
            text("t_a")
        ]));
    }

    #[test]
    fn ili2db_gives_a_table_to_an_association_with_attributes_and_makes_the_role_that_admits_several_unique() {
        let bytes = import_model(
            "",
            "TOPIC T = CLASS A = a : TEXT*10; END A; CLASS B = b : TEXT*10; END B; \
             ASSOCIATION ab = a -- {0..1} A; b -- {0..*} B; x : TEXT*10; END ab; END T;",
        )
        .unwrap();
        let table = "CREATE TABLE t_ab (\n  T_Id INTEGER NOT NULL PRIMARY KEY\n  ,T_basket INTEGER NOT NULL CONSTRAINT t_ab_T_basket_fkey \
                     REFERENCES T_ILI2DB_BASKET DEFERRABLE INITIALLY DEFERRED\n  ,a INTEGER NOT NULL CONSTRAINT t_ab_a_fkey REFERENCES \
                     t_a DEFERRABLE INITIALLY DEFERRED\n  ,b INTEGER NOT NULL CONSTRAINT t_ab_b_fkey REFERENCES t_b DEFERRABLE INITIALLY \
                     DEFERRED\n  ,x TEXT(10) NULL\n  ,CONSTRAINT t_ab_b_key UNIQUE (b)\n)";
        assert_eq!(statement(&bytes, "t_ab"), table);
        let schema = Db::new(bytes.clone()).unwrap().schema().unwrap();
        let names: Vec<&str> =
            schema.iter().map(|(_, n, ..)| n.as_str()).filter(|n| n.starts_with("t_ab") || n.contains("t_ab_")).collect();
        assert_eq!(names, ["t_ab", "sqlite_autoindex_t_ab_1", "t_ab_t_basket_idx", "t_ab_a_idx", "t_ab_b_idx"]);
        let text = |s: &str| Value::Text(s.into());
        let props = rows(&bytes, "T_ILI2DB_TABLE_PROP");
        assert!(props.contains(&vec![text("t_ab"), text("ch.ehi.ili2db.tableKind"), text("ASSOCIATION")]));
    }

    #[test]
    fn ili2db_orders_the_columns_of_several_embedded_associations_by_the_name_of_the_role() {
        let bytes = import_model(
            "",
            "TOPIC T = CLASS Z = z : TEXT*10; END Z; CLASS Q = q : TEXT*10; END Q; CLASS B = b : TEXT*10; END B; \
             ASSOCIATION za = zz -- {1} Z; bb -- {0..*} B; END za; ASSOCIATION qa = qq -- {1} Q; b2 -- {0..*} B; END qa; END T;",
        )
        .unwrap();
        // `ili2gpkg` 5.3.1 writes `qq` before `zz`, whatever the order of the associations.
        let table = statement(&bytes, "t_b");
        assert!(table.find(",qq INTEGER").unwrap() < table.find(",zz INTEGER").unwrap(), "{table}");
        let schema = Db::new(bytes).unwrap().schema().unwrap();
        let indexes: Vec<&str> = schema.iter().map(|(_, n, ..)| n.as_str()).filter(|n| n.starts_with("t_b_")).collect();
        assert_eq!(indexes, ["t_b_t_basket_idx", "t_b_qq_idx", "t_b_zz_idx"]);
    }

    #[test]
    fn ili2db_gives_a_table_to_an_abstract_class_that_a_role_points_to() {
        let bytes = import_model(
            "",
            "TOPIC T = CLASS A (ABSTRACT) = a : TEXT*10; END A; CLASS A1 EXTENDS A = a1 : TEXT*10; END A1; \
             CLASS B = b : TEXT*10; END B; ASSOCIATION ab = a -- {0..1} A; b -- {0..*} B; END ab; END T;",
        )
        .unwrap();
        let text = |s: &str| Value::Text(s.into());
        let trafo = rows(&bytes, "T_ILI2DB_TRAFO");
        let kind = |class: &str, kind: &str| trafo.contains(&vec![text(class), text("ch.ehi.ili2db.inheritance"), text(kind)]);
        assert!(kind("M.T.A", "newClass") && kind("M.T.A1", "superClass"));
        // The table of the abstract class lists the tables of its classes, and not its own.
        let props = rows(&bytes, "T_ILI2DB_COLUMN_PROP");
        assert!(props.iter().any(|r| r[0] == text("t_a") && r[2] == text("T_Type") && r[4] == text("[\"t_a1\"]")));
        assert!(statement(&bytes, "t_b").contains(",a INTEGER NULL CONSTRAINT t_b_a_fkey REFERENCES t_a "));
    }

    #[test]
    fn ili2db_refuses_the_associations_ili2c_refuses_and_those_it_does_not_write() {
        let ab = "CLASS A = a : TEXT*10; END A; CLASS B = b : TEXT*10; END B;";
        for (body, what) in [
            ("ASSOCIATION ab = r -- {0..1} A; r -- {0..*} B; END ab;", "twice"),
            ("ASSOCIATION ab = a -- {0..1} A; b -- {0..*} B; END ab;", "attribute or role"),
        ] {
            // The second reuses the name of the attribute of `B`, which `ili2c` refuses.
            let ili = if what == "twice" { format!("{ab} {body}") } else { format!("{} {body}", ab.replace("b : TEXT", "a : TEXT")) };
            let e = import(&ili).err().unwrap().to_string();
            assert!(e.contains("INTERLIS model") && !e.contains("not supported yet"), "{what}: {e}");
        }
        // An abstract class that nothing concrete extends is refused by `ili2c` even when a role points to it.
        let e = import(
            "CLASS A (ABSTRACT) = a : TEXT*10; END A; CLASS B = b : TEXT*10; END B; ASSOCIATION ab = a -- {0..1} A; b -- {0..*} B; END ab;",
        )
        .err()
        .unwrap();
        assert!(e.to_string().contains("no concrete class"), "{e}");
        let e = import_model(
            "",
            "TOPIC T1 = CLASS A = a : TEXT*10; END A; END T1; TOPIC T2 = DEPENDS ON M.T1; CLASS B = b : TEXT*10; END B; \
             ASSOCIATION ab = a -- {0..1} M.T1.A; b -- {0..*} B; END ab; END T2;",
        )
        .err()
        .unwrap();
        assert!(e.to_string().contains("EXTERNAL"), "{e}");
        for body in [
            "ASSOCIATION ab = a -- {0..1} A; b (ORDERED) -- {0..*} B; END ab;",
            "ASSOCIATION ab = OID AS INTERLIS.UUIDOID; a -- {0..1} A; b -- {0..*} B; END ab;",
            "ASSOCIATION ab = a -- {0..1} A; b -- {0..*} B; x (TRANSIENT) : TEXT*3 := \"a\"; END ab;",
        ] {
            let e = import(&format!("{ab} {body}")).err().unwrap();
            assert!(e.to_string().contains("not supported yet"), "{body}: {e}");
        }
    }

    #[test]
    fn ili2db_gives_a_table_to_a_structure_and_a_column_to_the_attributes_that_use_it_as_ili2gpkg() {
        // E1, E2 and E3 of the probe: `s : S`, `BAG {0..*} OF S` and `LIST OF S` write the same, whatever the cardinality.
        let table = "CREATE TABLE t_s (\n  T_Id INTEGER NOT NULL PRIMARY KEY\n  ,T_basket INTEGER NOT NULL CONSTRAINT t_s_T_basket_fkey \
                     REFERENCES T_ILI2DB_BASKET DEFERRABLE INITIALLY DEFERRED\n  ,T_Seq INTEGER NULL\n  ,x TEXT(10) NULL\n  ,t_c_s INTEGER NULL \
                     CONSTRAINT t_s_t_c_s_fkey REFERENCES t_c DEFERRABLE INITIALLY DEFERRED\n)";
        let text = |s: &str| Value::Text(s.into());
        for attribute in ["s : S", "s : BAG {0..*} OF S", "s : LIST {1..3} OF S"] {
            let (bytes, _) = import(&format!("STRUCTURE S = x : TEXT*10; END S; CLASS C = a : TEXT*10; {attribute}; END C;")).unwrap();
            assert_eq!(statement(&bytes, "t_s"), table, "{attribute}");
            assert_eq!(statement(&bytes, "t_s_t_c_s_idx"), "CREATE INDEX t_s_t_c_s_idx ON t_s ( t_c_s )");
            // The class has no column for the attribute.
            assert!(!statement(&bytes, "t_c").contains("s "), "{attribute}");
            assert!(rows(&bytes, "T_ILI2DB_TABLE_PROP").contains(&vec![text("t_s"), text("ch.ehi.ili2db.tableKind"), text("STRUCTURE")]));
            assert!(rows(&bytes, "T_ILI2DB_ATTRNAME").contains(&vec![text("M.T.C.s"), text("t_c_s"), text("t_s"), text("t_c")]));
            assert!(rows(&bytes, "T_ILI2DB_COLUMN_PROP").contains(&vec![
                text("t_s"),
                Value::Null,
                text("t_c_s"),
                text("ch.ehi.ili2db.foreignKey"),
                text("t_c")
            ]));
        }
        // Two attributes of a class, and a structure inside a structure (E5, E7).
        let (bytes, _) =
            import("STRUCTURE In = z : TEXT*5; END In; STRUCTURE S = i : BAG {0..*} OF In; END S; CLASS C = a : S; b : S; END C;").unwrap();
        assert!(statement(&bytes, "t_s").contains(",T_Seq INTEGER NULL\n  ,t_c_a INTEGER NULL"));
        assert!(statement(&bytes, "t_s").contains(",t_c_b INTEGER NULL"));
        assert!(statement(&bytes, "t_in").contains(",z TEXT(5) NULL\n  ,t_s_i INTEGER NULL"));
        // Names that ili2gpkg takes as a column when the attribute is a scalar are fine for an attribute typed by a structure (E34).
        let (bytes, _) = import("STRUCTURE S = x : TEXT*10; END S; CLASS C = T_Id : S; T_Basket : BAG {0..*} OF S; END C;").unwrap();
        assert!(
            statement(&bytes, "t_s").contains(",t_c_t_id INTEGER NULL") && statement(&bytes, "t_s").contains(",t_c_t_basket INTEGER NULL")
        );
        // A transient attribute has no column in the class and no reference in the structure (E38).
        let (bytes, _) =
            import("STRUCTURE S = x : TEXT*10; END S; CLASS C = a : BAG {0..*} OF S; b (TRANSIENT) : BAG {0..*} OF S := a; END C;")
                .unwrap();
        let table = statement(&bytes, "t_s");
        assert!(table.contains(",t_c_a INTEGER NULL") && !table.contains("t_c_b"), "{table}");
        assert!(!rows(&bytes, "T_ILI2DB_ATTRNAME").iter().any(|r| r[0] == Value::Text("M.T.C.b".into())));
        // A column of the structure that repeats the name of one of its own is numbered (E21).
        let (bytes, _) = import("STRUCTURE S = t_c_s : TEXT*10; END S; CLASS C = s : BAG {0..*} OF S; END C;").unwrap();
        assert!(statement(&bytes, "t_s").contains(",t_c_s TEXT(10) NULL\n  ,t_c_s1 INTEGER NULL"), "{}", statement(&bytes, "t_s"));
    }

    #[test]
    fn ili2db_maps_the_structures_of_a_hierarchy_as_ili2gpkg_does() {
        // E8: a structure that extends a concrete one is a row of its table, with `T_Type`.
        let (bytes, _) =
            import("STRUCTURE S = x : TEXT*10; END S; STRUCTURE S2 EXTENDS S = y : TEXT*5; END S2; CLASS C = s : BAG {0..*} OF S; END C;")
                .unwrap();
        let table = statement(&bytes, "t_s");
        assert!(
            table.contains(",T_Type TEXT(60) NOT NULL\n  ,T_Seq INTEGER NULL\n  ,x TEXT(10) NULL\n  ,y TEXT(5) NULL\n  ,t_c_s"),
            "{table}"
        );
        // E9: an abstract structure has no table, and each structure under it has its own column.
        let (bytes, _) = import(
            "STRUCTURE S (ABSTRACT) = x : TEXT*10; END S; STRUCTURE S1 EXTENDS S = y : TEXT*5; END S1; \
             STRUCTURE S2 EXTENDS S = w : TEXT*5; END S2; CLASS C = s : BAG {0..*} OF S; END C;",
        )
        .unwrap();
        let schema = Db::new(bytes.clone()).unwrap().schema().unwrap();
        assert!(!schema.iter().any(|(_, n, ..)| n == "t_s"));
        assert!(statement(&bytes, "t_s1").contains(",y TEXT(5) NULL\n  ,x TEXT(10) NULL\n  ,t_c_s INTEGER NULL"));
        assert!(statement(&bytes, "t_s2").contains(",w TEXT(5) NULL\n  ,x TEXT(10) NULL\n  ,t_c_s INTEGER NULL"));
        // E19: an abstract class that has a structure has one column for each class under it that has a table.
        let (bytes, _) = import(
            "STRUCTURE S = x : TEXT*10; END S; CLASS B (ABSTRACT) = s : BAG {0..*} OF S; END B; CLASS D1 EXTENDS B = END D1; CLASS D2 EXTENDS B = END D2;",
        )
        .unwrap();
        let table = statement(&bytes, "t_s");
        assert!(table.contains(",t_d1_s INTEGER NULL") && table.contains(",t_d2_s INTEGER NULL"), "{table}");
    }

    #[test]
    fn ili2db_refuses_a_translation_because_ili2gpkg_writes_the_model_it_translates_too() {
        let ili = "INTERLIS 2.3; MODEL M (en) AT \"u\" VERSION \"1\" TRANSLATION OF O [\"1\"] = TOPIC T = CLASS C = x : TEXT; END C; END T; END M.";
        let e = import_interlis_ili2db_bytes(EMPTY.as_bytes(), None, &[("m.ili".into(), ili.as_bytes().to_vec())]).err().unwrap();
        assert!(e.to_string().contains("TRANSLATION OF"), "{e}");
    }

    #[test]
    fn ili2db_refuses_the_structures_ili2c_refuses_and_those_it_does_not_write() {
        for (topic, why) in [
            ("STRUCTURE S = s : BAG {0..*} OF S; END S; CLASS C = c : BAG {0..*} OF S; END C;", "holds itself"),
            ("STRUCTURE S = x : TEXT; END S; CLASS C = c : TEXT; END C; ASSOCIATION a = r -- {0..1} S; c -- {0..*} C; END a;", "structure"),
            ("STRUCTURE S EXTENDS C = x : TEXT; END S; CLASS C = c : TEXT; END C;", "extends the class"),
            ("CLASS C = c : TEXT; END C; CLASS D EXTENDS S = x : TEXT; END D; STRUCTURE S = y : TEXT; END S;", "extends the structure"),
            ("STRUCTURE S = T_Seq : TEXT; END S; CLASS C = c : S; END C;", "would be changed"),
            ("CLASS C = c : BAG {0..*} OF ANYSTRUCTURE; END C;", "not supported yet"),
        ] {
            let e = import(topic).err().unwrap_or_else(|| panic!("{topic}: accepted")).to_string();
            assert!(e.contains(why), "{topic}: {e}");
        }
    }

    #[test]
    fn ili2db_gives_a_class_under_abstract_classes_a_table_that_refers_to_the_one_above_as_ili2gpkg() {
        let text = |s: &str| Value::Text(s.into());
        // `C0` has the table of what a role points to; `C1` under it has none; `CX` and `CZ` under `C1` have one each, and `CY` shares that of `C0`.
        let (bytes, _) = import(
            "CLASS C0 (ABSTRACT) = a0 : TEXT*10; END C0; CLASS C1 (ABSTRACT) EXTENDS C0 = a1 : TEXT*10; END C1; \
             CLASS CX EXTENDS C1 = x : TEXT*10; END CX; CLASS CZ EXTENDS C1 = z : TEXT*10; END CZ; \
             CLASS CY EXTENDS C0 = y : TEXT*10; END CY; \
             ASSOCIATION R = m -- {2..*} C0; g -<> {0..*} C1; p : TEXT*10; END R;",
        )
        .unwrap();
        let trafo = rows(&bytes, "T_ILI2DB_TRAFO");
        for (class, kind) in [("C0", "newClass"), ("C1", "subClass"), ("CX", "newClass"), ("CZ", "newClass"), ("CY", "superClass")] {
            assert!(trafo.contains(&vec![text(&format!("M.T.{class}")), text("ch.ehi.ili2db.inheritance"), text(kind)]), "{class}");
        }
        assert!(statement(&bytes, "t_c0").contains(",T_Type TEXT(60) NOT NULL\n  ,a0 TEXT(10) NULL\n  ,y TEXT(10) NULL"));
        let x = statement(&bytes, "t_cx");
        assert!(x.contains("T_Id INTEGER NOT NULL PRIMARY KEY CONSTRAINT t_cx_T_Id_fkey REFERENCES t_c0 "), "{x}");
        assert!(x.contains(",x TEXT(10) NULL\n  ,a1 TEXT(10) NULL"), "{x}");
        let r = statement(&bytes, "t_r");
        assert!(r.contains(",m INTEGER NOT NULL CONSTRAINT t_r_m_fkey REFERENCES t_c0 "), "{r}");
        assert!(r.contains(",g_t_cx INTEGER NULL") && r.contains(",g_t_cz INTEGER NULL"), "{r}");
        let props = rows(&bytes, "T_ILI2DB_COLUMN_PROP");
        assert!(props.iter().any(|r| r[0] == text("t_c0") && r[2] == text("T_Type") && r[4] == text("[\"t_cx\",\"t_cy\",\"t_cz\"]")));
        assert!(props.iter().any(|r| r[0] == text("t_cx") && r[2] == text("T_Id") && r[4] == text("t_c0")));
        // With one class under `C1` the role is a plain column.
        let (bytes, _) = import(
            "CLASS C0 (ABSTRACT) = a0 : TEXT*10; END C0; CLASS C1 (ABSTRACT) EXTENDS C0 = a1 : TEXT*10; END C1; \
             CLASS CX EXTENDS C1 = x : TEXT*10; END CX; \
             ASSOCIATION R = m -- {2..*} C0; g -<> {0..*} C1; p : TEXT*10; END R;",
        )
        .unwrap();
        assert!(statement(&bytes, "t_r").contains(",g INTEGER NOT NULL CONSTRAINT t_r_g_fkey REFERENCES t_cx "));
    }

    #[test]
    fn ili2db_preserves_per_table_uniqueness_for_a_role_to_an_abstract_class() {
        // ili2gpkg 5.3.1 writes a separate UNIQUE constraint for each column of this role.
        let (bytes, _) = import(
            "CLASS C0 (ABSTRACT) = END C0; CLASS C1 (ABSTRACT) EXTENDS C0 = END C1; \
             CLASS CX EXTENDS C1 = END CX; CLASS CZ EXTENDS C1 = END CZ; \
             ASSOCIATION R = g -- {0..*} C1; m -- {0..1} C0; p : TEXT*10; END R;",
        )
        .unwrap();
        let sql = statement(&bytes, "t_r");
        let schema = Db::new(bytes).unwrap().schema().unwrap();
        for column in ["g_t_cx", "g_t_cz"] {
            assert!(sql.contains(&format!("UNIQUE ({column})")), "{sql}");
        }
        assert_eq!(schema.iter().filter(|(_, name, ..)| name.starts_with("sqlite_autoindex_t_r_")).count(), 2);
    }

    #[test]
    fn ili2db_lists_linked_table_subclasses_in_the_base_type_discriminator() {
        // ili2gpkg 5.3.1 lists all four concrete classes in the discriminator on C0.
        let (bytes, _) = import(
            "CLASS C0 (ABSTRACT) = a0 : TEXT*10; END C0; CLASS C1 (ABSTRACT) EXTENDS C0 = a1 : TEXT*10; END C1; \
             CLASS CX EXTENDS C1 = x : TEXT*10; END CX; CLASS CXX EXTENDS CX = xx : TEXT*10; END CXX; \
             CLASS CZ EXTENDS C1 = z : TEXT*10; END CZ; CLASS CY EXTENDS C0 = y : TEXT*10; END CY; \
             ASSOCIATION R = m -- {2..*} C0; g -<> {0..*} C1; p : TEXT*10; END R;",
        )
        .unwrap();
        let sql = statement(&bytes, "t_cx");
        assert!(sql.contains(",xx TEXT(10) NULL") && !sql.contains("T_Type"), "{sql}");
        let text = |s: &str| Value::Text(s.into());
        let props = rows(&bytes, "T_ILI2DB_COLUMN_PROP");
        assert!(
            props
                .iter()
                .any(|r| { r[0] == text("t_c0") && r[2] == text("T_Type") && r[4] == text("[\"t_cx\",\"t_cxx\",\"t_cy\",\"t_cz\"]") })
        );
    }

    #[test]
    fn ili2db_classifies_forward_declared_abstract_bases_and_validates_associations() {
        let text = |s: &str| Value::Text(s.into());
        // A concrete class declared before its unreferenced abstract base gets its own table.
        let (bytes, _) = import("CLASS C EXTENDS A = c : TEXT*10; END C; CLASS A (ABSTRACT) = a : TEXT*10; END A;").unwrap();
        let trafo = rows(&bytes, "T_ILI2DB_TRAFO");
        assert!(trafo.contains(&vec![text("M.T.C"), text("ch.ehi.ili2db.inheritance"), text("newClass")]));
        assert!(trafo.contains(&vec![text("M.T.A"), text("ch.ehi.ili2db.inheritance"), text("subClass")]));
        assert!(statement(&bytes, "t_c").contains(",a TEXT(10) NULL"));
        // A concrete class declared before its referenced abstract base shares the base table.
        let (bytes, _) = import(
            "CLASS A1 EXTENDS A = a1 : TEXT*10; END A1; CLASS A (ABSTRACT) = a : TEXT*10; END A; \
             CLASS B = b : TEXT*10; END B; ASSOCIATION ab = a -- {0..1} A; b -- {0..*} B; END ab;",
        )
        .unwrap();
        let trafo = rows(&bytes, "T_ILI2DB_TRAFO");
        assert!(trafo.contains(&vec![text("M.T.A"), text("ch.ehi.ili2db.inheritance"), text("newClass")]));
        assert!(trafo.contains(&vec![text("M.T.A1"), text("ch.ehi.ili2db.inheritance"), text("superClass")]));
        // An abstract child declared before its referenced abstract base: the class under it has a table of its own that refers to the base.
        let (bytes, _) = import(
            "CLASS A2 EXTENDS A1 = a2 : TEXT*10; END A2; CLASS A1 (ABSTRACT) EXTENDS A = a1 : TEXT*10; END A1; \
             CLASS A (ABSTRACT) = a : TEXT*10; END A; CLASS B = b : TEXT*10; END B; \
             ASSOCIATION ab = a -- {0..1} A; b -- {0..*} B; END ab;",
        )
        .unwrap();
        let trafo = rows(&bytes, "T_ILI2DB_TRAFO");
        assert!(trafo.contains(&vec![text("M.T.A1"), text("ch.ehi.ili2db.inheritance"), text("subClass")]));
        assert!(trafo.contains(&vec![text("M.T.A2"), text("ch.ehi.ili2db.inheritance"), text("newClass")]));
        assert!(statement(&bytes, "t_a2").contains("T_Id INTEGER NOT NULL PRIMARY KEY CONSTRAINT t_a2_T_Id_fkey REFERENCES t_a "));
        // Reversed role cardinality, duplicate association attribute, descendant attribute clash, and duplicate class/association name.
        for (topic, why) in [
            ("CLASS A = END A; CLASS B = END B; ASSOCIATION ab = a -- {2..1} A; b -- {0..*} B; END ab;", "cardinality"),
            ("CLASS A = END A; CLASS B = END B; ASSOCIATION ab = a -- {0..1} A; b -- {0..*} B; x : TEXT*5; x : TEXT*5; END ab;", "twice"),
            ("CLASS A = END A; CLASS B = END B; ASSOCIATION ab = a -- {0..1} A; b -- {0..*} B; a : TEXT*5; END ab;", "already a role"),
            (
                "CLASS A = END A; CLASS C EXTENDS A = x : TEXT*5; END C; CLASS B = END B; \
                 ASSOCIATION ab = x -- {1} B; aa -- {0..*} A; END ab;",
                "attribute or role",
            ),
            (
                "CLASS ab = END ab; CLASS A = END A; CLASS B = END B; ASSOCIATION ab = a -- {0..1} A; b -- {0..*} B; END ab;",
                "defined twice",
            ),
        ] {
            let e = import(topic).err().unwrap().to_string();
            assert!(e.contains("INTERLIS model") && e.contains(why), "{topic}: {e}");
        }
        // Case-distinct association attributes and class/association names remain valid.
        let (bytes, _) = import(
            "CLASS ab = END ab; CLASS A = END A; CLASS B = END B; \
             ASSOCIATION AB = a -- {0..1} A; b -- {0..*} B; x : TEXT*5; X : TEXT*5; END AB;",
        )
        .unwrap();
        assert!(statement(&bytes, "mt_ab").contains(",x TEXT(5) NULL\n  ,x1 TEXT(5) NULL"));
        // Foreign-key index colliding with a table name is rejected for both embedded and own-table associations.
        let e = import(
            "CLASS A = END A; CLASS B = END B; CLASS B_r_idx = END B_r_idx; \
             ASSOCIATION ab = r -- {0..1} A; b -- {0..*} B; END ab;",
        )
        .err()
        .unwrap();
        assert!(e.to_string().contains("collides"), "{e}");
        let e = import(
            "CLASS A = END A; CLASS B = END B; CLASS ab_a_idx = END ab_a_idx; \
             ASSOCIATION ab = a -- {0..*} A; b -- {0..*} B; END ab;",
        )
        .err()
        .unwrap();
        assert!(e.to_string().contains("collides"), "{e}");
        // Embedded association extension (including when declared before its base) and cross-topic EXTERNAL role.
        let (bytes, _) = import(
            "CLASS A = END A; CLASS B = END B; \
             ASSOCIATION ab2 EXTENDS ab = END ab2; \
             ASSOCIATION ab = a -- {0..1} A; b -- {0..*} B; END ab;",
        )
        .unwrap();
        assert!(rows(&bytes, "T_ILI2DB_INHERITANCE").contains(&texts(&["M.T.ab2", "M.T.ab"])));
        let bytes = import_model(
            "",
            "TOPIC T1 = CLASS Root = x : TEXT*5; END Root; CLASS A EXTENDS Root = y : TEXT*5; END A; END T1; \
             TOPIC T2 = DEPENDS ON M.T1; CLASS B = END B; \
             ASSOCIATION ab = a (EXTERNAL) -- {1} M.T1.A; x -- {0..*} B; END ab; \
             ASSOCIATION ab2 = a2 (EXTERNAL) -- {1} M.T1.A; y -- {0..*} B; END ab2; END T2;",
        )
        .unwrap();
        assert!(statement(&bytes, "t2_b").contains(",a INTEGER NOT NULL CONSTRAINT t2_b_a_fkey REFERENCES t1_root"));
    }

    #[test]
    fn ili2db_refuses_an_annotation_that_ili2gpkg_cannot_parse_and_the_plain_import_does_not() {
        let ili = "INTERLIS 2.3;\nMODEL M (en) AT \"u\" VERSION \"1\" =\n TOPIC T =\n  !!@ flag\n  CLASS C =\n   x : TEXT*5;\n  END C;\n END T;\nEND M.\n";
        let files = [("m.ili".to_string(), ili.as_bytes().to_vec())];
        assert!(Catalog::from_files(&files).is_ok());
        // A malformed annotation in a model that is not the one imported is not read.
        let clean = ili.replace("  !!@ flag\n", "");
        let other = ili.replace("MODEL M ", "MODEL Z ").replace("END M.", "END Z.");
        let both = [("m.ili".to_string(), clean.into_bytes()), ("z.ili".to_string(), other.into_bytes())];
        assert!(import_interlis_ili2db_bytes(EMPTY.as_bytes(), None, &both).is_ok());
        let err = import_interlis_ili2db_bytes(EMPTY.as_bytes(), None, &files).unwrap_err().to_string();
        assert!(err.contains("m.ili: INTERLIS model: line 5: failed to parse Metavalue") && !err.contains("flag"), "{err}");
    }

    #[test]
    fn ili2db_an_empty_display_name_after_a_name_clears_it() {
        let ili = "INTERLIS 2.3;\nMODEL M (en) AT \"u\" VERSION \"1\" =\n TOPIC T =\n  !!@ ili2db.dispName=Caja\n  !!@ ili2db.dispName=\"\"\n  CLASS C =\n   x : TEXT*5;\n  END C;\n END T;\nEND M.\n";
        let (bytes, _) = import_interlis_ili2db_bytes(EMPTY.as_bytes(), None, &[("m.ili".into(), ili.into())]).unwrap();
        let tags: Vec<_> = rows(&bytes, "T_ILI2DB_TABLE_PROP");
        assert_eq!(tags, [texts(&["t_c", "ch.ehi.ili2db.tableKind", "CLASS"])]);
    }

    #[test]
    fn ili2db_writes_the_system_tables_of_ili2gpkg() {
        let ili = "INTERLIS 2.3;\r\nMODEL M (en) AT \"u\" VERSION \"1\" =\r\n TOPIC T =\r\n  /** Primera\r\n   *  segunda\r\n   */\r\n  \
                   !!@ ili2db.dispName=\"Caja; grande\"\r\n  CLASS C =\r\n   !!@ otro=b; ili2db.dispName = Nota\r\n   Nota : MTEXT*5;\r\n   \
                   t (TRANSIENT) : TEXT := Nota;\r\n  END C;\r\n END T;\r\nEND M.\r\n";
        let (bytes, report) = import_interlis_ili2db_bytes(EMPTY.as_bytes(), None, &[("dir/m.ili".into(), ili.into())]).unwrap();
        assert_eq!((report.tables, report.empty_tables), (1, 1));
        // `GP10` and no user version, as `ili2gpkg` leaves them.
        assert_eq!((&bytes[60..64], &bytes[68..72]), (&[0, 0, 0, 0][..], &b"GP10"[..]));
        let tag = |t: &str| format!("ch.ehi.ili2db.{t}");
        assert_eq!(rows(&bytes, "T_ILI2DB_CLASSNAME"), [texts(&["M.T.C", "t_c"])]);
        assert_eq!(rows(&bytes, "T_ILI2DB_ATTRNAME"), [texts(&["M.T.C.Nota", "nota", "t_c", ""])]);
        assert_eq!(rows(&bytes, "T_ILI2DB_INHERITANCE"), [texts(&["M.T.C", ""])]);
        assert_eq!(rows(&bytes, "T_ILI2DB_TRAFO"), [texts(&["M.T.C", &tag("inheritance"), "newClass"])]);
        let columns: Vec<_> = [("textKind", "MTEXT"), ("typeKind", "MTEXT"), ("dispName", "Nota")]
            .map(|(t, v)| texts(&["t_c", "", "nota", &tag(t), v]))
            .to_vec();
        assert_eq!(rows(&bytes, "T_ILI2DB_COLUMN_PROP"), columns);
        let tables = [texts(&["t_c", &tag("tableKind"), "CLASS"]), texts(&["t_c", &tag("dispName"), "Caja; grande"])];
        assert_eq!(rows(&bytes, "T_ILI2DB_TABLE_PROP"), tables);
        let model = rows(&bytes, "T_ILI2DB_MODEL");
        assert_eq!(model[0][..4], texts(&["m.ili", "2.3", "M", ili]));
        let settings = rows(&bytes, "T_ILI2DB_SETTINGS");
        assert_eq!(settings.len(), 19);
        let sender = texts(&[&tag("sender"), concat!("terrio-", env!("CARGO_PKG_VERSION"))]);
        assert!(settings.contains(&sender), "{settings:?}");
        assert_eq!(rows(&bytes, "gpkg_contents")[0][..4], texts(&["t_c", "attributes", "t_c", "Primera\nsegunda"]));
        assert_eq!(rows(&bytes, "gpkg_contents").len(), 12);
        assert_eq!(rows(&bytes, "gpkg_spatial_ref_sys").len(), 9);
        // The empty text, not NULL, in `column_name`, as `ili2gpkg` 5.3.1 writes it.
        let extensions = rows(&bytes, "gpkg_extensions");
        assert_eq!(extensions.len(), 2);
        assert!(extensions.iter().all(|row| row[1] == Value::Text("".into())), "{extensions:?}");
    }

    #[test]
    fn ili2db_refuses_model_files_it_cannot_keep() {
        let ili = "INTERLIS 2.3; MODEL M (en) AT \"u\" VERSION \"1\" = TOPIC T = CLASS C = END C; END T; END M.";
        let two = format!("{ili} MODEL N (en) AT \"u\" VERSION \"1\" = END N.");
        let latin1: Vec<u8> = [ili.as_bytes(), b" !! a\xf1o"].concat();
        for (bytes, why) in
            [(two.into_bytes(), "several models"), (format!("\u{feff}{ili}").into_bytes(), "byte order mark"), (latin1, "not UTF-8")]
        {
            let e = import_interlis_ili2db_bytes(EMPTY.as_bytes(), None, &[("m.ili".into(), bytes)]).err().unwrap();
            assert!(e.to_string().contains(why), "{e}");
        }
        // These reach the system tables of `ili2gpkg`.
        for topic in ["CLASS C = x : TEXT; END C; VIEW V PROJECTION OF C; = ALL OF C; END V;", "SIGN BASKET B ~ M.T OBJECTS OF C: a;"] {
            let e = import(topic).err().unwrap().to_string();
            assert!(e.contains("not supported yet"), "{topic}: {e}");
        }
        // The text of the file is stored, so a second copy has to be the same file.
        let read = |second: String| {
            let files = [("a.ili".into(), ili.into()), ("b.ili".into(), second.into_bytes())];
            import_interlis_ili2db_bytes(EMPTY.as_bytes(), None, &files)
        };
        assert!(read(ili.to_string()).is_ok());
        let e = read(ili.replace("CLASS C", "/** Other */ CLASS C")).err().unwrap();
        assert!(e.to_string().contains("two model files"), "{e}");
    }

    fn names(bytes: &[u8], table: &str) -> Vec<String> {
        let rows = rows(bytes, table);
        rows.iter().map(|r| r.iter().map(|v| format!("{v:?}")).collect::<Vec<_>>().join(" ")).collect()
    }

    #[test]
    fn ili2db_names_reserved_repeated_and_long_names_as_ili2gpkg() {
        let columns = |topic: &str| {
            let bytes = import(topic).unwrap().0;
            let mut found: Vec<String> = Db::new(bytes).unwrap().schema().unwrap().into_iter().map(|r| r.1).collect();
            // The tables and indexes of the classes are in lowercase; the system ones are not.
            found.retain(|n| !n.bytes().any(|b| b.is_ascii_uppercase()) && !n.starts_with("gpkg_") && !n.starts_with("sqlite_"));
            found
        };
        // A reserved class keeps its name; a reserved attribute gets an `a`; a repeated one is numbered.
        let bytes = import("CLASS Order = Order : TEXT; Value : TEXT; Boolean : TEXT; Aorder : TEXT; END Order;").unwrap().0;
        let attribute_names = names(&bytes, "T_ILI2DB_ATTRNAME");
        for (column, ili) in [
            ("aorder", "M.T.Order.Order"),
            ("avalue", "M.T.Order.Value"),
            ("aboolean", "M.T.Order.Boolean"),
            ("aorder1", "M.T.Order.Aorder"),
        ] {
            assert!(attribute_names.iter().any(|r| r.contains(column) && r.contains(ili)), "{column}: {attribute_names:?}");
        }
        assert_eq!(columns("CLASS Order = x : TEXT; END Order;"), ["t_order", "t_order_t_basket_idx"]);
        // A table of the enumeration of an attribute whose name a class has: it gets the model and the topic, whichever is first.
        for topic in ["CLASS C = E : (a, b); END C; CLASS C_E = END C_E;", "CLASS C_E = END C_E; CLASS C = E : (a, b); END C;"] {
            let found = columns(topic);
            assert!(found.contains(&"mt_c_e".to_string()) && found.contains(&"t_c_e".to_string()), "{found:?}");
        }
        // A domain whose table a class has: the domain gets the model and the topic, or the model alone if it is of the model.
        let found = columns("DOMAIN Dm = (a, b); CLASS dM = END dM;");
        assert!(found.contains(&"mt_dm".to_string()) && found.contains(&"t_dm".to_string()), "{found:?}");
        let bytes = import_model("", "DOMAIN T_x = (a, b); TOPIC T = CLASS X = END X; END T;").unwrap();
        let found: Vec<String> = Db::new(bytes).unwrap().schema().unwrap().into_iter().map(|r| r.1).collect();
        assert!(found.contains(&"m_t_x".to_string()) && found.contains(&"t_x".to_string()), "{found:?}");
        // A third class that repeats a name is numbered; two enumerations that repeat one cannot be matched.
        let tables = |body: &str| -> Vec<String> {
            let bytes = import_model("", body).unwrap();
            Db::new(bytes).unwrap().schema().unwrap().into_iter().map(|r| r.1).filter(|n| n.ends_with("_c") || n.ends_with("_c1")).collect()
        };
        let three =
            "TOPIC T = CLASS A_B_C = END A_B_C; END T; TOPIC T_A = CLASS B_C = END B_C; END T_A; TOPIC T_A_B = CLASS C = END C; END T_A_B;";
        assert_eq!(tables(three), ["t_a_b_c", "mt_a_b_c", "mt_a_b_c1"]);
        // Three classes of one topic cut to the same name, in half: `ili2gpkg` does not return, so it is refused.
        let long = |letter: &str| {
            let name = format!("Cbdfghjklmnpqrstvwxzbcdfghjklmnpqrs{letter}tvwxzbcdfghjklmnpqrstvwxzbcdfghjk");
            format!("CLASS {name} = END {name};")
        };
        let refused = import_model("", &format!("TOPIC T = {} {} {} END T;", long("b"), long("c"), long("d")));
        assert!(refused.err().unwrap().to_string().contains("is cut in half"));
        // The same with one vowel that is removed and does not leave the name short enough (V10).
        let vowel = |letter: &str| {
            let name = format!("Cbdfghjklmapqrstvwxzbcdfghjklmnpqrs{letter}vwxzbcdfghjklmnpqrstvwxzbcdfghjk");
            format!("CLASS {name} = END {name};")
        };
        let refused = import_model("", &format!("TOPIC T = {} {} {} END T;", vowel("b"), vowel("c"), vowel("d")));
        assert!(refused.err().unwrap().to_string().contains("is cut in half"));
        let two = "TOPIC T = CLASS A_B = E : (a, b); END A_B; END T; TOPIC T_A = CLASS B = E : (a, b); END B; END T_A;";
        assert!(import_model("", two).err().unwrap().to_string().contains("two enumerations"));
        // The attribute is cut to what the class leaves, in half if it has no vowel to remove.
        let class = "Administrativotambienterritorialregistralconsolidadounidadesespacialesdeterminadas";
        let found = columns(&format!("CLASS {class} = Nombre : (alfa, beta); END {class};"));
        assert!(found.iter().any(|n| n.ends_with("_nore") && n.len() == 60), "{found:?}");
        let bytes = import("CLASS C = Ab : TEXT; AB : TEXT; aB : TEXT; Ab1 : TEXT; Ab2 : TEXT; END C;").unwrap().0;
        let sql = Db::new(bytes).unwrap().schema().unwrap().into_iter().find(|r| r.1 == "t_c").unwrap().4;
        for column in ["ab TEXT", "ab1 TEXT", "ab2 TEXT", "ab11 TEXT", "ab21 TEXT"] {
            assert!(sql.contains(&format!(",{column}")), "{column}: {sql}");
        }
        // Two classes that are cut to the same name: the second gets the model and the topic before it, and the keys are numbered.
        let class = |vowel: &str| {
            format!(
                "CLASS Cabdf{vowel}Ghjklmnpqrstvwxz{0}Bcdfghjkl = END Cabdf{vowel}Ghjklmnpqrstvwxz{0}Bcdfghjkl;",
                "Ghjklmnpqrstvwxz".repeat(2)
            )
        };
        let found = columns(&format!("{} {}", class("a"), class("e")));
        assert_eq!(found.len(), 4, "{found:?}");
        assert!(found.iter().any(|n| n.starts_with("mt_c") && n.len() == 60), "{found:?}");
        // Tables that differ but give the same name to the key and the index of their `T_basket` column: the names are numbered.
        let class = |vowel: &str| {
            let name = format!("Cbd{vowel}Administrativotambienterritorialregistralconsolidadounidadesespacialesdeterminadas");
            format!("CLASS {name} = END {name};")
        };
        let found = columns(&format!("{} {} {}", class("a"), class("e"), class("o")));
        let numbered = |suffix: &str| found.iter().filter(|n| n.ends_with(suffix)).count();
        assert_eq!((numbered("_idx"), numbered("_idx1"), numbered("_idx2")), (1, 1, 1), "{found:?}");
    }

    #[test]
    fn ili2db_maps_a_hierarchy_as_ili2gpkg_does() {
        let tag = |t: &str| format!("ch.ehi.ili2db.{t}");
        // An abstract class has no table; `B` has one, and `C` and `D` keep their columns in it.
        let (bytes, report) = import(
            "CLASS A (ABSTRACT) = a : TEXT*10; END A; CLASS B EXTENDS A = b : TEXT*10; END B; \
             CLASS C EXTENDS B = c1 : TEXT*10; END C; CLASS D EXTENDS B = x : BOOLEAN; END D; CLASS E = x : TEXT; END E;",
        )
        .unwrap();
        assert_eq!(report.tables, 2);
        let schema = Db::new(bytes.clone()).unwrap().schema().unwrap();
        let sql = |name: &str| schema.iter().find(|(_, n, ..)| n == name).map(|r| r.4.clone()).unwrap();
        assert_eq!(
            sql("t_b"),
            "CREATE TABLE t_b (\n  T_Id INTEGER NOT NULL PRIMARY KEY\n  ,T_basket INTEGER NOT NULL CONSTRAINT t_b_T_basket_fkey \
             REFERENCES T_ILI2DB_BASKET DEFERRABLE INITIALLY DEFERRED\n  ,T_Type TEXT(60) NOT NULL\n  ,b TEXT(10) NULL\n  ,a TEXT(10) NULL\n  \
             ,c1 TEXT(10) NULL\n  ,x BOOLEAN NULL\n)"
        );
        assert!(!sql("t_e").contains("T_Type"));
        // A mandatory attribute of a class that has no table is null for the objects of the class above it, but not one of an abstract class.
        let (other, _) = import(
            "CLASS A (ABSTRACT) = a : MANDATORY TEXT; END A; CLASS B EXTENDS A = END B; CLASS C EXTENDS B = x : MANDATORY TEXT; END C;",
        )
        .unwrap();
        let found = Db::new(other).unwrap().schema().unwrap();
        let t_b = found.iter().find(|(_, n, ..)| n == "t_b").map(|r| r.4.clone()).unwrap();
        assert!(t_b.ends_with(",a TEXT NOT NULL\n  ,x TEXT NULL\n)"), "{t_b}");
        let kinds: Vec<_> = rows(&bytes, "T_ILI2DB_TRAFO").into_iter().map(|r| format!("{:?}", r[2])).collect();
        assert_eq!(kinds.iter().filter(|k| k.contains("subClass")).count(), 1);
        assert_eq!(kinds.iter().filter(|k| k.contains("superClass")).count(), 2);
        let inheritance = rows(&bytes, "T_ILI2DB_INHERITANCE");
        assert!(inheritance.contains(&texts(&["M.T.C", "M.T.B"])) && inheritance.contains(&texts(&["M.T.A", ""])));
        let props = rows(&bytes, "T_ILI2DB_COLUMN_PROP");
        let types = texts(&["t_b", "", "T_Type", &tag("types"), r#"["t_b","t_c","t_d"]"#]);
        assert!(props.contains(&types), "{props:?}");
        // The column of a class without a table says which one; a boolean has a row of its domain for each table that has it.
        assert!(props.contains(&texts(&["t_b", "t_c", "c1", &tag("typeKind"), "TEXT"])));
        assert!(props.contains(&texts(&["t_b", "t_d", "x", &tag("enumDomain"), "INTERLIS.BOOLEAN"])));
        // Two columns of one name across sibling subclasses are numbered, and the attribute of each class says which.
        let (siblings, _) =
            import("CLASS A = END A; CLASS B EXTENDS A = x : TEXT*10; END B; CLASS C EXTENDS A = x : TEXT*10; END C;").unwrap();
        let sibling_attrs = rows(&siblings, "T_ILI2DB_ATTRNAME");
        assert!(sibling_attrs.contains(&texts(&["M.T.B.x", "x", "t_a", ""])), "{sibling_attrs:?}");
        assert!(sibling_attrs.contains(&texts(&["M.T.C.x", "x1", "t_a", ""])), "{sibling_attrs:?}");
        // The table of an enumeration that repeats the name of a class without a table gets the model and the topic before it.
        let (named, _) = import("CLASS R = END R; CLASS a_b EXTENDS R = END a_b; CLASS a = b : (u, v); END a;").unwrap();
        let tables: Vec<_> = Db::new(named).unwrap().schema().unwrap().into_iter().filter(|(k, ..)| k == "table").map(|r| r.1).collect();
        assert!(tables.contains(&"mt_a_b".to_string()) && !tables.contains(&"t_a_b".to_string()), "{tables:?}");
        // A table of a class that is not in a hierarchy keeps a `T_Type` attribute.
        assert!(import("CLASS C = T_Type : TEXT; END C;").is_ok());
        // An abstract class inherited by two tables writes the table of its inline enumeration once.
        let (shared_enum, _) =
            import("CLASS A (ABSTRACT) = e : (u, v); END A; CLASS B EXTENDS A = END B; CLASS C EXTENDS A = END C;").unwrap();
        let enum_tables: Vec<_> =
            Db::new(shared_enum).unwrap().schema().unwrap().into_iter().filter(|(k, n, ..)| k == "table" && n == "t_a_e").collect();
        assert_eq!(enum_tables.len(), 1);
        // INTERLIS attribute names are case-sensitive: `x` and `X` are distinct attributes and get numbered columns.
        let (cased, _) = import("CLASS A = x : TEXT*10; END A; CLASS B EXTENDS A = X : TEXT*10; END B;").unwrap();
        let cased_attrs = rows(&cased, "T_ILI2DB_ATTRNAME");
        assert!(cased_attrs.contains(&texts(&["M.T.A.x", "x", "t_a", ""])), "{cased_attrs:?}");
        assert!(cased_attrs.contains(&texts(&["M.T.B.X", "x1", "t_a", ""])), "{cased_attrs:?}");
        let attributes = rows(&bytes, "T_ILI2DB_ATTRNAME");
        assert!(attributes.contains(&texts(&["M.T.A.a", "a", "t_b", ""])), "{attributes:?}");
    }

    #[test]
    fn ili2db_refuses_the_hierarchies_it_does_not_write() {
        for (topic, why) in [
            // `ili2gpkg` leaves the columns of the base class out of `D`.
            (
                "CLASS B = b : TEXT; END B; CLASS C (ABSTRACT) EXTENDS B = c1 : TEXT; END C; CLASS D EXTENDS C = d : TEXT; END D;",
                "extends a concrete one",
            ),
            ("CLASS A (ABSTRACT) = a : TEXT; END A;", "no concrete class extends"),
            ("CLASS B EXTENDS Z = b : TEXT; END B;", "outside its topic"),
            ("CLASS A = x : TEXT; END A; CLASS B EXTENDS A = x : TEXT; END B;", "extends another"),
            ("CLASS A = x : TEXT; END A; CLASS B EXTENDS A = T_Type : TEXT; END B;", "would be changed"),
            (
                "CLASS A = x (TRANSIENT) : TEXT := \"a\"; END A; CLASS B EXTENDS A = x (EXTENDED, TRANSIENT) : TEXT := \"b\"; END B;",
                "extends another",
            ),
            ("CLASS C = x (EXTENDED, TRANSIENT) : TEXT := \"a\"; END C;", "extends another"),
            ("CLASS C = x (TRANSIENT) : MANDATORY; END C;", "extends another"),
            ("CLASS A (ABSTRACT) EXTENDS A = a : TEXT; END A; CLASS B = b : TEXT; END B;", "inheritance cycle"),
            ("CLASS A EXTENDS B = a : TEXT; END A; CLASS B EXTENDS A = b : TEXT; END B; CLASS D = d : TEXT; END D;", "inheritance cycle"),
        ] {
            let e = import(topic).err().unwrap().to_string();
            assert!(e.contains(why), "{topic}: {e}");
        }
    }

    /// `OID AS INTERLIS.UUIDOID` in a topic: `T_Ili_Tid TEXT(36)` after `T_basket` in the tables of its classes and structures.
    #[test]
    fn ili2db_topic_uuid_oid_adds_t_ili_tid() {
        let bytes = import("OID AS INTERLIS.UUIDOID; STRUCTURE S = s : TEXT*3; END S; CLASS C = x : TEXT*5; y : S; END C;").unwrap().0;
        let schema = Db::new(bytes.clone()).unwrap().schema().unwrap();
        let sql = |name: &str| schema.iter().find(|r| r.1 == name).map(|r| r.4.clone()).unwrap();
        assert!(sql("t_c").contains("DEFERRABLE INITIALLY DEFERRED\n  ,T_Ili_Tid TEXT(36) NULL\n  ,x TEXT(5) NULL"), "{}", sql("t_c"));
        assert!(sql("t_s").contains(",T_Ili_Tid TEXT(36) NULL\n  ,T_Seq INTEGER NULL"), "{}", sql("t_s"));
        let props = rows(&bytes, "T_ILI2DB_COLUMN_PROP");
        let tag = |t: &str| {
            props.iter().filter(|r| r[..3] == texts(&[t, "", "T_Ili_Tid"])[..] && r[4] == Value::Text("INTERLIS.UUIDOID".into())).count()
        };
        assert_eq!((tag("t_c"), tag("t_s")), (1, 1));
    }

    /// `DEPENDS ON` and `TOPIC EXTENDS` a topic of another model write all its tables (`ili2gpkg`, K56 and K58).
    #[test]
    fn ili2db_writes_the_whole_topic_a_topic_depends_on_or_extends() {
        let lib = (
            "Lib.ili".to_string(),
            b"INTERLIS 2.3; MODEL Lib (en) AT \"u\" VERSION \"1\" = TOPIC LT (ABSTRACT) = DOMAIN Tipo = (a, b); \
              CLASS One = a : TEXT*5; END One; CLASS Two = b : TEXT*5; END Two; END LT; END Lib."
                .to_vec(),
        );
        let xtf = r#"<TRANSFER xmlns="http://www.interlis.ch/INTERLIS2.3"><HEADERSECTION VERSION="2.3" SENDER="s"><MODELS><MODEL NAME="M" VERSION="1" URI="u"/></MODELS></HEADERSECTION><DATASECTION><M.T BID="b"/></DATASECTION></TRANSFER>"#;
        for topic in ["TOPIC T = DEPENDS ON Lib.LT;", "TOPIC T EXTENDS Lib.LT ="] {
            let ili = format!(
                "INTERLIS 2.3; MODEL M (en) AT \"u\" VERSION \"1\" = IMPORTS Lib; {topic} CLASS C = c : TEXT*5; END C; END T; END M."
            );
            let bytes = import_interlis_ili2db_bytes(xtf.as_bytes(), None, &[("M.ili".into(), ili.into_bytes()), lib.clone()]).unwrap().0;
            let names: Vec<String> = Db::new(bytes).unwrap().schema().unwrap().into_iter().map(|r| r.1).collect();
            for table in ["t_c", "lt_one", "lt_two", "lt_tipo"] {
                assert!(names.iter().any(|n| n == table), "{topic}: {table} in {names:?}");
            }
        }

        // Model-level structures used by classes in a depended-on or extended imported topic get their table and FK column.
        let lib_struct = (
            "Lib.ili".to_string(),
            b"INTERLIS 2.3; MODEL Lib (en) AT \"u\" VERSION \"1\" = STRUCTURE S = x : TEXT*5; END S; \
              TOPIC LT = CLASS One = s : BAG OF S; END One; END LT; END Lib."
                .to_vec(),
        );
        for topic in ["TOPIC T = DEPENDS ON Lib.LT;", "TOPIC T EXTENDS Lib.LT ="] {
            let ili = format!(
                "INTERLIS 2.3; MODEL M (en) AT \"u\" VERSION \"1\" = IMPORTS Lib; {topic} CLASS C = c : TEXT*5; END C; END T; END M."
            );
            let bytes =
                import_interlis_ili2db_bytes(xtf.as_bytes(), None, &[("M.ili".into(), ili.into_bytes()), lib_struct.clone()]).unwrap().0;
            let schema = Db::new(bytes).unwrap().schema().unwrap();
            let sql = |name: &str| schema.iter().find(|r| r.1 == name).map(|r| r.4.clone());
            let s_sql = sql("s").unwrap();
            assert!(s_sql.contains("lt_one_s INTEGER NULL") && s_sql.contains("REFERENCES lt_one"), "{topic}: {s_sql}");
            assert!(!sql("lt_one").unwrap().contains("s "), "{topic}: {}", sql("lt_one").unwrap());
        }

        // A class in a depended-on or extended imported topic using a structure of a third model: the structure has the column that
        // refers to the class, as in K1 of the probe (`ili2gpkg` 5.3.1).
        let third = (
            "Third.ili".to_string(),
            b"INTERLIS 2.3; MODEL Third (en) AT \"u\" VERSION \"1\" = STRUCTURE S = x : TEXT*5; END S; END Third.".to_vec(),
        );
        let lib_third = (
            "Lib.ili".to_string(),
            b"INTERLIS 2.3; MODEL Lib (en) AT \"u\" VERSION \"1\" = IMPORTS Third; \
              TOPIC LT = CLASS One = s : BAG OF Third.S; END One; END LT; END Lib."
                .to_vec(),
        );
        let m_third = (
            "M.ili".to_string(),
            b"INTERLIS 2.3; MODEL M (en) AT \"u\" VERSION \"1\" = IMPORTS Lib; TOPIC T EXTENDS Lib.LT = \
              CLASS C = c : TEXT*5; END C; END T; END M."
                .to_vec(),
        );
        let bytes = import_interlis_ili2db_bytes(xtf.as_bytes(), None, &[m_third, lib_third, third]).unwrap().0;
        let schema = Db::new(bytes).unwrap().schema().unwrap();
        let s_sql = schema.iter().find(|r| r.1 == "s").map(|r| r.4.clone()).unwrap();
        assert!(s_sql.ends_with("\n  ,x TEXT(5) NULL\n  ,lt_one_s INTEGER NULL CONSTRAINT s_lt_one_s_fkey REFERENCES lt_one DEFERRABLE INITIALLY DEFERRED\n)"), "{s_sql}");

        // A depended-on or extended topic from an unimported model, or with a missing topic name, is refused.
        for ili in [
            "INTERLIS 2.3; MODEL M (en) AT \"u\" VERSION \"1\" = TOPIC T = DEPENDS ON Lib.LT; CLASS C = c : TEXT*5; END C; END T; END M.",
            "INTERLIS 2.3; MODEL M (en) AT \"u\" VERSION \"1\" = TOPIC T EXTENDS Lib.LT = CLASS C = c : TEXT*5; END C; END T; END M.",
            "INTERLIS 2.3; MODEL M (en) AT \"u\" VERSION \"1\" = IMPORTS Lib; TOPIC T EXTENDS Lib.Missing = CLASS C = c : TEXT*5; END C; END T; END M.",
            "INTERLIS 2.3; MODEL M (en) AT \"u\" VERSION \"1\" = IMPORTS Lib; TOPIC T = DEPENDS ON Lib.Missing; CLASS C = c : TEXT*5; END C; END T; END M.",
        ] {
            let e = import_interlis_ili2db_bytes(xtf.as_bytes(), None, &[("M.ili".into(), ili.as_bytes().to_vec()), lib.clone()])
                .unwrap_err()
                .to_string();
            assert!(e.contains("does not import") || e.contains("was not found"), "{ili}: {e}");
        }

        // Extending a topic of another main model in the same transfer is refused.
        let xtf_two = r#"<TRANSFER xmlns="http://www.interlis.ch/INTERLIS2.3"><HEADERSECTION VERSION="2.3" SENDER="s"><MODELS><MODEL NAME="M" VERSION="1" URI="u"/><MODEL NAME="B" VERSION="1" URI="u"/></MODELS></HEADERSECTION><DATASECTION><M.T BID="b"/></DATASECTION></TRANSFER>"#;
        let m_ext_b = (
            "M.ili".to_string(),
            b"INTERLIS 2.3; MODEL M (en) AT \"u\" VERSION \"1\" = IMPORTS B; TOPIC T EXTENDS B.U = CLASS C = c : TEXT*5; END C; END T; END M.".to_vec(),
        );
        let b_main = (
            "B.ili".to_string(),
            b"INTERLIS 2.3; MODEL B (en) AT \"u\" VERSION \"1\" = TOPIC U = CLASS D = d : TEXT*5; END D; END U; END B.".to_vec(),
        );
        let e = import_interlis_ili2db_bytes(xtf_two.as_bytes(), None, &[m_ext_b, b_main]).unwrap_err().to_string();
        assert!(e.contains("topic inheritance"), "{e}");

        // A depended-on or extended imported topic with an association to another topic is refused (its role has no table yet).
        let lib_assoc = (
            "Lib.ili".to_string(),
            b"INTERLIS 2.3; MODEL Lib (en) AT \"u\" VERSION \"1\" = \
              TOPIC Other = CLASS X = x : TEXT*5; END X; CLASS Y = y : TEXT*5; END Y; END Other; \
              TOPIC LT = DEPENDS ON Other; CLASS One = a : TEXT*5; END One; \
              ASSOCIATION R = x (EXTERNAL) -- {0..*} Other.X; y (EXTERNAL) -- {0..*} Other.Y; END R; END LT; END Lib."
                .to_vec(),
        );
        let m_assoc = (
            "M.ili".to_string(),
            b"INTERLIS 2.3; MODEL M (en) AT \"u\" VERSION \"1\" = IMPORTS Lib; TOPIC T = DEPENDS ON Lib.LT; CLASS C = c : TEXT*5; END C; END T; END M.".to_vec(),
        );
        let e = import_interlis_ili2db_bytes(xtf.as_bytes(), None, &[m_assoc, lib_assoc]).unwrap_err().to_string();
        assert!(e.contains("not supported yet") && e.contains("Other.X"), "{e}");

        // Transitive topic inheritance in an imported model is refused instead of omitting the root topic.
        let root = (
            "Root.ili".to_string(),
            b"INTERLIS 2.3; MODEL Root (en) AT \"u\" VERSION \"1\" = TOPIC BT = CLASS R = r : TEXT*5; END R; END BT; END Root.".to_vec(),
        );
        let lib_chain = (
            "Lib.ili".to_string(),
            b"INTERLIS 2.3; MODEL Lib (en) AT \"u\" VERSION \"1\" = IMPORTS Root; TOPIC LT EXTENDS Root.BT = CLASS One = a : TEXT*5; END One; END LT; END Lib.".to_vec(),
        );
        let m_chain = (
            "M.ili".to_string(),
            b"INTERLIS 2.3; MODEL M (en) AT \"u\" VERSION \"1\" = IMPORTS Lib; TOPIC T EXTENDS Lib.LT = CLASS C = c : TEXT*5; END C; END T; END M.".to_vec(),
        );
        let e = import_interlis_ili2db_bytes(xtf.as_bytes(), None, &[m_chain, lib_chain, root]).unwrap_err().to_string();
        assert!(e.contains("topic inheritance"), "{e}");
    }

    /// A class that extends an abstract class of another model has the columns of the abstract classes above it (`ili2gpkg`, K60, K62).
    #[test]
    fn ili2db_writes_a_class_that_extends_an_abstract_class_of_another_model() {
        let lib = (
            "Lib.ili".to_string(),
            b"INTERLIS 2.3; MODEL Lib (en) AT \"u\" VERSION \"1\" = TOPIC LT (ABSTRACT) = \
              CLASS A0 (ABSTRACT) = a0 : TEXT*5; END A0; CLASS A1 (ABSTRACT) EXTENDS A0 = a1 : TEXT*5; END A1; \
              CLASS Z = z : TEXT*5; END Z; END LT; END Lib."
                .to_vec(),
        );
        let xtf = r#"<TRANSFER xmlns="http://www.interlis.ch/INTERLIS2.3"><HEADERSECTION VERSION="2.3" SENDER="s"><MODELS><MODEL NAME="M" VERSION="1" URI="u"/></MODELS></HEADERSECTION><DATASECTION><M.T BID="b"/></DATASECTION></TRANSFER>"#;
        let main = |body: &str| {
            let ili = format!("INTERLIS 2.3; MODEL M (en) AT \"u\" VERSION \"1\" = IMPORTS Lib; TOPIC T = {body} END T; END M.");
            import_interlis_ili2db_bytes(xtf.as_bytes(), None, &[("M.ili".into(), ili.into_bytes()), lib.clone()]).map(|r| r.0)
        };
        let bytes = main("CLASS B EXTENDS Lib.LT.A1 = bx : TEXT*5; END B; CLASS C EXTENDS Lib.LT.A0 = cx : TEXT*5; END C;").unwrap();
        let schema = Db::new(bytes.clone()).unwrap().schema().unwrap();
        let sql = |name: &str| schema.iter().find(|r| r.1 == name).map(|r| r.4.clone());
        assert!(sql("t_b").unwrap().ends_with(",bx TEXT(5) NULL\n  ,a1 TEXT(5) NULL\n  ,a0 TEXT(5) NULL\n)"), "{:?}", sql("t_b"));
        assert!(sql("t_c").unwrap().ends_with(",cx TEXT(5) NULL\n  ,a0 TEXT(5) NULL\n)"), "{:?}", sql("t_c"));
        assert!(sql("lt_a0").is_none() && sql("lt_a1").is_none() && sql("lt_z").is_none());
        let names = rows(&bytes, "T_ILI2DB_INHERITANCE");
        for (class, base) in [("M.T.B", Some("Lib.LT.A1")), ("Lib.LT.A1", Some("Lib.LT.A0")), ("Lib.LT.A0", None)] {
            let row = vec![Value::Text(class.into()), base.map_or(Value::Null, |b| Value::Text(b.into()))];
            assert!(names.contains(&row), "{class}: {names:?}");
        }
        // The topic depended on is written whole, abstract classes included, once.
        let bytes = main("DEPENDS ON Lib.LT; CLASS B EXTENDS Lib.LT.A1 = b : TEXT*5; END B;").unwrap();
        let names = rows(&bytes, "T_ILI2DB_CLASSNAME");
        assert_eq!(names.iter().filter(|r| r[0] == Value::Text("Lib.LT.A0".into())).count(), 1, "{names:?}");
        assert!(Db::new(bytes).unwrap().schema().unwrap().iter().any(|r| r.1 == "lt_z"));
        // A concrete base that has classes under it, and an abstract class that extends one of another model, are refused.
        let body = "CLASS B EXTENDS Lib.LT.Z = b : TEXT*5; END B; CLASS E (ABSTRACT) EXTENDS Lib.LT.A1 = e : TEXT*5; END E;";
        let e = main(body).unwrap_err().to_string();
        assert!(e.contains("not supported yet"), "{body}: {e}");
        // The name of an abstract class of another model is taken: the class of the topic that has the same one gets the name of the model before it.
        let same = "CLASS A1 EXTENDS Lib.LT.A1 = bx : TEXT*5; END A1;";
        let ili = format!("INTERLIS 2.3; MODEL M (en) AT \"u\" VERSION \"1\" = IMPORTS Lib; TOPIC LT = {same} END LT; END M.");
        let xtf = xtf.replace("M.T BID", "M.LT BID");
        let (bytes, _) = import_interlis_ili2db_bytes(xtf.as_bytes(), None, &[("M.ili".into(), ili.into_bytes()), lib.clone()]).unwrap();
        assert!(Db::new(bytes).unwrap().schema().unwrap().iter().any(|r| r.1 == "mlt_a1"));
        // A chain whose last class extends one that is not given, and an association on an abstract ancestor, would lose what they hold.
        for libs in [
            "CLASS A0 (ABSTRACT) EXTENDS INTERLIS.METAOBJECT = a0 : TEXT*5; END A0;",
            "CLASS A0 (ABSTRACT) = a0 : TEXT*5; END A0; CLASS Z = END Z; ASSOCIATION R = p -- {0..1} Z; c -- {0..*} A0; END R;",
        ] {
            let lib = (
                "Lib.ili".to_string(),
                format!("INTERLIS 2.3; MODEL Lib (en) AT \"u\" VERSION \"1\" = TOPIC LT (ABSTRACT) = {libs} END LT; END Lib.").into_bytes(),
            );
            let ili = "INTERLIS 2.3; MODEL M (en) AT \"u\" VERSION \"1\" = IMPORTS Lib; TOPIC T = CLASS B EXTENDS Lib.LT.A0 = b : TEXT*5; END B; END T; END M.";
            let e = import_interlis_ili2db_bytes(xtf.as_bytes(), None, &[("M.ili".into(), ili.as_bytes().to_vec()), lib])
                .unwrap_err()
                .to_string();
            assert!(e.contains("not supported yet"), "{libs}: {e}");
        }
    }

    /// The structures that an abstract class of another model uses get a column for each class that has its attributes (`ili2gpkg`, K70, K72, K73).
    #[test]
    fn ili2db_writes_the_structures_of_an_abstract_class_of_another_model() {
        let xtf = r#"<TRANSFER xmlns="http://www.interlis.ch/INTERLIS2.3"><HEADERSECTION VERSION="2.3" SENDER="s"><MODELS><MODEL NAME="M" VERSION="1" URI="u"/></MODELS></HEADERSECTION><DATASECTION><M.T BID="b"/></DATASECTION></TRANSFER>"#;
        let import = |lib_topic: &str| {
            let lib = format!("INTERLIS 2.3; MODEL Lib (en) AT \"u\" VERSION \"1\" = TOPIC LT (ABSTRACT) = {lib_topic} END LT; END Lib.");
            let ili = "INTERLIS 2.3; MODEL M (en) AT \"u\" VERSION \"1\" = IMPORTS Lib; TOPIC T = \
                       CLASS B EXTENDS Lib.LT.A0 = bx : TEXT*5; END B; CLASS C EXTENDS Lib.LT.A0 = cx : TEXT*5; END C; END T; END M.";
            let files = [("M.ili".into(), ili.as_bytes().to_vec()), ("Lib.ili".into(), lib.into_bytes())];
            import_interlis_ili2db_bytes(xtf.as_bytes(), None, &files).map(|r| r.0)
        };
        let bytes = import(
            "STRUCTURE S = s : TEXT*5; END S; CLASS A0 (ABSTRACT) = a0 : TEXT*5; x : S; y : BAG {0..*} OF S; z : LIST {0..*} OF S; END A0;",
        )
        .unwrap();
        let schema = Db::new(bytes.clone()).unwrap().schema().unwrap();
        let sql = |name: &str| schema.iter().find(|r| r.1 == name).map(|r| r.4.clone());
        assert!(sql("lt_a0").is_none() && sql("t_b").is_some() && sql("t_c").is_some());
        let structure = sql("lt_s").unwrap();
        for column in ["t_b_x", "t_c_x", "t_b_y", "t_c_y", "t_b_z", "t_c_z"] {
            assert!(structure.contains(&format!(",{column} INTEGER NULL")), "{column}: {structure}");
        }
        assert!(
            !sql("t_b").unwrap().contains(",x ") && !sql("t_b").unwrap().contains(",y ") && !sql("t_b").unwrap().contains(",z "),
            "{:?}",
            sql("t_b")
        );
        let attributes = rows(&bytes, "T_ILI2DB_ATTRNAME");
        let row = |ili: &str, column: &str, owner: &str, target: &str| [ili, column, owner, target].map(|v| Value::Text(v.into())).to_vec();
        assert!(attributes.contains(&row("Lib.LT.A0.x", "t_c_x", "lt_s", "t_c")), "{attributes:?}");
        assert!(attributes.contains(&row("Lib.LT.A0.z", "t_b_z", "lt_s", "t_b")), "{attributes:?}");
        let inheritance = rows(&bytes, "T_ILI2DB_INHERITANCE");
        assert!(inheritance.contains(&vec![Value::Text("Lib.LT.S".into()), Value::Null]), "{inheritance:?}");
        // A structure that another one extends, and that is not used, would be written too: refused.
        let e =
            import("STRUCTURE S = s : TEXT*5; END S; STRUCTURE S2 EXTENDS S = t : TEXT*5; END S2; CLASS A0 (ABSTRACT) = x : S; END A0;")
                .unwrap_err()
                .to_string();
        assert!(e.contains("not supported yet"), "{e}");
        // A subclass of a used structure that is used by a later extending class is accepted regardless of declaration order.
        let lib = "INTERLIS 2.3; MODEL Lib (en) AT \"u\" VERSION \"1\" = TOPIC LT (ABSTRACT) = \
                   STRUCTURE S = s : TEXT*5; END S; STRUCTURE S2 EXTENDS S = t : TEXT*5; END S2; \
                   CLASS A0 (ABSTRACT) = x : S; END A0; CLASS A1 (ABSTRACT) EXTENDS A0 = y : S2; END A1; END LT; END Lib.";
        let ili = "INTERLIS 2.3; MODEL M (en) AT \"u\" VERSION \"1\" = IMPORTS Lib; TOPIC T = \
                   CLASS B EXTENDS Lib.LT.A0 = bx : TEXT*5; END B; CLASS C EXTENDS Lib.LT.A1 = cx : TEXT*5; END C; END T; END M.";
        let (bytes, _) = import_interlis_ili2db_bytes(
            xtf.as_bytes(),
            None,
            &[("M.ili".into(), ili.as_bytes().to_vec()), ("Lib.ili".into(), lib.as_bytes().to_vec())],
        )
        .unwrap();
        let schema = Db::new(bytes).unwrap().schema().unwrap();
        let structure = schema.iter().find(|r| r.1 == "lt_s").map(|r| r.4.clone()).unwrap();
        for column in ["t_b_x", "t_c_x", "t_c_y"] {
            assert!(structure.contains(&format!(",{column} INTEGER NULL")), "{column}: {structure}");
        }
        // A model-level structure held by a topic structure does not retain an unrelated same-named class in that topic.
        let lib = "INTERLIS 2.3; MODEL Lib (en) AT \"u\" VERSION \"1\" = STRUCTURE Leaf = v : TEXT*5; END Leaf; \
                   TOPIC LT (ABSTRACT) = CLASS Leaf = u : TEXT*5; END Leaf; \
                   STRUCTURE S = leaf : Lib.Leaf; END S; CLASS A0 (ABSTRACT) = x : S; END A0; END LT; END Lib.";
        let ili = "INTERLIS 2.3; MODEL M (en) AT \"u\" VERSION \"1\" = IMPORTS Lib; TOPIC T = \
                   CLASS B EXTENDS Lib.LT.A0 = bx : TEXT*5; END B; END T; END M.";
        let (bytes, _) = import_interlis_ili2db_bytes(
            xtf.as_bytes(),
            None,
            &[("M.ili".into(), ili.as_bytes().to_vec()), ("Lib.ili".into(), lib.as_bytes().to_vec())],
        )
        .unwrap();
        let schema = Db::new(bytes).unwrap().schema().unwrap();
        assert!(schema.iter().any(|r| r.1 == "leaf") && schema.iter().any(|r| r.1 == "lt_s"));
        assert!(!schema.iter().any(|r| r.1 == "lt_leaf"), "{schema:?}");
        // A structure from a model that the abstract class's model does not import is refused.
        let other = "INTERLIS 2.3; MODEL Other (en) AT \"u\" VERSION \"1\" = TOPIC OT (ABSTRACT) = STRUCTURE OS = s : TEXT*5; END OS; END OT; END Other.";
        let lib = "INTERLIS 2.3; MODEL Lib (en) AT \"u\" VERSION \"1\" = TOPIC LT (ABSTRACT) = CLASS A0 (ABSTRACT) = x : Other.OT.OS; END A0; END LT; END Lib.";
        let e = import_interlis_ili2db_bytes(
            xtf.as_bytes(),
            None,
            &[
                ("M.ili".into(), ili.as_bytes().to_vec()),
                ("Lib.ili".into(), lib.as_bytes().to_vec()),
                ("Other.ili".into(), other.as_bytes().to_vec()),
            ],
        )
        .unwrap_err()
        .to_string();
        assert!(e.contains("not supported yet"), "{e}");
    }

    #[test]
    fn ili2db_refuses_what_it_does_not_write() {
        for topic in [
            "CLASS C = T_Basket : TEXT; END C;",
            "CLASS C (ABSTRACT) = x : TEXT; END C;",
            "BASKET OID AS INTERLIS.UUIDOID; CLASS C = x : TEXT; END C;",
            "OID AS INTERLIS.STANDARDOID; CLASS C = x : TEXT; END C;",
        ] {
            let e = import(topic).err().unwrap().to_string();
            assert!(e.contains("not supported yet"), "{topic}: {e}");
        }
        for (attribute, why) in [
            ("x (EXTENDED) : TEXT", "extends another"),
            ("x : INTERLIS.GregorianYear", "domain or a structure"),
            ("x : ALL OF D", "not text, a number"),
        ] {
            let e = import(&format!("CLASS C = {attribute}; END C;")).err().unwrap().to_string();
            assert!(e.contains(why), "{attribute}: {e}");
        }
        // `ili2gpkg` declares the same tables with or without these.
        let layout = |bytes: Vec<u8>| {
            let columns = ["T_ILI2DB_ATTRNAME", "T_ILI2DB_COLUMN_PROP", "T_ILI2DB_TABLE_PROP"].map(|t| rows(&bytes, t));
            let schema = Db::new(bytes).unwrap().schema().unwrap();
            (schema.into_iter().map(|r| (r.1, r.4)).collect::<Vec<_>>(), columns)
        };
        let plain = layout(import("CLASS C = x : TEXT; END C;").unwrap().0);
        for topic in [
            "CLASS C = NO OID; x : TEXT; END C;",
            "CLASS C = x : TEXT; MANDATORY CONSTRAINT DEFINED(x); CONSTRAINT >= 90% DEFINED(x); END C;",
            "CLASS C = x : TEXT; UNIQUE x; SET CONSTRAINT INTERLIS.objectCount(ALL) >= 0; END C;",
            "CLASS C = x : TEXT; EXISTENCE CONSTRAINT x REQUIRED IN M.T.C : x; END C;",
            "CLASS C = x : TEXT; END C; CONSTRAINTS OF C = MANDATORY CONSTRAINT DEFINED(x); END;",
        ] {
            assert_eq!(layout(import(topic).unwrap().0), plain, "{topic}");
        }
        // A `TRANSIENT` attribute has no column.
        let (bytes, _) = import("CLASS C = x : TEXT; t (TRANSIENT) : TEXT := x; END C;").unwrap();
        let schema = Db::new(bytes).unwrap().schema().unwrap();
        let table = schema.iter().find(|(_, n, ..)| n == "t_c").map(|r| r.4.clone()).unwrap();
        assert!(table.ends_with("\n  ,x TEXT NULL\n)"), "{table}");
        // Reserved GeoPackage metadata table name.
        let reserved_gpkg =
            b"INTERLIS 2.3; MODEL M (en) AT \"u\" VERSION \"1\" = TOPIC Gpkg = CLASS Contents = END Contents; END Gpkg; END M.";
        let e = import_interlis_ili2db_bytes(EMPTY.as_bytes(), None, &[("m.ili".into(), reserved_gpkg.to_vec())]).err().unwrap();
        assert!(e.to_string().contains("reserved"), "{e}");
        let system = import("CLASS ILI2DB_BASKET = END ILI2DB_BASKET;").err().unwrap().to_string();
        assert!(system.contains("reserved"), "{system}");
        // VIEW TOPIC is rejected rather than silently dropping views.
        let view_topic = b"INTERLIS 2.3; MODEL M (en) AT \"u\" VERSION \"1\" = TOPIC T = CLASS C = x : TEXT; END C; END T; VIEW TOPIC Vt = VIEW V PROJECTION OF T.C; = ALL OF C; END V; END Vt; END M.";
        let e = import_interlis_ili2db_bytes(EMPTY.as_bytes(), None, &[("m.ili".into(), view_topic.to_vec())]).err().unwrap();
        assert!(e.to_string().contains("VIEW TOPIC"), "{e}");
        // Index name colliding with another class's table name or an enumeration table name.
        let index_collision = import("CLASS C = END C; CLASS C_t_basket_idx = END C_t_basket_idx;").err().unwrap();
        assert!(index_collision.to_string().contains("collides"), "{index_collision}");
        let enum_index_collision = import("CLASS C = T_basket_idx : (a, b); END C;").err().unwrap();
        assert!(enum_index_collision.to_string().contains("collides"), "{enum_index_collision}");
        let ili = b"INTERLIS 2.3; MODEL M (en) AT \"u\" VERSION \"1\" = TOPIC T = CLASS C = END C; END T; END M.";
        let with_object = EMPTY.replace(r#"<M.T BID="b"/>"#, r#"<M.T BID="b"><M.T.C TID="1"/></M.T>"#);
        let e = import_interlis_ili2db_bytes(with_object.as_bytes(), None, &[("m.ili".into(), ili.to_vec())]).err().unwrap();
        assert!(e.to_string().contains("objects"), "{e}");
    }

    fn import_with_geometry(topic: &str, epsg: Option<u32>) -> Result<Vec<u8>> {
        let ili = format!(
            "INTERLIS 2.3; MODEL M (en) AT \"u\" VERSION \"1\" = DOMAIN Plano = COORD 2460000.000 .. 2870000.000 [INTERLIS.m], \
             1045000.000 .. 1310000.000 [INTERLIS.m], ROTATION 2 -> 1; TOPIC T = {topic} END T; END M."
        );
        Ok(import_interlis_ili2db_bytes(EMPTY.as_bytes(), epsg, &[("m.ili".into(), ili.into_bytes())])?.0)
    }

    #[test]
    fn ili2db_writes_the_first_geometry_in_the_table_and_a_table_for_each_other_as_ili2gpkg() {
        let line = "POLYLINE WITH (STRAIGHTS, ARCS) VERTEX Plano";
        let surface = "SURFACE WITH (STRAIGHTS) VERTEX Plano WITHOUT OVERLAPS > 0.001";
        let bytes =
            import_with_geometry(&format!("CLASS C = a : MANDATORY Plano; b : MANDATORY {surface}; c : {line}; END C;"), Some(9377))
                .unwrap();
        // The domain of a coordinate has no table of values, and the column of the first geometry is in the table of the class.
        assert!(rows(&bytes, "T_ILI2DB_CLASSNAME").iter().all(|r| r[0] != Value::Text("M.Plano".into())));
        assert!(statement(&bytes, "t_c").contains(",a POINT NOT NULL"));
        // The others have a table of their own, whose key refers to the table of the class; a reserved name gets an `a`.
        assert_eq!(
            statement(&bytes, "t_c_b"),
            "CREATE TABLE t_c_b (\n  T_Id INTEGER NOT NULL PRIMARY KEY CONSTRAINT t_c_b_T_Id_fkey REFERENCES t_c DEFERRABLE INITIALLY DEFERRED\n  \
             ,T_basket INTEGER NOT NULL CONSTRAINT t_c_b_T_basket_fkey REFERENCES T_ILI2DB_BASKET DEFERRABLE INITIALLY DEFERRED\n  \
             ,b CURVEPOLYGON NOT NULL\n)"
        );
        assert!(statement(&bytes, "t_c_c").ends_with(",ac COMPOUNDCURVE NULL\n)"));
        assert_eq!(statement(&bytes, "t_c_b_t_basket_idx"), "CREATE INDEX t_c_b_t_basket_idx ON t_c_b ( t_basket )");
        let geometry = |table: &str, column: &str, kind: &str| {
            vec![
                Value::Text(table.into()),
                Value::Text(column.into()),
                Value::Text(kind.into()),
                Value::Int(9377),
                Value::Int(0),
                Value::Int(0),
            ]
        };
        let mut found = rows(&bytes, "gpkg_geometry_columns");
        found.sort_by_key(|r| format!("{:?}", r[0]));
        assert_eq!(
            found,
            [geometry("t_c", "a", "POINT"), geometry("t_c_b", "b", "CURVEPOLYGON"), geometry("t_c_c", "ac", "COMPOUNDCURVE")]
        );
        let contents = rows(&bytes, "gpkg_contents");
        let features = contents.iter().find(|r| r[0] == Value::Text("t_c_b".into())).unwrap();
        assert_eq!(features[1], Value::Text("features".into()));
        assert_eq!(
            features[5..],
            [Value::Real(2460000.0), Value::Real(1045000.0), Value::Real(2870000.0), Value::Real(1310000.0), Value::Int(9377)]
        );
        let tag = |t: &str| format!("ch.ehi.ili2db.{t}");
        let props = rows(&bytes, "T_ILI2DB_COLUMN_PROP");
        for (table, column, name, setting) in [
            ("t_c", "a", "typeKind", "COORD"),
            ("t_c", "a", "geomType", "POINT"),
            ("t_c", "a", "srid", "9377"),
            ("t_c", "a", "coordDimension", "2"),
            ("t_c", "a", "c1Min", "2460000.000"),
            ("t_c_b", "T_Id", "foreignKey", "t_c"),
            ("t_c_b", "b", "typeKind", "SURFACE"),
            ("t_c_c", "ac", "typeKind", "POLYLINE"),
        ] {
            let name = tag(name);
            assert!(props.contains(&texts(&[table, "", column, &name, setting])), "{table}.{column} {name}: {props:?}");
        }
        assert!(rows(&bytes, "T_ILI2DB_TRAFO").contains(&texts(&["M.T.C.b:9377(M.T.C)", &tag("secondaryTable"), "t_c_b"])));
        assert!(rows(&bytes, "T_ILI2DB_CLASSNAME").contains(&texts(&["M.T.C.b(M.T.C)", "t_c_b"])));
        assert!(rows(&bytes, "T_ILI2DB_SETTINGS").contains(&texts(&[&tag("defaultSrsCode"), "9377"])));
        // The table of a side geometry is no class of the model: it has no `tableKind`.
        assert!(rows(&bytes, "T_ILI2DB_TABLE_PROP").iter().all(|r| r[0] != Value::Text("t_c_b".into())));
    }

    #[test]
    fn ili2db_declares_three_axes_and_areas_as_ili2gpkg() {
        let ili = "INTERLIS 2.3; MODEL M (en) AT \"u\" VERSION \"1\" = DOMAIN Alto = COORD 0.000 .. 100.000, 0.000 .. 100.000, -5.000 .. 50.000; \
                   TOPIC T = CLASS C = g : AREA WITH (STRAIGHTS) VERTEX Alto WITHOUT OVERLAPS > 0.001; p : Alto; END C; END T; END M.";
        let bytes = import_interlis_ili2db_bytes(EMPTY.as_bytes(), Some(3116), &[("m.ili".into(), ili.as_bytes().to_vec())]).unwrap().0;
        let tag = |t: &str| format!("ch.ehi.ili2db.{t}");
        let props = rows(&bytes, "T_ILI2DB_COLUMN_PROP");
        for (table, column, name, setting) in
            [("t_c", "g", "typeKind", "AREA"), ("t_c_p", "p", "c3Min", "-5.000"), ("t_c_p", "p", "c3Max", "50.000")]
        {
            assert!(props.contains(&texts(&[table, "", column, &tag(name), setting])), "{table}.{column} {name}: {props:?}");
        }
        // Three axes: `z` is 1 in the GeoPackage tables, and the rest stays 2D.
        let found = rows(&bytes, "gpkg_geometry_columns");
        assert!(found.iter().any(|r| r[0] == Value::Text("t_c_p".into()) && r[3] == Value::Int(3116) && r[4] == Value::Int(1)));
        assert!(
            found.iter().any(|r| r[0] == Value::Text("t_c".into()) && r[2] == Value::Text("CURVEPOLYGON".into()) && r[4] == Value::Int(1))
        );
    }

    #[test]
    fn ili2db_needs_a_known_epsg_code_for_geometry_and_refuses_what_it_cannot_write() {
        let class = "CLASS C = g : Plano; END C;";
        assert!(import_with_geometry(class, None).unwrap_err().to_string().contains("EPSG"));
        // `ili2gpkg` knows the EPSG reference systems of the file and no other (including `NONE` row 0).
        assert!(import_with_geometry(class, Some(25832)).unwrap_err().to_string().contains("EPSG/25832"));
        assert!(import_with_geometry(class, Some(0)).unwrap_err().to_string().contains("EPSG/0"));
        // A coordinate with any unbounded axis (`NUMERIC`) has no complete box to write, even when other axes are bounded.
        for coord in ["COORD NUMERIC, NUMERIC", "COORD NUMERIC, 10.0 .. 20.0, 30.0 .. 40.0", "COORD 10.0 .. 20.0, 30.0 .. 40.0, NUMERIC"] {
            let ili = format!("INTERLIS 2.3; MODEL M (en) AT \"u\" VERSION \"1\" = TOPIC T = CLASS C = g : {coord}; END C; END T; END M.");
            let e = import_interlis_ili2db_bytes(EMPTY.as_bytes(), Some(9377), &[("m.ili".into(), ili.into_bytes())]).unwrap_err();
            assert!(e.to_string().contains("not supported yet"), "{coord}: {e}");
        }
        // The name of the table of a geometry that another table has: the layout of `ili2gpkg` has not been matched.
        let e = import_with_geometry("CLASS C = a : Plano; b : Plano; END C; CLASS C_B = n : TEXT*3; END C_B;", Some(9377)).unwrap_err();
        assert!(e.to_string().contains("collides"), "{e}");
    }

    #[test]
    fn ili2db_applies_mandatory_geometry_domains_local_shadowing_and_model_boundaries() {
        // A `MANDATORY` geometry domain (direct or inherited via `EXTENDS ... = MANDATORY;`) makes primary
        // and side columns `NOT NULL`, while merged subclasses stay `NULL`.
        let ili = "INTERLIS 2.3; MODEL M (en) AT \"u\" VERSION \"1\" = \
                   DOMAIN Pt = COORD 0.0 .. 10.0, 0.0 .. 10.0; \
                   DOMAIN RequiredPt EXTENDS Pt = MANDATORY; \
                   TOPIC T = CLASS A = a : RequiredPt; b : RequiredPt; END A; CLASS B EXTENDS A = c : RequiredPt; END B; END T; END M.";
        let bytes = import_interlis_ili2db_bytes(EMPTY.as_bytes(), Some(9377), &[("m.ili".into(), ili.as_bytes().to_vec())]).unwrap().0;
        assert!(statement(&bytes, "t_a").contains(",a POINT NOT NULL"), "{}", statement(&bytes, "t_a"));
        assert!(statement(&bytes, "t_a_b").contains(",b POINT NOT NULL"), "{}", statement(&bytes, "t_a_b"));
        assert!(statement(&bytes, "t_a_c").contains(",ac POINT NULL"), "{}", statement(&bytes, "t_a_c"));

        // A local domain (geometry or scalar) hides a predefined `INTERLIS` type of the same name when imported unqualified.
        let scalar_shadow = "INTERLIS 2.3; MODEL M (en) AT \"u\" VERSION \"1\" = IMPORTS UNQUALIFIED INTERLIS; \
                             DOMAIN XMLDate = TEXT*10; \
                             TOPIC T = CLASS C = p : XMLDate; d : INTERLIS.XMLDate; END C; END T; END M.";
        let catalog = Catalog::from_files(&[("m.ili".into(), scalar_shadow.as_bytes().to_vec())]).unwrap();
        let scope = Scope { model: &catalog.models[0], topic: Some(&catalog.models[0].topics[0]) };
        assert_eq!(catalog.kind(scope, &Type::Named("XMLDate".into())).unwrap(), ili::Kind::Text);
        assert_eq!(catalog.kind(scope, &Type::Named("INTERLIS.XMLDate".into())).unwrap(), ili::Kind::Date);
        let geom_shadow = "INTERLIS 2.3; MODEL M (en) AT \"u\" VERSION \"1\" = IMPORTS UNQUALIFIED INTERLIS; \
                           DOMAIN XMLDate = COORD 0.0 .. 10.0, 0.0 .. 10.0; \
                           TOPIC T = CLASS C = p : XMLDate; d : INTERLIS.XMLDate; END C; END T; END M.";
        let bytes =
            import_interlis_ili2db_bytes(EMPTY.as_bytes(), Some(9377), &[("m.ili".into(), geom_shadow.as_bytes().to_vec())]).unwrap().0;
        let sql = statement(&bytes, "t_c");
        assert!(sql.contains(",p POINT NULL") && sql.contains(",d DATE NULL"), "{sql}");

        // A model without geometry still accepts a valid `--epsg` and records `defaultSrsCode`, as `ili2gpkg` does.
        let plain = "INTERLIS 2.3; MODEL M (en) AT \"u\" VERSION \"1\" = TOPIC T = CLASS C = n : TEXT*10; END C; END T; END M.";
        let bytes = import_interlis_ili2db_bytes(EMPTY.as_bytes(), Some(9377), &[("m.ili".into(), plain.as_bytes().to_vec())]).unwrap().0;
        assert!(rows(&bytes, "T_ILI2DB_SETTINGS").contains(&texts(&["ch.ehi.ili2db.defaultSrsCode", "9377"])));

        // A geometry domain touching another supplied model without `IMPORTS` is refused: directly, through `VERTEX`,
        // through a foreign `EXTENDS` back into `M`, or through a local domain extending a foreign base.
        let other = "INTERLIS 2.3; MODEL Other (en) AT \"u\" VERSION \"1\" = \
                     DOMAIN Pt = MANDATORY COORD 0.0 .. 10.0, 0.0 .. 10.0; \
                     DOMAIN BackToM EXTENDS M.Local = MANDATORY; \
                     END Other.";
        for body in [
            "TOPIC T = CLASS C = g : Other.Pt; END C; END T;",
            "TOPIC T = CLASS C = g : POLYLINE WITH (STRAIGHTS) VERTEX Other.Pt; END C; END T;",
            "DOMAIN L = POLYLINE WITH (STRAIGHTS) VERTEX Other.Pt; TOPIC T = CLASS C = g : L; END C; END T;",
            "DOMAIN Local = COORD 0.0 .. 10.0, 0.0 .. 10.0; TOPIC T = CLASS C = g : Other.BackToM; END C; END T;",
            "DOMAIN Local = COORD 0.0 .. 10.0, 0.0 .. 10.0; TOPIC T = CLASS C = g : POLYLINE WITH (STRAIGHTS) VERTEX Other.BackToM; END C; END T;",
            "DOMAIN Local EXTENDS Other.Pt = COORD 0.0 .. 10.0, 0.0 .. 10.0; TOPIC T = CLASS C = g : Local; END C; END T;",
        ] {
            let m = format!("INTERLIS 2.3; MODEL M (en) AT \"u\" VERSION \"1\" = {body} END M.");
            let files = vec![("m.ili".into(), m.into_bytes()), ("other.ili".into(), other.as_bytes().to_vec())];
            let err = import_interlis_ili2db_bytes(EMPTY.as_bytes(), Some(9377), &files).unwrap_err();
            assert!(err.to_string().contains("another model"), "{body}: {err}");
        }
    }
}
