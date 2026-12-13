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

use super::geopackage::Builder;
use super::interlis::{self, Index};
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

/// Imports the XTF file at `src` as the GeoPackage `dst`, which is replaced only on success.
/// `epsg` is the CRS of the geometries, which the file does not declare. Memory grows with the
/// number of objects, not with the size of the file.
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
pub fn import_interlis_gpkg(src: &str, dst: &str, epsg: Option<u32>) -> Result<InterlisImport> {
    use crate::formats::VectorDriver;
    use crate::stream::GpkgLayersSink;
    use std::path::Path;

    crate::formats::check_allowed(src, Some(crate::formats::Kind::Vector))?;
    if let Some(code) = epsg {
        crate::crs::SpatialRef::from_epsg(code)?;
    }
    if crate::stream::same_dataset(src, dst, VectorDriver::GPKG) {
        return Err(Error::InvalidArgument("the source and the output are the same file".into()));
    }
    let (streams, index) = interlis::open_indexed(src)?;
    let spatial: Vec<bool> = streams.iter().map(|s| s.spatial).collect();
    let mut features = Vec::new();
    let mut schemas = Vec::new();
    for (stream, &spatial) in streams.into_iter().zip(&spatial) {
        let layer = located(crate::dataset::fix_layer(stream.layer, src, VectorDriver::Interlis), spatial, epsg);
        schemas.push(layer);
        features.push(stream.features);
    }
    check_names(&schemas)?;
    let mut report = InterlisImport { tables: schemas.len(), nested: index.nested, ..Default::default() };
    let mappings = plan(&schemas, &index, &mut report);
    drop(index);

    // The sink takes a layer with a geometry type as a spatial one, whatever its field names.
    let declared: Vec<Layer> = schemas
        .iter()
        .zip(&spatial)
        .map(|(layer, &spatial)| {
            let mut layer = layer.clone();
            if spatial {
                layer.geom_type = Some(crate::vector::GeometryType::GeometryCollection);
            }
            layer
        })
        .collect();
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
                let batch = rows.next_features(65_536, 8 << 20)?;
                if batch.is_empty() {
                    break;
                }
                let mut chunk = Layer::new(&schemas[i].name);
                chunk.schema = schemas[i].schema.clone();
                chunk.features = batch;
                sink.write(i, &chunk)?;
            }
        }
        sink.finish_with(|builder| relate(builder, &schemas, &spatial, mappings))
    })?;
    Ok(report)
}

/// [`import_interlis_gpkg`] in memory: the XTF `bytes` (up to 256 MiB) as the bytes of a
/// GeoPackage.
pub fn import_interlis_gpkg_bytes(bytes: &[u8], epsg: Option<u32>) -> Result<(Vec<u8>, InterlisImport)> {
    if let Some(code) = epsg {
        crate::crs::SpatialRef::from_epsg(code)?;
    }
    crate::formats::check_allowed_bytes("upload.xtf", bytes, Some(crate::formats::Kind::Vector))?;
    let (layers, index) = interlis::read_indexed(bytes)?;
    let spatial: Vec<bool> = layers.iter().map(|l| l.features.iter().any(|f| f.geometry.is_some())).collect();
    let layers: Vec<Layer> = layers.into_iter().zip(&spatial).map(|(l, &s)| located(l, s, epsg)).collect();
    check_names(&layers)?;
    let mut report = InterlisImport { tables: layers.len(), nested: index.nested, ..Default::default() };
    let mappings = plan(&layers, &index, &mut report);
    let mut builder = Builder::new();
    for layer in &layers {
        builder.add_layer(layer)?;
    }
    relate(&mut builder, &layers, &spatial, mappings)?;
    Ok((builder.finish()?, report))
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
        assert_eq!(*report, InterlisImport { tables: 7, relations: 3, dangling: 3, unpaired: 2, nested: 1, split: 1, unrelated });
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
        let report = import_interlis_gpkg(&path("a.xtf"), &path("a.gpkg"), None).unwrap();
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
        let (bytes, report) = import_interlis_gpkg_bytes(cadastre().as_bytes(), None).unwrap();
        let db = Db::new(bytes).unwrap();
        assert_eq!(pairs(&db, "T.Parcel__Owner__Person"), [(1, 1)]);
        assert_eq!(pairs(&db, "T.UnitParcel__link"), [(1, 1)]);
        check(&db, &report);
    }

    #[test]
    fn xtf_import_gives_the_epsg_to_the_tables_with_geometries_only() {
        let (bytes, _) = import_interlis_gpkg_bytes(cadastre().as_bytes(), Some(9377)).unwrap();
        let db = Db::new(bytes).unwrap();
        let text = |v: &Value| match v {
            Value::Text(s) => s.clone(),
            Value::Int(i) => i.to_string(),
            _ => String::new(),
        };
        let columns = db.table("gpkg_geometry_columns").unwrap().rows;
        assert_eq!(columns.iter().map(|r| (text(&r[0]), text(&r[3]))).collect::<Vec<_>>(), [("T.Unit".into(), "9377".into())]);
        assert!(import_interlis_gpkg_bytes(cadastre().as_bytes(), Some(999_999)).is_err());
    }

    #[test]
    fn xtf_import_without_references_declares_no_related_tables() {
        let xtf = transfer(r#"<M.T BID="b1"><M.T.A TID="1"/></M.T>"#);
        let (bytes, report) = import_interlis_gpkg_bytes(xtf.as_bytes(), None).unwrap();
        assert_eq!(report.relations, 0);
        assert!(Db::new(bytes).unwrap().table("gpkgext_relations").is_err());
    }

    #[test]
    fn xtf_import_splits_links_by_class_pair_and_names_homonyms_in_full() {
        let xtf = transfer(
            r#"<M.T BID="b"><M.T.A TID="a"/><M.T.B TID="b"/><M.T.L><x REF="a"/><y REF="a"/></M.T.L><M.T.L><x REF="a"/><y REF="b"/></M.T.L></M.T>
            <M.U BID="c"><M.U.A TID="u"/><M.U.R TID="r"><to REF="a"/></M.U.R><M.U.R TID="s"><to REF="u"/></M.U.R></M.U>"#,
        );
        let (bytes, report) = import_interlis_gpkg_bytes(xtf.as_bytes(), None).unwrap();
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
        let error = import_interlis_gpkg(&path("a.xtf"), &path("a.gpkg"), None).unwrap_err();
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
        let error = import_interlis_gpkg(&path("a.xtf"), &path("a.gpkg"), None).unwrap_err();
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
            let error = import_interlis_gpkg(&path("a.xtf"), &path("a.gpkg"), None).unwrap_err();
            assert!(error.to_string().contains(message), "{error}");
            assert_eq!(std::fs::read(path("a.gpkg")).unwrap(), b"before");
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2, "no temporary file is left");
        }
        std::fs::write(path("a.xtf"), cadastre()).unwrap();
        let error = import_interlis_gpkg(&path("a.xtf"), &path("a.xtf"), None).unwrap_err();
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
        import_interlis_gpkg(&path("a.xtf"), &path("link.gpkg"), None).unwrap();
        assert!(std::fs::symlink_metadata(path("link.gpkg")).unwrap().is_symlink());
        let written = std::fs::read(path("real.gpkg")).unwrap();
        assert!(written.starts_with(b"SQLite format 3"));

        std::fs::write(path("real.gpkg-wal"), [0u8; 64]).unwrap();
        assert!(import_interlis_gpkg(&path("a.xtf"), &path("real.gpkg"), None).is_err());
        std::fs::remove_file(path("real.gpkg-wal")).unwrap();
        // Also left beside an output that does not exist.
        std::fs::write(path("new.gpkg-wal"), [0u8; 64]).unwrap();
        assert!(import_interlis_gpkg(&path("a.xtf"), &path("new.gpkg"), None).is_err());
        assert!(!dir.path().join("new.gpkg").exists());

        // A class named as the mapping table of another one.
        let xtf = transfer(r#"<M.T BID="b"><M.T.A TID="a"><r REF="a"/></M.T.A><M.T.A__r TID="b"/></M.T>"#);
        std::fs::write(path("a.xtf"), xtf).unwrap();
        let error = import_interlis_gpkg(&path("a.xtf"), &path("real.gpkg"), None).unwrap_err();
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
            import_interlis_gpkg(&path("a.xtf"), &path("a.gpkg"), None).unwrap();
            assert_eq!(std::fs::metadata(path("a.gpkg")).unwrap().permissions().mode() & 0o777, mode);
        }
        let db = Db::open(&dir.path().join("a.gpkg")).unwrap();
        assert_eq!(texts(&db, "gpkg_contents", &[0])[0], ["T.Person"]);
    }
}
