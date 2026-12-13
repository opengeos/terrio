// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! GML documents read as streams, a feature at a time, in memory that does not grow with the
//! number of features (a batch of features is held whole, at least one however large).
//!
//! A document is read twice, as GDAL's GML reader reads it (GDAL 3.13.3, the reference version
//! of the whole-document reader in `gml.rs`): a first pass learns the layers (one
//! per feature type), their fields and types (from the application schema, or inferred from the
//! values with GDAL's prescan) and their CRS; each layer's stream then reads the document again,
//! decoding its features in order. Both passes cut the text of each feature out of the document
//! (the collection is read as XML events; a feature's markup is only delimited, while the next
//! batch is built), build the elements of a batch of features in parallel, as [`xml::parse`]
//! builds them in the whole document, and hand them to the decoding the whole-document reader
//! uses, so that the features are the same.
//!
//! Documents the stream does not take are read whole, which reports what is wrong with them:
//! UTF-16 documents, a root that is itself the feature, three-dimensional compound CRSs (whose
//! coordinates are checked before any feature is read) and documents the first pass refuses.

use super::super::xml::{self, Element, MAX_DEPTH};
use super::lists::Sub;
use super::{
    FeatureRef, GmlOpenOptions, LayerPlan, LayerScan, MAX_REFERENCE_NAMES, Raw, envelope_srs_name, explicit_schema, first_geometry,
    layer_model, sidecar_schema_warning,
};
use crate::vector::{Feature, Layer};
use crate::{Error, Result};
use quick_xml::Reader;
use quick_xml::events::Event;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::sync::Arc;

/// The most bytes of one feature the stream holds, which it keeps whole: the XML input limit of
/// CityGML documents ([`super::super::citygml::MAX_INPUT_BYTES`]). A first pass that meets a larger
/// feature gives up, and the document is read whole.
const MAX_FEATURE_BYTES: usize = super::super::citygml::MAX_INPUT_BYTES;

/// The most features, and bytes of the document, a first pass builds the elements of at once.
const FIRST_PASS_BATCH: usize = 4096;
const FIRST_PASS_BYTES: u64 = 16 << 20;

/// How a document's bytes become text, as [`xml::decode`] decides for the whole document: UTF-8
/// when all of it is, otherwise Latin-1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Encoding {
    Utf8,
    Latin1,
}

/// A layer of a GML document, read as a stream.
pub(crate) struct GmlLayerStream {
    /// The layer, without features.
    pub layer: Layer,
    /// The names of the `Integer` fields that hold values beyond 32 bits.
    pub wide_fields: Vec<String>,
    /// The layer's features.
    pub features: GmlFeatures,
}

/// Opens the layers of a local GML file as streams, or `None` when the file is to be read
/// whole: a CityGML model, a document the stream does not take (see the module documentation)
/// or one the first pass refuses, whose whole reading reports the error. The OGR types of list
/// fields are declared (see [`super::super::geojson::with_list_types`]) and warnings given only
/// when the file streams.
pub(crate) fn open(path: &str, options: &GmlOpenOptions) -> Result<Option<Vec<GmlLayerStream>>> {
    // Without the GML driver allowed, the file is not streamed: the whole reading judges it (a
    // CityGML model may still be allowed).
    if crate::formats::check_driver_allowed(crate::formats::VectorDriver::GML.name(), path, crate::formats::Kind::Vector).is_err() {
        return Ok(None);
    }
    let Some(start) = text_start(path)? else { return Ok(None) };
    let mut warnings = Vec::new();
    // The schema the options name, or the one beside the file, as the whole reading takes it.
    let xsd = match explicit_schema(options) {
        Ok(Some(xsd)) => Some(xsd),
        Ok(None) if options.xsd.is_none() => sidecar_schema_warning(path, |w| warnings.push(w)),
        Ok(None) => None,
        Err(_) => return Ok(None),
    };
    let file_version = version(&File::open(path)?)?;
    let (scans, encoding) = match first_pass(path, start, file_version, Encoding::Utf8, xsd.as_ref(), options) {
        Ok(Some(found)) => (found, Encoding::Utf8),
        Ok(None) => return Ok(None),
        Err(FirstPass::NotUtf8) => match first_pass(path, start, file_version, Encoding::Latin1, xsd.as_ref(), options) {
            Ok(Some(found)) => (found, Encoding::Latin1),
            _ => return Ok(None),
        },
        Err(FirstPass::Refused) => return Ok(None),
    };
    let (layers, collection_srs) = scans;
    let mut plans = Vec::with_capacity(layers.len());
    for (scan, warning) in layers {
        let name = scan.name.clone();
        warnings.extend(warning);
        // The scan keeps no schema model (it borrows the schema only while the first pass
        // runs), so the layer's model is compiled again here, once per layer.
        let model = match layer_model(xsd.as_ref(), &name, options) {
            Ok((model, _)) => model,
            Err(_) => return Ok(None),
        };
        let Ok(mut plan) = scan.finish(model.as_ref(), collection_srs.as_deref(), options, |w| warnings.push(w)) else { return Ok(None) };
        // A three-dimensional layer checks its coordinates before reading any feature; a
        // geometry naming another CRS or axis convention is refused: both read whole.
        if plan.dimension == 3 || plan.reference_names.len() > MAX_REFERENCE_NAMES {
            return Ok(None);
        }
        for name in plan.reference_names.clone() {
            if plan.check_reference_name(&name).is_err() {
                return Ok(None);
            }
        }
        plan.warn_file_order(|w| warnings.push(w));
        plans.push(plan);
    }
    for warning in warnings {
        crate::warnings::warn(warning);
    }
    let mut streams = Vec::with_capacity(plans.len());
    for plan in plans {
        plan.declare_list_types();
        let wide_fields = plan.wide_fields().map(str::to_owned).collect();
        let source = Source { path: path.into(), start, encoding, version: file_version };
        streams.push(GmlLayerStream { layer: plan.layer.clone(), wide_fields, features: GmlFeatures::new(source, plan)? });
    }
    Ok(Some(streams))
}

/// A local GML file, and how its text is read.
#[derive(Debug, Clone)]
struct Source {
    path: String,
    start: u64,
    encoding: Encoding,
    /// The file's length and modification time when it was opened: every pass reads the same.
    version: Version,
}

/// A file's length and modification time.
type Version = (u64, Option<std::time::SystemTime>);

/// The refusal of a feature larger than [`MAX_FEATURE_BYTES`].
fn feature_too_large() -> Error {
    Error::ResourceLimit(format!("GML: a feature exceeds {MAX_FEATURE_BYTES} bytes"))
}

/// The refusal of a document written to after its first pass.
fn changed() -> Error {
    Error::InvalidData("GML: the document changed while it was read".into())
}

/// The [`Version`] of an open file.
fn version(file: &File) -> Result<Version> {
    let metadata = file.metadata()?;
    Ok((metadata.len(), metadata.modified().ok()))
}

/// What the decoding of a feature's attributes takes from its element, owned: its identifier and
/// scalar properties (`None` for a nil element), and for a first pass the `srsName` its geometry
/// declares first and those its geometry's elements declare.
struct Owned {
    name: String,
    id: Option<String>,
    values: Vec<(String, Option<String>)>,
    srs_name: Option<String>,
    reference_names: Vec<String>,
}

impl Owned {
    /// The parts of a feature, keeping the CRS names when `references`.
    fn of(element: &Element, frame: &Frame, references: bool) -> Result<Self> {
        let raw = Raw::of(FeatureRef { element, parent: &frame.member, root: &frame.root }, None)?;
        let mut reference_names = Vec::new();
        if references && let Some(geometry) = raw.geometry {
            super::reference_names(geometry, &mut reference_names);
        }
        Ok(Self {
            name: element.name.clone(),
            id: raw.id.map(str::to_owned),
            values: raw
                .values
                .iter()
                .map(|(key, sub)| {
                    let text = match sub {
                        Sub::Nil => None,
                        Sub::Text(text) => Some((*text).to_owned()),
                    };
                    ((*key).to_owned(), text)
                })
                .collect(),
            srs_name: if references { raw.geometry.and_then(super::srs_name_of).map(str::to_owned) } else { None },
            reference_names,
        })
    }

    fn values(&self) -> Vec<(&str, Sub<'_>)> {
        self.values.iter().map(|(key, text)| (key.as_str(), text.as_deref().map_or(Sub::Nil, Sub::Text))).collect()
    }

    /// The feature's parts, as its attributes are decoded (its geometry aside).
    fn raw(&self) -> Raw<'_> {
        Raw { id: self.id.as_deref(), geometry: None, values: self.values() }
    }
}

/// The features of a layer of a GML document, decoded one at a time.
pub(crate) struct GmlFeatures {
    source: Source,
    /// The walker, opened at the first batch: a layer that is not read opens no file.
    walker: Option<Walker>,
    plan: LayerPlan,
    reading: Option<super::lists::Inference>,
    /// The features decoded, and those cut out of the document.
    fid: usize,
    cut: usize,
    /// The next batch, cut out while the last was decoded.
    ahead: Option<Result<Batch>>,
    /// Whether a batch failed: the stream reads no further.
    failed: bool,
}

impl GmlFeatures {
    fn new(source: Source, plan: LayerPlan) -> Result<Self> {
        Ok(Self { source, walker: None, reading: plan.reading(), plan, fid: 0, cut: 0, ahead: None, failed: false })
    }

    /// The features of the layer from the first, read again without a first pass.
    pub(crate) fn reopen(&self) -> Result<Self> {
        Self::new(self.source.clone(), self.plan.clone())
    }

    /// The next features of the layer, in order: at most `max`, and those of about `bytes` of the
    /// document at most (at least one); none after the last. Their elements are built and their
    /// geometries decoded in parallel, their attributes in turn, as GDAL's inference reads them;
    /// the next batch is cut out of the document meanwhile, with the same `max` and `bytes`: a
    /// call that changes them takes effect from the batch after the one it returns.
    pub(crate) fn next_features(&mut self, max: usize, bytes: u64) -> Result<Vec<Feature>> {
        // After an error the stream does not go on: what follows would skip features.
        if self.failed {
            return Err(Error::InvalidData("GML: the stream stopped at an earlier error".into()));
        }
        let features = self.next_batch(max, bytes);
        self.failed = features.is_err();
        features
    }

    fn next_batch(&mut self, max: usize, bytes: u64) -> Result<Vec<Feature>> {
        let count = self.plan.count;
        let walker = match &mut self.walker {
            Some(walker) => walker,
            None => self.walker.insert(Walker::open(&self.source, Some(self.plan.layer.name.clone()))?),
        };
        let frames = match self.ahead.take() {
            Some(frames) => frames?,
            None => walker.frames(&mut self.cut, count, max, bytes)?,
        };
        // Each batch is read from the file as the first pass read it: a file written since (its
        // length or modification time changed) is not decoded with a plan learnt from another.
        if version(&File::open(&self.source.path)?)? != self.source.version {
            return Err(changed());
        }
        let (plan, cut) = (&self.plan, &mut self.cut);
        let (built, ahead) = overlap(
            || {
                crate::par::map_range(frames.len(), |i| {
                    let element = xml::parse(frames.text(i))?;
                    let geometry = first_geometry(&element).and_then(|node| plan.decode_geometry(node));
                    let owned = Owned::of(&element, &frames.frames[i], false)?;
                    let prepared = plan.prepare_attributes(&owned.raw());
                    Ok::<_, Error>((owned, geometry, prepared))
                })
            },
            || (*cut < count).then(|| walker.frames(cut, count, max, bytes)),
        );
        self.ahead = ahead;
        let mut features = Vec::with_capacity(frames.len());
        for built in built {
            let (owned, geometry, prepared) = built?;
            let attributes = self.plan.finish_attributes(&mut self.reading, self.fid, &owned.raw(), prepared)?;
            features.push(Feature { fid: self.fid as u64, geometry, attributes });
            self.fid += 1;
        }
        Ok(features)
    }
}

/// Runs `a`, and `b` on a thread of its own meanwhile (in turn without threads). The thread is
/// counted as a scoped worker of [`crate::par`] until it has joined, so that a `fork()` waits for
/// it (it holds no lock, and cuts one batch); while a fork is in progress, `b` runs after `a` on
/// the calling thread instead.
fn overlap<A, B: Send>(a: impl FnOnce() -> A, b: impl FnOnce() -> B + Send) -> (A, B) {
    #[cfg(not(target_family = "wasm"))]
    if let Some(_running) = crate::par::count_scoped_workers() {
        return std::thread::scope(|scope| {
            let other = scope.spawn(b);
            let a = a();
            (a, other.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic)))
        });
    }
    let a = a();
    (a, b())
}

/// Why a first pass gave up.
enum FirstPass {
    /// The document is not UTF-8: it is read as Latin-1.
    NotUtf8,
    /// The document is read whole.
    Refused,
}

/// The layers' scans, with the warning each schema gave, and the collection's `srsName`.
type Scans = (Vec<(LayerScan, Option<String>)>, Option<String>);

/// Reads the document once, learning its layers: `None` when it has no feature collection.
fn first_pass(
    path: &str,
    start: u64,
    version: Version,
    encoding: Encoding,
    xsd: Option<&Element>,
    options: &GmlOpenOptions,
) -> std::result::Result<Option<Scans>, FirstPass> {
    let source = Source { path: path.into(), start, encoding, version };
    let mut walker = Walker::open(&source, None).map_err(|_| FirstPass::Refused)?;
    let mut layers: Vec<(LayerScan, Option<String>)> = Vec::new();
    let mut cut = 0;
    let mut next = walker.frames(&mut cut, usize::MAX, FIRST_PASS_BATCH, FIRST_PASS_BYTES);
    loop {
        let frames = match next {
            Ok(frames) => frames,
            Err(_) if walker.not_utf8() => return Err(FirstPass::NotUtf8),
            Err(_) => return Err(FirstPass::Refused),
        };
        if frames.is_empty() {
            break;
        }
        // The elements of a batch are built in parallel while the next is cut out, then learnt
        // from in order.
        let (owned, ahead) = overlap(
            || {
                crate::par::map_range(frames.len(), |i| {
                    shallow_element(frames.text(i)).and_then(|element| Owned::of(&element, &frames.frames[i], true))
                })
            },
            || walker.frames(&mut cut, usize::MAX, FIRST_PASS_BATCH, FIRST_PASS_BYTES),
        );
        next = ahead;
        for owned in owned {
            let owned = owned.map_err(|_| FirstPass::Refused)?;
            let i = match layers.iter().position(|(scan, _)| scan.name == owned.name) {
                Some(i) => i,
                None => {
                    let (model, warning) = layer_model(xsd, &owned.name, options).map_err(|_| FirstPass::Refused)?;
                    layers.push((LayerScan::new(&owned.name, model.as_ref(), false, options, true), warning));
                    layers.len() - 1
                }
            };
            layers[i].0.observe_values(&owned.values(), owned.srs_name.as_deref(), &owned.reference_names);
        }
    }
    if walker.not_utf8() {
        return Err(FirstPass::NotUtf8);
    }
    if layers.is_empty() {
        return Ok(None);
    }
    let collection_srs = envelope_srs_name(walker.bounded_by.as_ref()).map(str::to_owned);
    Ok(Some((layers, collection_srs)))
}

/// Where the text of a local file starts (after a UTF-8 byte order mark), or `None` when it is
/// not read as a stream: a path that is not a regular file (a FIFO), a UTF-16 document, a start
/// that is not XML, or a root the probe does not show to be other than a CityGML model.
fn text_start(path: &str) -> Result<Option<u64>> {
    // A document is opened again for each pass: one that is not a regular file (a FIFO, which
    // opening would also wait on) is read whole, once.
    if !std::fs::metadata(path)?.is_file() {
        return Ok(None);
    }
    let mut file = File::open(path)?;
    let mut prefix = Vec::new();
    file.by_ref().take(crate::inspection::IDENTIFICATION_HEADER_BYTES as u64).read_to_end(&mut prefix)?;
    let start = if prefix.starts_with(b"\xEF\xBB\xBF") { 3 } else { 0 };
    let text = &prefix[start..];
    if text.starts_with(b"\xff\xfe") || text.starts_with(b"\xfe\xff") || !super::super::citygml::is_xml_prefix(&prefix) {
        return Ok(None);
    }
    // The root must show it is not a city model, as the whole reading's probe tells.
    Ok((super::super::citygml::root_probe(&prefix) == Some(false)).then_some(start as u64))
}

/// What a member of the collection holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Member {
    /// No feature: another child of the root, or a member whose feature was read.
    None,
    /// One feature (`featureMember`, `member`): its first child.
    One,
    /// Any number of features (`featureMembers`).
    Many,
}

/// What the walker is cutting out of the document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cut {
    Feature,
    BoundedBy,
}

/// A feature cut out of the document: where its text is in its batch's, and the member and
/// root holding it.
struct Frame {
    start: usize,
    end: usize,
    member: Arc<Element>,
    root: Arc<Element>,
}

/// The features cut out of the document at once, their texts one after another.
#[derive(Default)]
struct Batch {
    text: String,
    frames: Vec<Frame>,
}

impl Batch {
    fn len(&self) -> usize {
        self.frames.len()
    }

    fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    /// The text of feature `i`.
    fn text(&self, i: usize) -> &str {
        &self.text[self.frames[i].start..self.frames[i].end]
    }
}

/// A pull reading of a GML collection that cuts out the text of one feature at a time (its
/// elements are then built as [`xml::parse`] builds them in the whole document), and keeps the
/// root, the member open and the collection's `boundedBy`.
struct Walker {
    /// The reader of the document: started again after each feature, whose elements it does not
    /// read (see [`Tee::cut_element`]).
    reader: Option<Reader<Tee>>,
    buf: Vec<u8>,
    /// The elements open, the root included.
    depth: usize,
    /// The root, without its children.
    root: Arc<Element>,
    /// The member open, without its children.
    member: Arc<Element>,
    kind: Member,
    /// The root's first `boundedBy`.
    bounded_by: Option<Element>,
    seen_bounded_by: bool,
    /// What is being cut out, the depth of its element and where its text starts.
    cutting: Option<(Cut, usize, usize)>,
    /// Only the features of this local name are cut out.
    only: Option<String>,
    /// Whether the root has closed: what follows is not part of the collection.
    ended: bool,
    /// Whether reading failed: the walker reads no further.
    failed: bool,
}

impl Walker {
    fn open(source: &Source, only: Option<String>) -> Result<Self> {
        let mut file = File::open(&source.path)?;
        // The layers were learnt from the file as the first pass read it.
        if version(&file)? != source.version {
            return Err(changed());
        }
        file.seek(SeekFrom::Start(source.start))?;
        let decoded = Decoded {
            inner: file,
            encoding: source.encoding,
            carry: Vec::new(),
            not_utf8: false,
            raw: Vec::new(),
            pending: Vec::new(),
            pos: 0,
        };
        let tee = Tee { inner: BufReader::with_capacity(1 << 16, decoded), out: Vec::new(), cutting: false, consumed: 0 };
        Ok(Self {
            reader: Some(xml_reader(tee)),
            buf: Vec::new(),
            depth: 0,
            root: Arc::default(),
            member: Arc::default(),
            kind: Member::None,
            bounded_by: None,
            seen_bounded_by: false,
            cutting: None,
            only,
            ended: false,
            failed: false,
        })
    }

    /// Whether reading stopped at bytes that are not UTF-8.
    fn not_utf8(&self) -> bool {
        self.tee_ref().inner.get_ref().not_utf8
    }

    fn reader(&mut self) -> &mut Reader<Tee> {
        self.reader.as_mut().expect("the walker's reader is put back after each feature")
    }

    fn tee(&mut self) -> &mut Tee {
        self.reader().get_mut()
    }

    fn tee_ref(&self) -> &Tee {
        self.reader.as_ref().expect("the walker's reader is put back after each feature").get_ref()
    }

    /// The bytes of the document read so far.
    fn position(&self) -> u64 {
        self.tee_ref().consumed
    }

    /// Whether a feature of this qualified name is cut out.
    fn wanted(&self, qname: &str) -> bool {
        self.only.as_deref().is_none_or(|only| xml::local_name(qname) == only)
    }

    /// Starts cutting out the element whose start tag (`<`, `content`, `>`) was just read.
    fn start_cut(&mut self, cut: Cut, content: &str) {
        let tee = self.tee();
        let start = tee.out.len();
        tee.out.push(b'<');
        tee.out.extend_from_slice(content.as_bytes());
        tee.out.push(b'>');
        tee.cutting = true;
        self.cutting = Some((cut, self.depth, start));
    }

    /// Ends the cut: a feature, or `None` once the collection's `boundedBy` is kept.
    fn end_cut(&mut self) -> Result<Option<Frame>> {
        let Some((cut, _, start)) = self.cutting.take() else { return Ok(None) };
        let tee = self.reader.as_mut().expect("the walker's reader is put back after each feature").get_mut();
        tee.cutting = false;
        match cut {
            Cut::Feature => Ok(Some(Frame { start, end: tee.out.len(), member: self.member.clone(), root: self.root.clone() })),
            Cut::BoundedBy => {
                let text =
                    std::str::from_utf8(&tee.out[start..]).map_err(|_| Error::InvalidData("XML: the document is not UTF-8".into()))?;
                self.bounded_by = Some(xml::parse(text)?);
                tee.out.truncate(start);
                Ok(None)
            }
        }
    }

    /// Cuts out the rest of the feature whose start tag was just read, without reading its
    /// elements.
    fn cut_feature(&mut self) -> Result<Frame> {
        let reader = self.reader.take().expect("the walker's reader is put back after each feature");
        let mut tee = reader.into_inner();
        let feature = self.cutting.map_or(tee.out.len(), |(_, _, start)| start);
        let closed = tee.cut_element(self.depth, feature);
        // A reader started again: the feature's start tag, which it read, is left behind.
        self.reader = Some(xml_reader(tee));
        if closed? {
            self.depth -= 1;
        } else {
            // As `xml::parse` closes the elements a truncated document leaves open.
            self.ended = true;
        }
        Ok(self.end_cut()?.expect("a feature is being cut"))
    }

    /// The next features, in document order: at most `max`, of about `bytes` of the document at
    /// most (at least one), and `count` in all, counted in `cut`; none at the end of the
    /// collection.
    fn frames(&mut self, cut: &mut usize, count: usize, max: usize, bytes: u64) -> Result<Batch> {
        // A walker that failed is left where it stopped, possibly in a feature: it does not go on.
        if self.failed {
            return Err(Error::InvalidData("GML: the stream stopped at an earlier error".into()));
        }
        let batch = self.frames_from(cut, count, max, bytes);
        self.failed = batch.is_err();
        batch
    }

    fn frames_from(&mut self, cut: &mut usize, count: usize, max: usize, bytes: u64) -> Result<Batch> {
        let start = self.position();
        let mut frames = Vec::new();
        self.tee().out.clear();
        while *cut < count && frames.len() < max.max(1) && (frames.is_empty() || self.position() - start < bytes) {
            match self.next_frame()? {
                Some(frame) => frames.push(frame),
                // A layer's stream knows how many features it has.
                None if count != usize::MAX => return Err(Error::InvalidData("GML: the document changed while it was read".into())),
                None => break,
            }
            *cut += 1;
        }
        let out = std::mem::take(&mut self.tee().out);
        let text = String::from_utf8(out).map_err(|_| Error::InvalidData("XML: the document is not UTF-8".into()))?;
        Ok(Batch { text, frames })
    }

    /// The text of the next feature, in document order, or `None` at the end of the collection
    /// (of the document in a first pass, which reads it all).
    fn next_frame(&mut self) -> Result<Option<Frame>> {
        let mut buf = std::mem::take(&mut self.buf);
        let next = self.next_in(&mut buf);
        self.buf = buf;
        next
    }

    fn next_in(&mut self, buf: &mut Vec<u8>) -> Result<Option<Frame>> {
        let err = |e: &dyn std::fmt::Display| Error::InvalidData(format!("XML: {e}"));
        loop {
            if self.ended && self.only.is_some() {
                return Ok(None);
            }
            buf.clear();
            let event = self
                .reader
                .as_mut()
                .expect("the walker's reader is put back after each feature")
                .read_event_into(buf)
                .map_err(|e| err(&e))?;
            if matches!(&event, Event::Start(_) | Event::Empty(_)) && self.depth + 1 > MAX_DEPTH {
                return Err(Error::ResourceLimit(format!("XML: nesting exceeds {MAX_DEPTH} element levels")));
            }
            match event {
                Event::Start(e) => {
                    self.depth += 1;
                    if self.ended || self.cutting.is_some() {
                        continue;
                    }
                    let name = e.name();
                    let qname: &str = name.as_ref();
                    match self.depth {
                        1 => self.root = Arc::new(xml::element(&e, false)?),
                        2 => {
                            self.kind = Member::None;
                            match xml::local_name(qname) {
                                "featureMember" | "member" => {
                                    self.member = Arc::new(xml::element(&e, false)?);
                                    self.kind = Member::One;
                                }
                                "featureMembers" => {
                                    self.member = Arc::new(xml::element(&e, false)?);
                                    self.kind = Member::Many;
                                }
                                "boundedBy" if !self.seen_bounded_by => {
                                    self.seen_bounded_by = true;
                                    self.start_cut(Cut::BoundedBy, &e);
                                }
                                _ => {}
                            }
                        }
                        3 => {
                            if !(self.takes_feature() && self.wanted(qname)) {
                                continue;
                            }
                            self.start_cut(Cut::Feature, &e);
                            return self.cut_feature().map(Some);
                        }
                        _ => {}
                    }
                }
                Event::Empty(e) => {
                    if self.ended || self.cutting.is_some() {
                        continue;
                    }
                    let name = e.name();
                    let qname: &str = name.as_ref();
                    match self.depth {
                        // An empty root holds no features.
                        0 => {
                            self.root = Arc::new(xml::element(&e, false)?);
                            self.ended = true;
                        }
                        1 if xml::local_name(qname) == "boundedBy" && !self.seen_bounded_by => {
                            self.seen_bounded_by = true;
                            self.bounded_by = Some(xml::element(&e, false)?);
                        }
                        2 => {
                            if !(self.takes_feature() && self.wanted(qname)) {
                                continue;
                            }
                            let out = &mut self.tee().out;
                            let start = out.len();
                            out.push(b'<');
                            out.extend_from_slice(e.as_bytes());
                            out.extend_from_slice(b"/>");
                            let end = out.len();
                            if end - start > MAX_FEATURE_BYTES {
                                return Err(feature_too_large());
                            }
                            return Ok(Some(Frame { start, end, member: self.member.clone(), root: self.root.clone() }));
                        }
                        _ => {}
                    }
                }
                Event::End(e) => {
                    if self.depth == 0 {
                        // As the whole reading refuses it.
                        return Err(err(&format_args!("close tag `</{}>` does not match any open tag", &*e)));
                    }
                    self.depth -= 1;
                    if self.ended {
                        continue;
                    }
                    if let Some((_, depth, _)) = self.cutting {
                        if self.depth < depth
                            && let Some(frame) = self.end_cut()?
                        {
                            return Ok(Some(frame));
                        }
                        continue;
                    }
                    match self.depth {
                        0 => self.ended = true,
                        1 => self.kind = Member::None,
                        _ => {}
                    }
                }
                Event::Eof => {
                    // As `xml::parse` closes the elements a truncated document leaves open.
                    self.ended = true;
                    return self.end_cut();
                }
                _ => {}
            }
        }
    }

    /// Whether the member open takes the element that opens now as a feature: the first of a
    /// `featureMember` or `member`, every one of a `featureMembers`.
    fn takes_feature(&mut self) -> bool {
        match self.kind {
            Member::One => {
                self.kind = Member::None;
                true
            }
            Member::Many => true,
            Member::None => false,
        }
    }
}

/// The element of a feature's text for a first pass, as [`xml::parse`] builds it, but for the
/// parts of the properties' children (a geometry's rings and coordinates): of those, only the
/// `srsName` values, in document order, each held by a nameless child of the property's child
/// (what [`super::srs_name_of`] and [`super::reference_names`] find).
fn shallow_element(text: &str) -> Result<Element> {
    let err = |e: &dyn std::fmt::Display| Error::InvalidData(format!("XML: {e}"));
    let mut reader = Reader::from_str(text);
    reader.config_mut().check_end_names = false;
    let mut stack: Vec<Element> = Vec::new();
    let mut root = None;
    let mut skipped = 0usize;
    let close = |stack: &mut Vec<Element>, root: &mut Option<Element>| {
        if let Some(element) = stack.pop() {
            match stack.last_mut() {
                Some(parent) => parent.children.push(element),
                None => *root = root.take().or(Some(element)),
            }
        }
    };
    loop {
        let event = reader.read_event().map_err(|e| err(&e))?;
        match &event {
            Event::Start(e) | Event::Empty(e) if root.is_none() && (skipped > 0 || stack.len() >= 3) => {
                if matches!(event, Event::Start(_)) {
                    skipped += 1;
                }
                if e.attributes().any(|a| a.is_ok_and(|a| AsRef::<str>::as_ref(&a.key).ends_with("srsName")))
                    && let (Some(name), Some(geometry)) = (xml::element(e, false)?.attr("srsName").map(str::to_owned), stack.get_mut(2))
                {
                    geometry.children.push(Element { attrs: vec![("srsName".into(), name)], ..Default::default() });
                }
            }
            Event::Start(e) if root.is_none() => stack.push(xml::element(e, false)?),
            Event::Empty(e) if root.is_none() => {
                let element = xml::element(e, false)?;
                match stack.last_mut() {
                    Some(parent) => parent.children.push(element),
                    None => root = Some(element),
                }
            }
            Event::End(_) if skipped > 0 => skipped -= 1,
            Event::End(_) => close(&mut stack, &mut root),
            Event::Text(_) | Event::CData(_) | Event::GeneralRef(_) if skipped == 0 && stack.len() <= 2 => {
                if let Some(top) = stack.last_mut() {
                    xml::append_text(&mut top.text, &event, false)?;
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    while !stack.is_empty() {
        close(&mut stack, &mut root);
    }
    root.ok_or_else(|| Error::InvalidData("XML: no root element".into()))
}

/// A reader of a document as `xml::parse` reads it: closing tags are not matched to their
/// opening tags. Started again after each feature, it does not know the elements open: the
/// walker refuses a closing tag that closes none.
fn xml_reader(tee: Tee) -> Reader<Tee> {
    let mut reader = Reader::from_reader(tee);
    reader.config_mut().check_end_names = false;
    reader.config_mut().allow_unmatched_ends = true;
    reader
}

/// The document read through a buffer, its bytes copied to `out` while a feature is cut.
struct Tee {
    inner: BufReader<Decoded>,
    out: Vec<u8>,
    cutting: bool,
    /// The bytes read.
    consumed: u64,
}

impl Tee {
    /// Copies to `out` the rest of the element whose start tag was just read, at `depth` in the
    /// document, through its end tag: `false` when the document ends first. Its markup is
    /// delimited as `quick_xml` delimits it (the cut is read again as XML), without building
    /// events: comments, CDATA sections and processing instructions are skipped, quotes are
    /// matched in tags, and any closing tag closes the innermost element. The element, from
    /// `feature` (where its start tag was copied), may not exceed [`MAX_FEATURE_BYTES`].
    fn cut_element(&mut self, depth: usize, feature: usize) -> Result<bool> {
        let start = self.out.len();
        let mut scan = Scan { at: start, open: 1, depth, resume: None };
        // Text is copied in steps that grow, so that little is copied beyond the end tag.
        let mut step = 512;
        loop {
            let chunk = match self.inner.fill_buf() {
                Ok(chunk) => chunk,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e.into()),
            };
            if chunk.is_empty() {
                return if scan.at == self.out.len() {
                    Ok(false)
                } else {
                    Err(Error::InvalidData("XML: the document ends in markup".into()))
                };
            }
            let before = self.out.len();
            // A feature is held whole: one larger than a whole document may be is refused.
            if before - feature > MAX_FEATURE_BYTES {
                return Err(feature_too_large());
            }
            let n = chunk.len().min(step);
            step = step.saturating_mul(2);
            self.out.extend_from_slice(&chunk[..n]);
            let end = scan.feed(&self.out)?;
            let used = end.map_or(n, |end| end - before);
            self.inner.consume(used);
            self.consumed += used as u64;
            if let Some(end) = end {
                self.out.truncate(end);
                if end - feature > MAX_FEATURE_BYTES {
                    return Err(feature_too_large());
                }
                return Ok(true);
            }
        }
    }
}

/// Where the cut of an element stands: the markup in `text` from `at` on is not yet read,
/// `open` of its elements are open, and it is at `depth` in the document.
struct Scan {
    at: usize,
    open: usize,
    depth: usize,
    /// For markup at `at` that the text read so far does not end: where the search for its end
    /// goes on, and the quote a tag has open there, so that no byte is searched twice.
    resume: Option<(usize, Option<u8>)>,
}

impl Scan {
    /// Reads `text` on: where the element ends (after its end tag), or `None` when more text is
    /// needed (`at` is then where the next markup starts, or the end).
    fn feed(&mut self, text: &[u8]) -> Result<Option<usize>> {
        let ill = |what: &str| Error::InvalidData(format!("XML: {what}"));
        loop {
            let Some(lt) = memchr::memchr(b'<', &text[self.at..]) else {
                self.at = text.len();
                return Ok(None);
            };
            let i = self.at + lt;
            self.at = i;
            let Some(&kind) = text.get(i + 1) else { return Ok(None) };
            let (from, quote) = self.resume.take().unwrap_or((i + 1, None));
            let end = match kind {
                b'!' => {
                    let Some(&bang) = text.get(i + 2) else { return Ok(None) };
                    let close: &[u8] = match bang {
                        b'-' => b"--",
                        b'[' => b"]]",
                        _ => return Err(ill("unsupported markup in a feature")),
                    };
                    // As `quick_xml` ends them: at the first `>` after `--` (`]]`), at least
                    // `<!---->` long for a comment.
                    let from = from.max(i + 2);
                    let found = memchr::memchr_iter(b'>', &text[from..])
                        .map(|j| from + j)
                        .find(|&j| j >= i + 4 && &text[j - 2..j] == close && (bang == b'[' || j - i > 5));
                    let Some(j) = found else {
                        self.resume = Some((text.len(), None));
                        return Ok(None);
                    };
                    let prefix: &[u8] = if bang == b'-' { b"<!--" } else { b"<![CDATA[" };
                    if !text[i..=j].starts_with(prefix) {
                        return Err(ill("unsupported markup in a feature"));
                    }
                    j
                }
                b'?' => {
                    let from = from.max(i + 2);
                    let found = memchr::memchr_iter(b'>', &text[from..]).map(|j| from + j).find(|&j| text[j - 1] == b'?');
                    let Some(j) = found else {
                        self.resume = Some((text.len(), None));
                        return Ok(None);
                    };
                    j
                }
                _ => {
                    // A tag, its quoted values skipped.
                    let mut quote = quote;
                    let mut found = None;
                    for j in memchr::memchr3_iter(b'>', b'\'', b'"', &text[from..]).map(|j| from + j) {
                        match (quote, text[j]) {
                            (None, b'>') => {
                                found = Some(j);
                                break;
                            }
                            (None, q) => quote = Some(q),
                            (Some(q), c) if q == c => quote = None,
                            _ => {}
                        }
                    }
                    let Some(j) = found else {
                        self.resume = Some((text.len(), quote));
                        return Ok(None);
                    };
                    if kind == b'/' {
                        self.open -= 1;
                        if self.open == 0 {
                            return Ok(Some(j + 1));
                        }
                    } else {
                        if self.depth + self.open > MAX_DEPTH {
                            return Err(Error::ResourceLimit(format!("XML: nesting exceeds {MAX_DEPTH} element levels")));
                        }
                        if text[j - 1] != b'/' {
                            self.open += 1;
                        }
                    }
                    j
                }
            };
            self.at = end + 1;
        }
    }
}

impl Read for Tee {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        if self.cutting {
            self.out.extend_from_slice(&buf[..n]);
        }
        self.consumed += n as u64;
        Ok(n)
    }
}

impl BufRead for Tee {
    fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
        self.inner.fill_buf()
    }

    fn consume(&mut self, n: usize) {
        if self.cutting {
            self.out.extend_from_slice(&self.inner.buffer()[..n]);
        }
        self.consumed += n as u64;
        self.inner.consume(n);
    }
}

/// The text of a file, from where its text starts: its UTF-8 bytes, checked, or its Latin-1
/// bytes as UTF-8.
struct Decoded {
    inner: File,
    encoding: Encoding,
    /// The start of a UTF-8 sequence a read cut.
    carry: Vec<u8>,
    /// Whether the bytes are not UTF-8.
    not_utf8: bool,
    /// Latin-1: the bytes read and the text they make, given from `pos`.
    raw: Vec<u8>,
    pending: Vec<u8>,
    pos: usize,
}

impl Decoded {
    fn invalid(&mut self) -> std::io::Error {
        self.not_utf8 = true;
        std::io::Error::new(std::io::ErrorKind::InvalidData, "the document is not UTF-8")
    }

    /// Checks that `data`, following what was read, is UTF-8.
    fn check(&mut self, mut data: &[u8]) -> std::io::Result<()> {
        if let Some(&lead) = self.carry.first() {
            let width = match lead {
                0xC0..=0xDF => 2,
                0xE0..=0xEF => 3,
                _ => 4,
            };
            let take = (width - self.carry.len()).min(data.len());
            self.carry.extend_from_slice(&data[..take]);
            data = &data[take..];
            if self.carry.len() < width {
                return Ok(());
            }
            if std::str::from_utf8(&self.carry).is_err() {
                return Err(self.invalid());
            }
            self.carry.clear();
        }
        match std::str::from_utf8(data) {
            Ok(_) => Ok(()),
            Err(e) if e.error_len().is_none() => {
                self.carry.extend_from_slice(&data[e.valid_up_to()..]);
                Ok(())
            }
            Err(_) => Err(self.invalid()),
        }
    }
}

impl Read for Decoded {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.encoding == Encoding::Utf8 {
            let n = self.inner.read(buf)?;
            if n == 0 && !self.carry.is_empty() {
                return Err(self.invalid());
            }
            self.check(&buf[..n])?;
            return Ok(n);
        }
        if self.pos == self.pending.len() {
            self.raw.resize(1 << 16, 0);
            let n = self.inner.read(&mut self.raw)?;
            self.pending.clear();
            self.pos = 0;
            for &b in &self.raw[..n] {
                if b < 0x80 {
                    self.pending.push(b);
                } else {
                    self.pending.extend_from_slice(&[0xC0 | (b >> 6), 0x80 | (b & 0x3F)]);
                }
            }
        }
        let n = buf.len().min(self.pending.len() - self.pos);
        buf[..n].copy_from_slice(&self.pending[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::super::{GmlFieldTypes, GmlSwapCoordinates, parse_path_bytes};
    use super::*;

    fn data(path: &str) -> String {
        format!("{}/tests/data/{path}", env!("CARGO_MANIFEST_DIR"))
    }

    /// The layers, as text that tells every difference (their schemas' name index aside).
    fn shown(layers: &[Layer]) -> String {
        layers
            .iter()
            .map(|l| format!("{} {:?} {:?} {:?} {:?} {:?}\n", l.name, l.geom_type, l.crs, l.schema.fields(), l.extent, l.features))
            .collect()
    }

    /// The OGR types declared for list fields, by layer.
    type ListTypes = Vec<(String, Vec<(String, crate::ops::vector_schema::OgrType)>)>;

    /// The layers of a file read whole, with their list types.
    fn whole(path: &str, options: &GmlOpenOptions) -> (String, ListTypes) {
        let (layers, lists) =
            super::super::super::geojson::with_list_types(|| parse_path_bytes(&std::fs::read(path).unwrap(), path, options));
        (shown(&layers.unwrap()), lists)
    }

    /// The layers of a file read as streams, with their list types and wide fields; `None` when
    /// the file is read whole.
    fn streamed(path: &str, options: &GmlOpenOptions) -> Option<(String, ListTypes, Vec<Vec<String>>)> {
        let (streams, lists) = super::super::super::geojson::with_list_types(|| open(path, options).unwrap());
        let mut layers = Vec::new();
        let mut wide = Vec::new();
        for mut stream in streams? {
            let mut layer = stream.layer;
            // Small batches, to cross batch boundaries.
            loop {
                let features = stream.features.next_features(2, 1).unwrap();
                if features.is_empty() {
                    break;
                }
                layer.features.extend(features);
            }
            wide.push(stream.wide_fields);
            layers.push(layer);
        }
        Some((shown(&layers), lists, wide))
    }

    fn assert_same(path: &str, options: &GmlOpenOptions) -> Vec<Vec<String>> {
        let _ = crate::warnings::take();
        let (layers, lists) = whole(path, options);
        let warnings = crate::warnings::take();
        let (streamed, streamed_lists, wide) = streamed(path, options).unwrap_or_else(|| panic!("{path} is read whole"));
        assert_eq!(streamed, layers, "{path} {options:?}");
        assert_eq!(streamed_lists, lists, "{path} {options:?}");
        assert_eq!(crate::warnings::take(), warnings, "{path} {options:?}");
        wide
    }

    fn option_variants() -> Vec<GmlOpenOptions> {
        let mut variants = vec![GmlOpenOptions::default()];
        for swap in [GmlSwapCoordinates::Yes, GmlSwapCoordinates::No] {
            variants.push(GmlOpenOptions { swap_coordinates: swap, ..Default::default() });
        }
        variants.push(GmlOpenOptions { invert_axis_order_if_lat_long: false, ..Default::default() });
        variants.push(GmlOpenOptions { field_types: GmlFieldTypes::AlwaysString, ..Default::default() });
        variants
    }

    #[test]
    fn streamed_fixtures_match_whole_documents() {
        let mut files = Vec::new();
        for dir in ["gml_lists", "gml_options"] {
            for entry in std::fs::read_dir(data(dir)).unwrap() {
                let path = entry.unwrap().path();
                if path.extension().is_some_and(|e| e == "gml") {
                    files.push(path.to_str().unwrap().to_string());
                }
            }
        }
        files.sort();
        assert!(files.len() >= 7);
        for file in &files {
            for options in option_variants() {
                assert_same(file, &options);
            }
        }
        // The XSD option types fields the document's values would not.
        let xsd = data("gml_options/dzialka_schema.xsd");
        for file in ["gml_options/parcels_urn.gml", "gml_options/parcels_short.gml"] {
            for field_types in [GmlFieldTypes::Auto, GmlFieldTypes::AlwaysString] {
                assert_same(&data(file), &GmlOpenOptions { xsd: Some(xsd.clone()), field_types, ..Default::default() });
            }
        }
    }

    const NS: &str = r#"xmlns:wfs="http://www.opengis.net/wfs/2.0" xmlns:gml="http://www.opengis.net/gml/3.2" xmlns:t="urn:t""#;

    fn polygon(srs: &str, x: f64) -> String {
        format!(
            r#"<gml:Polygon{srs}><gml:exterior><gml:LinearRing><gml:posList>{y0} {x} {y0} {x1} {y1} {x1} {y0} {x}</gml:posList></gml:LinearRing></gml:exterior></gml:Polygon>"#,
            y0 = 500000.0 + x,
            y1 = 500010.0 + x,
            x1 = x + 10.0,
        )
    }

    fn write(dir: &tempfile::TempDir, name: &str, text: &[u8]) -> String {
        let path = dir.path().join(name);
        std::fs::write(&path, text).unwrap();
        path.to_str().unwrap().to_string()
    }

    #[test]
    fn streamed_documents_match_whole_documents() {
        let dir = tempfile::tempdir().unwrap();
        let urn = r#" srsName="urn:ogc:def:crs:EPSG::2180""#;
        // Two feature types interleaved under featureMember, member and featureMembers, with
        // repeated (list) and nil properties, entities, CDATA, wide integers and leading zeros.
        let mixed = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<wfs:FeatureCollection {NS}>
  <wfs:boundedBy><gml:Envelope{urn}><gml:lowerCorner>0 0</gml:lowerCorner></gml:Envelope></wfs:boundedBy>
  <gml:featureMember><t:parcel gml:id="p.1"><t:id>0012</t:id><t:n>1</t:n><t:big>1</t:big><t:name>A &amp; B</t:name><t:geom>{p1}</t:geom></t:parcel><t:ignored/></gml:featureMember>
  <wfs:member><t:building gml:id="b.1"><t:tag>x</t:tag><t:tag>  y</t:tag><t:geom>{p2}</t:geom></t:building></wfs:member>
  <gml:featureMembers>
    <t:parcel gml:id="p.2"><t:id>13</t:id><t:n>2</t:n><t:big>5000000000</t:big><t:name><![CDATA[<c>]]></t:name><t:geom>{p3}</t:geom></t:parcel>
    <t:building gml:id="b.2"><t:tag xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xsi:nil="true"/><t:geom>{p4}</t:geom></t:building>
    <t:parcel gml:id="p.3"/>
  </gml:featureMembers>
  <wfs:member><t:parcel fid="p.4"><t:n>3</t:n><t:n>4</t:n><t:geom>{p5}</t:geom></t:parcel></wfs:member>
</wfs:FeatureCollection>"#,
            p1 = polygon("", 1.0),
            p2 = polygon(urn, 2.0),
            p3 = polygon("", 3.0),
            p4 = polygon(r#" srsName="http://www.opengis.net/def/crs/EPSG/0/2180""#, 4.0),
            p5 = polygon("", 5.0),
        );
        let path = write(&dir, "mixed.gml", mixed.as_bytes());
        for options in option_variants() {
            let wide = assert_same(&path, &options);
            if options.field_types == GmlFieldTypes::Auto {
                assert_eq!(wide, vec![vec!["big".to_string()], vec![]]);
            }
        }
        let (layers, _, _) = streamed(&path, &Default::default()).unwrap();
        assert!(layers.starts_with("parcel ") && layers.contains("\nbuilding "));

        // Latin-1 text, read as the whole document is.
        let mut latin1 = format!(r#"<wfs:FeatureCollection {NS}><wfs:member><t:a><t:name>caf"#).into_bytes();
        latin1.push(0xE9);
        latin1.extend(format!(r#"</t:name><t:g>{}</t:g></t:a></wfs:member></wfs:FeatureCollection>"#, polygon(urn, 1.0)).into_bytes());
        assert_same(&write(&dir, "latin1.gml", &latin1), &Default::default());
        // A byte order mark, and a truncated document whose last feature is kept as far as it goes.
        let truncated = format!("\u{feff}{}", &mixed[..mixed.find("<t:n>3</t:n>").unwrap() + 12]);
        assert_same(&write(&dir, "truncated.gml", truncated.as_bytes()), &Default::default());
        // A multi-byte character cut by the reader's buffer.
        let long = format!(
            r#"<wfs:FeatureCollection {NS}>{}</wfs:FeatureCollection>"#,
            (0..3000)
                .map(|i| format!("<wfs:member><t:a><t:name>é{i}ü€😀</t:name><t:g>{}</t:g></t:a></wfs:member>", polygon(urn, i as f64)))
                .collect::<String>()
        );
        assert_same(&write(&dir, "long.gml", long.as_bytes()), &Default::default());
        // Markup that holds what looks like tags, and features many buffers long, whose markup
        // the buffer cuts.
        let markup = format!(
            r#"<wfs:FeatureCollection {NS}>{}</wfs:FeatureCollection>"#,
            (0..400)
                .map(|i| format!(
                    r#"<wfs:member><t:a note='a > b' other="</t:a>"><!-- </t:a> --><!----><t:name><![CDATA[</t:a>]]>{i}</t:name><?pi </t:a> ?><t:x/><t:y></t:y><t:g>{}</t:g><t:pad>{}</t:pad></t:a ></wfs:member>"#,
                    polygon(urn, i as f64),
                    "p".repeat(i * 7)
                ))
                .collect::<String>()
        );
        for options in option_variants() {
            assert_same(&write(&dir, "markup.gml", markup.as_bytes()), &options);
        }
        // Markup many read buffers long (a CDATA section, a comment, a processing instruction and
        // a quoted value), each searched once.
        let long = "x>]-?".repeat(1 << 20);
        let big = format!(
            r#"<wfs:FeatureCollection {NS}><wfs:member><t:a note="{long}"><!--{long}--><?pi {long}?><t:name><![CDATA[{long}]]></t:name><t:g>{}</t:g></t:a></wfs:member></wfs:FeatureCollection>"#,
            polygon(urn, 1.0)
        );
        let started = std::time::Instant::now();
        assert_same(&write(&dir, "big.gml", big.as_bytes()), &Default::default());
        assert!(started.elapsed() < std::time::Duration::from_secs(60));
        let (layers, _, _) = streamed(&write(&dir, "markup.gml", markup.as_bytes()), &Default::default()).unwrap();
        assert!(layers.contains("</t:a>399"), "{}", &layers[..300]);
    }

    #[test]
    fn a_stream_that_failed_reads_no_further() {
        let dir = tempfile::tempdir().unwrap();
        let member = |i: usize| format!("<wfs:member><t:a><t:n>{i}</t:n><t:g>{}</t:g></t:a></wfs:member>", polygon("", i as f64));
        let document =
            |n: usize| format!(r#"<wfs:FeatureCollection {NS}>{}</wfs:FeatureCollection>"#, (0..n).map(member).collect::<String>());
        let path = write(&dir, "changed.gml", document(4).as_bytes());
        let mut streams = open(&path, &Default::default()).unwrap().unwrap();
        // The document loses a feature in a markup it cuts across, after its first pass.
        let mut changed = document(3);
        changed.truncate(changed.len() - 40);
        std::fs::write(&path, changed).unwrap();
        let features = &mut streams[0].features;
        assert!(features.next_features(10, 1 << 20).is_err());
        assert!(features.next_features(10, 1 << 20).is_err());
        // An edit that keeps the number of features is refused too.
        let path = write(&dir, "edited.gml", document(4).as_bytes());
        let mut streams = open(&path, &Default::default()).unwrap().unwrap();
        std::fs::write(&path, document(4).replace("<t:n>1</t:n>", "<t:n>x</t:n><t:m>1</t:m>")).unwrap();
        assert!(streams[0].features.next_features(10, 1 << 20).is_err());
        // An edit after a batch was read stops the next batch, though its frames were cut first.
        let path = write(&dir, "later.gml", document(4).as_bytes());
        let mut streams = open(&path, &Default::default()).unwrap().unwrap();
        let features = &mut streams[0].features;
        assert_eq!(features.next_features(1, 1 << 20).unwrap().len(), 1);
        std::fs::write(&path, document(4).replace("<t:n>2</t:n>", "<t:n>9</t:n>")).unwrap();
        let earlier = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1);
        std::fs::File::options().write(true).open(&path).unwrap().set_modified(earlier).unwrap();
        assert!(features.next_features(10, 1 << 20).is_err());
    }

    #[test]
    fn documents_the_stream_does_not_take_are_read_whole() {
        let dir = tempfile::tempdir().unwrap();
        let one = |srs: &str, g: &str| {
            format!(
                r#"<wfs:FeatureCollection {NS}><wfs:member><t:a><t:g>{}</t:g></t:a></wfs:member><wfs:member><t:a><t:g>{g}</t:g></t:a></wfs:member></wfs:FeatureCollection>"#,
                polygon(srs, 1.0)
            )
        };
        let none = |name: &str, text: &[u8]| {
            let path = write(&dir, name, text);
            assert!(open(&path, &Default::default()).unwrap().is_none(), "{name}");
        };
        // UTF-16.
        let mut utf16 = vec![0xff, 0xfe];
        utf16.extend(one("", "").encode_utf16().flat_map(u16::to_le_bytes));
        none("utf16.gml", &utf16);
        // A feature as the root, a CityGML model, a mixed CRS and a property named gml_id.
        none("root.gml", format!(r#"<t:a {NS}><t:g>{}</t:g></t:a>"#, polygon("", 1.0)).as_bytes());
        none("city.gml", br#"<core:CityModel xmlns:core="http://www.opengis.net/citygml/2.0"/>"#);
        let mixed = one(r#" srsName="EPSG:2180""#, &polygon(r#" srsName="EPSG:4326""#, 1.0));
        none("mixed.gml", mixed.as_bytes());
        none(
            "gml_id.gml",
            format!(r#"<wfs:FeatureCollection {NS}><wfs:member><t:a><t:gml_id>1</t:gml_id></t:a></wfs:member></wfs:FeatureCollection>"#)
                .as_bytes(),
        );
        // A FIFO, which a second pass could not read again: read whole, and not opened here.
        #[cfg(unix)]
        {
            let fifo = dir.path().join("fifo.gml");
            let name = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
            // SAFETY: `name` is a NUL-terminated path that outlives the call.
            assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
            assert!(open(fifo.to_str().unwrap(), &Default::default()).unwrap().is_none());
        }
        // A closing tag that closes no element, after a feature.
        none("stray.gml", format!("{}</wfs:member>", one("", "")).as_bytes());
        // Whose whole reading reports the error (natively: a GDAL build may read it).
        let path = write(&dir, "mixed.gml", mixed.as_bytes());
        assert!(parse_path_bytes(mixed.as_bytes(), &path, &Default::default()).is_err());
    }
}
