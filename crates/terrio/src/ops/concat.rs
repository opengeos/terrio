// Written to match the behavior of:
//   GDAL v3.13.3:
//     apps/gdalalg_vector_concat.cpp
//     ogr/ogrsf_frmts/generic/ogrunionlayer.cpp
//     swig/python/gdal-utils/osgeo_utils/ogrmerge.py
// No code is translated from these sources.

//! Concatenating vector layers, as `gdal vector concat` (and `ogrmerge.py`) do: layers of the
//! same name merged (`merge-per-layer-name`), every layer kept apart under a name built from a
//! template (`stack`), or everything merged into one layer (`single`), with the union or the
//! intersection of the source fields, an optional field naming each feature's source layer,
//! and optional reprojection to a common CRS.

use crate::crs::{SpatialRef, TransformOptions};
#[cfg(feature = "parquet")]
use crate::drivers::vector::geoparquet_stored::StoredColumns;
use crate::ops::vector_schema::{self as vs, OgrType};
use crate::vector::{Feature, FieldDef, FieldType, FieldValue, Layer};
use crate::{Error, Result};
use std::borrow::Cow;

/// How output layers are made from source layers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ConcatMode {
    /// One output layer per distinct source layer name.
    #[default]
    MergePerLayerName,
    /// One output layer per source layer, named from a template.
    Stack,
    /// One output layer.
    Single,
}

impl ConcatMode {
    /// Parses `merge-per-layer-name`, `stack` or `single`.
    pub fn parse(s: &str) -> Result<Self> {
        Ok(match s.to_ascii_lowercase().as_str() {
            "merge-per-layer-name" => Self::MergePerLayerName,
            "stack" => Self::Stack,
            "single" => Self::Single,
            _ => return Err(Error::InvalidArgument(format!("unknown concat mode '{s}': expected merge-per-layer-name, stack or single"))),
        })
    }
}

/// How the fields of an output layer are made from those of its source layers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FieldStrategy {
    /// Every field of every source layer.
    #[default]
    Union,
    /// The fields every source layer has.
    Intersection,
}

impl FieldStrategy {
    /// Parses `union` or `intersection`.
    pub fn parse(s: &str) -> Result<Self> {
        Ok(match s.to_ascii_lowercase().as_str() {
            "union" => Self::Union,
            "intersection" => Self::Intersection,
            _ => return Err(Error::InvalidArgument(format!("unknown field strategy '{s}': expected union or intersection"))),
        })
    }
}

/// A source dataset: its name (a path, whose base name the name templates use) and layers.
#[derive(Debug, Clone)]
pub struct ConcatSource {
    /// The dataset name.
    pub name: String,
    /// Its layers.
    pub layers: Vec<Layer>,
}

/// Options of [`concat()`].
#[derive(Debug, Clone, Default)]
pub struct ConcatOptions {
    /// How output layers are made.
    pub mode: ConcatMode,
    /// The output layer name (`single` mode, `merged` by default) or name template (`stack`
    /// mode, `{AUTO_NAME}` by default). Not allowed in `merge-per-layer-name` mode.
    pub output_layer: Option<String>,
    /// The name of a field added first to each output layer, naming each feature's source
    /// (`source_ds_lyr` when only the content is given).
    pub source_layer_field_name: Option<String>,
    /// The template of that field's values (`{AUTO_NAME}` by default).
    pub source_layer_field_content: Option<String>,
    /// Union or intersection of the source fields.
    pub field_strategy: FieldStrategy,
    /// The CRS of every source layer, overriding what they declare.
    pub src_crs: Option<SpatialRef>,
    /// Reproject every source layer to this CRS.
    pub dst_crs: Option<SpatialRef>,
    /// Coordinate operation controls for the reprojection.
    pub transform_options: TransformOptions,
}

/// The base name of a dataset name: its file name without extension.
fn basename(ds: &str) -> String {
    let file = ds.rsplit(['/', '\\']).next().unwrap_or(ds);
    match file.rfind('.') {
        Some(i) if i > 0 => file[..i].to_string(),
        _ => file.to_string(),
    }
}

/// A name from a template, as GDAL builds it: `{AUTO_NAME}` (`{DS_BASENAME}_{LAYER_NAME}`, or
/// the layer name when both are the same), `{DS_NAME}`, `{DS_BASENAME}`, `{DS_INDEX}`,
/// `{LAYER_NAME}` and `{LAYER_INDEX}` (indexes from 0).
pub fn layer_name_template(template: &str, ds_index: usize, ds_name: &str, layer_index: usize, layer_name: &str) -> String {
    let base = basename(ds_name);
    let base = if base.is_empty() { ds_name.to_string() } else { base };
    let auto = if base == layer_name { base.clone() } else { format!("{base}_{layer_name}") };
    let (ds_index, layer_index) = (ds_index.to_string(), layer_index.to_string());
    fill_template(
        template,
        &[
            ("AUTO_NAME", &auto),
            ("DS_BASENAME", &base),
            ("DS_NAME", ds_name),
            ("DS_INDEX", &ds_index),
            ("LAYER_NAME", layer_name),
            ("LAYER_INDEX", &layer_index),
        ],
    )
}

/// A template with its `{NAME}` variables replaced, in one pass over the template (values
/// holding braces are not substituted again). Unknown variables are kept.
pub(crate) fn fill_template(template: &str, vars: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        match after.find('}').and_then(|close| vars.iter().find(|(k, _)| *k == &after[..close]).map(|(_, v)| (close, *v))) {
            Some((close, v)) => {
                out.push_str(v);
                rest = &after[close + 1..];
            }
            None => {
                out.push('{');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// Concatenates the layers of datasets, as `gdal vector concat` does. Output layers come in
/// the order of their names (as GDAL orders them); each has the geometry type and CRS of its
/// first source layer (or `dst_crs`), and the union (or intersection) of the source fields,
/// fields of the same name merged into a type that holds both (reals over integers, 64-bit
/// over 32-bit integers, strings otherwise). Features of source layers in another CRS are
/// reprojected to the output layer's.
pub fn concat(sources: &[ConcatSource], o: &ConcatOptions) -> Result<Vec<Layer>> {
    let members = sources.iter().enumerate().flat_map(|(di, ds)| {
        ds.layers.iter().enumerate().map(move |(li, l)| {
            let types = (0..l.schema.len()).map(|i| vs::ogr_type(l, i)).collect();
            Member { ds: di, ds_name: &ds.name, index: li, layer: crate::stream::schema_of(l), types }
        })
    });
    let groups = groups(members, o)?;
    groups
        .into_iter()
        .map(|(name, members)| {
            let merge = Merge::new(&name, members, o)?;
            let mut out = merge.schema.clone();
            for (k, m) in merge.members.iter().enumerate() {
                let layer = &sources[m.ds].layers[m.index];
                if merge.moves(k) {
                    let features = merge.features(k, layer.clone(), out.features.len() as u64)?;
                    out.features.extend(features);
                } else {
                    let first = out.features.len() as u64;
                    out.features.extend((first..).zip(&layer.features).map(|(n, f)| merge.feature(k, Cow::Borrowed(f), n + 1)));
                }
            }
            Ok(out)
        })
        .collect()
}

/// A source layer: its dataset (index and name), its index there, its fields, geometry type and
/// CRS (no features), and the OGR types of its fields.
struct Member<'a> {
    ds: usize,
    ds_name: &'a str,
    index: usize,
    layer: Layer,
    types: Vec<OgrType>,
}

/// The source layers of each output layer, by its name.
fn groups<'a>(members: impl Iterator<Item = Member<'a>>, o: &ConcatOptions) -> Result<std::collections::BTreeMap<String, Vec<Member<'a>>>> {
    let template = match (o.mode, &o.output_layer) {
        (ConcatMode::MergePerLayerName, Some(_)) => {
            return Err(Error::InvalidArgument("an output layer name cannot be given in merge-per-layer-name mode".into()));
        }
        (ConcatMode::Single, None) => "merged",
        (ConcatMode::Stack, None) => "{AUTO_NAME}",
        (_, Some(t)) => t,
        (ConcatMode::MergePerLayerName, None) => "",
    };
    let mut groups: std::collections::BTreeMap<String, Vec<Member>> = Default::default();
    for m in members {
        let l = &m.layer;
        if o.dst_crs.is_some() && o.src_crs.is_none() && SpatialRef::from_layer(l).is_unknown() {
            return Err(Error::Crs(format!("layer '{}' of '{}' has no spatial reference system", l.name, m.ds_name)));
        }
        let name = match o.mode {
            ConcatMode::Single => template.to_string(),
            ConcatMode::MergePerLayerName => l.name.clone(),
            ConcatMode::Stack => layer_name_template(template, m.ds, m.ds_name, m.index, &l.name),
        };
        groups.entry(name).or_default().push(m);
    }
    Ok(groups)
}

/// How the features of the source layers of one output layer become its own.
struct Merge<'a> {
    members: Vec<Member<'a>>,
    /// The output layer, without features.
    schema: Layer,
    /// The type of each output field, the one naming the source aside.
    types: Vec<OgrType>,
    /// For each member and output field, the source field it comes from.
    maps: Vec<Vec<Option<usize>>>,
    /// The value of the field naming the source, for each member, when there is one.
    labels: Option<Vec<String>>,
    target: Option<SpatialRef>,
    o: &'a ConcatOptions,
}

impl<'a> Merge<'a> {
    fn new(name: &str, mut members: Vec<Member<'a>>, o: &'a ConcatOptions) -> Result<Self> {
        let content = o.source_layer_field_content.as_deref().unwrap_or("{AUTO_NAME}");
        let source_field = match (&o.source_layer_field_name, &o.source_layer_field_content) {
            (Some(n), _) => Some(n.as_str()),
            (None, Some(_)) => Some("source_ds_lyr"),
            (None, None) => None,
        };
        if let Some(s) = &o.src_crs {
            members.iter_mut().for_each(|m| s.apply_to_layer(&mut m.layer));
        }
        // The output CRS is that of the first layer, or `dst_crs`: GDAL's union layers reproject
        // the others to it.
        let first = members.first().map(|m| &m.layer);
        let target = o.dst_crs.clone().or_else(|| first.map(SpatialRef::from_layer).filter(|s| !s.is_unknown()));

        // The output fields: (name, type, width, precision).
        struct Out {
            name: String,
            t: OgrType,
            width: usize,
            precision: usize,
        }
        let field = |(def, &t): (&FieldDef, &OgrType)| Out { name: def.name.clone(), t, width: def.width, precision: def.precision };
        let merge_into = |f: &mut Out, t: OgrType, def: &FieldDef| {
            f.t = vs::merge_types(f.t, t);
            if f.width != def.width || f.precision != def.precision {
                f.width = 0;
                f.precision = 0;
            }
        };
        let mut fields: Vec<Out> = Vec::new();
        match o.field_strategy {
            FieldStrategy::Union => {
                for m in &members {
                    for (def, t) in m.layer.schema.fields().iter().zip(&m.types) {
                        match fields.iter_mut().find(|f| f.name == def.name) {
                            Some(f) => merge_into(f, *t, def),
                            None => fields.push(field((def, t))),
                        }
                    }
                }
            }
            FieldStrategy::Intersection => {
                if let Some(first) = members.first() {
                    fields = first.layer.schema.fields().iter().zip(&first.types).map(field).collect();
                }
                for m in members.iter().skip(1) {
                    fields.retain_mut(|f| match m.layer.schema.fields().iter().position(|d| d.name.eq_ignore_ascii_case(&f.name)) {
                        Some(i) => {
                            merge_into(f, m.types[i], &m.layer.schema.fields()[i]);
                            true
                        }
                        None => false,
                    });
                }
            }
        }
        if let Some(source_field) = source_field
            && fields.iter().any(|field| field.name.eq_ignore_ascii_case(source_field))
        {
            return Err(Error::InvalidArgument(format!("source-layer field '{source_field}' already exists; choose an unused name")));
        }

        let mut schema = Layer::new(name);
        schema.geom_type = first.and_then(|l| l.geom_type).filter(|t| members.iter().all(|m| m.layer.geom_type == Some(*t)));
        if let Some(t) = &target {
            t.apply_to_layer(&mut schema);
        }
        if let Some(sf) = source_field {
            schema.add_field(FieldDef::new(sf, FieldType::Text));
        }
        for f in &fields {
            schema.add_field(vs::field_def(&f.name, f.t, f.width, f.precision));
        }
        let position = |m: &Member, name: &str| {
            m.layer.schema.fields().iter().position(|d| match o.field_strategy {
                // Union fields are merged by exact name, intersection fields ignoring case.
                FieldStrategy::Union => d.name == name,
                FieldStrategy::Intersection => d.name.eq_ignore_ascii_case(name),
            })
        };
        let maps = members.iter().map(|m| fields.iter().map(|f| position(m, &f.name)).collect()).collect();
        let label = |m: &Member| layer_name_template(content, m.ds, m.ds_name, m.index, &m.layer.name);
        let labels = source_field.map(|_| members.iter().map(label).collect());
        Ok(Self { schema, types: fields.iter().map(|f| f.t).collect(), maps, labels, target, members, o })
    }

    /// The columns of the output, no row in them yet, when they are those each member keeps (`kept`), in
    /// the same order and with the same types.
    #[cfg(feature = "parquet")]
    fn stored_columns(&self, kept: &[Option<StoredColumns>]) -> Option<StoredColumns> {
        let first = kept.first()?.as_ref()?;
        let same = |(map, m): (&Vec<Option<usize>>, &Member)| {
            map.len() == m.layer.schema.len() && map.iter().enumerate().all(|(i, source)| *source == Some(i))
        };
        (self.labels.is_none()
            && self.maps.iter().zip(&self.members).all(same)
            && kept.iter().all(|own| own.as_ref().is_some_and(|own| own.same_fields(first))))
        .then(|| first.without_rows())
    }

    /// The CRS the features of member `k` are reprojected to, if they are.
    fn reprojection(&self, k: usize) -> Option<&SpatialRef> {
        self.target.as_ref().filter(|_| !SpatialRef::from_layer(&self.members[k].layer).is_unknown())
    }

    /// Whether the coordinates of member `k` change.
    fn moves(&self, k: usize) -> bool {
        self.reprojection(k).is_some_and(|t| !SpatialRef::from_layer(&self.members[k].layer).same_as(t))
    }

    /// The output's features for `chunk`, features of member `k`, numbered after `last`.
    fn features(&self, k: usize, mut chunk: Layer, last: u64) -> Result<Vec<Feature>> {
        if let Some(s) = &self.o.src_crs {
            s.apply_to_layer(&mut chunk);
        }
        if let Some(t) = self.reprojection(k) {
            chunk = crate::vector::reproject_layer_with_options(chunk, t, &self.o.transform_options)?;
        }
        Ok((last + 1..).zip(chunk.features).map(|(fid, f)| self.feature(k, Cow::Owned(f), fid)).collect())
    }

    /// The output's feature `fid`, for a feature of member `k` already in the output's CRS.
    fn feature(&self, k: usize, feature: Cow<Feature>, fid: u64) -> Feature {
        let m = &self.members[k];
        let label = self.labels.as_ref().map(|l| FieldValue::Text(l[k].clone()));
        let values = self.types.iter().zip(&self.maps[k]).map(|(t, i)| match i {
            Some(i) => match feature.attributes.get(*i) {
                Some(v) => vs::convert_value(v, &m.layer.schema.fields()[*i], m.types[*i], *t),
                None => FieldValue::Null,
            },
            None => FieldValue::Null,
        });
        let attributes = label.into_iter().chain(values).collect();
        let geometry = match feature {
            Cow::Borrowed(f) => f.geometry.clone(),
            Cow::Owned(f) => f.geometry,
        };
        Feature { fid, geometry, attributes }
    }
}

/// Reads the layers of datasets to concatenate; `layers` names those to keep (empty: every layer).
pub fn read_sources(inputs: &[String], layers: &[String]) -> Result<Vec<ConcatSource>> {
    let read = |input: &String| {
        let mut read = crate::open_vector(input, &Default::default())?.into_resolved_layers();
        read.retain(|l| layers.is_empty() || layers.contains(&l.name));
        Ok(ConcatSource { name: input.clone(), layers: read })
    };
    inputs.iter().map(read).collect()
}

/// Concatenates the layers of the datasets `inputs` into the new dataset `dst`, as [`concat()`] of
/// [`read_sources`] written with [`crate::write_vector`] does. The features flow from one to the
/// other a chunk at a time, when the output is one layer and the formats allow it (as
/// [`crate::stream::convert`] streams local files); otherwise the layers are read whole.
pub fn concat_to_file(inputs: &[String], layers: &[String], dst: &str, o: &ConcatOptions, write: &crate::VectorWriteOptions) -> Result<()> {
    // The file may be there: an append or overwrite of it under way would lose what it writes.
    #[cfg(fs)]
    let _lock = crate::update_lock::UpdateLock::beside(dst)?;
    if concat_stream(inputs, layers, dst, o, write)? {
        return Ok(());
    }
    let out = concat(&read_sources(inputs, layers)?, o)?;
    if out.is_empty() {
        return Err(Error::InvalidArgument("no input layer".into()));
    }
    crate::write_vector(&out, dst, write)
}

/// The layer readers kept open between reading their fields and their features; the others are opened again.
const OPEN_READERS: usize = 64;

/// [`concat_to_file`] as a stream; `false`, `dst` left as it was, when it cannot be one.
fn concat_stream(inputs: &[String], layers: &[String], dst: &str, o: &ConcatOptions, write: &crate::VectorWriteOptions) -> Result<bool> {
    use crate::formats::VectorDriver;
    use crate::stream::{self, DEFAULT_CHUNK, FeatureReader};
    for input in inputs {
        crate::formats::check_allowed(input, Some(crate::formats::Kind::Vector))?;
    }
    let convert = stream::ConvertOptions { write: write.clone(), ..Default::default() };
    let streams = |input: &String| {
        crate::vfs::Location::parse(input).is_local()
            && VectorDriver::for_extension(input) != Some(VectorDriver::OSM)
            && stream::can_convert_stream(input, dst, &convert)
    };
    let Some(driver) = write.driver.or_else(|| VectorDriver::for_extension(dst)) else { return Ok(false) };
    if !inputs.iter().all(streams) {
        return Ok(false);
    }
    crate::dataset::ensure_vector_options_apply(write, Some(driver))?;
    crate::dataset::ensure_vector_output(dst, Some(driver))?;

    let open = |input: &str| -> Result<Vec<Option<FeatureReader>>> {
        crate::formats::check_allowed(input, Some(crate::formats::Kind::Vector))?;
        let mut readers = stream::open_layers(input, &Default::default(), DEFAULT_CHUNK)?;
        readers.retain(|r| layers.is_empty() || layers.contains(&r.layer().name));
        Ok(readers.into_iter().map(Some).collect())
    };
    let mut readers: Vec<Vec<Option<FeatureReader>>> = Vec::with_capacity(inputs.len());
    let mut members = Vec::new();
    // Between GeoParquet files with the same columns, these are written as the files store them.
    #[cfg(feature = "parquet")]
    let stores = driver == VectorDriver::Parquet
        && !write.preserve_fid
        && !write.parquet.sort_by_bbox
        && write.parquet.geometry_encoding == Default::default();
    #[cfg(feature = "parquet")]
    let mut kept = Vec::new();
    let mut retained = 0usize;
    for (ds, name) in inputs.iter().enumerate() {
        let mut opened = open(name)?;
        for (index, r) in opened.iter().flatten().enumerate() {
            let types = vs::reader_types(r);
            members.push(Member { ds, ds_name: name, index, layer: r.layer().clone(), types });
        }
        #[cfg(feature = "parquet")]
        kept.extend(opened.iter_mut().flatten().map(|r| stores.then(|| stream::store_all_columns(r, Some(&[]), &write.parquet)).flatten()));
        if retained + opened.len() <= OPEN_READERS {
            retained += opened.len();
        } else {
            opened.clear();
        }
        readers.push(opened);
    }
    let mut groups = groups(members.into_iter(), o)?;
    let Some((name, members)) = groups.pop_first().filter(|_| groups.is_empty()) else { return Ok(false) };
    let merge = &Merge::new(&name, members, o)?;
    #[cfg(feature = "parquet")]
    let stored = &merge.stored_columns(&kept);
    #[cfg(feature = "parquet")]
    if stored.is_none() && kept.iter().any(Option::is_some) {
        // These readers give features without values: they are opened again.
        readers.iter_mut().for_each(Vec::clear);
    }

    // The type of an integer field depends on its values, which are only known once read: one past
    // 32 bits in a field taken as a 32-bit one makes other fields, or values, than those merged.
    let past_int32 = &std::sync::atomic::AtomicBool::new(false);
    let narrow = OgrType::new(vs::OgrFieldType::Integer);
    let narrow: &Vec<Vec<usize>> = &merge.members.iter().map(|m| (0..m.types.len()).filter(|&i| m.types[i] == narrow).collect()).collect();
    // A pipe or device (such as `/dev/stdout`) cannot be discarded if an integer past 32 bits
    // triggers the whole-layer fallback after chunks were already written.
    if !stream::can_start_over(dst)
        && !stream::profile_first(driver, &merge.schema, write)
        && narrow.iter().any(|fields| !fields.is_empty())
    {
        return Ok(false);
    }
    let features = |mut readers: Vec<Vec<Option<FeatureReader>>>| {
        let (mut k, mut last) = (0, 0);
        let mut reader: Option<FeatureReader> = None;
        #[cfg(feature = "parquet")]
        let mut kept = kept.clone();
        move || -> Result<Option<Layer>> {
            while let Some(m) = merge.members.get(k) {
                let changed = || Error::InvalidData(format!("'{}' changed while it was read", m.ds_name));
                if reader.is_none() {
                    let again = readers[m.ds].is_empty();
                    if again {
                        readers[m.ds] = open(m.ds_name)?;
                    }
                    #[cfg_attr(not(feature = "parquet"), allow(unused_mut))]
                    let mut taken = readers[m.ds].get_mut(m.index).and_then(Option::take).ok_or_else(changed)?;
                    if !same_reader(&taken, m, o.src_crs.is_none()) {
                        return Err(changed());
                    }
                    #[cfg(feature = "parquet")]
                    if let (Some(stored), true) = (stored, again) {
                        let own = stream::store_all_columns(&mut taken, Some(&[]), &write.parquet).filter(|own| own.same_fields(stored));
                        kept[k] = Some(own.ok_or_else(changed)?);
                    }
                    reader = Some(taken);
                }
                let r = reader.as_mut().ok_or_else(changed)?;
                r.set_chunk_bytes(stream::AHEAD_CHUNK_BYTES);
                let Some(chunk) = r.read_chunk(DEFAULT_CHUNK)? else {
                    reader = None;
                    k += 1;
                    if merge.members.get(k).is_none_or(|next| next.ds != m.ds) {
                        readers[m.ds].clear();
                    }
                    continue;
                };
                if vs::has_past_int32(&chunk.features, &narrow[k]) {
                    past_int32.store(true, std::sync::atomic::Ordering::Relaxed);
                    return Err(Error::InvalidData("an integer past 32 bits".into()));
                }
                #[cfg(feature = "parquet")]
                if let (Some(stored), Some(own), Some(f)) = (stored, &kept[k], chunk.features.first()) {
                    // The chunks before this one are written. A file's rows are numbered one after the
                    // other, without a gap: the shift is the same for all of them.
                    stored.drop_before(last + 1);
                    stored.take_rows(own, last + 1 - f.fid);
                }
                let mut out = merge.schema.clone();
                out.features = merge.features(k, chunk, last)?;
                last += out.features.len() as u64;
                return Ok(Some(out));
            }
            Ok(None)
        }
    };
    let mut written = || {
        #[cfg(feature = "parquet")]
        let unprofiled = stored.is_some();
        #[cfg(not(feature = "parquet"))]
        let unprofiled = false;
        #[cfg_attr(not(feature = "parquet"), allow(unused_mut))]
        let mut profile = if !unprofiled && stream::profile_first(driver, &merge.schema, write) {
            let again = |r: &Option<FeatureReader>| r.as_ref().and_then(FeatureReader::reopen).transpose();
            let again = readers.iter().map(|ds| ds.iter().map(again).collect::<Result<Vec<_>>>()).collect::<Result<Vec<_>>>()?;
            // A reader that cannot start over is opened again.
            let again = again.into_iter().map(|ds| if ds.iter().any(Option::is_none) { Vec::new() } else { ds }).collect();
            let mut profile = crate::drivers::vector::profile::LayerProfile::new(&merge.schema);
            let mut next = features(again);
            while let Some(c) = next()? {
                profile.add(&c.features);
            }
            Some(profile)
        } else {
            None
        };
        #[cfg(feature = "parquet")]
        if stored.is_some() {
            profile.get_or_insert_with(|| crate::drivers::vector::profile::LayerProfile::new(&merge.schema)).stored = stored.clone();
        }
        stream::write_layer(dst, driver, &merge.schema, profile.as_ref(), write, features(std::mem::take(&mut readers)))
    };
    match written() {
        Err(_) if past_int32.load(std::sync::atomic::Ordering::Relaxed) => Ok(false),
        written => written,
    }
}

/// Whether a reopened reader still exposes the layer schema captured during the first pass.
fn same_reader(r: &crate::stream::FeatureReader, m: &Member, check_crs: bool) -> bool {
    let a = r.layer();
    let b = &m.layer;
    a.name == b.name
        && a.geom_type == b.geom_type
        && a.schema.fields().len() == b.schema.fields().len()
        && a.schema
            .fields()
            .iter()
            .zip(b.schema.fields())
            .all(|(x, y)| x.name == y.name && x.field_type == y.field_type && x.width == y.width && x.precision == y.precision)
        && (!check_crs || a.crs.as_ref().map(|c| (c.epsg, c.wkt.as_deref())) == b.crs.as_ref().map(|c| (c.epsg, c.wkt.as_deref())))
        && vs::reader_types(r) == m.types
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::vector::{FieldDef, FieldType, Geometry};

    fn layer(name: &str, fields: &[(&str, FieldType)], rows: &[Vec<FieldValue>]) -> Layer {
        let mut l = Layer::new(name).with_epsg(4326);
        for (n, t) in fields {
            l.add_field(FieldDef::new(*n, *t));
        }
        for (i, r) in rows.iter().enumerate() {
            l.push(Feature { fid: i as u64, geometry: Some(Geometry::point(i as f64, 1.0)), attributes: r.clone() });
        }
        l
    }

    fn sources() -> Vec<ConcatSource> {
        let a = layer(
            "a",
            &[("id", FieldType::Integer), ("name", FieldType::Text)],
            &[vec![FieldValue::Integer(1), FieldValue::Text("x".into())]],
        );
        let b1 = layer("b", &[("id", FieldType::Float)], &[vec![FieldValue::Float(2.5)]]);
        let b2 = layer(
            "b",
            &[("ID", FieldType::Integer), ("extra", FieldType::Text)],
            &[vec![FieldValue::Integer(3), FieldValue::Text("e".into())]],
        );
        vec![ConcatSource { name: "data/one.gpkg".into(), layers: vec![a, b1] }, ConcatSource { name: "two.gpkg".into(), layers: vec![b2] }]
    }

    #[test]
    fn source_layer_field_cannot_duplicate_an_output_field() {
        let options = ConcatOptions { mode: ConcatMode::Single, source_layer_field_name: Some("name".into()), ..Default::default() };
        let error = concat(&sources(), &options).unwrap_err();
        assert!(error.to_string().contains("already exists"));
    }

    #[test]
    fn merges_layers_of_the_same_name() {
        let out = concat(&sources(), &ConcatOptions::default()).unwrap();
        assert_eq!(out.iter().map(|l| (l.name.as_str(), l.len())).collect::<Vec<_>>(), [("a", 1), ("b", 2)]);
        // Union by exact name: `id` (real) and `ID` stay apart.
        let names: Vec<&str> = out[1].schema.fields().iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["id", "ID", "extra"]);
        let values: Vec<Vec<FieldValue>> = out[1].features.iter().map(|f| f.attributes.clone()).collect();
        assert_eq!(
            values,
            [
                vec![FieldValue::Float(2.5), FieldValue::Null, FieldValue::Null],
                vec![FieldValue::Null, FieldValue::Integer(3), FieldValue::Text("e".into())]
            ]
        );
    }

    #[test]
    fn stacks_with_templates_and_source_fields() {
        let o = ConcatOptions {
            mode: ConcatMode::Stack,
            source_layer_field_content: Some("{DS_INDEX}:{LAYER_NAME}".into()),
            ..Default::default()
        };
        let out = concat(&sources(), &o).unwrap();
        assert_eq!(out.iter().map(|l| l.name.as_str()).collect::<Vec<_>>(), ["one_a", "one_b", "two_b"]);
        assert_eq!(out[2].schema.fields()[0].name, "source_ds_lyr");
        assert_eq!(out[2].features[0].attributes[0], FieldValue::Text("1:b".into()));
    }

    #[test]
    fn single_layer_with_intersection() {
        let o = ConcatOptions { mode: ConcatMode::Single, field_strategy: FieldStrategy::Intersection, ..Default::default() };
        let out = concat(&sources(), &o).unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].name, "merged");
        // `id` is in every layer (ignoring case); integers and reals merge into reals.
        assert_eq!(out[0].schema.fields().iter().map(|f| (f.name.as_str(), f.field_type)).collect::<Vec<_>>(), [("id", FieldType::Float)]);
        assert_eq!(out[0].features.iter().map(|f| f.attributes[0].clone()).collect::<Vec<_>>(), [1.0, 2.5, 3.0].map(FieldValue::Float));
        assert!(concat(&sources(), &ConcatOptions { output_layer: Some("x".into()), ..Default::default() }).is_err());
    }

    #[test]
    fn mixed_declared_geometry_types_are_not_misreported() {
        let mut sources = sources();
        sources[0].layers[0].geom_type = Some(crate::vector::GeometryType::Point);
        sources[0].layers[1].geom_type = Some(crate::vector::GeometryType::LineString);
        let out = concat(&sources, &ConcatOptions { mode: ConcatMode::Single, ..Default::default() }).unwrap();
        assert_eq!(out[0].geom_type, None);
    }

    #[test]
    fn fills_templates_once() {
        assert_eq!(layer_name_template("{LAYER_NAME}-{DS_INDEX}", 3, "d.gpkg", 0, "x{DS_INDEX}"), "x{DS_INDEX}-3");
        assert_eq!(fill_template("{A}{B}{C}", &[("A", "{B}"), ("B", "b")]), "{B}b{C}");
    }

    #[test]
    fn reprojects_to_a_common_crs() {
        let o = ConcatOptions { mode: ConcatMode::Single, dst_crs: Some(SpatialRef::from_epsg(3857).unwrap()), ..Default::default() };
        let out = concat(&sources(), &o).unwrap();
        assert_eq!(out[0].crs_epsg(), Some(3857));
        let Some(Geometry::Point(c)) = &out[0].features[1].geometry else { panic!() };
        assert!((c.x - 0.0).abs() < 1e-6 && c.y > 100_000.0, "{c:?}");
    }

    /// The features of `n` source layers of two kinds, whose fields partly differ in type.
    fn written_sources(dir: &std::path::Path, extension: &str, wide: bool, crs: [u32; 2]) -> Vec<String> {
        let kind = |k: usize, rows: i64| {
            let mut l = Layer::new(if k == 0 { "zones" } else { "areas" }).with_epsg(crs[k]);
            l.geom_type = Some(crate::vector::GeometryType::Point);
            let value = [FieldType::Integer, FieldType::Float][k];
            for (name, t) in [("id", FieldType::Integer), ("value", value), (["first", "second"][k], FieldType::Text)] {
                l.add_field(FieldDef::new(name, t));
            }
            for i in 0..rows {
                let id = if wide && k == 1 && i == rows - 1 { 5_000_000_000 } else { i };
                let value = if k == 0 { FieldValue::Integer(i * 2) } else { FieldValue::Float(i as f64 / 4.0) };
                let text = if i % 5 == 0 { FieldValue::Null } else { FieldValue::Text(format!("n{i}")) };
                let geometry = (i % 7 != 0).then(|| Geometry::point(2.0 + i as f64 * 1e-3, 45.0));
                l.push(Feature { fid: i as u64, geometry, attributes: vec![FieldValue::Integer(id), value, text] });
            }
            l
        };
        [(0, 40), (1, 25), (0, 3)]
            .iter()
            .enumerate()
            .map(|(n, &(k, rows))| {
                let path = dir.join(format!("in{n}.{extension}")).to_str().unwrap().to_string();
                crate::write_vector(&[kind(k, rows)], &path, &Default::default()).unwrap();
                path
            })
            .collect()
    }

    /// Every file of a folder, a GeoPackage by its layers (it records when it was written).
    pub(crate) fn contents(dir: &std::path::Path) -> Vec<(String, String)> {
        let mut files: Vec<_> = std::fs::read_dir(dir).unwrap().map(|f| f.unwrap().path()).collect();
        files.sort();
        let content = |p: &std::path::PathBuf| match p.extension().and_then(|e| e.to_str()) {
            Some("gpkg") => {
                let layers = crate::open_vector(p.to_str().unwrap(), &Default::default()).unwrap().layers;
                layers
                    .iter()
                    .map(|l| format!("{} {:?} {:?} {:?} {:?}", l.name, l.schema.fields(), l.geom_type, l.crs, l.features))
                    .collect()
            }
            _ => format!("{:?}", std::fs::read(p).unwrap()),
        };
        files.iter().map(|p| (p.file_name().unwrap().to_string_lossy().into_owned(), content(p))).collect()
    }

    /// The formats of this build that are read and written as streams, by their extension.
    pub(crate) fn stream_extensions() -> Vec<&'static str> {
        [("flatgeobuf", "fgb"), ("sqlite", "gpkg"), ("parquet", "parquet")]
            .iter()
            .filter(|(f, _)| {
                (*f == "flatgeobuf" && cfg!(feature = "flatgeobuf"))
                    || (*f == "sqlite" && cfg!(feature = "sqlite"))
                    || (*f == "parquet" && cfg!(feature = "parquet"))
            })
            .map(|(_, e)| *e)
            .chain(["geojson", "geojsonl", "csv", "shp"])
            .collect()
    }

    /// The same files as from the layers read whole, for each input and output format, field
    /// strategy, CRS and integer width, and a file already there replaced.
    #[test]
    fn a_streamed_output_is_that_of_the_layers_read_whole() {
        let extensions = stream_extensions();
        let mut streamed = std::collections::BTreeSet::new();
        for (n, input) in extensions.iter().enumerate() {
            for (m, output) in extensions.iter().enumerate() {
                for (wide, crs) in [(false, [4326, 4326]), (true, [4326, 4326]), (false, [4326, 4258])] {
                    let dir = tempfile::tempdir().unwrap();
                    let inputs = written_sources(dir.path(), input, wide, crs);
                    let o = ConcatOptions {
                        mode: ConcatMode::Single,
                        field_strategy: if (n + m) % 2 == 0 { FieldStrategy::Union } else { FieldStrategy::Intersection },
                        source_layer_field_name: (m % 3 == 0).then(|| "source".into()),
                        ..Default::default()
                    };
                    let label = format!("{input} to {output}, wide {wide}, {crs:?}");
                    let folder = |name: &str| {
                        let d = dir.path().join(name);
                        std::fs::create_dir(&d).unwrap();
                        let file = d.join(format!("out.{output}")).to_str().unwrap().to_string();
                        (d, file)
                    };
                    let (whole, file) = folder("whole");
                    crate::write_vector(&concat(&read_sources(&inputs, &[]).unwrap(), &o).unwrap(), &file, &Default::default()).unwrap();
                    let (stream, file) = folder("stream");
                    if concat_stream(&inputs, &[], &file, &o, &Default::default()).unwrap() {
                        assert!(contents(&stream) == contents(&whole), "{label}");
                        streamed.insert((*input, *output, wide));
                    }
                    for _ in 0..2 {
                        concat_to_file(&inputs, &[], &file, &o, &Default::default()).unwrap();
                        assert_eq!(contents(&stream), contents(&whole), "{label}, written to a file");
                    }
                }
            }
        }
        for (input, output) in extensions.iter().flat_map(|i| extensions.iter().map(move |o| (*i, *o))) {
            assert!(streamed.contains(&(input, output, false)), "{input} to {output} is not streamed");
        }
    }

    /// Several output layers, an input that is the output, and more inputs than are kept open.
    #[test]
    fn concatenates_files_that_cannot_all_be_streamed_or_kept_open() {
        let dir = tempfile::tempdir().unwrap();
        let inputs = written_sources(dir.path(), "geojson", false, [4326, 4326]);
        let out = dir.path().join("many.geojson").to_str().unwrap().to_string();
        let single = ConcatOptions { mode: ConcatMode::Single, ..Default::default() };
        let many: Vec<String> = inputs.iter().cycle().take(OPEN_READERS + 7).cloned().collect();
        assert!(concat_stream(&many, &[], &out, &single, &Default::default()).unwrap());
        let read = |path: &str| crate::open_vector(path, &Default::default()).unwrap().layers;
        assert_eq!(read(&out)[0].len(), 23 * 68 + 65);
        #[cfg(feature = "sqlite")]
        {
            // Multi-layer GeoPackages bound retained readers by layer count, not dataset count.
            let gpkg = dir.path().join("multi.gpkg").to_str().unwrap().to_string();
            let multi: Vec<Layer> =
                (0..4).map(|i| layer(&format!("l{i}"), &[("id", FieldType::Integer)], &[vec![FieldValue::Integer(i)]])).collect();
            crate::write_vector(&multi, &gpkg, &Default::default()).unwrap();
            let many_gpkg = vec![gpkg; OPEN_READERS / 4 + 3];
            let gpkg_out = dir.path().join("many_gpkg.geojson").to_str().unwrap().to_string();
            assert!(concat_stream(&many_gpkg, &[], &gpkg_out, &single, &Default::default()).unwrap());
            assert_eq!(read(&gpkg_out)[0].len(), many_gpkg.len() * 4);
        }
        assert!(!concat_stream(&inputs, &[], &out, &Default::default(), &Default::default()).unwrap(), "two layers");
        assert!(!concat_stream(&inputs, &[], &inputs[0], &single, &Default::default()).unwrap(), "an input is the output");
        concat_to_file(&inputs, &[], &inputs[0], &single, &Default::default()).unwrap();
        assert_eq!(read(&inputs[0])[0].len(), 68);
        // Not while another update of the file runs, streamed or not.
        #[cfg(fs)]
        for dst in [&out, &inputs[0]] {
            let before = std::fs::read(dst).unwrap();
            let held = crate::update_lock::UpdateLock::beside(dst).unwrap();
            let refused = concat_to_file(&inputs, &[], dst, &single, &Default::default()).unwrap_err().to_string();
            assert!(refused.contains("is being updated by another"), "{refused}");
            assert!(std::fs::read(dst).unwrap() == before);
            drop(held);
        }
        let none = concat_to_file(&inputs[1..], &["missing".into()], &out, &single, &Default::default());
        assert!(none.unwrap_err().to_string().contains("no input layer"));
    }
}
