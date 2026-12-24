// Written to match the behavior of:
//   GDAL v3.13.3:
//     ogr/ogrsf_frmts/gml/gmlreader.cpp
//     ogr/ogrsf_frmts/gml/ogrgmldatasource.cpp
// No code is translated from these sources.

//! GML simple features, read and written as GDAL does.
//!
//! Reading makes one layer per feature type, with a `gml_id` field, field types from the
//! application schema (`.xsd` next to the file) or inferred from the values, geometries in GML 2
//! or 3 encodings, and the CRS from `srsName`. Authority-order names (URNs or modern URLs)
//! with north/east axes are normalized to GIS XY, including northing-first projected CRSs.
//!
//! Writing produces GML 3.2 with an `.xsd` schema, like GDAL's default output.

use super::xml::{self, Element};
#[path = "gml_lists.rs"]
mod lists;
#[path = "gml_options.rs"]
mod options;
#[path = "gml_schema.rs"]
mod schema;
#[path = "gml_stream.rs"]
mod stream;
use crate::crs::SpatialRef;
use crate::vector::{Coord, Curve, CurveSegment, Feature, FieldDef, FieldType, FieldValue, Geometry, Layer, Ring, Surface};
use crate::{Error, Result};
use lists::{Inference, State, Sub};
pub use options::{
    GmlCompoundCurve, GmlFieldTypes, GmlGeometryOptions, GmlGeometryReadOptions, GmlOpenOptions, GmlSrsNameFormat, GmlSwapCoordinates,
    GmlWriteOptions,
};
pub(crate) use schema::{ApplicationSchema, PropertyKind};
use schema::{Scalar, is_gml};
use std::fmt::Write as _;
use std::path::Path;
pub(crate) use stream::{GmlFeatures, GmlLayerStream, open as open_stream};

pub(crate) const GEOMETRIES: &[&str] = &[
    "Point",
    "LineString",
    "LinearRing",
    "Curve",
    "Polygon",
    "Surface",
    "MultiPoint",
    "MultiLineString",
    "MultiCurve",
    "MultiPolygon",
    "MultiSurface",
    "MultiGeometry",
    "GeometryCollection",
    "CompositeCurve",
    "CompositeSurface",
    "OrientableSurface",
];

/// Reads a GML file with open options: one layer per feature type.
pub fn read_with_options(path: &str, options: &GmlOpenOptions) -> Result<Vec<Layer>> {
    parse_path_bytes(&std::fs::read(path)?, path, options)
}

/// Parse already-read GML bytes while retaining the native sibling schema lookup, unless the
/// options name a schema.
pub(crate) fn parse_path_bytes(bytes: &[u8], path: &str, options: &GmlOpenOptions) -> Result<Vec<Layer>> {
    let text = xml::decode(bytes);
    let root = xml::parse(&text)?;
    // `explicit_schema` gives a schema whenever the option names one, so `None` means the sidecar.
    let xsd = match explicit_schema(options)? {
        Some(xsd) => Some(xsd),
        None => sidecar_schema(path),
    };
    parse_with_options(&root, xsd.as_ref(), options)
}

/// The parsed `.xsd` next to a GML file, read with the guards of the `XSD` option. A missing or
/// unparsable sidecar leaves the fields to inference, as before; one refused by those guards
/// (not a regular file, or above [`SCHEMA_CAP`]) does so with a warning.
fn sidecar_schema(path: &str) -> Option<Element> {
    sidecar_schema_warning(path, crate::warnings::warn)
}

/// [`sidecar_schema`], its warning given to `warn`.
fn sidecar_schema_warning(path: &str, warn: impl FnOnce(String)) -> Option<Element> {
    let sidecar = Path::new(path).with_extension("xsd");
    let bytes = match read_local_schema(&sidecar.to_string_lossy()) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            warn(format!("GML: the schema next to the document is not used ({e}); inferring its fields"));
            return None;
        }
    };
    xml::parse(&xml::decode(&bytes)).ok()
}

/// Parses GML bytes without a file name: only the schema the options name applies.
pub(crate) fn parse_bytes(bytes: &[u8], options: &GmlOpenOptions) -> Result<Vec<Layer>> {
    let root = xml::parse(&xml::decode(bytes))?;
    let xsd = explicit_schema(options)?;
    parse_with_options(&root, xsd.as_ref(), options)
}

/// The application schema named by the `XSD` open option: a local path or, with the `remote`
/// feature, an HTTP(S) URL. A schema that cannot be read or parsed is an error.
fn explicit_schema(options: &GmlOpenOptions) -> Result<Option<Element>> {
    let Some(location) = options.xsd.as_deref() else { return Ok(None) };
    let shown = || crate::vsi::redact_diagnostic_location(location);
    let lower = location.to_ascii_lowercase();
    let bytes = if lower.starts_with("http://") || lower.starts_with("https://") {
        // A transfer that fails below HTTP (a refused connection, a timeout) is a network error,
        // which is not retried through GDAL, which would read the document without the schema.
        fetch_schema(location).map_err(|e| match e {
            Error::Io(io) => Error::Http(format!("GML XSD {}: {io}", shown())),
            e => e,
        })?
    } else {
        read_local_schema(location).map_err(|e| Error::InvalidArgument(format!("GML: cannot read the XSD schema '{}': {e}", shown())))?
    };
    // The parser's diagnostic is left out: it can quote the file, which the caller may not see.
    let root =
        xml::parse(&xml::decode(&bytes)).map_err(|_| Error::InvalidArgument(format!("GML: the XSD schema '{}' is not XML", shown())))?;
    if root.name != "schema" {
        return Err(Error::InvalidArgument(format!("GML: the XSD option '{}' is not an XML schema", shown())));
    }
    Ok(Some(root))
}

/// Ends a native GML refusal that is not retried through GDAL: GDAL would read the file without
/// the caller's GML open options and return attribute types or coordinates they did not ask for.
pub(crate) const OPTIONS_KEEP_NATIVE: &str = "; no fallback reader is tried because it would ignore the GML open options";

/// `error`, marked as final when `options` differ from the defaults, so that a build with the
/// `gdal` feature does not retry the read through GDAL without them. Defaults leave it unchanged.
///
/// Args:
///     error: The native reader's error.
///     options: The GML open options of the read.
///
/// Returns:
///     The error, with [`OPTIONS_KEEP_NATIVE`] appended when it would otherwise be retried.
pub(crate) fn keep_native(error: Error, options: &GmlOpenOptions) -> Error {
    if *options == GmlOpenOptions::default() {
        return error;
    }
    match error {
        Error::InvalidData(message) => Error::InvalidData(format!("{message}{OPTIONS_KEEP_NATIVE}")),
        Error::Unsupported(message) => Error::Unsupported(format!("{message}{OPTIONS_KEEP_NATIVE}")),
        Error::Crs(message) => Error::Crs(format!("{message}{OPTIONS_KEEP_NATIVE}")),
        error => error,
    }
}

/// Whether `error` is a native GML refusal marked by [`keep_native`].
#[cfg_attr(not(feature = "gdal"), allow(dead_code))]
pub(crate) fn keeps_native(error: &Error) -> bool {
    matches!(error, Error::InvalidData(m) | Error::Unsupported(m) | Error::Crs(m) if m.ends_with(OPTIONS_KEEP_NATIVE))
}

/// The most bytes of an application schema read for the `XSD` option, from a file or as a WFS
/// DescribeFeatureType answer.
const SCHEMA_CAP: u64 = 16 << 20;

/// Why a local schema that is a directory, a FIFO or a device is refused.
const NOT_A_FILE: &str = "not a regular file";

/// A local schema file, refused above [`SCHEMA_CAP`] before it is read.
fn read_local_schema(path: &str) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let mut open = std::fs::OpenOptions::new();
    open.read(true);
    // Opening a FIFO for reading would wait for a writer: open without blocking, then refuse
    // anything but a regular file from the handle itself, so a swapped path cannot slip through.
    // A regular file reads the same with the flag.
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut open, libc::O_NONBLOCK);
    // Windows refuses to open a directory as a file ("Access is denied"): name the cause, as the
    // check of the opened handle below does where the open succeeds.
    let mut file = open.open(path).map_err(|error| match std::fs::metadata(path) {
        Ok(metadata) if !metadata.is_file() => std::io::Error::new(error.kind(), format!("{NOT_A_FILE} ({error})")),
        _ => error,
    })?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(std::io::Error::other(NOT_A_FILE));
    }
    if metadata.len() > SCHEMA_CAP {
        return Err(std::io::Error::other(format!("larger than {SCHEMA_CAP} bytes")));
    }
    // The cap holds even if the file grows after its size was read.
    let mut bytes = Vec::new();
    file.by_ref().take(SCHEMA_CAP + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > SCHEMA_CAP {
        return Err(std::io::Error::other(format!("larger than {SCHEMA_CAP} bytes")));
    }
    Ok(bytes)
}

#[cfg(remote)]
fn fetch_schema(url: &str) -> Result<Vec<u8>> {
    use std::io::Read;
    let cap = SCHEMA_CAP;
    crate::http::with_reader_status(&crate::http::Remote::Url(url.into()), true, |status, reader| {
        // An error answer is reported by its status, without reading its body.
        if !(200..300).contains(&status) {
            return Err(Error::Http(format!("GML XSD {}: status {status}", crate::vsi::redact_diagnostic_location(url))));
        }
        let mut bytes = Vec::new();
        reader.take(cap.saturating_add(1)).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > cap {
            return Err(crate::http::over_cap(url, cap));
        }
        Ok(bytes)
    })
}

#[cfg(not(remote))]
fn fetch_schema(_url: &str) -> Result<Vec<u8>> {
    Err(Error::InvalidArgument("GML: an XSD URL needs a build with the remote feature".into()))
}

/// A feature and the namespace scopes on its collection/member path.
#[derive(Clone, Copy)]
pub(crate) struct FeatureRef<'a> {
    pub element: &'a Element,
    pub parent: &'a Element,
    pub root: &'a Element,
}
impl<'a> FeatureRef<'a> {
    pub fn namespace(&self, node: &'a Element, prefix: &str) -> Option<&'a str> {
        node.namespace(prefix)
            .or_else(|| self.element.namespace(prefix))
            .or_else(|| self.parent.namespace(prefix))
            .or_else(|| self.root.namespace(prefix))
            .filter(|namespace| !namespace.is_empty())
    }
    fn id(&self) -> Option<&'a str> {
        self.element
            .attrs
            .iter()
            .find_map(|(key, value)| {
                let (prefix, local) = key.split_once(':')?;
                (local == "id" && is_gml(self.namespace(self.element, prefix))).then_some(value.as_str())
            })
            .or_else(|| {
                self.element
                    .attrs
                    .iter()
                    .find(|(key, _)| key == "fid")
                    .or_else(|| self.element.attrs.iter().find(|(key, _)| key == "id"))
                    .map(|(_, value)| value.as_str())
            })
    }
    pub fn property_kind(&self, property: &'a Element, model: &ApplicationSchema<'_>) -> Result<PropertyKind> {
        model.kind(&property.name, self.namespace(property, &property.prefix))
    }
}

fn feature_refs(root: &Element) -> Vec<FeatureRef<'_>> {
    let mut out = Vec::new();
    for parent in &root.children {
        let children = match parent.name.as_str() {
            "featureMember" | "member" => &parent.children[..parent.children.len().min(1)],
            "featureMembers" => &parent.children[..],
            _ => continue,
        };
        out.extend(children.iter().map(|element| FeatureRef { element, parent, root }));
    }
    if out.is_empty() && !root.name.ends_with("FeatureCollection") && root.children.iter().any(|c| geometry_child(c).is_some()) {
        out.push(FeatureRef { element: root, parent: root, root });
    }
    out
}

/// The geometry element inside a property element.
fn geometry_child(prop: &Element) -> Option<&Element> {
    prop.children.iter().find(|c| GEOMETRIES.contains(&c.name.as_str()))
}

/// Reads a GML file permissively for `TERRIO_WBVECTOR_FALLBACK=YES`, skipping per-layer CRS
/// uniformity checks and naming a single layer after the file stem.
pub(crate) fn read_permissive_fallback(path: &str) -> Result<Vec<Layer>> {
    let bytes = std::fs::read(path)?;
    let root = xml::parse(&xml::decode(&bytes))?;
    let mut layers = parse_impl(&root, None, None, &GmlOpenOptions::default(), false)?;
    if layers.len() == 1
        && let Some(stem) = Path::new(path).file_stem().and_then(|s| s.to_str())
        && !stem.is_empty()
    {
        layers[0].name = stem.to_string();
    }
    Ok(layers)
}

/// Parses a GML document into layers.
#[cfg(test)]
pub fn parse(root: &Element, xsd: Option<&Element>) -> Result<Vec<Layer>> {
    parse_impl(root, xsd, None, &GmlOpenOptions::default(), true)
}

/// Parses a GML document into layers with open options. `xsd` is the application schema; the
/// options' `xsd` location is not read here.
pub fn parse_with_options(root: &Element, xsd: Option<&Element>, options: &GmlOpenOptions) -> Result<Vec<Layer>> {
    parse_impl(root, xsd, None, options, true)
}

/// A WFS page, under the strict schema DescribeFeatureType gave. The WFS driver does not take
/// the GML open options.
pub(crate) fn parse_with_schema(root: &Element, schema: &ApplicationSchema<'_>) -> Result<Vec<Layer>> {
    parse_impl(root, None, Some(schema), &GmlOpenOptions::default(), true)
}

fn parse_impl(
    root: &Element,
    xsd: Option<&Element>,
    compiled: Option<&ApplicationSchema<'_>>,
    options: &GmlOpenOptions,
    strict_crs: bool,
) -> Result<Vec<Layer>> {
    let mut groups: Vec<(String, Vec<FeatureRef<'_>>)> = Vec::new();
    for feature in feature_refs(root) {
        match groups.iter_mut().find(|(name, _)| *name == feature.element.name) {
            Some((_, rows)) => rows.push(feature),
            None => groups.push((feature.element.name.clone(), vec![feature])),
        }
    }
    let collection_srs = envelope_srs_name(root.child("boundedBy"));
    let mut layers = Vec::new();
    for (name, features) in groups {
        let (owned, warning) = layer_model(xsd, &name, options)?;
        if let Some(warning) = warning {
            crate::warnings::warn(warning);
        }
        let model = compiled.or(owned.as_ref());
        let raws = features.into_iter().map(|feature| Raw::of(feature, compiled)).collect::<Result<Vec<_>>>()?;
        let mut scan = LayerScan::new(&name, model, compiled.is_some(), options, false);
        for raw in &raws {
            scan.observe(raw);
        }
        let mut plan = scan.finish(model, collection_srs, options, crate::warnings::warn)?;
        plan.declare_list_types();
        // One layer uses one coordinate convention. Refuse conflicting declarations,
        // including nested geometry members, before applying its shared XY normalization.
        if strict_crs {
            for raw in &raws {
                if let Some(node) = raw.geometry {
                    plan.check_geometry(node)?;
                }
            }
        }
        plan.warn_file_order(crate::warnings::warn);
        let mut layer = plan.layer.clone();
        let mut reading = plan.reading();
        for (fid, raw) in raws.iter().enumerate() {
            layer.push(plan.decode(&mut reading, fid, raw)?);
        }
        layers.push(layer);
    }
    if layers.is_empty() {
        return Err(Error::InvalidData("GML: no features".into()));
    }
    Ok(layers)
}

/// The application schema of feature type `name` in the schema document `xsd`, and the warning
/// to give when the document does not describe it although the `XSD` option named it.
fn layer_model<'x>(
    xsd: Option<&'x Element>,
    name: &str,
    options: &GmlOpenOptions,
) -> Result<(Option<ApplicationSchema<'x>>, Option<String>)> {
    // Local GML has historically inferred fields when its companion schema
    // depends on unavailable imports. A WFS read supplies a strict compiled model.
    match xsd.map(|schema| ApplicationSchema::compile(schema, name)).transpose() {
        Err(error @ Error::ResourceLimit(_)) => Err(error),
        Err(_) => {
            // The compiler's diagnostic is left out: it quotes names from a caller-chosen file.
            let warning = options.xsd.is_some().then(|| format!("GML: the XSD schema does not describe {name}; inferring its fields"));
            Ok((None, warning))
        }
        Ok(model) => Ok((model, None)),
    }
}

/// The `srsName` of the `Envelope` in a collection's `boundedBy`, the CRS of features whose
/// geometries name none.
fn envelope_srs_name(bounded_by: Option<&Element>) -> Option<&str> {
    bounded_by.and_then(|node| node.find("Envelope")).and_then(|node| node.attr("srsName"))
}

/// A feature's identifier, geometry and scalar properties.
struct Raw<'a> {
    id: Option<&'a str>,
    geometry: Option<&'a Element>,
    /// The scalar properties, in document order.
    values: Vec<(&'a str, Sub<'a>)>,
}

impl<'a> Raw<'a> {
    /// The identifier, geometry and scalar properties of a feature, under the strict schema of a
    /// WFS read when `compiled` gives one.
    fn of(feature: FeatureRef<'a>, compiled: Option<&ApplicationSchema<'_>>) -> Result<Self> {
        if let Some(model) = compiled
            && feature.namespace(feature.element, &feature.element.prefix) != model.namespace
        {
            return Err(Error::InvalidData("GML: feature namespace differs from application schema".into()));
        }
        let mut raw = Raw { id: feature.id(), geometry: None, values: Vec::new() };
        for property in &feature.element.children {
            if property.name == "gml_id" {
                return Err(Error::Unsupported("GML: application property gml_id conflicts with the source identifier".into()));
            }
            if let Some(model) = compiled {
                match feature.property_kind(property, model)? {
                    PropertyKind::Metadata => continue,
                    PropertyKind::Scalar(_) => {
                        if !property.children.is_empty() {
                            return Err(Error::Unsupported("GML: complex scalar properties are unsupported".into()));
                        }
                        raw.values.extend(Sub::of(property).map(|sub| (property.name.as_str(), sub)));
                    }
                    PropertyKind::Geometry(_) => {
                        if raw.geometry.is_none() {
                            raw.geometry = geometry_child(property);
                        }
                    }
                }
            } else if property.name != "boundedBy" {
                // The first geometry, as `first_geometry` finds it.
                match geometry_child(property) {
                    Some(geometry) if raw.geometry.is_none() => raw.geometry = Some(geometry),
                    None if property.children.is_empty() => raw.values.extend(Sub::of(property).map(|sub| (property.name.as_str(), sub))),
                    _ => {}
                }
            }
        }
        Ok(raw)
    }
}

/// The geometry element of a feature [`Raw::of`] takes without a strict schema: the first a
/// property other than `boundedBy` holds.
fn first_geometry(feature: &Element) -> Option<&Element> {
    feature.children.iter().filter(|property| property.name != "boundedBy").find_map(geometry_child)
}

/// What reading the features of a layer once learns before they are decoded: its fields and
/// their types (GDAL's prescan), and the CRS its geometries declare.
struct LayerScan {
    name: String,
    /// Whether a WFS read gave the strict schema, which keeps scalars.
    compiled: bool,
    always_string: bool,
    /// Whether the fields are found in the features rather than in a schema.
    inferred: bool,
    fields: Vec<(String, Scalar)>,
    index: std::collections::HashMap<String, usize>,
    /// The scalar type each inferred field's values make.
    types: Vec<super::csv::TypeInference>,
    /// GDAL's list inference, when some field needs it.
    inference: Option<Inference>,
    /// The first `srsName` a geometry declares.
    srs_name: Option<String>,
    /// Every `srsName` the geometries' elements declare, each once, in document order: kept by a
    /// streamed reading, which checks them against the layer's CRS without the geometries.
    reference_names: Option<Vec<String>>,
    /// Whether the first value of a field in some feature is an integer beyond 32 bits.
    wide: Vec<bool>,
    /// For each field, the feature it last had a value in, plus one.
    last: Vec<usize>,
    /// The features observed.
    count: usize,
}

impl LayerScan {
    /// The scan of layer `name` under its application schema `model`, if any. `compiled` tells a
    /// WFS read's strict schema; `reference_names` keeps the geometries' CRS names.
    fn new(name: &str, model: Option<&ApplicationSchema<'_>>, compiled: bool, options: &GmlOpenOptions, reference_names: bool) -> Self {
        // GML_FIELDTYPES=ALWAYS_STRING: every field holds its text as the document gives it,
        // the types a schema declares included (GDAL applies it to fields found without one).
        let always_string = !compiled && options.always_string();
        let text_scalar = Scalar::inferred(FieldType::Text);
        let fields: Vec<(String, Scalar)> = model
            .map(|model| model.scalars().map(|(name, scalar)| (name.into(), if always_string { text_scalar } else { scalar })).collect())
            .unwrap_or_default();
        let inferred = !compiled && fields.is_empty();
        let mut index = std::collections::HashMap::with_capacity(fields.len());
        for (i, (name, _)) in fields.iter().enumerate() {
            index.entry(name.clone()).or_insert(i);
        }
        // The list fields of a local file (a WFS read keeps scalars): those the schema declares,
        // or, without one, GDAL's inference, which goes on while GDAL reads the features.
        let infers_lists = !compiled
            && (inferred || fields.iter().any(|(name, _)| model.and_then(|model| model.list(name)) == Some(lists::ListRule::Infer)));
        let inference = infers_lists
            .then(|| if always_string { Inference::from_states(vec![State::String; fields.len()]) } else { Inference::new(fields.len()) });
        let n = fields.len();
        Self {
            name: name.into(),
            compiled,
            always_string,
            inferred,
            fields,
            index,
            types: Vec::new(),
            inference,
            srs_name: None,
            reference_names: reference_names.then(Vec::new),
            wide: vec![false; n],
            last: vec![0; n],
            count: 0,
        }
    }

    /// Learns from the next feature of the layer.
    fn observe(&mut self, raw: &Raw<'_>) {
        let mut names = Vec::new();
        if self.reference_names.is_some()
            && let Some(geometry) = raw.geometry
        {
            reference_names(geometry, &mut names);
        }
        self.observe_values(&raw.values, raw.geometry.and_then(srs_name_of), &names);
    }

    /// Learns from the next feature of the layer: its scalar properties, the first `srsName` its
    /// geometry declares and those its geometry's elements declare.
    fn observe_values(&mut self, values: &[(&str, Sub<'_>)], srs_name: Option<&str>, names: &[String]) {
        let fid = self.count;
        self.count += 1;
        if self.srs_name.is_none() {
            self.srs_name = srs_name.map(str::to_owned);
        }
        if let Some(known) = &mut self.reference_names {
            for name in names {
                // One beyond the most a stream takes is enough to refuse it.
                if known.len() <= MAX_REFERENCE_NAMES && !known.contains(name) {
                    known.push(name.clone());
                }
            }
        }
        for (key, sub) in values {
            let i = match self.index.get(*key) {
                Some(&i) => i,
                None if self.inferred => {
                    let i = self.fields.len();
                    self.fields.push(((*key).into(), Scalar::inferred(FieldType::Text)));
                    self.index.insert((*key).into(), i);
                    self.types.push(super::csv::TypeInference::default());
                    if let Some(inference) = &mut self.inference {
                        inference.push(if self.always_string { State::String } else { State::Untyped });
                    }
                    self.wide.push(false);
                    self.last.push(0);
                    i
                }
                None => continue,
            };
            if let Sub::Text(text) = sub {
                if self.inferred && !self.always_string {
                    // GDAL reads a number written with a leading zero (`0025`) as text.
                    if lists::has_leading_zero(text) {
                        self.types[i].set_text();
                    } else {
                        self.types[i].add(text);
                    }
                }
                // The value a feature sets is its first. A layer read whole tells wide integers
                // from its features.
                if self.reference_names.is_some() && self.last[i] != fid + 1 {
                    let text = self.fields[i].1.normalize(if self.inferred { text.trim() } else { text });
                    self.wide[i] |= text.parse::<i64>().is_ok_and(|v| i32::try_from(v).is_err());
                }
            }
            self.last[i] = fid + 1;
            if let Some(inference) = &mut self.inference {
                inference.add(fid, i, *sub);
            }
        }
    }

    /// The layer the observed features make: its fields, their types and its CRS, from the
    /// collection's `srsName` when no geometry declares one. Warnings go to `warn`.
    fn finish(
        mut self,
        model: Option<&ApplicationSchema<'_>>,
        collection_srs: Option<&str>,
        options: &GmlOpenOptions,
        mut warn: impl FnMut(String),
    ) -> Result<LayerPlan> {
        if self.inferred && !self.always_string {
            for ((_, scalar), t) in self.fields.iter_mut().zip(&self.types) {
                *scalar = Scalar::inferred(t.field_type());
            }
        }
        let rules: Vec<_> = self
            .fields
            .iter()
            .map(|(name, _)| {
                model.and_then(|model| model.list(name)).map(|rule| match rule {
                    lists::ListRule::Typed(_) if self.always_string => lists::ListRule::Typed(State::StringList),
                    rule => rule,
                })
            })
            .collect();
        let infer_fields: Vec<_> = rules.iter().map(|rule| self.inferred || *rule == Some(lists::ListRule::Infer)).collect();
        let typed = |rule: &Option<lists::ListRule>| match rule {
            Some(lists::ListRule::Typed(state)) => Some(*state),
            _ => None,
        };
        let (listed, prescan): (Vec<Option<State>>, _) = if self.compiled {
            (vec![None; self.fields.len()], None)
        } else if let Some(inference) = self.inference {
            let states = inference.into_states();
            let listed = states
                .iter()
                .zip(&rules)
                .zip(&infer_fields)
                .map(|((s, rule), infer)| if *infer { s.list_type().map(|_| *s) } else { typed(rule) })
                .collect();
            (listed, Some(states))
        } else {
            (rules.iter().map(typed).collect(), None)
        };
        let mut layer = Layer::new(&self.name);
        layer.add_field(FieldDef::new("gml_id", FieldType::Text));
        let mut list_types = Vec::new();
        for ((name, scalar), list) in self.fields.iter().zip(&listed) {
            match list.and_then(|s| s.list_type()) {
                Some(t) => {
                    layer.add_field(FieldDef::new(name, FieldType::Json));
                    list_types.push((name.clone(), t));
                }
                None => layer.add_field(FieldDef::new(name, scalar.field_type)),
            }
        }
        let srs_name = self.srs_name.or_else(|| collection_srs.map(str::to_owned));
        let srs = match srs_name.as_deref() {
            // A partially recognized compound reference would attach the wrong CRS to
            // three-dimensional coordinates. Refuse the entire declaration instead.
            Some(name)
                if {
                    let upper = name.trim().to_ascii_uppercase();
                    upper.starts_with("URN:OGC:DEF:CRS,") || (upper.starts_with("EPSG:") && upper.contains('+'))
                } =>
            {
                Some(parse_srs_name(name)?)
            }
            Some(name) => match parse_srs_name(name) {
                Ok(srs) => Some(srs),
                Err(_) => {
                    let shown = crate::vsi::redact_diagnostic_location(name);
                    let shown: String = shown.chars().take(120).flat_map(char::escape_debug).collect();
                    warn(format!("GML srsName '{shown}' cannot be resolved; reading features without a CRS"));
                    None
                }
            },
            None => None,
        };
        let authority_north_east =
            srs_name.as_deref().is_some_and(authority_axis_order) && srs.as_ref().is_some_and(SpatialRef::has_north_east_axis_order);
        let swap = options.swaps(authority_north_east);
        // Forced (or disabled) swapping applies to every geometry alike: only the automatic swap
        // needs one declared axis convention per layer.
        let convention = options.follows_declared_axes().then_some(authority_north_east);
        let dimension = if srs.as_ref().is_some_and(|srs| srs.compound_parts().is_some()) { 3 } else { 2 };
        if let Some(srs) = &srs {
            srs.apply_to_layer(&mut layer);
        }
        Ok(LayerPlan {
            layer,
            list_types,
            fields: self.fields,
            index: self.index,
            listed,
            prescan,
            infer_fields,
            always_string: self.always_string,
            inferred: self.inferred,
            compiled: self.compiled,
            srs_name,
            srs,
            convention,
            swap,
            north_east_declared: authority_north_east,
            dimension,
            wide: self.wide,
            reference_names: self.reference_names.unwrap_or_default(),
            count: self.count,
        })
    }
}

/// The most distinct `srsName` values the geometries of a layer read as a stream may declare;
/// layers with more are read whole.
const MAX_REFERENCE_NAMES: usize = 64;

/// Adds the `srsName` of a geometry element and of the elements under it to `names`, each once.
fn reference_names(node: &Element, names: &mut Vec<String>) {
    // Past the most a stream takes, the walk stops: the layer is read whole.
    if names.len() > MAX_REFERENCE_NAMES {
        return;
    }
    if let Some(name) = node.attr("srsName")
        && !names.iter().any(|known| known == name)
    {
        names.push(name.into());
    }
    for child in &node.children {
        reference_names(child, names);
    }
}

/// How the features of a layer are decoded: its schema and what its first reading found.
#[derive(Clone)]
struct LayerPlan {
    /// The layer, without features.
    layer: Layer,
    list_types: Vec<(String, crate::ops::vector_schema::OgrType)>,
    fields: Vec<(String, Scalar)>,
    index: std::collections::HashMap<String, usize>,
    /// The list type of each field that holds lists.
    listed: Vec<Option<State>>,
    /// The types GDAL's prescan gave, when it inferred lists.
    prescan: Option<Vec<State>>,
    infer_fields: Vec<bool>,
    always_string: bool,
    inferred: bool,
    compiled: bool,
    srs_name: Option<String>,
    srs: Option<SpatialRef>,
    convention: Option<bool>,
    swap: bool,
    /// Whether the layer, or a geometry checked so far, declares north/east authority order.
    north_east_declared: bool,
    dimension: usize,
    wide: Vec<bool>,
    reference_names: Vec<String>,
    count: usize,
}

impl LayerPlan {
    /// Records the OGR types of the list fields (see [`super::geojson::with_list_types`]).
    fn declare_list_types(&self) {
        if !self.list_types.is_empty() {
            super::geojson::declare_list_types(&self.layer.name, self.list_types.clone());
        }
    }

    /// Refuses a geometry whose CRS or axis convention differs from the layer's, or whose
    /// coordinates do not fill the layer's three dimensions.
    fn check_geometry(&mut self, node: &Element) -> Result<()> {
        check_geometry_reference(node, self.srs_name.as_deref(), self.srs.as_ref(), self.convention, &mut self.north_east_declared)?;
        if self.dimension == 3 {
            validate_geometry_dimensions(node, self.dimension)?;
        }
        Ok(())
    }

    /// Refuses a geometry `srsName` whose CRS or axis convention differs from the layer's (see
    /// [`check_reference_name`]).
    fn check_reference_name(&mut self, name: &str) -> Result<()> {
        check_reference_name(name, self.srs_name.as_deref(), self.srs.as_ref(), self.convention, &mut self.north_east_declared)
    }

    /// Warns, once the geometries are checked, when coordinates that a north/east CRS declares
    /// stay in file order.
    fn warn_file_order(&self, mut warn: impl FnMut(String)) {
        if self.north_east_declared && !self.swap {
            // The layer keeps a north/east CRS that terrio holds in east/north order.
            warn(format!(
                "GML: layer {} keeps its north/east coordinates in file order (SWAP_COORDINATES or \
                 INVERT_AXIS_ORDER_IF_LAT_LONG). If the file holds them north/east, its CRS no longer describes their order: \
                 set the intended source CRS before reprojecting (the CLI's --s-srs, or the source CRS argument of a \
                 reprojection in the bindings). A file that wrote them east/north, as older terrio versions did, needs nothing more",
                self.layer.name
            ));
        }
    }

    /// The names of the `Integer` fields holding values beyond 32 bits (64-bit in OGR terms).
    fn wide_fields(&self) -> impl Iterator<Item = &str> {
        self.fields.iter().zip(&self.listed).zip(&self.wide).filter_map(|(((name, scalar), list), wide)| {
            (*wide && list.is_none() && !self.always_string && scalar.field_type == FieldType::Integer).then_some(name.as_str())
        })
    }

    /// The list inference GDAL goes on with while it reads the features, from its prescan.
    fn reading(&self) -> Option<Inference> {
        self.prescan.clone().map(Inference::from_states)
    }

    /// Decodes the feature `fid` of the layer, in order: `reading` is [`Self::reading`], carried
    /// from feature to feature.
    fn decode(&self, reading: &mut Option<Inference>, fid: usize, raw: &Raw<'_>) -> Result<Feature> {
        let attributes = self.decode_attributes(reading, fid, raw)?;
        let geometry = raw.geometry.and_then(|node| self.decode_geometry(node));
        Ok(Feature { fid: fid as u64, geometry, attributes })
    }

    /// The geometry of a geometry element, in the layer's dimension and axis order.
    fn decode_geometry(&self, node: &Element) -> Option<Geometry> {
        geometry(node, self.dimension).map(|geometry| if self.swap { swap_xy(geometry) } else { geometry })
    }

    /// The attributes of the feature `fid` (see [`Self::decode`]): its `gml_id`, then its fields.
    fn decode_attributes(&self, reading: &mut Option<Inference>, fid: usize, raw: &Raw<'_>) -> Result<Vec<FieldValue>> {
        let prepared = self.prepare_attributes(raw);
        self.finish_attributes(reading, fid, raw, prepared)
    }

    /// What the attributes of a feature are before the reading of the features before it decides
    /// which scalar properties are kept: in any order, in parallel.
    fn prepare_attributes(&self, raw: &Raw<'_>) -> Prepared {
        let fields = &self.fields;
        let mut attributes = vec![FieldValue::Null; fields.len() + 1];
        attributes[0] = raw.id.map_or(FieldValue::Null, |id| FieldValue::Text(id.into()));
        let mut subs: Vec<Vec<Sub<'_>>> = vec![Vec::new(); fields.len()];
        let mut present = Vec::new();
        for (key, sub) in &raw.values {
            let Some(&i) = self.index.get(*key) else { continue };
            if subs[i].is_empty() {
                present.push(i);
            }
            subs[i].push(*sub);
        }
        let mut scalars = Vec::new();
        for &i in &present {
            let values = &subs[i];
            if let Some(list) = self.listed[i] {
                attributes[i + 1] = if self.always_string { lists::verbatim_string_list(values) } else { lists::list_value(values, list) };
                continue;
            }
            // GDAL sets a scalar property's first value, unless its reading made it a list.
            let value = match values.first() {
                Some(Sub::Text(text)) => Some(self.scalar_value(i, text)),
                _ => None,
            };
            scalars.push(ScalarProperty { field: i, count: values.len(), value });
        }
        Prepared { attributes, scalars }
    }

    /// The value of the scalar property of field `i` whose text is `text`.
    fn scalar_value(&self, i: usize, text: &str) -> Result<FieldValue> {
        if self.always_string {
            return Ok(FieldValue::Text(text.into()));
        }
        let (name, scalar) = &self.fields[i];
        let text = scalar.normalize(if self.inferred { text.trim() } else { text });
        let parsed = if text.is_empty() { FieldValue::Null } else { value(&text, scalar.field_type) };
        if self.compiled
            && !text.is_empty()
            && ((matches!(scalar.field_type, FieldType::Integer | FieldType::Float) && matches!(&parsed, FieldValue::Text(_)))
                || scalar.field_type == FieldType::Boolean && !matches!(text.as_ref(), "true" | "false" | "1" | "0"))
        {
            return Err(Error::InvalidData(format!("WFS: malformed value for field {name}")));
        }
        Ok(parsed)
    }

    /// The attributes of the feature `fid` that `prepared` prepared from `raw`, in order (see
    /// [`Self::decode_attributes`]).
    fn finish_attributes(&self, reading: &mut Option<Inference>, fid: usize, raw: &Raw<'_>, prepared: Prepared) -> Result<Vec<FieldValue>> {
        let Prepared { mut attributes, scalars } = prepared;
        if let Some(reading) = reading {
            for (key, sub) in &raw.values {
                if let Some(&i) = self.index.get(*key) {
                    reading.add(fid, i, *sub);
                }
            }
        }
        for ScalarProperty { field: i, count, value } in scalars {
            let read = self
                .prescan
                .as_ref()
                .zip(reading.as_ref())
                .filter(|_| self.infer_fields[i])
                .and_then(|(p, r)| lists::scalar_read(p[i], r.state(i), count));
            if read == Some(false) {
                continue;
            }
            if let Some(value) = value {
                attributes[i + 1] = value?;
            }
        }
        Ok(attributes)
    }
}

/// The attributes of a feature, prepared (see [`LayerPlan::prepare_attributes`]): the
/// identifier and lists set, and the scalar properties that its reading may keep.
pub(super) struct Prepared {
    attributes: Vec<FieldValue>,
    scalars: Vec<ScalarProperty>,
}

/// A scalar property of a feature: its field, how many times the feature gives it and the
/// value of the first, if it is not nil.
struct ScalarProperty {
    field: usize,
    count: usize,
    value: Option<Result<FieldValue>>,
}

fn validate_geometry_dimensions(node: &Element, dimension: usize) -> Result<()> {
    let dimension = node.attr("srsDimension").and_then(|value| value.parse().ok()).unwrap_or(dimension);
    match node.name.as_str() {
        "MultiPoint" | "MultiLineString" | "MultiCurve" | "MultiPolygon" | "MultiSurface" | "CompositeSurface" | "MultiGeometry"
        | "GeometryCollection" => {
            for member in &node.children {
                if member.name.ends_with("Members") {
                    for child in &member.children {
                        validate_geometry_dimensions(child, dimension)?;
                    }
                } else if member.name.ends_with("Member")
                    && let Some(child) = member.children.first()
                {
                    validate_geometry_dimensions(child, dimension)?;
                }
            }
            Ok(())
        }
        "OrientableSurface" => {
            if let Some(surface) = node.find("Polygon").or_else(|| node.find("Surface")) {
                validate_geometry_dimensions(surface, dimension)?;
            }
            Ok(())
        }
        "Polygon" | "Surface" => {
            let patch = node.find("PolygonPatch").unwrap_or(node);
            for boundary in patch
                .children
                .iter()
                .filter(|child| matches!(child.name.as_str(), "exterior" | "outerBoundaryIs" | "interior" | "innerBoundaryIs"))
            {
                validate_coordinate_dimensions(boundary, dimension)?;
            }
            Ok(())
        }
        "Point" | "LineString" | "Curve" | "LinearRing" | "CompositeCurve" => validate_coordinate_dimensions(node, dimension),
        _ => Ok(()),
    }
}

fn validate_coordinate_dimensions(node: &Element, dimension: usize) -> Result<()> {
    let dimension = node.attr("srsDimension").and_then(|value| value.parse().ok()).unwrap_or(dimension);
    if matches!(node.name.as_str(), "pos" | "posList") {
        let dimension = dimension.max(2);
        let mut count = 0usize;
        for value in node.text.split_ascii_whitespace() {
            value.parse::<f64>().map_err(|_| Error::InvalidData("GML: invalid coordinate value".into()))?;
            count += 1;
        }
        if !count.is_multiple_of(dimension) {
            return Err(Error::InvalidData(format!("GML: {count} coordinate values do not form complete {dimension}-dimensional tuples")));
        }
    } else if !matches!(node.name.as_str(), "coordinates" | "coord") {
        for child in &node.children {
            validate_coordinate_dimensions(child, dimension)?;
        }
    }
    Ok(())
}

/// Refuses a geometry whose CRS differs from the layer's, or, when `convention` gives the layer's
/// declared north/east authority order, whose declared axis order differs from it. Sets
/// `north_east_declared` when a differing reference declares north/east authority order.
fn check_geometry_reference(
    node: &Element,
    reference: Option<&str>,
    layer_srs: Option<&SpatialRef>,
    convention: Option<bool>,
    north_east_declared: &mut bool,
) -> Result<()> {
    if let Some(name) = node.attr("srsName") {
        check_reference_name(name, reference, layer_srs, convention, north_east_declared)?;
    }
    for child in &node.children {
        check_geometry_reference(child, reference, layer_srs, convention, north_east_declared)?;
    }
    Ok(())
}

/// Refuses a geometry `srsName` that differs from the layer's `reference` and names another CRS,
/// or, when `convention` gives the layer's declared north/east authority order, another axis
/// order. Sets `north_east_declared` when a differing name declares north/east authority order.
fn check_reference_name(
    name: &str,
    reference: Option<&str>,
    layer_srs: Option<&SpatialRef>,
    convention: Option<bool>,
    north_east_declared: &mut bool,
) -> Result<()> {
    if Some(name) == reference {
        return Ok(());
    }
    let srs = parse_srs_name(name).map_err(|_| Error::Unsupported("GML: a differing geometry CRS cannot be resolved".into()))?;
    let layer_srs =
        layer_srs.ok_or_else(|| Error::Unsupported("GML: layer CRS is unresolved; cannot validate a differing geometry CRS".into()))?;
    if !layer_srs.same_as(&srs) {
        return Err(Error::Unsupported("GML: mixed coordinate reference systems within a layer".into()));
    }
    let north_east = authority_axis_order(name) && srs.has_north_east_axis_order();
    *north_east_declared |= north_east;
    if convention.is_some_and(|convention| north_east != convention) {
        return Err(Error::Unsupported(
            "GML: mixed coordinate axis conventions within a layer; set SWAP_COORDINATES=YES or NO to read them as one convention".into(),
        ));
    }
    Ok(())
}

fn value(v: &str, t: FieldType) -> FieldValue {
    match t {
        FieldType::Integer => v.parse().map_or_else(|_| FieldValue::Text(v.into()), FieldValue::Integer),
        FieldType::Float => v.parse().map_or_else(|_| FieldValue::Text(v.into()), FieldValue::Float),
        FieldType::Boolean => FieldValue::Boolean(matches!(v, "true" | "1")),
        FieldType::Date => FieldValue::Date(v.into()),
        FieldType::DateTime => FieldValue::DateTime(v.replace('/', "-")),
        _ => FieldValue::Text(v.into()),
    }
}

/// The CRS declaration the single-type GML collection parser will use.
pub(crate) fn collection_srs_name<'a>(root: &'a Element, model: &ApplicationSchema<'_>) -> Result<Option<&'a str>> {
    for feature in feature_refs(root) {
        if feature.namespace(feature.element, &feature.element.prefix) != model.namespace {
            return Err(Error::InvalidData("WFS: GetFeature returned a different feature namespace".into()));
        }
        for property in &feature.element.children {
            if matches!(feature.property_kind(property, model)?, PropertyKind::Geometry(_))
                && let Some(srs) = geometry_child(property).and_then(srs_name_of)
            {
                return Ok(Some(srs));
            }
        }
    }
    Ok(root.child("boundedBy").and_then(|node| node.find("Envelope")).and_then(|node| node.attr("srsName")))
}

fn srs_name_of(g: &Element) -> Option<&str> {
    g.attr("srsName").or_else(|| g.children.iter().find_map(srs_name_of))
}

/// GML 2 also uses the pre-URN OGC EPSG dictionary URL (GDAL 3.13.3).
/// This identifier keeps traditional XY order and does not fetch the dictionary.
pub(crate) fn parse_srs_name(name: &str) -> Result<SpatialRef> {
    let name = name.trim();
    for prefix in ["http://www.opengis.net/gml/srs/epsg.xml#", "https://www.opengis.net/gml/srs/epsg.xml#"] {
        if let Some(code) = name.strip_prefix(prefix)
            && !code.is_empty()
            && code.bytes().all(|byte| byte.is_ascii_digit())
        {
            return SpatialRef::parse_literal(&format!("EPSG:{code}"));
        }
    }
    SpatialRef::parse_literal(name)
}

/// EPSG, ESRI and IAU URNs and modern URLs declare authority axis order.
/// Short identifiers, legacy EPSG URLs and OGC CRS84/CRS27/CRS83 retain XY.
pub(crate) fn authority_axis_order(srs_name: &str) -> bool {
    let s = srs_name.to_ascii_lowercase();
    (s.starts_with("urn:") || s.contains("/def/crs/"))
        && ["epsg", "esri", "iau_2015", "/def/crs/iau/", ":iau:"].iter().any(|authority| s.contains(authority))
}

fn swap_xy(g: Geometry) -> Geometry {
    crate::ops::vector_geom::swap_xy(g)
}

/// Inherited coordinate dimension and whether an ancestor explicitly declared `srsDimension`.
#[derive(Clone, Copy)]
struct DimCtx {
    dim: usize,
    explicit: bool,
}

impl DimCtx {
    fn inherit(self, e: &Element) -> Self {
        match e.attr("srsDimension").and_then(|d| d.parse().ok()) {
            Some(dim) => Self { dim, explicit: true },
            None => self,
        }
    }
}

/// Parses a coordinate list: `pos`, `posList`, GML 2 `coordinates` and `coord` elements under an
/// element, in document order.
fn coords(e: &Element, ctx: DimCtx) -> Vec<Coord> {
    let ctx = ctx.inherit(e);
    let mut out = Vec::new();
    match e.name.as_str() {
        "pos" => {
            let tokens: Vec<&str> = e.text.split_ascii_whitespace().collect();
            let nums: Vec<f64> = tokens.iter().filter_map(|t| t.parse().ok()).collect();
            // A single <gml:pos> with three valid numbers and no explicit srsDimension is 3D,
            // matching GDAL 3.13.3 for both GML layer reads and OGR_G_CreateFromGML.
            let dim = if !ctx.explicit && ctx.dim == 2 && tokens.len() == 3 && nums.len() == 3 { 3 } else { ctx.dim.max(2) };
            for c in nums.chunks_exact(dim) {
                out.push(Coord { x: c[0], y: c[1], z: (dim > 2).then(|| c[2]), m: None });
            }
        }
        "posList" => {
            let nums: Vec<f64> = e.text.split_ascii_whitespace().filter_map(|t| t.parse().ok()).collect();
            let dim = if ctx.dim < 2 { 2 } else { ctx.dim };
            for c in nums.chunks_exact(dim) {
                out.push(Coord { x: c[0], y: c[1], z: (dim > 2).then(|| c[2]), m: None });
            }
        }
        "coordinates" => {
            let cs = e.attr("cs").unwrap_or(",");
            let ts = e.attr("ts").unwrap_or(" ");
            let decimal = e.attr("decimal").unwrap_or(".");
            let tuples: Vec<&str> =
                if ts.trim().is_empty() { e.text.split_whitespace().collect() } else { e.text.split(ts).map(str::trim).collect() };
            for t in tuples.into_iter().filter(|t| !t.is_empty()) {
                let nums: Vec<f64> = t.split(cs).filter_map(|n| n.trim().replace(decimal, ".").parse().ok()).collect();
                if nums.len() >= 2 {
                    out.push(Coord { x: nums[0], y: nums[1], z: nums.get(2).copied(), m: None });
                }
            }
        }
        "coord" => {
            let n = |k: &str| e.child_text(k).and_then(|t| t.parse().ok());
            if let (Some(x), Some(y)) = (n("X"), n("Y")) {
                out.push(Coord { x, y, z: n("Z"), m: None });
            }
        }
        _ => {
            for c in &e.children {
                out.extend(coords(c, ctx));
            }
        }
    }
    out
}

/// Strictly validates coordinate tokens and tuple lengths under a standalone GML geometry,
/// rejecting non-finite tokens, excess values in `<pos>`, and incomplete tuples in `<posList>`.
fn validate_geometry_coords(e: &Element, ctx: DimCtx) -> Result<()> {
    let ctx = ctx.inherit(e);
    match e.name.as_str() {
        "pos" => {
            let mut count = 0usize;
            for tok in e.text.split_ascii_whitespace() {
                if tok.parse::<f64>().ok().filter(|v| v.is_finite()).is_none() {
                    return Err(Error::InvalidData(format!("GML: invalid coordinate value '{tok}' in <pos>")));
                }
                count += 1;
            }
            let dim = if !ctx.explicit && ctx.dim == 2 && count == 3 { 3 } else { ctx.dim.max(2) };
            if count != dim {
                return Err(Error::InvalidData(format!("GML: expected {dim} coordinate values in <pos>, got {count}")));
            }
        }
        "posList" => {
            let mut count = 0usize;
            for tok in e.text.split_ascii_whitespace() {
                if tok.parse::<f64>().ok().filter(|v| v.is_finite()).is_none() {
                    return Err(Error::InvalidData(format!("GML: invalid coordinate value '{tok}' in <posList>")));
                }
                count += 1;
            }
            let dim = ctx.dim.max(2);
            if !count.is_multiple_of(dim) {
                return Err(Error::InvalidData(format!("GML: <posList> coordinate count {count} is not a multiple of dimension {dim}")));
            }
        }
        "coordinates" => {
            let cs = e.attr("cs").unwrap_or(",");
            let ts = e.attr("ts").unwrap_or(" ");
            let decimal = e.attr("decimal").unwrap_or(".");
            let tuples: Vec<&str> =
                if ts.trim().is_empty() { e.text.split_whitespace().collect() } else { e.text.split(ts).map(str::trim).collect() };
            for t in tuples.into_iter().filter(|t| !t.is_empty()) {
                let mut count = 0usize;
                for n in t.split(cs) {
                    let s = n.trim().replace(decimal, ".");
                    if s.parse::<f64>().ok().filter(|v| v.is_finite()).is_none() {
                        return Err(Error::InvalidData(format!("GML: invalid coordinate value '{}' in <coordinates>", n.trim())));
                    }
                    count += 1;
                }
                if count < 2 {
                    return Err(Error::InvalidData("GML: incomplete coordinate tuple in <coordinates>".into()));
                }
            }
        }
        "coord" => {
            for k in ["X", "Y", "Z"] {
                if let Some(t) = e.child_text(k)
                    && t.trim().parse::<f64>().ok().filter(|v| v.is_finite()).is_none()
                {
                    return Err(Error::InvalidData(format!("GML: invalid coordinate value '{}' in <{k}>", t.trim())));
                }
            }
        }
        _ => {
            for c in &e.children {
                validate_geometry_coords(c, ctx)?;
            }
        }
    }
    Ok(())
}

fn stitch_linestring(segments: Vec<Vec<Coord>>) -> Vec<Coord> {
    let mut out: Vec<Coord> = Vec::new();
    for seg in segments {
        for (i, c) in seg.into_iter().enumerate() {
            if i == 0 && out.last().is_some_and(|prev| crate::vector::coord_eq(prev, &c)) {
                continue;
            }
            out.push(c);
        }
    }
    out
}

fn parse_curve_segment(e: &Element, ctx: DimCtx) -> std::result::Result<CurveSegment, String> {
    let ctx = ctx.inherit(e);
    match e.name.as_str() {
        "LineStringSegment" | "LineString" => Ok(CurveSegment::LineString(coords(e, ctx))),
        "Arc" => {
            let cs = coords(e, ctx);
            if cs.len() == 3 {
                Ok(CurveSegment::CircularString(cs))
            } else {
                Err(format!("GML: invalid Arc segment (expected 3 positions, got {})", cs.len()))
            }
        }
        "ArcString" => {
            let cs = coords(e, ctx);
            if crate::vector::curve::is_valid_circular_string_len(cs.len()) {
                Ok(CurveSegment::CircularString(cs))
            } else {
                Err(format!("GML: invalid ArcString segment (expected 0 or an odd number >= 3 of positions, got {})", cs.len()))
            }
        }
        "Circle" => {
            let cs = coords(e, ctx);
            if cs.len() == 3 {
                Ok(CurveSegment::CircularString(crate::vector::curve::circle_from_three_points(&cs[0], &cs[1], &cs[2])))
            } else if crate::vector::curve::is_valid_circular_string_len(cs.len()) {
                Ok(CurveSegment::CircularString(cs))
            } else {
                Err(format!("GML: invalid Circle segment (expected 3 or an odd number >= 3 of positions, got {})", cs.len()))
            }
        }
        "CircleByCenterPoint" => {
            let center =
                coords(e, ctx).into_iter().next().ok_or_else(|| "GML: CircleByCenterPoint is missing center position".to_string())?;
            let radius: f64 = e
                .child_text("radius")
                .and_then(|t| t.trim().parse().ok())
                .ok_or_else(|| "GML: CircleByCenterPoint has missing or invalid radius".to_string())?;
            if !radius.is_finite() || radius <= 0.0 {
                return Err("GML: CircleByCenterPoint radius must be a positive finite number".into());
            }
            Ok(CurveSegment::CircularString(crate::vector::curve::circle_by_center_point(&center, radius)))
        }
        "ArcByCenterPoint" => {
            let center = coords(e, ctx).into_iter().next().ok_or_else(|| "GML: ArcByCenterPoint is missing center position".to_string())?;
            let radius: f64 = e
                .child_text("radius")
                .and_then(|t| t.trim().parse().ok())
                .ok_or_else(|| "GML: ArcByCenterPoint has missing or invalid radius".to_string())?;
            let start_deg: f64 = e
                .child_text("startAngle")
                .and_then(|t| t.trim().parse().ok())
                .ok_or_else(|| "GML: ArcByCenterPoint has missing or invalid startAngle".to_string())?;
            let end_deg: f64 = e
                .child_text("endAngle")
                .and_then(|t| t.trim().parse().ok())
                .ok_or_else(|| "GML: ArcByCenterPoint has missing or invalid endAngle".to_string())?;
            if !radius.is_finite() || radius <= 0.0 || !start_deg.is_finite() || !end_deg.is_finite() {
                return Err("GML: ArcByCenterPoint requires a positive finite radius and finite angles".into());
            }
            Ok(CurveSegment::CircularString(crate::vector::curve::arc_by_center_point(
                &center,
                radius,
                start_deg.to_radians(),
                end_deg.to_radians(),
            )))
        }
        other => Err(format!("GML: unsupported curve segment <{other}>")),
    }
}

fn check_contiguous_segments(segs: &[CurveSegment]) -> std::result::Result<(), String> {
    let mut prev_end: Option<&Coord> = None;
    for seg in segs {
        if let (Some(prev), Some(start)) = (prev_end, seg.coords().first())
            && !crate::vector::coord_spatial_eq(prev, start)
        {
            return Err("GML: consecutive curve segments are not contiguous".into());
        }
        if let Some(end) = seg.coords().last() {
            prev_end = Some(end);
        }
    }
    Ok(())
}

fn collapse_segments(segs: Vec<CurveSegment>) -> std::result::Result<Curve, String> {
    if segs.is_empty() {
        return Err("GML: curve has no segments".into());
    }
    check_contiguous_segments(&segs)?;
    if segs.iter().all(|s| matches!(s, CurveSegment::LineString(_))) {
        let lines = segs
            .into_iter()
            .map(|s| match s {
                CurveSegment::LineString(cs) => cs,
                CurveSegment::CircularString(_) => unreachable!(),
            })
            .collect();
        return Ok(Curve::LineString(stitch_linestring(lines)));
    }
    if segs.len() == 1 {
        return Ok(match segs.into_iter().next().unwrap() {
            CurveSegment::LineString(cs) => Curve::LineString(cs),
            CurveSegment::CircularString(cs) => Curve::CircularString(cs),
        });
    }
    Ok(Curve::CompoundCurve(segs))
}

fn parse_curve_element(e: &Element, ctx: DimCtx) -> std::result::Result<Curve, String> {
    let ctx = ctx.inherit(e);
    match e.name.as_str() {
        "LineString" | "LinearRing" => Ok(Curve::LineString(coords(e, ctx))),
        "Curve" => {
            if let Some(segments) = e.child("segments") {
                let mut segs = Vec::new();
                for child in &segments.children {
                    segs.push(parse_curve_segment(child, ctx)?);
                }
                if !segs.is_empty() {
                    return collapse_segments(segs);
                }
                // Match CompositeCurve and GDAL 3.13.3: an empty <gml:segments/> decodes as an empty LineString.
                return Ok(Curve::LineString(Vec::new()));
            }
            Ok(Curve::LineString(coords(e, ctx)))
        }
        "CompositeCurve" => {
            let mut segs = Vec::new();
            let mut saw_member = false;
            for m in &e.children {
                if m.name == "curveMember"
                    && let Some(child) = m.children.first()
                {
                    saw_member = true;
                    let curve = parse_curve_element(child, ctx)?;
                    match curve {
                        Curve::LineString(cs) => segs.push(CurveSegment::LineString(cs)),
                        Curve::CircularString(cs) => segs.push(CurveSegment::CircularString(cs)),
                        Curve::CompoundCurve(inner) => segs.extend(inner),
                    }
                }
            }
            if !segs.is_empty() {
                collapse_segments(segs)
            } else if saw_member {
                Err("GML: CompositeCurve members produced no curve segments".into())
            } else {
                Ok(Curve::LineString(coords(e, ctx)))
            }
        }
        "Arc" | "ArcString" | "Circle" | "ArcByCenterPoint" | "CircleByCenterPoint" | "LineStringSegment" => parse_curve_segment(e, ctx)
            .map(|s| match s {
                CurveSegment::LineString(cs) => Curve::LineString(cs),
                CurveSegment::CircularString(cs) => Curve::CircularString(cs),
            }),
        other => Err(format!("GML: unsupported curve element <{other}>")),
    }
}

fn check_ring_closed(c: &Curve, accept_unclosed_ring: bool) -> std::result::Result<(), String> {
    if !c.is_closed() {
        if accept_unclosed_ring {
            crate::warnings::warn("GML: non-closed ring detected".into());
        } else {
            return Err("GML: non-closed ring detected".into());
        }
    }
    Ok(())
}

fn boundary_curve(e: &Element, ctx: DimCtx, accept_unclosed_ring: bool) -> std::result::Result<Curve, String> {
    let ctx = ctx.inherit(e);
    let curve = if let Some(ring_el) = e.child("Ring") {
        let rctx = ctx.inherit(ring_el);
        let mut segs = Vec::new();
        for m in &ring_el.children {
            if m.name == "curveMember"
                && let Some(child) = m.children.first()
            {
                let curve = parse_curve_element(child, rctx)?;
                match curve {
                    Curve::LineString(cs) => segs.push(CurveSegment::LineString(cs)),
                    Curve::CircularString(cs) => segs.push(CurveSegment::CircularString(cs)),
                    Curve::CompoundCurve(inner) => segs.extend(inner),
                }
            }
        }
        collapse_segments(segs)?
    } else {
        Curve::LineString(coords(e, ctx))
    };
    check_ring_closed(&curve, accept_unclosed_ring)?;
    Ok(curve)
}

fn polygon_or_curve_surface(e: &Element, ctx: DimCtx, accept_unclosed_ring: bool) -> std::result::Result<Surface, String> {
    let ctx = ctx.inherit(e);
    let ext_el = e
        .child("exterior")
        .or_else(|| e.child("outerBoundaryIs"))
        .ok_or_else(|| format!("GML: <{}> is missing exterior boundary", e.name))?;
    let exterior = boundary_curve(ext_el, ctx, accept_unclosed_ring)?;
    let mut interiors = Vec::new();
    for x in e.children.iter().filter(|c| c.name == "interior" || c.name == "innerBoundaryIs") {
        interiors.push(boundary_curve(x, ctx, accept_unclosed_ring)?);
    }
    let is_linear = matches!(exterior, Curve::LineString(_)) && interiors.iter().all(|r| matches!(r, Curve::LineString(_)));
    if is_linear {
        let Curve::LineString(ext_cs) = exterior else { unreachable!() };
        let int_rings = interiors
            .into_iter()
            .map(|r| match r {
                Curve::LineString(cs) => crate::vector::open_ring(cs),
                _ => unreachable!(),
            })
            .collect();
        Ok(Surface::Polygon { exterior: crate::vector::open_ring(ext_cs), interiors: int_rings })
    } else {
        Ok(Surface::CurvePolygon { exterior, interiors })
    }
}

/// The geometries held by the member properties of a multi-geometry.
fn members(e: &Element, ctx: DimCtx) -> Vec<Geometry> {
    let mut out = Vec::new();
    for m in &e.children {
        if m.name.ends_with("Members") {
            out.extend(m.children.iter().filter_map(|g| geometry_with_dim(g, ctx)));
        } else if m.name.ends_with("Member") {
            out.extend(m.children.first().and_then(|g| geometry_with_dim(g, ctx)));
        }
    }
    out
}

/// Parses a GML geometry element, preserving circular-arc curves (`CircularString`,
/// `CompoundCurve`, `CurvePolygon`, `MultiCurve`, `MultiSurface`).
pub fn geometry(e: &Element, dim: usize) -> Option<Geometry> {
    geometry_with_dim(e, DimCtx { dim, explicit: false })
}

enum GmlGeomError {
    UnsupportedElement(String),
    Invalid(String),
}

impl GmlGeomError {
    fn into_message(self) -> String {
        match self {
            Self::UnsupportedElement(name) => format!("GML: unsupported geometry element <{name}>"),
            Self::Invalid(msg) => msg,
        }
    }
}

impl From<String> for GmlGeomError {
    fn from(msg: String) -> Self {
        Self::Invalid(msg)
    }
}

fn geometry_with_dim(e: &Element, ctx: DimCtx) -> Option<Geometry> {
    match decode_geometry_element(e, ctx, true) {
        Ok(geom) => Some(geom),
        Err(GmlGeomError::UnsupportedElement(_)) => None,
        Err(GmlGeomError::Invalid(msg)) => {
            crate::warnings::warn(msg);
            None
        }
    }
}

fn decode_geometry_element(e: &Element, ctx: DimCtx, accept_unclosed_ring: bool) -> std::result::Result<Geometry, GmlGeomError> {
    let ctx = ctx.inherit(e);
    Ok(match e.name.as_str() {
        "Point" => {
            let pt = coords(e, ctx).into_iter().next().ok_or_else(|| GmlGeomError::Invalid("GML: Point has no coordinate".into()))?;
            Geometry::Point(pt)
        }
        "LineString" => Geometry::LineString(coords(e, ctx)),
        "LinearRing" => {
            let cs = coords(e, ctx);
            check_ring_closed(&Curve::LineString(cs.clone()), accept_unclosed_ring)?;
            Geometry::LineString(cs)
        }
        "Curve" | "CompositeCurve" | "Arc" | "ArcString" | "Circle" | "ArcByCenterPoint" | "CircleByCenterPoint" => {
            parse_curve_element(e, ctx)?.into_geometry()
        }
        "Polygon" => polygon_or_curve_surface(e, ctx, accept_unclosed_ring)?.into_geometry(),
        "Surface" => {
            let patches: Vec<&Element> =
                e.child("patches").map(|p| p.children.iter().filter(|c| c.name == "PolygonPatch").collect()).unwrap_or_default();
            if patches.len() > 1 {
                let mut surfaces = Vec::with_capacity(patches.len());
                for p in patches {
                    surfaces.push(polygon_or_curve_surface(p, ctx, accept_unclosed_ring)?);
                }
                if surfaces.iter().all(|s| matches!(s, Surface::Polygon { .. })) {
                    Geometry::MultiPolygon(
                        surfaces
                            .into_iter()
                            .map(|s| match s {
                                Surface::Polygon { exterior, interiors } => (exterior, interiors),
                                _ => unreachable!(),
                            })
                            .collect(),
                    )
                } else {
                    Geometry::MultiSurface(surfaces)
                }
            } else {
                let target = patches.into_iter().next().or_else(|| e.find("PolygonPatch")).unwrap_or(e);
                polygon_or_curve_surface(target, ctx, accept_unclosed_ring)?.into_geometry()
            }
        }
        "OrientableSurface" => {
            let target = e
                .find("Polygon")
                .or_else(|| e.find("Surface"))
                .ok_or_else(|| GmlGeomError::Invalid("GML: OrientableSurface has no Polygon or Surface child".into()))?;
            decode_geometry_element(target, ctx, accept_unclosed_ring)?
        }
        "MultiPoint" => Geometry::MultiPoint(
            members(e, ctx)
                .into_iter()
                .flat_map(|g| match g {
                    Geometry::Point(c) => vec![c],
                    Geometry::MultiPoint(cs) => cs,
                    _ => vec![],
                })
                .collect(),
        ),
        "MultiLineString" | "MultiCurve" => {
            let parts = members(e, ctx);
            let has_curve = parts.iter().any(Geometry::is_curved);
            if has_curve {
                let curves = parts
                    .into_iter()
                    .flat_map(|g| match g {
                        Geometry::LineString(cs) => vec![Curve::LineString(cs)],
                        Geometry::CircularString(cs) => vec![Curve::CircularString(cs)],
                        Geometry::CompoundCurve(segs) => vec![Curve::CompoundCurve(segs)],
                        Geometry::MultiLineString(ls) => ls.into_iter().map(Curve::LineString).collect(),
                        Geometry::MultiCurve(cs) => cs,
                        _ => vec![],
                    })
                    .collect();
                Geometry::MultiCurve(curves)
            } else {
                Geometry::MultiLineString(
                    parts
                        .into_iter()
                        .flat_map(|g| match g {
                            Geometry::LineString(cs) => vec![cs],
                            Geometry::MultiLineString(ls) => ls,
                            _ => vec![],
                        })
                        .collect(),
                )
            }
        }
        "MultiPolygon" | "MultiSurface" | "CompositeSurface" => {
            let parts = members(e, ctx);
            let has_curve = parts.iter().any(Geometry::is_curved);
            if has_curve {
                let surfaces = parts
                    .into_iter()
                    .flat_map(|g| match g {
                        Geometry::Polygon { exterior, interiors } => vec![Surface::Polygon { exterior, interiors }],
                        Geometry::CurvePolygon { exterior, interiors } => vec![Surface::CurvePolygon { exterior, interiors }],
                        Geometry::MultiPolygon(ps) => {
                            ps.into_iter().map(|(exterior, interiors)| Surface::Polygon { exterior, interiors }).collect()
                        }
                        Geometry::MultiSurface(ss) => ss,
                        _ => vec![],
                    })
                    .collect();
                Geometry::MultiSurface(surfaces)
            } else {
                Geometry::MultiPolygon(
                    parts
                        .into_iter()
                        .flat_map(|g| match g {
                            Geometry::Polygon { exterior, interiors } => vec![(exterior, interiors)],
                            Geometry::MultiPolygon(ps) => ps,
                            _ => vec![],
                        })
                        .collect(),
                )
            }
        }
        "MultiGeometry" | "GeometryCollection" => Geometry::GeometryCollection(members(e, ctx)),
        other => return Err(GmlGeomError::UnsupportedElement(other.to_string())),
    })
}

fn resolve_geometry_srs(name: &str) -> Result<Option<SpatialRef>> {
    let upper = name.trim().to_ascii_uppercase();
    if upper.starts_with("URN:OGC:DEF:CRS,") || (upper.starts_with("EPSG:") && upper.contains('+')) {
        return Ok(Some(parse_srs_name(name)?));
    }
    match parse_srs_name(name) {
        Ok(srs) => Ok(Some(srs)),
        Err(_) => {
            let shown = crate::vsi::redact_diagnostic_location(name);
            let shown: String = shown.chars().take(120).flat_map(char::escape_debug).collect();
            crate::warnings::warn(format!("GML srsName '{shown}' cannot be resolved; reading geometry without axis normalization"));
            Ok(None)
        }
    }
}

/// Axis-swap state inherited from an ancestor or declared on the current geometry element.
#[derive(Clone, Copy)]
enum InheritedSwap {
    /// No `srsName` seen on this element or its ancestors.
    None,
    /// An `srsName` was seen, but could not be resolved (warning already emitted).
    Unresolved,
    /// An `srsName` resolved with this swap decision.
    Resolved(bool),
}

fn srs_dim_and_swap(name: &str, options: &GmlGeometryReadOptions) -> Result<(usize, Option<bool>)> {
    let srs = resolve_geometry_srs(name)?;
    let dim = if srs.as_ref().is_some_and(|s| s.compound_parts().is_some()) { 3 } else { 2 };
    let swap = srs.as_ref().map(|resolved| {
        let authority_north_east = authority_axis_order(name) && resolved.has_north_east_axis_order();
        options.swaps(authority_north_east)
    });
    Ok((dim, swap))
}

fn collect_descendant_srs(
    node: &Element,
    expected_swap: &mut Option<bool>,
    has_compound_3d: &mut bool,
    options: &GmlGeometryReadOptions,
) -> Result<()> {
    for child in &node.children {
        if let Some(name) = child.attr("srsName") {
            let (dim, swap) = srs_dim_and_swap(name, options)?;
            if dim == 3 {
                *has_compound_3d = true;
                validate_geometry_dimensions(child, dim)?;
            }
            if let Some(actual) = swap {
                match *expected_swap {
                    Some(expected) if expected != actual => {
                        return Err(Error::InvalidData(
                            "GML: mixed srsName axis conventions within a leaf geometry are not supported".into(),
                        ));
                    }
                    None => *expected_swap = Some(actual),
                    Some(_) => {}
                }
            }
        }
        collect_descendant_srs(child, expected_swap, has_compound_3d, options)?;
    }
    Ok(())
}

fn parse_geometry_node(
    node: &Element,
    inherited_dim: DimCtx,
    inherited_swap: InheritedSwap,
    options: &GmlGeometryReadOptions,
) -> Result<Geometry> {
    let (dim, my_swap) = if let Some(name) = node.attr("srsName") {
        let (srs_dim, swap) = srs_dim_and_swap(name, options)?;
        if srs_dim == 3 {
            validate_geometry_dimensions(node, srs_dim)?;
        }
        let base = if srs_dim == 3 { DimCtx { dim: 3, explicit: false } } else { DimCtx { dim: 2, explicit: inherited_dim.explicit } };
        let next_swap = match swap {
            Some(s) => InheritedSwap::Resolved(s),
            None => InheritedSwap::Unresolved,
        };
        (base.inherit(node), next_swap)
    } else {
        (inherited_dim.inherit(node), inherited_swap)
    };
    let parse_members = |parent: &Element| -> Result<Vec<Geometry>> {
        let mut out = Vec::new();
        for m in &parent.children {
            if m.name.ends_with("Members") {
                for g in &m.children {
                    out.push(parse_geometry_node(g, dim, my_swap, options)?);
                }
            } else if m.name.ends_with("Member")
                && let Some(g) = m.children.first()
            {
                out.push(parse_geometry_node(g, dim, my_swap, options)?);
            }
        }
        Ok(out)
    };
    match node.name.as_str() {
        "MultiPoint" => {
            let parts = parse_members(node)?;
            Ok(Geometry::MultiPoint(
                parts
                    .into_iter()
                    .flat_map(|g| match g {
                        Geometry::Point(c) => vec![c],
                        Geometry::MultiPoint(cs) => cs,
                        _ => vec![],
                    })
                    .collect(),
            ))
        }
        "MultiLineString" | "MultiCurve" => {
            let parts = parse_members(node)?;
            let has_curve = parts.iter().any(Geometry::is_curved);
            if has_curve {
                let curves = parts
                    .into_iter()
                    .flat_map(|g| match g {
                        Geometry::LineString(cs) => vec![Curve::LineString(cs)],
                        Geometry::CircularString(cs) => vec![Curve::CircularString(cs)],
                        Geometry::CompoundCurve(segs) => vec![Curve::CompoundCurve(segs)],
                        Geometry::MultiLineString(ls) => ls.into_iter().map(Curve::LineString).collect(),
                        Geometry::MultiCurve(cs) => cs,
                        _ => vec![],
                    })
                    .collect();
                Ok(Geometry::MultiCurve(curves))
            } else {
                Ok(Geometry::MultiLineString(
                    parts
                        .into_iter()
                        .flat_map(|g| match g {
                            Geometry::LineString(cs) => vec![cs],
                            Geometry::MultiLineString(ls) => ls,
                            _ => vec![],
                        })
                        .collect(),
                ))
            }
        }
        "MultiPolygon" | "MultiSurface" | "CompositeSurface" => {
            let parts = parse_members(node)?;
            let has_curve = parts.iter().any(Geometry::is_curved);
            if has_curve {
                let surfaces = parts
                    .into_iter()
                    .flat_map(|g| match g {
                        Geometry::Polygon { exterior, interiors } => vec![Surface::Polygon { exterior, interiors }],
                        Geometry::CurvePolygon { exterior, interiors } => vec![Surface::CurvePolygon { exterior, interiors }],
                        Geometry::MultiPolygon(ps) => {
                            ps.into_iter().map(|(exterior, interiors)| Surface::Polygon { exterior, interiors }).collect()
                        }
                        Geometry::MultiSurface(ss) => ss,
                        _ => vec![],
                    })
                    .collect();
                Ok(Geometry::MultiSurface(surfaces))
            } else {
                Ok(Geometry::MultiPolygon(
                    parts
                        .into_iter()
                        .flat_map(|g| match g {
                            Geometry::Polygon { exterior, interiors } => vec![(exterior, interiors)],
                            Geometry::MultiPolygon(ps) => ps,
                            _ => vec![],
                        })
                        .collect(),
                ))
            }
        }
        "MultiGeometry" | "GeometryCollection" => Ok(Geometry::GeometryCollection(parse_members(node)?)),
        "OrientableSurface" => {
            let Some(child) = node.find("Polygon").or_else(|| node.find("Surface")) else {
                return Err(Error::InvalidData("GML: OrientableSurface has no Polygon or Surface child".into()));
            };
            parse_geometry_node(child, dim, my_swap, options)
        }
        _ => {
            let mut expected = match my_swap {
                InheritedSwap::Resolved(s) => Some(s),
                InheritedSwap::Unresolved | InheritedSwap::None => None,
            };
            let mut has_compound_3d = false;
            collect_descendant_srs(node, &mut expected, &mut has_compound_3d, options)?;
            let leaf_dim = if matches!(my_swap, InheritedSwap::None) && has_compound_3d && !dim.explicit {
                validate_geometry_dimensions(node, 3)?;
                DimCtx { dim: 3, explicit: false }
            } else {
                dim
            };
            let swap = match my_swap {
                InheritedSwap::Resolved(s) => s,
                InheritedSwap::Unresolved => options.swaps(false),
                InheritedSwap::None => expected.unwrap_or_else(|| options.swaps(false)),
            };
            validate_geometry_coords(node, leaf_dim)?;
            let geom =
                decode_geometry_element(node, leaf_dim, options.accept_unclosed_ring).map_err(|e| Error::InvalidData(e.into_message()))?;
            Ok(if swap { swap_xy(geom) } else { geom })
        }
    }
}

/// Returns whether `s` is a valid XML 1.0 NCName (required for `xs:ID` / `gml:id`).
fn is_xml_ncname(s: &str) -> bool {
    let is_name_start = |c: char| {
        matches!(
            c,
            'A'..='Z'
                | '_'
                | 'a'..='z'
                | '\u{C0}'..='\u{D6}'
                | '\u{D8}'..='\u{F6}'
                | '\u{F8}'..='\u{2FF}'
                | '\u{370}'..='\u{37D}'
                | '\u{37F}'..='\u{1FFF}'
                | '\u{200C}'..='\u{200D}'
                | '\u{2070}'..='\u{218F}'
                | '\u{2C00}'..='\u{2FEF}'
                | '\u{3001}'..='\u{D7FF}'
                | '\u{F900}'..='\u{FDCF}'
                | '\u{FDF0}'..='\u{FFFD}'
                | '\u{10000}'..='\u{EFFFF}'
        )
    };
    let is_name_char =
        |c: char| is_name_start(c) || matches!(c, '-' | '.' | '0'..='9' | '\u{B7}' | '\u{0300}'..='\u{036F}' | '\u{203F}'..='\u{2040}');
    let mut chars = s.chars();
    chars.next().is_some_and(is_name_start) && chars.all(is_name_char)
}

/// Parses a single GML 2 or GML 3.2 geometry element (such as `<gml:Point>`, `<gml:Curve>`,
/// `<gml:Polygon>`, `<gml:Surface>`, `<gml:MultiCurve>`, `<gml:MultiSurface>`) into a [`Geometry`].
///
/// Matches GDAL 3.13.3's `OGR_G_CreateFromGML` geometry decoding, with configurable axis
/// normalization: by default (`GmlSwapCoordinates::Auto`), authority-order `srsName` values
/// (OGC URNs and modern OGC URLs) with north/east axes are normalized to traditional GIS XY order,
/// matching [`read_with_options`] and round-tripping with [`format_geometry`]. Set
/// `options.swap_coordinates = GmlSwapCoordinates::No` to keep file-order coordinates.
pub fn parse_geometry(gml: &str, options: &GmlGeometryReadOptions) -> Result<Geometry> {
    let root = xml::parse_strict(gml)?;
    parse_geometry_node(&root, DimCtx { dim: 2, explicit: false }, InheritedSwap::None, options)
}

/// Formats a single [`Geometry`] as a GML 3.2 element (matching GDAL 3.13.3's `OGR_G_ExportToGML`
/// with `FORMAT=GML32`).
pub fn format_geometry(geom: &Geometry, options: &GmlGeometryOptions) -> Result<String> {
    if let Some(id) = options.gml_id.as_deref()
        && !is_xml_ncname(id)
    {
        return Err(Error::InvalidArgument("GML: gml_id must be a valid XML NCName".into()));
    }
    let (srs, swap) = match options.crs.as_ref() {
        Some(reference) => {
            let authority = spatial_ref_authority(reference, reference.epsg, false);
            resolve_srs_attr(authority, reference.is_unknown(), options.srs_name_format, "geometry")?
        }
        None => (String::new(), false),
    };
    let ns = if options.namespace_decl { GML32_NS_ATTR } else { "" };
    let explicit_2d = options.crs.as_ref().is_some_and(SpatialRef::has_height);
    let ctx = WriteCtx { ns, srs: &srs, swap, compound_curve: options.compound_curve, explicit_2d };
    let mut s = String::new();
    let mut counter = 0;
    write_geometry(&mut s, geom, ctx, options.gml_id.as_deref(), &mut counter);
    Ok(s)
}

/// Writes a layer as GML 3.2 with write options, with an `.xsd` application schema next to it.
pub fn write_with_options(layer: &Layer, path: &str, options: &GmlWriteOptions) -> Result<()> {
    let p = Path::new(path);
    let schema_name = p.with_extension("xsd").file_name().and_then(|s| s.to_str()).unwrap_or("schema.xsd").to_string();
    let text = to_string_with_options(layer, &schema_name, options)?;
    std::fs::write(p.with_extension("xsd"), xsd(layer))?;
    std::fs::write(path, text)?;
    Ok(())
}

/// A layer name usable as an XML element name.
fn element_name(name: &str) -> String {
    let mut s: String = name.chars().map(|c| if c.is_alphanumeric() || c == '_' || c == '-' || c == '.' { c } else { '_' }).collect();
    if !s.starts_with(|c: char| c.is_alphabetic() || c == '_') {
        s.insert(0, '_');
    }
    s
}

/// Field names the writer uses: element names, without the `gml_id` the writer adds itself.
fn written_fields(layer: &Layer) -> Vec<(usize, String)> {
    layer.schema.fields().iter().enumerate().filter(|(_, f)| f.name != "gml_id").map(|(i, f)| (i, element_name(&f.name))).collect()
}

fn xsd(layer: &Layer) -> String {
    let name = element_name(&layer.name);
    let mut s = String::from(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<xs:schema targetNamespace="http://ogr.maptools.org/" xmlns:ogr="http://ogr.maptools.org/" xmlns:xs="http://www.w3.org/2001/XMLSchema" xmlns:gml="http://www.opengis.net/gml/3.2" elementFormDefault="qualified" version="1.0">
<xs:import namespace="http://www.opengis.net/gml/3.2" schemaLocation="http://schemas.opengis.net/gml/3.2.1/gml.xsd"/>
<xs:element name="FeatureCollection" type="ogr:FeatureCollectionType" substitutionGroup="gml:AbstractFeature"/>
<xs:complexType name="FeatureCollectionType">
  <xs:complexContent>
    <xs:extension base="gml:AbstractFeatureType">
      <xs:sequence minOccurs="0" maxOccurs="unbounded">
        <xs:element name="featureMember">
          <xs:complexType>
            <xs:complexContent>
              <xs:extension base="gml:AbstractFeatureMemberType">
                <xs:sequence>
                  <xs:element ref="gml:AbstractFeature"/>
                </xs:sequence>
              </xs:extension>
            </xs:complexContent>
          </xs:complexType>
        </xs:element>
      </xs:sequence>
    </xs:extension>
  </xs:complexContent>
</xs:complexType>
"#,
    );
    let _ = writeln!(s, r#"<xs:element name="{name}" type="ogr:{name}_Type" substitutionGroup="gml:AbstractFeature"/>"#);
    let _ = writeln!(
        s,
        r#"<xs:complexType name="{name}_Type">
  <xs:complexContent>
    <xs:extension base="gml:AbstractFeatureType">
      <xs:sequence>
        <xs:element name="geometryProperty" type="gml:GeometryPropertyType" nillable="true" minOccurs="0" maxOccurs="1"/>"#
    );
    for (i, fname) in written_fields(layer) {
        let base = match layer.schema.fields()[i].field_type {
            FieldType::Integer => "integer",
            FieldType::Float => "decimal",
            FieldType::Date => "date",
            FieldType::DateTime => "dateTime",
            FieldType::Boolean => "boolean",
            _ => "string",
        };
        let _ = writeln!(
            s,
            r#"        <xs:element name="{fname}" nillable="true" minOccurs="0" maxOccurs="1"><xs:simpleType><xs:restriction base="xs:{base}"/></xs:simpleType></xs:element>"#
        );
    }
    s.push_str("      </xs:sequence>\n    </xs:extension>\n  </xs:complexContent>\n</xs:complexType>\n</xs:schema>\n");
    s
}

fn spatial_ref_authority(reference: &SpatialRef, epsg_fallback: Option<u32>, prefer_epsg_fallback: bool) -> Option<(&str, u32)> {
    match reference.authority() {
        // A refused ESRI claim must not fall back to a nested geographic EPSG identifier.
        Some(("ESRI", _)) => reference.trusted_esri().map(|code| ("ESRI", code)),
        Some((authority, code)) if !(prefer_epsg_fallback && authority == "EPSG") => Some((authority, code)),
        _ => epsg_fallback.map(|code| ("EPSG", code)),
    }
    // A horizontal code alone cannot name a retained compound definition.
    .filter(|(authority, code)| {
        reference.compound_parts().is_none_or(|parts| {
            SpatialRef::parse_literal(&format!("{authority}:{code}")).ok().and_then(|s| s.compound_parts()) == Some(parts)
        })
    })
}

fn resolve_srs_attr(authority: Option<(&str, u32)>, is_unknown: bool, format: GmlSrsNameFormat, subject: &str) -> Result<(String, bool)> {
    if authority.is_none() && !is_unknown {
        return Err(Error::Unsupported(format!(
            "GML cannot name this {subject}'s CRS: reproject to a named CRS or use a format that stores CRS definitions"
        )));
    }
    // Only a resolvable authority declares recoverable authority axes. Keep unknown codes
    // in the legacy XY naming convention, so reading them cannot silently transpose coordinates.
    let canonical = authority.and_then(|(authority, code)| SpatialRef::parse_literal(&format!("{authority}:{code}")).ok());
    let swap = format.uses_authority_axis_order() && canonical.as_ref().is_some_and(SpatialRef::has_north_east_axis_order);
    let srs = authority
        .map(|(authority, code)| {
            let name = if canonical.is_some() {
                format.format_authority(authority, code)
            } else {
                let name = format!("{authority}:{code}");
                crate::warnings::warn(format!("GML writes unresolved srsName '{name}'; Terrio will read it without a CRS"));
                name
            };
            format!(r#" srsName="{name}""#)
        })
        .unwrap_or_default();
    Ok((srs, swap))
}

/// Encodes a layer as GML 3.2 referring to the application schema file `schema` (none when empty).
#[cfg(test)]
pub fn to_string(layer: &Layer, schema: &str) -> Result<String> {
    to_string_with_options(layer, schema, &GmlWriteOptions::default())
}

/// Encodes a layer as GML 3.2 with write options, referring to the application schema file
/// `schema` (none when empty).
pub fn to_string_with_options(layer: &Layer, schema: &str, options: &GmlWriteOptions) -> Result<String> {
    let name = element_name(&layer.name);
    let reference = SpatialRef::from_layer(layer);
    let authority = spatial_ref_authority(&reference, super::naming_epsg(layer), true);
    let (srs, swap) = resolve_srs_attr(authority, reference.is_unknown(), options.srs_name_format, "layer")?;
    let fields = written_fields(layer);
    let mut s = String::new();
    let _ = write!(
        s,
        r#"<?xml version="1.0" encoding="utf-8" ?>
<ogr:FeatureCollection gml:id="aFeatureCollection"{} xmlns:ogr="http://ogr.maptools.org/" xmlns:gml="http://www.opengis.net/gml/3.2">
"#,
        if schema.is_empty() {
            String::new()
        } else {
            format!(
                r#" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xsi:schemaLocation="http://ogr.maptools.org/ {}""#,
                xml::escape(schema)
            )
        }
    );
    // A CRS with heights implies three values per position: the envelope and 2D geometries declare their two.
    let srs_2d = if reference.has_height() { format!(r#"{srs} srsDimension="2""#) } else { srs.clone() };
    if let Some(e) = crate::vector::layer_extent(layer) {
        let (a, b) = if swap { ((e.1, e.0), (e.3, e.2)) } else { ((e.0, e.1), (e.2, e.3)) };
        let _ = writeln!(
            s,
            "  <gml:boundedBy><gml:Envelope{srs_2d}><gml:lowerCorner>{} {}</gml:lowerCorner><gml:upperCorner>{} {}</gml:upperCorner></gml:Envelope></gml:boundedBy>",
            a.0, a.1, b.0, b.1
        );
    }
    for (n, f) in layer.features.iter().enumerate() {
        let _ = writeln!(
            s,
            r#"  <ogr:featureMember>
    <ogr:{name} gml:id="{name}.{n}">"#
        );
        if let Some(g) = &f.geometry {
            let mut gs = String::new();
            let mut counter = 0;
            let gid = format!("{name}.geom.{n}");
            let srs = if g.has_z() { &srs } else { &srs_2d };
            let ctx =
                WriteCtx { ns: "", srs, swap, compound_curve: options.compound_curve, explicit_2d: reference.has_height() && g.has_z() };
            write_geometry(&mut gs, g, ctx, Some(&gid), &mut counter);
            let _ = writeln!(s, "      <ogr:geometryProperty>{gs}</ogr:geometryProperty>");
        }
        for (i, fname) in &fields {
            let v = match f.attributes.get(*i) {
                None | Some(FieldValue::Null) => continue,
                Some(FieldValue::Text(t) | FieldValue::Date(t) | FieldValue::DateTime(t)) => xml::escape(t),
                Some(FieldValue::Integer(x)) => x.to_string(),
                Some(FieldValue::Float(x)) => x.to_string(),
                Some(FieldValue::Boolean(b)) => b.to_string(),
                Some(FieldValue::Blob(b)) => b.iter().map(|x| format!("{x:02X}")).collect(),
            };
            let _ = writeln!(s, "      <ogr:{fname}>{v}</ogr:{fname}>");
        }
        let _ = writeln!(s, "    </ogr:{name}>\n  </ogr:featureMember>");
    }
    s.push_str("</ogr:FeatureCollection>\n");
    Ok(s)
}

const GML32_NS_ATTR: &str = r#" xmlns:gml="http://www.opengis.net/gml/3.2""#;

#[derive(Clone, Copy)]
struct WriteCtx<'a> {
    ns: &'a str,
    srs: &'a str,
    swap: bool,
    compound_curve: GmlCompoundCurve,
    explicit_2d: bool,
}

impl WriteCtx<'_> {
    fn child(self) -> WriteCtx<'static> {
        WriteCtx { ns: "", srs: "", swap: self.swap, compound_curve: self.compound_curve, explicit_2d: self.explicit_2d }
    }
}

fn write_id_attr(s: &mut String, id: Option<&str>) {
    if let Some(id) = id {
        let _ = write!(s, r#" gml:id="{}""#, xml::escape(id));
    }
}

fn next_id(id: Option<&str>, counter: &mut usize) -> Option<String> {
    let base = id?;
    *counter += 1;
    Some(format!("{base}.{}", *counter - 1))
}

fn pos_list(s: &mut String, cs: &[Coord], close: bool, swap: bool) {
    let z = cs.iter().any(|c| c.z.is_some());
    let first = (close && crate::vector::ring_needs_closing(cs)).then(|| &cs[0]);
    for (i, c) in cs.iter().chain(first).enumerate() {
        if i > 0 {
            s.push(' ');
        }
        let (a, b) = if swap { (c.y, c.x) } else { (c.x, c.y) };
        let _ = write!(s, "{a} {b}");
        if z {
            let _ = write!(s, " {}", c.z.unwrap_or(0.0));
        }
    }
}

fn dim_attr(has_z: bool, explicit_2d: bool) -> &'static str {
    if has_z {
        r#" srsDimension="3""#
    } else if explicit_2d {
        r#" srsDimension="2""#
    } else {
        ""
    }
}

fn write_polygon(s: &mut String, exterior: &Ring, interiors: &[Ring], ctx: WriteCtx<'_>, id: Option<&str>) {
    let z = exterior.0.iter().any(|c| c.z.is_some());
    let _ = write!(s, "<gml:Polygon{}{}", ctx.ns, ctx.srs);
    write_id_attr(s, id);
    let _ = write!(s, "><gml:exterior><gml:LinearRing><gml:posList{}>", dim_attr(z, ctx.explicit_2d));
    pos_list(s, &exterior.0, true, ctx.swap);
    s.push_str("</gml:posList></gml:LinearRing></gml:exterior>");
    for r in interiors {
        let iz = r.0.iter().any(|c| c.z.is_some());
        let _ = write!(s, "<gml:interior><gml:LinearRing><gml:posList{}>", dim_attr(iz, ctx.explicit_2d));
        pos_list(s, &r.0, true, ctx.swap);
        s.push_str("</gml:posList></gml:LinearRing></gml:interior>");
    }
    s.push_str("</gml:Polygon>");
}

/// If `cs` is a 3-point SQL/MM full circle (`cs[0] == cs[2]` in XY with non-zero diameter
/// `cs[0]..cs[1]`), returns three distinct points `[p0, mid, p1]` on the circle so GML 3.2 writers
/// emit `<gml:Circle>` (matching GDAL 3.13.3) instead of an ambiguous 2-distinct-point `<gml:ArcString>`.
fn three_point_circle_points(cs: &[Coord]) -> Option<[Coord; 3]> {
    if cs.len() != 3 {
        return None;
    }
    let (p0, p1, p2) = (&cs[0], &cs[1], &cs[2]);
    if ![p0.x, p0.y, p1.x, p1.y, p2.x, p2.y].iter().all(|v| v.is_finite()) {
        return None;
    }
    if (p0.x - p2.x).abs() > 1e-12 || (p0.y - p2.y).abs() > 1e-12 {
        return None;
    }
    let z_closed = match (p0.z, p2.z) {
        (Some(a), Some(b)) => (a - b).abs() <= 1e-12,
        (None, None) => true,
        _ => false,
    };
    if !z_closed {
        return None;
    }
    let cx = 0.5 * (p0.x + p1.x);
    let cy = 0.5 * (p0.y + p1.y);
    let dx = p0.x - cx;
    let dy = p0.y - cy;
    if dx.hypot(dy) <= 1e-12 {
        return None;
    }
    let z = match (p0.z, p1.z) {
        (Some(z0), Some(z1)) => Some(0.5 * (z0 + z1)),
        (Some(z0), None) => Some(z0),
        (None, Some(z1)) => Some(z1),
        (None, None) => None,
    };
    let mid = Coord { x: cx + dy, y: cy - dx, z, m: None };
    Some([p0.clone(), mid, p1.clone()])
}

fn write_circular_segment(s: &mut String, cs: &[Coord], swap: bool, explicit_2d: bool) {
    let z = cs.iter().any(|c| c.z.is_some());
    if let Some(circle) = three_point_circle_points(cs) {
        let _ = write!(s, "<gml:Circle><gml:posList{}>", dim_attr(z, explicit_2d));
        pos_list(s, &circle, false, swap);
        s.push_str("</gml:posList></gml:Circle>");
    } else {
        let _ = write!(s, "<gml:ArcString><gml:posList{}>", dim_attr(z, explicit_2d));
        pos_list(s, cs, false, swap);
        s.push_str("</gml:posList></gml:ArcString>");
    }
}

fn write_circular_string(s: &mut String, cs: &[Coord], ctx: WriteCtx<'_>, id: Option<&str>) {
    let _ = write!(s, "<gml:Curve{}{}", ctx.ns, ctx.srs);
    write_id_attr(s, id);
    s.push_str("><gml:segments>");
    write_circular_segment(s, cs, ctx.swap, ctx.explicit_2d);
    s.push_str("</gml:segments></gml:Curve>");
}

fn write_curve_segments(s: &mut String, segs: &[CurveSegment], swap: bool, explicit_2d: bool) {
    for seg in segs {
        match seg {
            CurveSegment::LineString(cs) => {
                let z = cs.iter().any(|c| c.z.is_some());
                let _ = write!(s, "<gml:LineStringSegment><gml:posList{}>", dim_attr(z, explicit_2d));
                pos_list(s, cs, false, swap);
                s.push_str("</gml:posList></gml:LineStringSegment>");
            }
            CurveSegment::CircularString(cs) => write_circular_segment(s, cs, swap, explicit_2d),
        }
    }
}

fn write_curve_segment(s: &mut String, seg: &CurveSegment, ctx: WriteCtx<'_>, id: Option<&str>) {
    match seg {
        CurveSegment::LineString(cs) => {
            let z = cs.iter().any(|c| c.z.is_some());
            s.push_str("<gml:LineString");
            write_id_attr(s, id);
            let _ = write!(s, "><gml:posList{}>", dim_attr(z, ctx.explicit_2d));
            pos_list(s, cs, false, ctx.swap);
            s.push_str("</gml:posList></gml:LineString>");
        }
        CurveSegment::CircularString(cs) => write_circular_string(s, cs, ctx.child(), id),
    }
}

fn write_compound_curve(s: &mut String, segs: &[CurveSegment], ctx: WriteCtx<'_>, id: Option<&str>, counter: &mut usize) {
    match ctx.compound_curve {
        GmlCompoundCurve::CompositeCurve => {
            let _ = write!(s, "<gml:CompositeCurve{}{}", ctx.ns, ctx.srs);
            write_id_attr(s, id);
            s.push('>');
            let child_ctx = ctx.child();
            for seg in segs {
                let cid = next_id(id, counter);
                s.push_str("<gml:curveMember>");
                write_curve_segment(s, seg, child_ctx, cid.as_deref());
                s.push_str("</gml:curveMember>");
            }
            s.push_str("</gml:CompositeCurve>");
        }
        GmlCompoundCurve::Curve => {
            let _ = write!(s, "<gml:Curve{}{}", ctx.ns, ctx.srs);
            write_id_attr(s, id);
            s.push_str("><gml:segments>");
            write_curve_segments(s, segs, ctx.swap, ctx.explicit_2d);
            s.push_str("</gml:segments></gml:Curve>");
        }
    }
}

fn write_curve_ring(s: &mut String, c: &Curve, ctx: WriteCtx<'_>, id: Option<&str>, counter: &mut usize) {
    let child_ctx = ctx.child();
    match c {
        Curve::LineString(cs) => {
            let z = cs.iter().any(|p| p.z.is_some());
            let _ = write!(s, "<gml:LinearRing><gml:posList{}>", dim_attr(z, ctx.explicit_2d));
            pos_list(s, cs, true, ctx.swap);
            s.push_str("</gml:posList></gml:LinearRing>");
        }
        Curve::CircularString(cs) => {
            let cid = next_id(id, counter);
            s.push_str("<gml:Ring><gml:curveMember>");
            write_circular_string(s, cs, child_ctx, cid.as_deref());
            s.push_str("</gml:curveMember></gml:Ring>");
        }
        Curve::CompoundCurve(segs) => match ctx.compound_curve {
            GmlCompoundCurve::CompositeCurve => {
                s.push_str("<gml:Ring>");
                for seg in segs {
                    let cid = next_id(id, counter);
                    s.push_str("<gml:curveMember>");
                    write_curve_segment(s, seg, child_ctx, cid.as_deref());
                    s.push_str("</gml:curveMember>");
                }
                s.push_str("</gml:Ring>");
            }
            GmlCompoundCurve::Curve => {
                let cid = next_id(id, counter);
                s.push_str("<gml:Ring><gml:curveMember>");
                write_compound_curve(s, segs, child_ctx, cid.as_deref(), counter);
                s.push_str("</gml:curveMember></gml:Ring>");
            }
        },
    }
}

fn write_curve_polygon(s: &mut String, exterior: &Curve, interiors: &[Curve], ctx: WriteCtx<'_>, id: Option<&str>, counter: &mut usize) {
    let _ = write!(s, "<gml:Polygon{}{}", ctx.ns, ctx.srs);
    write_id_attr(s, id);
    s.push_str("><gml:exterior>");
    write_curve_ring(s, exterior, ctx, id, counter);
    s.push_str("</gml:exterior>");
    for hole in interiors {
        s.push_str("<gml:interior>");
        write_curve_ring(s, hole, ctx, id, counter);
        s.push_str("</gml:interior>");
    }
    s.push_str("</gml:Polygon>");
}

fn write_geometry(s: &mut String, g: &Geometry, ctx: WriteCtx<'_>, id: Option<&str>, counter: &mut usize) {
    let child_ctx = ctx.child();
    match g {
        Geometry::Point(c) => {
            let _ = write!(s, "<gml:Point{}{}", ctx.ns, ctx.srs);
            write_id_attr(s, id);
            let _ = write!(s, "><gml:pos{}>", dim_attr(c.z.is_some(), ctx.explicit_2d));
            pos_list(s, std::slice::from_ref(c), false, ctx.swap);
            s.push_str("</gml:pos></gml:Point>");
        }
        Geometry::LineString(cs) => {
            let _ = write!(s, "<gml:LineString{}{}", ctx.ns, ctx.srs);
            write_id_attr(s, id);
            let _ = write!(s, "><gml:posList{}>", dim_attr(cs.iter().any(|c| c.z.is_some()), ctx.explicit_2d));
            pos_list(s, cs, false, ctx.swap);
            s.push_str("</gml:posList></gml:LineString>");
        }
        Geometry::Polygon { exterior, interiors } => write_polygon(s, exterior, interiors, ctx, id),
        Geometry::MultiPoint(cs) => {
            let _ = write!(s, "<gml:MultiPoint{}{}", ctx.ns, ctx.srs);
            write_id_attr(s, id);
            s.push('>');
            for c in cs {
                let cid = next_id(id, counter);
                s.push_str("<gml:pointMember>");
                write_geometry(s, &Geometry::Point(c.clone()), child_ctx, cid.as_deref(), counter);
                s.push_str("</gml:pointMember>");
            }
            s.push_str("</gml:MultiPoint>");
        }
        Geometry::MultiLineString(ls) => {
            let _ = write!(s, "<gml:MultiCurve{}{}", ctx.ns, ctx.srs);
            write_id_attr(s, id);
            s.push('>');
            for l in ls {
                let cid = next_id(id, counter);
                s.push_str("<gml:curveMember>");
                write_geometry(s, &Geometry::LineString(l.clone()), child_ctx, cid.as_deref(), counter);
                s.push_str("</gml:curveMember>");
            }
            s.push_str("</gml:MultiCurve>");
        }
        Geometry::MultiPolygon(ps) => {
            let _ = write!(s, "<gml:MultiSurface{}{}", ctx.ns, ctx.srs);
            write_id_attr(s, id);
            s.push('>');
            for (e, hs) in ps {
                let cid = next_id(id, counter);
                s.push_str("<gml:surfaceMember>");
                write_polygon(s, e, hs, child_ctx, cid.as_deref());
                s.push_str("</gml:surfaceMember>");
            }
            s.push_str("</gml:MultiSurface>");
        }
        Geometry::GeometryCollection(gs) => {
            let _ = write!(s, "<gml:MultiGeometry{}{}", ctx.ns, ctx.srs);
            write_id_attr(s, id);
            s.push('>');
            for g in gs {
                let cid = next_id(id, counter);
                s.push_str("<gml:geometryMember>");
                write_geometry(s, g, child_ctx, cid.as_deref(), counter);
                s.push_str("</gml:geometryMember>");
            }
            s.push_str("</gml:MultiGeometry>");
        }
        Geometry::CircularString(cs) => write_circular_string(s, cs, ctx, id),
        Geometry::CompoundCurve(segs) => write_compound_curve(s, segs, ctx, id, counter),
        Geometry::CurvePolygon { exterior, interiors } => write_curve_polygon(s, exterior, interiors, ctx, id, counter),
        Geometry::MultiCurve(curves) => {
            let _ = write!(s, "<gml:MultiCurve{}{}", ctx.ns, ctx.srs);
            write_id_attr(s, id);
            s.push('>');
            for c in curves {
                let cid = next_id(id, counter);
                s.push_str("<gml:curveMember>");
                match c {
                    Curve::LineString(cs) => write_geometry(s, &Geometry::LineString(cs.clone()), child_ctx, cid.as_deref(), counter),
                    Curve::CircularString(cs) => write_circular_string(s, cs, child_ctx, cid.as_deref()),
                    Curve::CompoundCurve(segs) => write_compound_curve(s, segs, child_ctx, cid.as_deref(), counter),
                }
                s.push_str("</gml:curveMember>");
            }
            s.push_str("</gml:MultiCurve>");
        }
        Geometry::MultiSurface(surfaces) => {
            let _ = write!(s, "<gml:MultiSurface{}{}", ctx.ns, ctx.srs);
            write_id_attr(s, id);
            s.push('>');
            for surf in surfaces {
                let sid = next_id(id, counter);
                s.push_str("<gml:surfaceMember>");
                match surf {
                    Surface::Polygon { exterior, interiors } => write_polygon(s, exterior, interiors, child_ctx, sid.as_deref()),
                    Surface::CurvePolygon { exterior, interiors } => {
                        write_curve_polygon(s, exterior, interiors, child_ctx, sid.as_deref(), counter);
                    }
                }
                s.push_str("</gml:surfaceMember>");
            }
            s.push_str("</gml:MultiSurface>");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unresolved_gml_names_warn_and_preserve_coordinates() {
        for name in ["EPSG:5800", "urn:ogc:def:crs:EPSG::5800", "urn:ogc:def:crs:FOO::1"] {
            crate::warnings::take();
            let text = format!(
                "<FeatureCollection><featureMember><p><geom><Point srsName=\"{name}\"><pos>12000 34000</pos></Point></geom></p></featureMember></FeatureCollection>"
            );
            let layers = parse(&xml::parse(&text).unwrap(), None).unwrap();
            assert!(SpatialRef::from_layer(&layers[0]).is_unknown());
            assert_eq!(layers[0].features[0].geometry, Some(Geometry::point(12000., 34000.)));
            let warnings = crate::warnings::take();
            assert_eq!(warnings.len(), 1);
            assert!(warnings[0].contains(name));
            assert!(warnings[0].contains("cannot be resolved"));
        }
    }

    /// GDAL 3.12.1 reads the IAU URN's latitude-first coordinates back in GIS XY order.
    #[test]
    fn named_non_epsg_authorities_preserve_coordinates() {
        for name in ["ESRI:102003", "IAU_2015:49900"] {
            let mut layer = Layer::new("points");
            SpatialRef::parse_literal(name).unwrap().apply_to_layer(&mut layer);
            layer.push(Feature { fid: 0, geometry: Some(Geometry::point(12., 34.)), attributes: vec![] });
            let text = to_string(&layer, "").unwrap();
            let restored = parse(&xml::parse(&text).unwrap(), None).unwrap();
            assert_eq!(SpatialRef::from_layer(&restored[0]).authority(), SpatialRef::from_layer(&layer).authority());
            assert_eq!(restored[0].features[0].geometry, layer.features[0].geometry);
        }
    }

    /// GDAL 3.13.3 keeps both compound components and normalizes only horizontal XY.
    #[test]
    fn compound_urns_keep_vertical_metadata_and_coordinates() {
        for (horizontal, vertical, pos, xy) in
            [(2154, 5720, (652_000.0, 6_862_000.0), (652_000.0, 6_862_000.0)), (4269, 5713, (52.0, 4.0), (4.0, 52.0))]
        {
            let name = format!("urn:ogc:def:crs,crs:EPSG::{horizontal},crs:EPSG::{vertical}");
            let text = format!(
                "<FeatureCollection><featureMember><point><geom><Point srsName=\"{name}\" srsDimension=\"3\"><pos>{} {} 35</pos></Point></geom></point></featureMember></FeatureCollection>",
                pos.0, pos.1
            );
            let layers = parse(&xml::parse(&text).unwrap(), None).unwrap();
            let layer = &layers[0];
            assert_eq!(layer.crs_wkt(), SpatialRef::compound(horizontal, vertical).unwrap().to_wkt().as_deref());
            assert_eq!(layer.features[0].geometry, Some(Geometry::Point(Coord { x: xy.0, y: xy.1, z: Some(35.0), m: None })));
        }
    }

    /// Compound CRS axes supply the implicit dimension; explicit GML dimensions still win.
    #[test]
    fn compound_geometry_dimensions_preserve_height_without_an_explicit_dimension() {
        let srs = "urn:ogc:def:crs,crs:EPSG::4269,crs:EPSG::5713";
        for (geometry, expected) in [
            ("<Point><pos>52 4 35</pos></Point>", Geometry::Point(Coord { x: 4., y: 52., z: Some(35.), m: None })),
            (
                "<LineString><posList>52 4 35 53 5 36</posList></LineString>",
                Geometry::LineString(vec![Coord { x: 4., y: 52., z: Some(35.), m: None }, Coord { x: 5., y: 53., z: Some(36.), m: None }]),
            ),
            ("<Point srsDimension=\"2\"><pos>52 4</pos></Point>", Geometry::point(4., 52.)),
            ("<Point srsDimension=\"3\"><pos>52 4 35</pos></Point>", Geometry::Point(Coord { x: 4., y: 52., z: Some(35.), m: None })),
        ] {
            let text = format!(
                "<FeatureCollection><boundedBy><Envelope srsName=\"{srs}\"/></boundedBy><featureMember><p><geom>{geometry}</geom></p></featureMember></FeatureCollection>"
            );
            let layers = parse(&xml::parse(&text).unwrap(), None).unwrap();
            assert_eq!(layers[0].features[0].geometry, Some(expected));
        }
    }

    #[test]
    fn incomplete_compound_coordinate_tuples_are_refused_instead_of_truncated() {
        for geometry in [
            "<Point><pos>52 4</pos></Point>",
            "<LineString><posList>52 4 53 5</posList></LineString>",
            "<MultiPoint><pointMember><Point><pos>52 4</pos></Point></pointMember></MultiPoint>",
        ] {
            let text = format!(
                "<FeatureCollection><boundedBy><Envelope srsName=\"EPSG:4269+5713\"/></boundedBy><featureMember><p><geom>{geometry}</geom></p></featureMember></FeatureCollection>"
            );
            let error = parse(&xml::parse(&text).unwrap(), None).unwrap_err();
            assert!(matches!(error, Error::InvalidData(ref message) if message.contains("complete 3-dimensional tuples")), "{error}");
        }
    }

    /// GDAL 3.13.3 compound syntax identifies both components; Terrio stores one CRS per layer.
    #[test]
    fn compound_geometry_references_must_agree_with_the_layer() {
        let first = "urn:ogc:def:crs,crs:EPSG::2154,crs:EPSG::5720";
        for second in ["EPSG:2154+5720", "urn:ogc:def:crs,crs:EPSG:6.6:2154,crs:EPSG::5720"] {
            let text = format!(
                "<FeatureCollection><featureMember><point><geom><Point srsName=\"{first}\" srsDimension=\"3\"><pos>1 2 35</pos></Point></geom></point></featureMember><featureMember><point><geom><Point srsName=\"{second}\" srsDimension=\"3\"><pos>3 4 36</pos></Point></geom></point></featureMember></FeatureCollection>"
            );
            let layers = parse(&xml::parse(&text).unwrap(), None).unwrap();
            assert_eq!(layers[0].features.len(), 2);
            assert_eq!(layers[0].crs_wkt(), SpatialRef::compound(2154, 5720).unwrap().to_wkt().as_deref());
            assert_eq!(layers[0].features[1].geometry, Some(Geometry::Point(Coord { x: 3., y: 4., z: Some(36.), m: None })));
        }
        let second = "urn:ogc:def:crs,crs:EPSG::2154,crs:EPSG::5773";
        for geometry in [
            format!(
                "<Point srsName=\"{first}\"><pos>1 2 35</pos></Point></geom></point></featureMember><featureMember><point><geom><Point srsName=\"{second}\"><pos>3 4 36</pos></Point>"
            ),
            format!(
                "<MultiPoint srsName=\"{first}\"><pointMember><Point srsName=\"{second}\" srsDimension=\"3\"><pos>3 4 36</pos></Point></pointMember></MultiPoint>"
            ),
        ] {
            let text =
                format!("<FeatureCollection><featureMember><point><geom>{geometry}</geom></point></featureMember></FeatureCollection>");
            let error = parse(&xml::parse(&text).unwrap(), None).unwrap_err();
            assert!(matches!(error, Error::Unsupported(ref message) if message.contains("mixed coordinate reference systems")), "{error}");
        }
    }

    #[test]
    fn unsupported_compound_urns_are_errors_instead_of_partial_metadata() {
        for name in [
            "urn:ogc:def:crs,crs:IGNF::LAMB93,crs:EPSG::5720",
            "urn:ogc:def:crs,crs:EPSG::2154,crs:EPSG::999999999",
            "urn:ogc:def:crs,crs:EPSG::2154",
            "EPSG:4979+5720",
            "EPSG:5720+5713",
            "EPSG:+2154+5720",
        ] {
            let text = format!(
                "<FeatureCollection><featureMember><point><geom><Point srsName=\"{name}\"><pos>1 2</pos></Point></geom></point></featureMember></FeatureCollection>"
            );
            assert!(parse(&xml::parse(&text).unwrap(), None).is_err(), "{name}");
        }
    }

    /// Metadata references use literal CRS syntax, including GDAL 3.13.3 WKT definitions.
    #[test]
    #[cfg(fs)]
    fn geometry_metadata_does_not_follow_local_crs_files() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("definition.wkt");
        std::fs::write(&path, SpatialRef::from_epsg(2154).unwrap().to_wkt().unwrap()).unwrap();
        let name = path.to_str().unwrap();
        assert!(SpatialRef::parse(name).is_ok(), "the control is a readable CRS definition");
        assert!(parse_srs_name(name).is_err(), "geometry metadata must remain literal");
    }

    /// GDAL 3.12.1 exposes EPSG:6708 GML coordinates in traditional easting, northing order.
    #[test]
    fn authority_order_projected_coordinates_become_easting_northing() {
        let text = r#"<gml:FeatureCollection xmlns:gml="http://www.opengis.net/gml/3.2" xmlns:ex="http://example.org/ex"><gml:featureMember><ex:p gml:id="p.1"><ex:name>a</ex:name><ex:geom><gml:Point srsName="urn:ogc:def:crs:EPSG::6708" gml:id="g.1"><gml:pos>4823832.72 561996.39</gml:pos></gml:Point></ex:geom></ex:p></gml:featureMember></gml:FeatureCollection>"#;
        let layers = parse(&xml::parse(text).unwrap(), None).unwrap();
        assert_eq!(layers[0].crs_epsg(), Some(6708));
        assert_eq!(layers[0].features[0].geometry, Some(Geometry::point(561_996.39, 4_823_832.72)));
    }

    /// GDAL 3.12.1 honors authority order only for URNs and modern CRS URLs.
    #[test]
    fn authority_identifier_forms_preserve_xy_controls() {
        for (code, authority, xy) in [
            (6708, (4_823_832.72, 561_996.39), (561_996.39, 4_823_832.72)),
            (7792, (561_996.39, 4_823_832.72), (561_996.39, 4_823_832.72)),
            (4326, (43.56, 12.24), (12.24, 43.56)),
        ] {
            for (name, pos) in [
                (format!("urn:ogc:def:crs:EPSG::{code}"), authority),
                (format!("urn:x-ogc:def:crs:EPSG:{code}"), authority),
                (format!("http://www.opengis.net/def/crs/EPSG/0/{code}"), authority),
                (format!("http://www.opengis.net/gml/srs/epsg.xml#{code}"), xy),
                (format!("EPSG:{code}"), xy),
            ] {
                let text = format!(
                    "<FeatureCollection><featureMember><point><geom><Point srsName=\"{name}\" srsDimension=\"3\"><pos>{} {} 7</pos></Point></geom></point></featureMember></FeatureCollection>",
                    pos.0, pos.1
                );
                let layer = &parse(&xml::parse(&text).unwrap(), None).unwrap()[0];
                assert_eq!(layer.crs_epsg(), Some(code), "{name}");
                assert_eq!(layer.features[0].geometry, Some(Geometry::Point(Coord { x: xy.0, y: xy.1, z: Some(7.0), m: None })), "{name}");
            }
        }
    }

    /// GDAL 3.12.1 reads EPSG:6708 GML output in N-E authority order, including its envelope.
    #[test]
    fn northing_first_projected_gml_writes_authority_order() {
        let mut layer = Layer::new("places").with_epsg(6708);
        layer.push(Feature {
            fid: 0,
            geometry: Some(Geometry::Point(Coord { x: 561_996.39, y: 4_823_832.72, z: Some(7.0), m: None })),
            attributes: vec![],
        });
        let text = to_string(&layer, "").unwrap();
        assert!(text.contains(">4823832.72 561996.39 7<"), "{text}");
        assert!(text.contains("<gml:lowerCorner>4823832.72 561996.39</gml:lowerCorner>"), "{text}");
        let restored = &parse(&xml::parse(&text).unwrap(), None).unwrap()[0];
        assert_eq!(restored.features[0].geometry, layer.features[0].geometry);
        assert_eq!(restored.crs_epsg(), Some(6708));
    }

    /// GDAL 3.13.3 uses the emitted EPSG URN's axes even when source WKT has no AXIS clauses.
    #[test]
    fn gml_writer_uses_emitted_authority_axes_when_source_axes_are_absent() {
        let mut layer = Layer::new("places").with_epsg(4326);
        layer.set_crs_wkt(Some(
            r#"GEOGCS["WGS 84",DATUM["WGS_1984",SPHEROID["WGS 84",6378137,298.257223563]],PRIMEM["Greenwich",0],UNIT["degree",0.0174532925199433],AUTHORITY["EPSG","4326"]]"#.into(),
        ));
        layer.push(Feature { fid: 0, geometry: Some(Geometry::point(12.24, 43.56)), attributes: vec![] });
        let text = to_string(&layer, "").unwrap();
        assert!(text.contains("urn:ogc:def:crs:EPSG::4326"), "{text}");
        assert!(text.contains(">43.56 12.24<"), "{text}");
        let restored = &parse(&xml::parse(&text).unwrap(), None).unwrap()[0];
        assert_eq!(restored.features[0].geometry, layer.features[0].geometry);
    }

    #[test]
    fn gml_refuses_an_esri_code_that_conflicts_with_stored_parameters() {
        let canonical = SpatialRef::parse_literal("ESRI:102003").unwrap().to_wkt().unwrap();
        let changed = canonical.replace(r#"PARAMETER["longitude_of_center",-96]"#, r#"PARAMETER["longitude_of_center",-95]"#);
        assert_ne!(changed, canonical);
        let mut layer = Layer::new("places");
        // GML attaches srsName to an envelope or geometry, so the success control needs one.
        layer.push(Feature { fid: 0, geometry: Some(Geometry::point(12., 34.)), attributes: vec![] });
        layer.set_crs_wkt(Some(changed));
        assert!(matches!(to_string(&layer, ""), Err(Error::Unsupported(message)) if message.contains("cannot name")));
        layer.set_crs_wkt(Some(canonical));
        assert!(to_string(&layer, "").unwrap().contains("urn:ogc:def:crs:ESRI::102003"));
    }

    #[test]
    fn gml_writer_retains_xy_when_authority_is_unknown() {
        assert!(SpatialRef::from_epsg(999999).is_err());
        let geographic = r#"GEOGCS["Custom geographic",DATUM["Custom",SPHEROID["Sphere",6371000,0]],PRIMEM["Greenwich",0],UNIT["degree",0.0174532925199433],AXIS["Latitude",NORTH],AXIS["Longitude",EAST],AUTHORITY["EPSG","999999"]]"#;
        let projected = format!(
            r#"PROJCS["Custom projected",{geographic},PROJECTION["Transverse_Mercator"],PARAMETER["latitude_of_origin",0],PARAMETER["central_meridian",0],PARAMETER["scale_factor",1],PARAMETER["false_easting",0],PARAMETER["false_northing",0],UNIT["metre",1],AXIS["Northing",NORTH],AXIS["Easting",EAST],AUTHORITY["EPSG","999999"]]"#
        );
        for wkt in [geographic, projected.as_str()] {
            let mut layer = Layer::new("places").with_epsg(999999);
            layer.set_crs_wkt(Some(wkt.into()));
            layer.push(Feature { fid: 0, geometry: Some(Geometry::point(12.24, 43.56)), attributes: vec![] });
            let text = to_string(&layer, "").unwrap();
            assert!(text.contains(r#"srsName="EPSG:999999""#), "{text}");
            assert!(text.contains(">12.24 43.56<"), "{text}");
            let restored = &parse(&xml::parse(&text).unwrap(), None).unwrap()[0];
            assert_eq!(restored.features[0].geometry, layer.features[0].geometry);
        }
    }

    #[test]
    fn unresolved_layer_crs_refuses_differing_geometry_references_explicitly() {
        let text = r#"<FeatureCollection><featureMember><p><geom><Point srsName="EPSG:999999"><pos>1 2</pos></Point></geom></p></featureMember><featureMember><p><geom><Point srsName="EPSG:4326"><pos>3 4</pos></Point></geom></p></featureMember></FeatureCollection>"#;
        let error = parse(&xml::parse(text).unwrap(), None).unwrap_err();
        assert!(matches!(error, Error::Unsupported(ref message) if message.contains("layer CRS is unresolved")), "{error}");
    }

    #[test]
    fn mixed_geometry_axis_conventions_are_refused_including_nested_members() {
        let collection = |body: &str| format!("<FeatureCollection>{body}</FeatureCollection>");
        let point = |srs: &str, pos: &str| format!("<Point srsName=\"{srs}\"><pos>{pos}</pos></Point>");
        let feature = |geometry: &str| format!("<featureMember><p><geom>{geometry}</geom></p></featureMember>");
        let urn = point("urn:ogc:def:crs:EPSG::6708", "4823832.72 561996.39");
        let short = point("EPSG:6708", "561996.39 4823832.72");
        let unknown = point("EPSG:999999", "561996.39 4823832.72");
        for body in [
            format!("{}{}", feature(&urn), feature(&short)),
            feature(&format!("<MultiPoint><pointMember>{urn}</pointMember><pointMember>{unknown}</pointMember></MultiPoint>")),
            feature(&format!("<MultiPoint><pointMember>{urn}</pointMember><pointMember>{short}</pointMember></MultiPoint>")),
        ] {
            let result = parse(&xml::parse(&collection(&body)).unwrap(), None);
            assert!(matches!(result, Err(Error::Unsupported(_))));
        }
        // Identifier styles can mix when both describe the same effective E/N convention.
        let body = format!("{}{}", feature(&point("urn:ogc:def:crs:EPSG::7792", "1 2")), feature(&point("EPSG:7792", "3 4")));
        assert_eq!(parse(&xml::parse(&collection(&body)).unwrap(), None).unwrap()[0].features.len(), 2);
    }

    #[test]
    fn non_default_options_keep_native_refusals_from_gdal() {
        let refusal = || Error::Unsupported("GML: mixed coordinate axis conventions within a layer".into());
        assert!(!keeps_native(&keep_native(refusal(), &GmlOpenOptions::default())));
        let options = GmlOpenOptions { field_types: GmlFieldTypes::AlwaysString, ..GmlOpenOptions::default() };
        let kept = keep_native(refusal(), &options);
        assert!(keeps_native(&kept) && matches!(kept, Error::Unsupported(_)), "{kept}");
        // I/O and caller errors keep their own kind.
        let denied = keep_native(std::io::Error::from(std::io::ErrorKind::PermissionDenied).into(), &options);
        assert!(matches!(denied, Error::Io(_)) && !keeps_native(&denied));
        assert!(matches!(keep_native(Error::InvalidArgument("x".into()), &options), Error::InvalidArgument(_)));
    }

    #[test]
    fn reads_gml2_and_gml3() {
        let gml2 = r#"<wfs:FeatureCollection xmlns:wfs="w" xmlns:gml="http://www.opengis.net/gml" xmlns:x="x"><gml:featureMember><x:roads fid="r.1"><x:name>A</x:name><x:lanes>2</x:lanes>
            <x:geom><gml:MultiLineString srsName="EPSG:4326"><gml:lineStringMember><gml:LineString><gml:coordinates>1,2 3,4</gml:coordinates></gml:LineString></gml:lineStringMember></gml:MultiLineString></x:geom></x:roads></gml:featureMember></wfs:FeatureCollection>"#;
        let layers = parse(&xml::parse(gml2).unwrap(), None).unwrap();
        let l = &layers[0];
        assert_eq!((l.name.as_str(), l.crs_epsg()), ("roads", Some(4326)));
        assert_eq!(l.schema.fields().iter().map(|f| f.name.as_str()).collect::<Vec<_>>(), ["gml_id", "name", "lanes"]);
        assert_eq!(l.features[0].attributes[2], FieldValue::Integer(2));
        assert_eq!(l.features[0].geometry, Some(Geometry::MultiLineString(vec![vec![Coord::xy(1.0, 2.0), Coord::xy(3.0, 4.0)]])));

        // GML 3.2 with a URN: latitude first.
        let gml3 = r#"<ogr:FeatureCollection xmlns:ogr="o" xmlns:gml="http://www.opengis.net/gml"><ogr:featureMember><ogr:t gml:id="t.0"><ogr:geometryProperty><gml:Polygon srsName="urn:ogc:def:crs:EPSG::4326"><gml:exterior><gml:LinearRing><gml:posList>10 1 10 2 11 2 10 1</gml:posList></gml:LinearRing></gml:exterior></gml:Polygon></ogr:geometryProperty></ogr:t></ogr:featureMember></ogr:FeatureCollection>"#;
        let l = &parse(&xml::parse(gml3).unwrap(), None).unwrap()[0];
        let Some(Geometry::Polygon { exterior, .. }) = &l.features[0].geometry else { panic!("no polygon") };
        assert_eq!((exterior.0[0].x, exterior.0[0].y), (1.0, 10.0));
        assert_eq!(l.features[0].attributes[0], FieldValue::Text("t.0".into()));
    }

    #[test]
    fn application_source_identifier_collision_is_refused() {
        let root = xml::parse(r#"<FeatureCollection><featureMember><road id="r1"><gml_id>app</gml_id><geom><Point><pos>1 2</pos></Point></geom></road></featureMember></FeatureCollection>"#).unwrap();
        assert!(matches!(parse(&root, None), Err(Error::Unsupported(_))));
        let schema = xml::parse(r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema"><xs:element name="road"><xs:complexType><xs:sequence><xs:element name="rank" type="xs:int"/></xs:sequence></xs:complexType></xs:element></xs:schema>"#).unwrap();
        assert!(matches!(parse(&root, Some(&schema)), Err(Error::Unsupported(_))));
    }

    #[test]
    fn unavailable_companion_schema_types_keep_local_inference() {
        let root = xml::parse(r#"<wfs:FeatureCollection xmlns:wfs="http://www.opengis.net/wfs" xmlns:t="urn:test" xmlns:gml="http://www.opengis.net/gml"><gml:featureMember><t:road fid="r1"><t:code>007</t:code><t:geom><gml:Point><gml:pos>1 2</gml:pos></gml:Point></t:geom></t:road></gml:featureMember></wfs:FeatureCollection>"#).unwrap();
        let schema = xml::parse(r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema" xmlns:f="urn:foreign" targetNamespace="urn:test"><xs:import namespace="urn:foreign"/><xs:element name="road" type="f:RoadType"/></xs:schema>"#).unwrap();
        let layers = parse(&root, Some(&schema)).unwrap();
        assert_eq!(layers[0].features.len(), 1);
        assert_eq!(layers[0].features[0].geometry, Some(Geometry::point(1., 2.)));
        // Inferred as GDAL infers it: a number with a leading zero stays text.
        assert_eq!(layers[0].features[0].attributes[1], FieldValue::Text("007".into()));
    }

    #[test]
    fn inferred_text_keeps_internal_whitespace() {
        let root = xml::parse(
            "<FeatureCollection><featureMember><road><name>  Main   Street\nNorth  </name></road></featureMember></FeatureCollection>",
        )
        .unwrap();
        let layer = &parse(&root, None).unwrap()[0];
        assert_eq!(layer.features[0].attributes[1], FieldValue::Text("Main   Street\nNorth".into()));
    }

    #[test]
    fn partial_companion_schemas_keep_permissive_file_reads() {
        let root = xml::parse(r#"<FeatureCollection xmlns:t="urn:other" xmlns:gml="http://www.opengis.net/gml"><featureMember><t:road><gml:boundedBy/><t:rank>7</t:rank><t:extra>ignored</t:extra><t:geom><gml:Point><gml:pos>1 2</gml:pos></gml:Point></t:geom></t:road></featureMember></FeatureCollection>"#).unwrap();
        let schema = xml::parse(r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema" xmlns:t="urn:test" targetNamespace="urn:test"><xs:element name="road" type="t:RoadType"/><xs:complexType name="RoadType"><xs:sequence><xs:element name="rank" type="xs:int"/></xs:sequence></xs:complexType></xs:schema>"#).unwrap();
        let layer = &parse(&root, Some(&schema)).unwrap()[0];
        assert_eq!(layer.schema.fields().len(), 2);
        assert_eq!(layer.features[0].attributes[1], FieldValue::Integer(7));
        assert_eq!(layer.features[0].geometry, Some(Geometry::point(1., 2.)));
        let mut duplicate = schema.clone();
        duplicate.children.push(schema.children[0].clone());
        let layers = parse(&root, Some(&duplicate)).unwrap();
        assert!(layers[0].schema.field_index("extra").is_some(), "bad companion schemas fall back to inference");
    }

    #[test]
    fn legacy_epsg_dictionary_identifiers_keep_traditional_xy() {
        let root = xml::parse(r#"<FeatureCollection><featureMember><road><geom><Point srsName="http://www.opengis.net/gml/srs/epsg.xml#4326"><coordinates>10,50</coordinates></Point></geom></road></featureMember></FeatureCollection>"#).unwrap();
        let layers = parse(&root, None).unwrap();
        assert_eq!(layers[0].crs_epsg(), Some(4326));
        assert_eq!(layers[0].features[0].geometry, Some(Geometry::point(10., 50.)));
        assert_eq!(
            parse_srs_name("https://www.opengis.net/gml/srs/epsg.xml#25832").unwrap().authority_code().as_deref(),
            Some("EPSG:25832")
        );
        assert!(parse_srs_name("http://www.opengis.net/gml/srs/epsg.xml#bad").is_err());
    }

    #[test]
    fn round_trips() {
        let mut l = Layer::new("places").with_epsg(4326);
        l.add_field(FieldDef::new("name", FieldType::Text));
        l.add_field(FieldDef::new("pop", FieldType::Float));
        l.push(Feature {
            fid: 0,
            geometry: Some(Geometry::point(10.5, 45.0)),
            attributes: vec![FieldValue::Text("A & B".into()), FieldValue::Float(1.5)],
        });
        let text = to_string(&l, "places.xsd").unwrap();
        let schema = xml::parse(&xsd(&l)).unwrap();
        let back = &parse(&xml::parse(&text).unwrap(), Some(&schema)).unwrap()[0];
        assert_eq!(back.features[0].geometry, Some(Geometry::point(10.5, 45.0)));
        assert_eq!(back.features[0].attributes[1], FieldValue::Text("A & B".into()));
        assert_eq!(back.schema.fields()[2].field_type, FieldType::Float);
    }

    #[test]
    fn parses_and_round_trips_xplangml_curve_geometries() {
        let gml = r#"<?xml version="1.0" encoding="utf-8"?>
<xplan:XPlanAuszug xmlns:xplan="http://www.xplanung.de/xplangml/6/0" xmlns:gml="http://www.opengis.net/gml/3.2" gml:id="doc.1">
  <gml:featureMember>
    <xplan:BP_BaugebietsTeilFlaeche gml:id="f.arc">
      <xplan:name>arc</xplan:name>
      <xplan:position>
        <gml:Curve srsName="EPSG:25832" gml:id="g.1">
          <gml:segments>
            <gml:Arc><gml:posList>500000 5500000 500010 5500010 500020 5500000</gml:posList></gml:Arc>
          </gml:segments>
        </gml:Curve>
      </xplan:position>
    </xplan:BP_BaugebietsTeilFlaeche>
  </gml:featureMember>
  <gml:featureMember>
    <xplan:BP_BaugebietsTeilFlaeche gml:id="f.arcstring">
      <xplan:name>arcstring</xplan:name>
      <xplan:position>
        <gml:Curve srsName="EPSG:25832" gml:id="g.2">
          <gml:segments>
            <gml:ArcString><gml:posList>0 0 1 1 2 0 3 -1 4 0</gml:posList></gml:ArcString>
          </gml:segments>
        </gml:Curve>
      </xplan:position>
    </xplan:BP_BaugebietsTeilFlaeche>
  </gml:featureMember>
  <gml:featureMember>
    <xplan:BP_BaugebietsTeilFlaeche gml:id="f.circle">
      <xplan:name>circle</xplan:name>
      <xplan:position>
        <gml:Curve srsName="EPSG:25832" gml:id="g.3">
          <gml:segments>
            <gml:Circle><gml:posList>0 0 1 1 2 0</gml:posList></gml:Circle>
          </gml:segments>
        </gml:Curve>
      </xplan:position>
    </xplan:BP_BaugebietsTeilFlaeche>
  </gml:featureMember>
  <gml:featureMember>
    <xplan:BP_BaugebietsTeilFlaeche gml:id="f.arccenter">
      <xplan:name>arc_center</xplan:name>
      <xplan:position>
        <gml:Curve srsName="EPSG:25832" gml:id="g.4">
          <gml:segments>
            <gml:ArcByCenterPoint numArc="1">
              <gml:pos>0 0</gml:pos>
              <gml:radius uom="m">10</gml:radius>
              <gml:startAngle uom="deg">0</gml:startAngle>
              <gml:endAngle uom="deg">90</gml:endAngle>
            </gml:ArcByCenterPoint>
          </gml:segments>
        </gml:Curve>
      </xplan:position>
    </xplan:BP_BaugebietsTeilFlaeche>
  </gml:featureMember>
  <gml:featureMember>
    <xplan:BP_BaugebietsTeilFlaeche gml:id="f.circlecenter">
      <xplan:name>circle_center</xplan:name>
      <xplan:position>
        <gml:Polygon srsName="EPSG:25832" gml:id="g.5">
          <gml:exterior>
            <gml:Ring>
              <gml:curveMember>
                <gml:Curve gml:id="g.5.c">
                  <gml:segments>
                    <gml:CircleByCenterPoint numArc="1">
                      <gml:pos>5 5</gml:pos>
                      <gml:radius uom="m">2</gml:radius>
                    </gml:CircleByCenterPoint>
                  </gml:segments>
                </gml:Curve>
              </gml:curveMember>
            </gml:Ring>
          </gml:exterior>
        </gml:Polygon>
      </xplan:position>
    </xplan:BP_BaugebietsTeilFlaeche>
  </gml:featureMember>
  <gml:featureMember>
    <xplan:BP_BaugebietsTeilFlaeche gml:id="f.compoundpoly">
      <xplan:name>compound_poly</xplan:name>
      <xplan:position>
        <gml:Surface srsName="EPSG:25832" gml:id="g.6">
          <gml:patches>
            <gml:PolygonPatch>
              <gml:exterior>
                <gml:Ring>
                  <gml:curveMember><gml:LineString gml:id="g.6.1"><gml:posList>0 0 4 0</gml:posList></gml:LineString></gml:curveMember>
                  <gml:curveMember><gml:Curve gml:id="g.6.2"><gml:segments><gml:Arc><gml:posList>4 0 5 1 4 2</gml:posList></gml:Arc></gml:segments></gml:Curve></gml:curveMember>
                  <gml:curveMember><gml:LineString gml:id="g.6.3"><gml:posList>4 2 0 2 0 0</gml:posList></gml:LineString></gml:curveMember>
                </gml:Ring>
              </gml:exterior>
              <gml:interior>
                <gml:LinearRing><gml:posList>1 0.5 2 0.5 2 1.5 1 1.5 1 0.5</gml:posList></gml:LinearRing>
              </gml:interior>
            </gml:PolygonPatch>
          </gml:patches>
        </gml:Surface>
      </xplan:position>
    </xplan:BP_BaugebietsTeilFlaeche>
  </gml:featureMember>
  <gml:featureMember>
    <xplan:BP_BaugebietsTeilFlaeche gml:id="f.multicurve">
      <xplan:name>multicurve</xplan:name>
      <xplan:position>
        <gml:MultiCurve srsName="EPSG:25832" gml:id="g.7">
          <gml:curveMember><gml:LineString gml:id="g.7.1"><gml:posList>0 0 1 1</gml:posList></gml:LineString></gml:curveMember>
          <gml:curveMember><gml:Curve gml:id="g.7.2"><gml:segments><gml:Arc><gml:posList>1 1 2 2 3 1</gml:posList></gml:Arc></gml:segments></gml:Curve></gml:curveMember>
        </gml:MultiCurve>
      </xplan:position>
    </xplan:BP_BaugebietsTeilFlaeche>
  </gml:featureMember>
  <gml:featureMember>
    <xplan:BP_BaugebietsTeilFlaeche gml:id="f.multisurface">
      <xplan:name>multisurface</xplan:name>
      <xplan:position>
        <gml:MultiSurface srsName="EPSG:25832" gml:id="g.8">
          <gml:surfaceMember><gml:Polygon gml:id="g.8.1"><gml:exterior><gml:LinearRing><gml:posList>0 0 1 0 1 1 0 0</gml:posList></gml:LinearRing></gml:exterior></gml:Polygon></gml:surfaceMember>
          <gml:surfaceMember><gml:Polygon gml:id="g.8.2"><gml:exterior><gml:Ring><gml:curveMember><gml:Curve gml:id="g.8.2c"><gml:segments><gml:Circle><gml:posList>10 0 11 1 12 0</gml:posList></gml:Circle></gml:segments></gml:Curve></gml:curveMember></gml:Ring></gml:exterior></gml:Polygon></gml:surfaceMember>
        </gml:MultiSurface>
      </xplan:position>
    </xplan:BP_BaugebietsTeilFlaeche>
  </gml:featureMember>
</xplan:XPlanAuszug>"#;
        let layers = parse(&xml::parse(gml).unwrap(), None).unwrap();
        assert_eq!(layers.len(), 1);
        let l = &layers[0];
        assert_eq!(l.crs_epsg(), Some(25832));
        assert_eq!(l.features.len(), 8);
        assert!(matches!(&l.features[0].geometry, Some(Geometry::CircularString(cs)) if cs.len() == 3));
        assert!(matches!(&l.features[1].geometry, Some(Geometry::CircularString(cs)) if cs.len() == 5));
        assert!(matches!(&l.features[2].geometry, Some(Geometry::CircularString(cs)) if cs.len() == 5));
        // ArcByCenterPoint: (10, 0), (~7.071, ~7.071), (~0, 10)
        let Some(Geometry::CircularString(arc_c)) = &l.features[3].geometry else { panic!("expected CircularString") };
        assert_eq!(arc_c.len(), 3);
        assert!((arc_c[0].x - 10.0).abs() < 1e-12 && arc_c[0].y.abs() < 1e-12);
        assert!((arc_c[1].x - std::f64::consts::FRAC_1_SQRT_2 * 10.0).abs() < 1e-12);
        assert!((arc_c[2].y - 10.0).abs() < 1e-12);
        // CircleByCenterPoint inside Polygon/Ring -> CurvePolygon with 5-point CircularString
        assert!(matches!(
            &l.features[4].geometry,
            Some(Geometry::CurvePolygon { exterior: Curve::CircularString(cs), interiors }) if cs.len() == 5 && interiors.is_empty()
        ));
        // Compound CurvePolygon with 1 linear interior hole
        assert!(matches!(
            &l.features[5].geometry,
            Some(Geometry::CurvePolygon { exterior: Curve::CompoundCurve(segs), interiors }) if segs.len() == 3 && interiors.len() == 1
        ));
        assert!(matches!(&l.features[6].geometry, Some(Geometry::MultiCurve(cs)) if cs.len() == 2));
        assert!(matches!(&l.features[7].geometry, Some(Geometry::MultiSurface(ss)) if ss.len() == 2));

        // Write back to GML 3.2 and round-trip every single curved geometry unchanged!
        let written = to_string(l, "xplan.xsd").unwrap();
        let schema = xml::parse(&xsd(l)).unwrap();
        let back = &parse(&xml::parse(&written).unwrap(), Some(&schema)).unwrap()[0];
        assert_eq!(back.features.len(), l.features.len());
        for (i, (orig, rt)) in l.features.iter().zip(&back.features).enumerate() {
            assert_eq!(rt.geometry, orig.geometry, "feature {i} round-trip mismatch");
        }

        // A Curve containing a malformed 2-point Arc alongside a LineStringSegment must not
        // silently drop the Arc and stitch a partial curve across the gap.
        let bad_arc = r#"<gml:FeatureCollection xmlns:gml="http://www.opengis.net/gml/3.2" xmlns:app="urn:test">
          <gml:featureMember><app:Bad gml:id="b1"><app:geom>
            <gml:Curve srsDimension="2"><gml:segments>
              <gml:LineStringSegment><gml:posList>0 0 1 0</gml:posList></gml:LineStringSegment>
              <gml:Arc><gml:posList>1 0 2 0</gml:posList></gml:Arc>
              <gml:LineStringSegment><gml:posList>2 0 3 0</gml:posList></gml:LineStringSegment>
            </gml:segments></gml:Curve>
          </app:geom></app:Bad></gml:featureMember>
        </gml:FeatureCollection>"#;
        let bad_layers = parse(&xml::parse(bad_arc).unwrap(), None).unwrap();
        assert!(bad_layers[0].features[0].geometry.is_none());

        // A Polygon with a malformed curved interior ring must not silently lose its hole.
        let bad_hole = r#"<gml:FeatureCollection xmlns:gml="http://www.opengis.net/gml/3.2" xmlns:app="urn:test">
          <gml:featureMember><app:BadHole gml:id="bh1"><app:geom>
            <gml:Polygon srsDimension="2">
              <gml:exterior><gml:LinearRing><gml:posList>0 0 10 0 10 10 0 10 0 0</gml:posList></gml:LinearRing></gml:exterior>
              <gml:interior><gml:Ring><gml:curveMember>
                <gml:Curve><gml:segments><gml:Arc><gml:posList>2 2 4 4</gml:posList></gml:Arc></gml:segments></gml:Curve>
              </gml:curveMember></gml:Ring></gml:interior>
            </gml:Polygon>
          </app:geom></app:BadHole></gml:featureMember>
        </gml:FeatureCollection>"#;
        let bad_hole_layers = parse(&xml::parse(bad_hole).unwrap(), None).unwrap();
        assert!(bad_hole_layers[0].features[0].geometry.is_none());

        // A multi-patch Surface with one malformed patch must not silently drop the bad patch.
        let bad_patch = r#"<gml:FeatureCollection xmlns:gml="http://www.opengis.net/gml/3.2" xmlns:app="urn:test">
          <gml:featureMember><app:BadPatch gml:id="bp1"><app:geom>
            <gml:Surface srsDimension="2"><gml:patches>
              <gml:PolygonPatch><gml:exterior><gml:LinearRing><gml:posList>0 0 1 0 1 1 0 0</gml:posList></gml:LinearRing></gml:exterior></gml:PolygonPatch>
              <gml:PolygonPatch><gml:exterior><gml:Ring><gml:curveMember>
                <gml:Curve><gml:segments><gml:Arc><gml:posList>2 2 4 4</gml:posList></gml:Arc></gml:segments></gml:Curve>
              </gml:curveMember></gml:Ring></gml:exterior></gml:PolygonPatch>
            </gml:patches></gml:Surface>
          </app:geom></app:BadPatch></gml:featureMember>
        </gml:FeatureCollection>"#;
        let bad_patch_layers = parse(&xml::parse(bad_patch).unwrap(), None).unwrap();
        assert!(bad_patch_layers[0].features[0].geometry.is_none());

        // An unsupported curve segment (e.g. Spline) between two LineStringSegments must not
        // be silently dropped and stitched across the gap.
        let unsupported_seg = r#"<gml:FeatureCollection xmlns:gml="http://www.opengis.net/gml/3.2" xmlns:app="urn:test">
          <gml:featureMember><app:BadSpline gml:id="bs1"><app:geom>
            <gml:Curve srsDimension="2"><gml:segments>
              <gml:LineStringSegment><gml:posList>0 0 1 0</gml:posList></gml:LineStringSegment>
              <gml:Spline><gml:posList>1 0 1.5 1 2 0</gml:posList></gml:Spline>
              <gml:LineStringSegment><gml:posList>2 0 3 0</gml:posList></gml:LineStringSegment>
            </gml:segments></gml:Curve>
          </app:geom></app:BadSpline></gml:featureMember>
        </gml:FeatureCollection>"#;
        let unsupported_layers = parse(&xml::parse(unsupported_seg).unwrap(), None).unwrap();
        assert!(unsupported_layers[0].features[0].geometry.is_none());
    }

    #[test]
    fn compound_curve_option_writes_single_gml_curve_with_segments() {
        let compound = Geometry::CompoundCurve(vec![
            CurveSegment::LineString(vec![Coord::xy(0.0, 0.0), Coord::xy(4.0, 0.0)]),
            CurveSegment::CircularString(vec![Coord::xy(4.0, 0.0), Coord::xy(5.0, 1.0), Coord::xy(4.0, 2.0)]),
            CurveSegment::LineString(vec![Coord::xy(4.0, 2.0), Coord::xy(0.0, 2.0), Coord::xy(0.0, 0.0)]),
        ]);
        let curve_poly = Geometry::CurvePolygon {
            exterior: Curve::CompoundCurve(vec![
                CurveSegment::LineString(vec![Coord::xy(0.0, 0.0), Coord::xy(4.0, 0.0)]),
                CurveSegment::CircularString(vec![Coord::xy(4.0, 0.0), Coord::xy(5.0, 1.0), Coord::xy(4.0, 2.0)]),
                CurveSegment::LineString(vec![Coord::xy(4.0, 2.0), Coord::xy(0.0, 2.0), Coord::xy(0.0, 0.0)]),
            ]),
            interiors: vec![Curve::LineString(vec![
                Coord::xy(1.0, 0.5),
                Coord::xy(2.0, 0.5),
                Coord::xy(2.0, 1.5),
                Coord::xy(1.0, 1.5),
                Coord::xy(1.0, 0.5),
            ])],
        };
        let multi_curve = Geometry::MultiCurve(vec![
            Curve::LineString(vec![Coord::xy(0.0, 0.0), Coord::xy(1.0, 1.0)]),
            Curve::CompoundCurve(vec![
                CurveSegment::LineString(vec![Coord::xy(1.0, 1.0), Coord::xy(2.0, 1.0)]),
                CurveSegment::CircularString(vec![Coord::xy(2.0, 1.0), Coord::xy(3.0, 2.0), Coord::xy(4.0, 1.0)]),
            ]),
        ]);
        let multi_surface = Geometry::MultiSurface(vec![Surface::CurvePolygon {
            exterior: Curve::CompoundCurve(vec![
                CurveSegment::LineString(vec![Coord::xy(0.0, 0.0), Coord::xy(4.0, 0.0)]),
                CurveSegment::CircularString(vec![Coord::xy(4.0, 0.0), Coord::xy(5.0, 1.0), Coord::xy(4.0, 2.0)]),
                CurveSegment::LineString(vec![Coord::xy(4.0, 2.0), Coord::xy(0.0, 2.0), Coord::xy(0.0, 0.0)]),
            ]),
            interiors: vec![],
        }]);

        // Default writes gml:CompositeCurve (GDAL 3.13.3 default)
        let default_xml = compound.to_gml(&GmlGeometryOptions::default()).unwrap();
        assert!(default_xml.starts_with("<gml:CompositeCurve>"), "{default_xml}");
        assert_eq!(Geometry::from_gml(&default_xml).unwrap(), compound);

        // Curve mode writes a single gml:Curve with gml:segments and no gml:CompositeCurve
        let curve_opts = GmlGeometryOptions {
            gml_id: Some("g1".into()),
            namespace_decl: true,
            crs: Some(SpatialRef::from_epsg(25832).unwrap()),
            srs_name_format: GmlSrsNameFormat::OgcUrn,
            compound_curve: GmlCompoundCurve::Curve,
        };
        let curve_xml = compound.to_gml(&curve_opts).unwrap();
        assert!(
            curve_xml.starts_with(
                r#"<gml:Curve xmlns:gml="http://www.opengis.net/gml/3.2" srsName="urn:ogc:def:crs:EPSG::25832" gml:id="g1"><gml:segments>"#
            ),
            "{curve_xml}"
        );
        assert!(!curve_xml.contains("CompositeCurve"), "{curve_xml}");
        assert!(curve_xml.contains("<gml:LineStringSegment><gml:posList>0 0 4 0</gml:posList></gml:LineStringSegment>"), "{curve_xml}");
        assert!(curve_xml.contains("<gml:ArcString><gml:posList>4 0 5 1 4 2</gml:posList></gml:ArcString>"), "{curve_xml}");
        assert_eq!(Geometry::from_gml(&curve_xml).unwrap(), compound);

        // CurvePolygon boundary writes one <gml:curveMember><gml:Curve><gml:segments>...
        let poly_xml = curve_poly.to_gml(&curve_opts).unwrap();
        assert!(!poly_xml.contains("CompositeCurve"), "{poly_xml}");
        assert_eq!(poly_xml.matches("<gml:curveMember>").count(), 1, "{poly_xml}");
        assert!(poly_xml.contains(r#"<gml:Ring><gml:curveMember><gml:Curve gml:id="g1.0"><gml:segments>"#), "{poly_xml}");
        assert_eq!(Geometry::from_gml(&poly_xml).unwrap(), curve_poly);

        // MultiCurve & MultiSurface round-trip with no CompositeCurve
        for g in [&multi_curve, &multi_surface] {
            let xml = g.to_gml(&curve_opts).unwrap();
            assert!(!xml.contains("CompositeCurve"), "{xml}");
            assert_eq!(Geometry::from_gml(&xml).unwrap(), *g);
        }

        // Layer-level write options also apply to FeatureCollection output
        let mut layer = Layer::new("plan").with_epsg(25832);
        layer.push(Feature { fid: 0, geometry: Some(compound.clone()), attributes: vec![] });
        layer.push(Feature { fid: 1, geometry: Some(curve_poly.clone()), attributes: vec![] });
        let write_opts = GmlWriteOptions { srs_name_format: GmlSrsNameFormat::Short, compound_curve: GmlCompoundCurve::Curve };
        let doc = to_string_with_options(&layer, "", &write_opts).unwrap();
        assert!(!doc.contains("CompositeCurve"), "{doc}");
        assert!(doc.contains(r#"srsName="EPSG:25832""#), "{doc}");
        let parsed = &parse(&xml::parse(&doc).unwrap(), None).unwrap()[0];
        assert_eq!(parsed.crs_epsg(), Some(25832));
        assert_eq!(parsed.features[0].geometry, Some(compound));
        assert_eq!(parsed.features[1].geometry, Some(curve_poly));
    }

    #[test]
    fn geometry_from_gml_and_to_gml_options_and_axis_order() {
        let pt = Geometry::point(12.24, 43.56);

        // SRSNAME_FORMAT: SHORT, OGC_URN, OGC_URL for north/east geographic EPSG:4326
        let short_xml = pt
            .to_gml(&GmlGeometryOptions {
                gml_id: Some("p1".into()),
                crs: Some(SpatialRef::from_epsg(4326).unwrap()),
                srs_name_format: GmlSrsNameFormat::Short,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(short_xml, r#"<gml:Point srsName="EPSG:4326" gml:id="p1"><gml:pos>12.24 43.56</gml:pos></gml:Point>"#);
        assert_eq!(Geometry::from_gml(&short_xml).unwrap(), pt);

        let urn_xml = pt
            .to_gml(&GmlGeometryOptions {
                gml_id: Some("p1".into()),
                namespace_decl: true,
                crs: Some(SpatialRef::from_epsg(4326).unwrap()),
                srs_name_format: GmlSrsNameFormat::OgcUrn,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            urn_xml,
            r#"<gml:Point xmlns:gml="http://www.opengis.net/gml/3.2" srsName="urn:ogc:def:crs:EPSG::4326" gml:id="p1"><gml:pos>43.56 12.24</gml:pos></gml:Point>"#
        );
        // Default from_gml swaps north/east authority URN back to GIS XY
        assert_eq!(Geometry::from_gml(&urn_xml).unwrap(), pt);
        // SwapCoordinates::No keeps file-order coordinates (matching OGR_G_CreateFromGML)
        assert_eq!(
            Geometry::from_gml_with_options(
                &urn_xml,
                &GmlGeometryReadOptions { swap_coordinates: GmlSwapCoordinates::No, ..Default::default() },
            )
            .unwrap(),
            Geometry::point(43.56, 12.24)
        );

        let url_xml = pt
            .to_gml(&GmlGeometryOptions {
                crs: Some(SpatialRef::from_epsg(4326).unwrap()),
                srs_name_format: GmlSrsNameFormat::OgcUrl,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            url_xml,
            r#"<gml:Point srsName="http://www.opengis.net/def/crs/EPSG/0/4326"><gml:pos>43.56 12.24</gml:pos></gml:Point>"#
        );
        assert_eq!(Geometry::from_gml(&url_xml).unwrap(), pt);

        // 3D <gml:pos> without explicit srsDimension (as GDAL ExportToGML emits it)
        let gdal_3d = r#"<gml:Point gml:id="z1"><gml:pos>1 2 3.5</gml:pos></gml:Point>"#;
        assert_eq!(Geometry::from_gml(gdal_3d).unwrap(), Geometry::point_z(1.0, 2.0, 3.5));

        // Valid NCNames are accepted, None omits gml:id, invalid NCNames (empty, NUL, spaces,
        // leading digit, colons, XML metachars) are rejected with InvalidArgument.
        let valid_id = pt.to_gml(&GmlGeometryOptions { gml_id: Some("_id-1.2".into()), ..Default::default() }).unwrap();
        assert!(valid_id.contains(r#"gml:id="_id-1.2""#), "{valid_id}");
        let no_id = pt.to_gml(&GmlGeometryOptions::default()).unwrap();
        assert_eq!(no_id, "<gml:Point><gml:pos>12.24 43.56</gml:pos></gml:Point>");
        for bad_id in ["", "a\0b", "1abc", "a b", "a:b", "a&b\"c"] {
            assert!(
                matches!(
                    pt.to_gml(&GmlGeometryOptions { gml_id: Some(bad_id.into()), ..Default::default() }),
                    Err(Error::InvalidArgument(_))
                ),
                "expected InvalidArgument for gml_id={bad_id:?}"
            );
        }

        // Invalid XML, multiple roots, non-geometry elements, and invalid coordinate tokens fail.
        assert!(matches!(Geometry::from_gml("<not-a-geom/>"), Err(Error::InvalidData(_))));
        assert!(matches!(Geometry::from_gml("not xml"), Err(Error::InvalidData(_))));
        assert!(matches!(Geometry::from_gml("<Point><pos>1 2</pos></Point><Point><pos>3 4</pos></Point>"), Err(Error::InvalidData(_))));
        assert!(matches!(Geometry::from_gml("<Point><pos>12 invalid 43 7</pos></Point>"), Err(Error::InvalidData(_))));
        assert!(matches!(Geometry::from_gml("<Point><pos>1 2 3 4</pos></Point>"), Err(Error::InvalidData(_))));
        assert!(matches!(Geometry::from_gml("<LineString><posList>1 2 3</posList></LineString>"), Err(Error::InvalidData(_))));
    }

    #[test]
    fn standalone_gml_iau_url_mixed_member_srs_and_inherited_srs_dimension() {
        // IAU_2015 OGC_URL emits a parser-recognized versioned URL and round-trips CRS + XY.
        let iau = SpatialRef::parse_literal("IAU_2015:49900").unwrap();
        assert!(iau.has_north_east_axis_order());
        let pt = Geometry::point(12.24, 43.56);
        let iau_url_xml = pt
            .to_gml(&GmlGeometryOptions { crs: Some(iau.clone()), srs_name_format: GmlSrsNameFormat::OgcUrl, ..Default::default() })
            .unwrap();
        assert_eq!(
            iau_url_xml,
            r#"<gml:Point srsName="http://www.opengis.net/def/crs/IAU/2015/49900"><gml:pos>43.56 12.24</gml:pos></gml:Point>"#
        );
        assert_eq!(Geometry::from_gml(&iau_url_xml).unwrap(), pt);
        // HTTPS versioned IAU URL is also recognized as authority axis order.
        let https_iau = r#"<gml:Point srsName="https://www.opengis.net/def/crs/IAU/2015/49900"><gml:pos>43.56 12.24</gml:pos></gml:Point>"#;
        assert_eq!(Geometry::from_gml(https_iau).unwrap(), pt);
        assert_eq!(
            Geometry::from_gml_with_options(
                https_iau,
                &GmlGeometryReadOptions { swap_coordinates: GmlSwapCoordinates::No, ..Default::default() },
            )
            .unwrap(),
            Geometry::point(43.56, 12.24)
        );
        // Layer round-trip with IAU_2015 + OGC_URL preserves CRS identity and XY.
        let mut layer = Layer::new("mars");
        iau.apply_to_layer(&mut layer);
        layer.push(Feature { fid: 0, geometry: Some(pt.clone()), attributes: vec![] });
        let gml = to_string_with_options(&layer, "", &GmlWriteOptions { srs_name_format: GmlSrsNameFormat::OgcUrl, ..Default::default() })
            .unwrap();
        assert!(gml.contains("http://www.opengis.net/def/crs/IAU/2015/49900"), "{gml}");
        let back = parse(&xml::parse(&gml).unwrap(), None).unwrap();
        assert_eq!(SpatialRef::from_layer(&back[0]).authority(), Some(("IAU_2015", 49900)));
        assert_eq!(back[0].features[0].geometry.as_ref(), Some(&pt));

        // Mixed child srsName conventions: child 1 inherits URN swap, child 2 keeps short XY.
        let mixed = r#"<gml:MultiPoint srsName="urn:ogc:def:crs:EPSG::4326">
            <gml:pointMember><gml:Point><gml:pos>43 12</gml:pos></gml:Point></gml:pointMember>
            <gml:pointMember><gml:Point srsName="EPSG:4326"><gml:pos>12 43</gml:pos></gml:Point></gml:pointMember>
        </gml:MultiPoint>"#;
        assert_eq!(Geometry::from_gml(mixed).unwrap(), Geometry::MultiPoint(vec![Coord::xy(12.0, 43.0), Coord::xy(12.0, 43.0)]));

        // Explicit ancestor srsDimension="2" prevents 3D inference on a descendant <gml:pos>.
        let explicit_2d = r#"<gml:MultiPoint srsDimension="2">
            <gml:pointMember><gml:Point><gml:pos>1 2 3</gml:pos></gml:Point></gml:pointMember>
        </gml:MultiPoint>"#;
        // Standalone parse_geometry rejects 3 values under explicit srsDimension="2", while
        // permissive layer/element decoding keeps 2D (no Z).
        assert!(matches!(Geometry::from_gml(explicit_2d), Err(Error::InvalidData(_))));
        assert_eq!(geometry(&xml::parse(explicit_2d).unwrap(), 2).unwrap(), Geometry::MultiPoint(vec![Coord::xy(1.0, 2.0)]));

        // Duplicate GML creation options with whitespace padding fail atomically.
        let mut write_opts = crate::VectorWriteOptions::default();
        let err = write_opts.set_creation_options("out.gml", [("COMPOUND_CURVE", "CURVE"), (" COMPOUND_CURVE ", "COMPOSITE_CURVE")]);
        assert!(matches!(err, Err(Error::InvalidArgument(_))), "{err:?}");
        assert_eq!(write_opts.gml.compound_curve, GmlCompoundCurve::CompositeCurve);

        // Concrete empty geometries round-trip through WKB -> WKT -> Geometry::from_wkt.
        for empty in [
            Geometry::LineString(Vec::new()),
            Geometry::Polygon { exterior: crate::vector::Ring::new(Vec::new()), interiors: Vec::new() },
            Geometry::MultiPoint(Vec::new()),
            Geometry::MultiLineString(Vec::new()),
            Geometry::MultiPolygon(Vec::new()),
            Geometry::GeometryCollection(Vec::new()),
            Geometry::CircularString(Vec::new()),
            Geometry::CompoundCurve(Vec::new()),
            Geometry::CurvePolygon { exterior: Curve::LineString(Vec::new()), interiors: Vec::new() },
            Geometry::MultiCurve(Vec::new()),
            Geometry::MultiSurface(Vec::new()),
        ] {
            let wkb = empty.to_wkb();
            let decoded = Geometry::from_wkb(&wkb).unwrap();
            let wkt = decoded.to_wkt();
            assert_eq!(Geometry::from_wkt(&wkt).unwrap(), empty, "round-trip failed for {wkt}");
        }
        assert!(Geometry::from_wkt("NOT_A_GEOM (1 2)").is_err());
    }

    #[test]
    fn gml_layer_iau_url_pos3_empty_compound_curve_and_unresolved_descendant_srs() {
        // Third-party GML layer with IAU OGC URL and URN swaps north/east -> XY, matching GDAL 3.13.3.
        for srs in ["http://www.opengis.net/def/crs/IAU/2015/49900", "urn:ogc:def:crs:IAU:2015:49900"] {
            let doc = format!(
                r#"<?xml version="1.0" encoding="utf-8"?>
<ogr:FeatureCollection xmlns:ogr="http://ogr.maptools.org/" xmlns:gml="http://www.opengis.net/gml/3.2">
  <ogr:featureMember>
    <ogr:pts gml:id="pts.0">
      <ogr:geometryProperty>
        <gml:Point srsName="{srs}" gml:id="pts.geom.0"><gml:pos>10 20</gml:pos></gml:Point>
      </ogr:geometryProperty>
    </ogr:pts>
  </ogr:featureMember>
</ogr:FeatureCollection>"#
            );
            let layers = parse(&xml::parse(&doc).unwrap(), None).unwrap();
            assert_eq!(SpatialRef::from_layer(&layers[0]).authority(), Some(("IAU_2015", 49900)));
            assert_eq!(layers[0].features[0].geometry, Some(Geometry::point(20.0, 10.0)), "srs={srs}");
        }

        // Layer-level 3-value <gml:pos> under a 2D CRS without explicit srsDimension preserves Z,
        // matching GDAL 3.13.3's OGR GML layer reader and OGR_G_CreateFromGML.
        let pos3_doc = r#"<?xml version="1.0" encoding="utf-8"?>
<ogr:FeatureCollection xmlns:ogr="http://ogr.maptools.org/" xmlns:gml="http://www.opengis.net/gml/3.2">
  <ogr:featureMember>
    <ogr:pts gml:id="pts.0">
      <ogr:geometryProperty>
        <gml:Point srsName="EPSG:4326" gml:id="pts.geom.0"><gml:pos>1 2 3</gml:pos></gml:Point>
      </ogr:geometryProperty>
    </ogr:pts>
  </ogr:featureMember>
</ogr:FeatureCollection>"#;
        let layers = parse(&xml::parse(pos3_doc).unwrap(), None).unwrap();
        assert_eq!(layers[0].features[0].geometry, Some(Geometry::point_z(1.0, 2.0, 3.0)));

        // Empty CompoundCurve matches GDAL 3.13.3: writes empty CompositeCurve or Curve/segments
        // and reads back as empty LineString in both modes.
        let empty_cc = Geometry::CompoundCurve(Vec::new());
        for mode in [GmlCompoundCurve::CompositeCurve, GmlCompoundCurve::Curve] {
            let xml = empty_cc.to_gml(&GmlGeometryOptions { compound_curve: mode, ..Default::default() }).unwrap();
            assert_eq!(Geometry::from_gml(&xml).unwrap(), Geometry::LineString(Vec::new()), "mode={mode:?} xml={xml}");
        }

        // Unresolvable descendant srsName under a north/east URN leaf warns instead of failing as
        // mixed axis conventions, while a conflicting resolved descendant still fails.
        let unresolved_child = r#"<gml:Polygon srsName="urn:ogc:def:crs:EPSG::4326">
            <gml:exterior><gml:LinearRing srsName="UNKNOWN:999"><gml:posList>43 12 43 13 44 13 43 12</gml:posList></gml:LinearRing></gml:exterior>
        </gml:Polygon>"#;
        let poly = Geometry::from_gml(unresolved_child).unwrap();
        match poly {
            Geometry::Polygon { exterior, .. } => assert_eq!(exterior.coords()[0], Coord::xy(12.0, 43.0)),
            other => panic!("expected Polygon, got {other:?}"),
        }

        let conflicting_child = r#"<gml:Polygon srsName="urn:ogc:def:crs:EPSG::4326">
            <gml:exterior><gml:LinearRing srsName="EPSG:4326"><gml:posList>12 43 13 43 13 44 12 43</gml:posList></gml:LinearRing></gml:exterior>
        </gml:Polygon>"#;
        assert!(matches!(Geometry::from_gml(conflicting_child), Err(Error::InvalidData(_))));
    }

    #[test]
    fn compound_crs_mixed_dimension_geometries_roundtrip() {
        let collection = Geometry::GeometryCollection(vec![Geometry::point_z(5.0, 52.0, 7.0), Geometry::point(6.0, 53.0)]);
        let multiline = Geometry::MultiLineString(vec![
            vec![Coord::xyz(5.0, 52.0, 7.0), Coord::xyz(5.5, 52.5, 8.0)],
            vec![Coord::xy(6.0, 53.0), Coord::xy(6.5, 53.5)],
        ]);
        let poly = Geometry::Polygon {
            exterior: Ring(vec![
                Coord::xyz(0.0, 0.0, 1.0),
                Coord::xyz(10.0, 0.0, 1.0),
                Coord::xyz(10.0, 10.0, 1.0),
                Coord::xyz(0.0, 10.0, 1.0),
            ]),
            interiors: vec![Ring(vec![Coord::xy(2.0, 2.0), Coord::xy(4.0, 2.0), Coord::xy(4.0, 4.0), Coord::xy(2.0, 4.0)])],
        };
        let mut layer = Layer::new("mixed");
        layer.set_crs_epsg(Some(7415));
        for (fid, g) in [collection.clone(), multiline.clone(), poly.clone()].into_iter().enumerate() {
            layer.push(Feature { fid: fid as u64, geometry: Some(g), attributes: vec![] });
        }
        let text = to_string(&layer, "").unwrap();
        let restored = parse(&xml::parse(&text).unwrap(), None).unwrap();
        assert_eq!(restored[0].crs_epsg(), Some(7415));
        assert_eq!(restored[0].features[0].geometry.as_ref(), Some(&collection));
        assert_eq!(restored[0].features[1].geometry, Some(multiline));
        assert_eq!(restored[0].features[2].geometry, Some(poly));

        let opts = GmlGeometryOptions { crs: Some(SpatialRef::from_epsg(7415).unwrap()), ..Default::default() };
        for geom in [Geometry::point(6.0, 53.0), collection] {
            let xml = geom.to_gml(&opts).unwrap();
            assert_eq!(Geometry::from_gml(&xml).unwrap(), geom, "{xml}");
        }
    }
}
