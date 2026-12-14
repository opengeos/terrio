// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! INTERLIS 2.3 transfer files (XTF), read without the INTERLIS model (`.ili`), following the
//! XML coding of the reference manual (edition 2006-04-13, chapter 3.3).
//!
//! One layer per class or association, named `Topic.Class`, with one feature per object. `TID` is
//! the first field. Without the model the values cannot be typed: a simple value is `Text`, as
//! written, and the rest is JSON text (`Json` field) of a fixed shape:
//!
//! - A reference (`REF`) or an OID attribute is the identifier. With a `BID`, an `ORDER_POS` or
//!   attributes of the association it is an object: `{"REF": ..., "BID": ..., "Model.Topic.Assoc": {...}}`.
//! - A structure, `BAG` or `LIST` is always an array in file order, also with one element:
//!   `[{"Model.Struct": {attribute: value}}]`. An element repeated, one structure each, as files in
//!   use write them, joins into one array.
//! - A geometry attribute holds a `COORD`, `POLYLINE` or `SURFACE`, directly or wrapped in structures
//!   that hold nothing else. The first one a class shows supplies the layer's geometry (`Point` for
//!   one `COORD`, `MultiPoint` for several, `LineString`/`MultiLineString`/`CircularString`/`CompoundCurve`/`MultiCurve`,
//!   `Polygon`/`MultiPolygon`/`CurvePolygon`/`MultiSurface`, or `GeometryCollection` when
//!   kinds mix); other geometry attributes are kept as JSON, where each child element name holds an
//!   array. Without the model, `Layer::geom_type` is left unset and features in one layer may mix
//!   geometry types.
//!
//! The file is UTF-8, as the coding requires; another declared encoding is refused.
//! `CLIPPED` parts are separate lines or polygons, `LINEATTR` is skipped, and `ARC` segments
//! (`C1`/`C2` with `A1`/`A2` intermediate arc point and optional `C3` elevation) are preserved as
//! circular-arc curve geometries. Refused: unknown line forms, one-dimensional coordinates,
//! `XMLBLBOX`, and incremental transfers (`UPDATE` baskets, `DELETE`, `SETORDERPOS`), which
//! describe changes rather than a state. The `BID` and `CONSISTENCY` of baskets and objects are
//! not kept, and the alias table is not applied. The file does not declare its CRS, so the layers
//! have none.
//!
//! Validation against the model (areas, intersections, types, cardinalities, dangling references)
//! is not the reader's job. Hostile or broken input is an error, never a crash: nesting is bounded
//! at 128 levels, a file that ends inside an element or has a second root is refused,
//! coordinates must be finite and a ring must close.
//!
//! [`read`] and [`read_bytes`] hold the whole dataset in memory. Input already in memory is limited
//! to 256 MiB. A file read from its path, including the local copy of a remote one, is not capped by
//! size, only refused up front when the system cannot grant about three times its size: municipal
//! files are over a gigabyte.
//!
//! [`open_stream`] reads a file once, spooling the objects of each class to a temporary file, and
//! serves each layer in batches, so memory does not grow with the file. It decodes and refuses what
//! [`read`] does, and also refuses an object larger than 256 MiB.

use super::xml::{self, Element};
use crate::vector::open_ring;
use crate::vector::{Coord, Curve, CurveSegment, Feature, FieldDef, FieldType, FieldValue, Geometry, Layer};
use crate::{Error, Result};
use quick_xml::Reader;
use quick_xml::events::{BytesStart, Event};
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufWriter, Read, Seek, SeekFrom, Write};
use std::sync::{Arc, Mutex};

fn invalid(message: impl std::fmt::Display) -> Error {
    Error::InvalidData(format!("INTERLIS: {message}"))
}

const NAMESPACE: &str = "http://www.interlis.ch/INTERLIS2.3";

/// The deepest nesting read. Real files nest about ten levels, and values are converted
/// recursively, so this stays well within a small stack (including Windows debug builds' 1 MiB
/// default stack).
const MAX_DEPTH: usize = 128;

/// Whether `e` is the root of an INTERLIS 2.3 transfer.
fn is_transfer(e: &BytesStart) -> bool {
    e.local_name().into_inner() == "TRANSFER"
        && e.attributes().flatten().any(|a| a.key.as_ref().starts_with("xmlns") && a.value == NAMESPACE)
}

/// Whether the start of a file is an INTERLIS 2.3 transfer, by its root element. The window grows
/// until the root is found, as comments may come first.
pub(crate) fn looks_like(head: &[u8]) -> bool {
    let start = head.strip_prefix(b"\xef\xbb\xbf").unwrap_or(head);
    if start.iter().find(|b| !b.is_ascii_whitespace()) != Some(&b'<') {
        return false;
    }
    let mut end = head.len().min(4096);
    loop {
        let text = String::from_utf8_lossy(&head[..end]);
        let mut reader = Reader::from_str(&text);
        loop {
            match reader.read_event() {
                Ok(Event::Start(e) | Event::Empty(e)) => return is_transfer(&e),
                Ok(Event::Eof) | Err(_) => break,
                Ok(_) => {}
            }
        }
        if end == head.len() {
            return false;
        }
        end = (end * 2).min(head.len());
    }
}

/// Reads the layers of an XTF file.
pub(crate) fn read(path: &str) -> Result<Vec<Layer>> {
    let (reader, len) = open(path)?;
    reserve(len)?;
    whole(reader)
}

/// Opens a file and gives its size, refusing one that is not XML.
fn open(path: &str) -> Result<(std::io::BufReader<std::fs::File>, u64)> {
    let file = std::fs::File::open(path)?;
    let len = file.metadata()?.len();
    let mut reader = std::io::BufReader::with_capacity(1 << 20, file);
    // Reject non-XML `.xtf` files (such as Triton sonar rasters) before probing 3x file size, so
    // a large binary `.xtf` fails with `InvalidData` and remains eligible for the GDAL fallback.
    let head = reader.fill_buf()?;
    let start = head.strip_prefix(b"\xef\xbb\xbf").unwrap_or(head);
    if let Some(&first) = start.iter().find(|b| !b.is_ascii_whitespace())
        && first != b'<'
    {
        return Err(invalid("not an XML document"));
    }
    Ok((reader, len))
}

fn whole<R: BufRead>(input: R) -> Result<Vec<Layer>> {
    Ok(scan(input, None, None)?.into_iter().map(Collected::into_layer).collect())
}

/// Reads the layers of an XTF held in memory, which may come from anywhere: it is refused over the
/// size CityGML's reader accepts. A file read from its path is not capped by size, only by
/// available memory (`reserve`).
pub(crate) fn read_bytes(bytes: &[u8]) -> Result<Vec<Layer>> {
    check_size(bytes.len())?;
    reserve(bytes.len() as u64)?;
    whole(bytes)
}

/// Refuses a file whose reading, about 3 bytes of memory per byte (3.3 GB for a 1.26 GB file), the
/// system would not even grant in one block, as GeoJSON's reader does. The block is released at
/// once: this is an early error for sizes far too large, not a guarantee that the read fits.
fn reserve(len: u64) -> Result<()> {
    let need = usize::try_from(len).unwrap_or(usize::MAX).saturating_mul(3);
    let mut probe: Vec<u8> = Vec::new();
    probe.try_reserve_exact(need).map_err(|_| {
        Error::ResourceLimit(format!("INTERLIS: reading {len} bytes needs about {need} bytes of memory, more than is available"))
    })
}

fn check_size(len: usize) -> Result<()> {
    if len > super::citygml::MAX_INPUT_BYTES {
        return Err(Error::ResourceLimit("INTERLIS: input in memory exceeds the 256 MiB XML limit".into()));
    }
    Ok(())
}

/// A feature being collected: its geometry parts and its values by field index, each flagged when
/// it is already JSON.
type Row = (Vec<Part>, Vec<(usize, String, bool)>);

/// Where the rows of a layer go: memory, or a temporary file read back in batches.
enum Rows {
    Memory(Vec<Row>),
    Spool { out: BufWriter<Box<dyn super::Spill>>, count: u64 },
}

/// A layer being collected: its fields as they appear, and its rows.
struct Collected {
    name: String,
    /// The field names, and whether any value is a structure (JSON).
    fields: Vec<(String, bool)>,
    /// The attribute that holds the layer's geometry.
    geometry: Option<String>,
    /// The class as the objects name it (`Model.Topic.Class`), and whether objects of two models
    /// share the layer.
    qualified: String,
    mixed: bool,
    index: HashMap<String, usize>,
    /// The attribute that holds each column (lowercase) and whether it was renamed, to refuse two attributes in one column.
    claims: HashMap<String, (String, bool)>,
    rows: Rows,
}

impl Collected {
    fn new(name: String, qualified: String, spool: bool) -> Result<Self> {
        let rows = if spool { Rows::Spool { out: BufWriter::new(super::spill()?), count: 0 } } else { Rows::Memory(Vec::new()) };
        Ok(Self { name, fields: Vec::new(), geometry: None, qualified, mixed: false, index: HashMap::new(), claims: HashMap::new(), rows })
    }

    /// Records that `attribute` is written to `column`; an error when another attribute is, and one of them was renamed.
    fn claim(&mut self, column: &str, attribute: &str) -> Result<()> {
        let renamed = column != attribute;
        let (other, was_renamed) = self.claims.entry(column.to_lowercase()).or_insert_with(|| (attribute.to_string(), renamed)).clone();
        if other != attribute && (renamed || was_renamed) {
            return Err(invalid(format!("the attributes {other} and {attribute} are both written to the column {column}")));
        }
        Ok(())
    }

    fn field(&mut self, name: &str, json: bool) -> usize {
        let i = *self.index.entry(name.to_string()).or_insert_with(|| {
            self.fields.push((name.to_string(), false));
            self.fields.len() - 1
        });
        self.fields[i].1 |= json;
        i
    }

    fn len(&self) -> u64 {
        match &self.rows {
            Rows::Memory(rows) => rows.len() as u64,
            Rows::Spool { count, .. } => *count,
        }
    }

    fn push(&mut self, row: Row) -> Result<()> {
        match &mut self.rows {
            Rows::Memory(rows) => rows.push(row),
            Rows::Spool { out, count } => {
                write_row(out, &row)?;
                *count += 1;
            }
        }
        Ok(())
    }

    /// The layer without features.
    fn schema(&self) -> Layer {
        let mut layer = Layer::new(&self.name);
        for (name, json) in &self.fields {
            layer.add_field(FieldDef::new(name, if *json { FieldType::Json } else { FieldType::Text }));
        }
        layer
    }

    fn into_layer(self) -> Layer {
        let mut layer = self.schema();
        if let Rows::Memory(rows) = self.rows {
            for (fid, row) in rows.into_iter().enumerate() {
                layer.push(feature(fid as u64, row, &self.fields));
            }
        }
        layer
    }
}

fn feature(fid: u64, (parts, values): Row, fields: &[(String, bool)]) -> Feature {
    let mut attributes = vec![FieldValue::Null; fields.len()];
    for (i, v, json) in values {
        // A plain value in a `Json` column has to be a JSON string.
        let v = if fields[i].1 && !json { Value::String(v).to_string() } else { v };
        attributes[i] = FieldValue::Text(v);
    }
    Feature { fid, geometry: (!parts.is_empty()).then(|| combine(parts)), attributes }
}

/// A layer of a file read as a stream.
#[cfg_attr(not(feature = "sqlite"), allow(dead_code))]
pub(crate) struct LayerStream {
    /// The layer, without features.
    pub layer: Layer,
    pub features: Features,
    /// Whether a feature has a geometry.
    pub spatial: bool,
}

/// Where an object is: its layer, its feature id and its basket.
#[cfg_attr(not(feature = "sqlite"), allow(dead_code))]
#[derive(Clone, Copy)]
pub(crate) struct Target {
    pub layer: u32,
    pub fid: u32,
    basket: u32,
}

/// A `REF` that a child element of an object holds.
#[cfg_attr(not(feature = "sqlite"), allow(dead_code))]
pub(crate) struct Reference {
    pub layer: u32,
    pub field: u32,
    pub fid: u32,
    tid: Box<str>,
    basket: Option<u32>,
}

/// The objects and references of a transfer, gathered while it is read. Its memory grows with the
/// number of objects and references.
#[cfg_attr(not(feature = "sqlite"), allow(dead_code))]
#[derive(Default)]
pub(crate) struct Index {
    /// The number of each basket identifier, and that of the basket being read.
    baskets: HashMap<String, u32>,
    basket: u32,
    objects: HashMap<Box<str>, Target>,
    pub references: Vec<Reference>,
    /// The layers with an object that has a `TID`.
    pub identified: HashSet<u32>,
    /// The number of objects of each layer.
    sizes: HashMap<u32, usize>,
    /// The `REF`s inside structures, which stay in their JSON values.
    pub nested: usize,
    /// The models the header names.
    pub models: Vec<String>,
    /// The class of each layer, in the order of the layers.
    pub classes: Vec<ClassName>,
}

/// The class a layer holds, as the objects name it.
#[cfg_attr(not(feature = "sqlite"), allow(dead_code))]
pub(crate) struct ClassName {
    /// `Model.Topic.Class`; `None` when objects of two models share the layer (same topic and
    /// class names), so that no model describes it.
    pub qualified: Option<String>,
    /// The attribute the layer's geometry comes from.
    pub geometry: Option<String>,
}

#[cfg_attr(not(feature = "sqlite"), allow(dead_code))]
impl ClassName {
    /// The model of the class, the first part of its name.
    pub(crate) fn model(&self) -> Option<&str> {
        self.qualified.as_deref()?.split('.').next()
    }
}

#[cfg_attr(not(feature = "sqlite"), allow(dead_code))]
impl Index {
    fn basket_id(&mut self, bid: &str) -> u32 {
        let next = self.baskets.len() as u32;
        *self.baskets.entry(bid.to_string()).or_insert(next)
    }

    /// The object a reference points to; `None` when the file does not hold it. A `BID` names the
    /// basket of that object (manual 3.3.9), which may be outside the transfer.
    pub(crate) fn target(&self, r: &Reference) -> Option<Target> {
        self.objects.get(&r.tid).copied().filter(|t| r.basket.is_none_or(|b| b == t.basket))
    }

    /// The objects of a layer.
    pub(crate) fn objects_in(&self, layer: u32) -> usize {
        self.sizes.get(&layer).copied().unwrap_or(0)
    }

    fn add(&mut self, layer: u32, fid: u32, object: &Element, fields: &HashMap<String, usize>) -> Result<()> {
        *self.sizes.entry(layer).or_default() += 1;
        if let Some(tid) = object.attr("TID") {
            // `BID` on an object is its original basket, when it is not in it.
            let basket = object.attr("BID").map_or(self.basket, |b| self.basket_id(b));
            // Manual 3.3.7: "in connection with the transfer-type 'FULL' all TIDs incl. all BIDs must
            // be unequivocal along the entire transfer", so one key serves the whole transfer; `UPDATE`
            // baskets are refused, and `INITIAL` ones need OIDs, unique too.
            if self.objects.insert(tid.into(), Target { layer, fid, basket }).is_some() {
                return Err(invalid(format!("the TID {tid} identifies two objects")));
            }
            self.identified.insert(layer);
        }
        for child in &object.children {
            if let Some(tid) = child.attr("REF")
                && let Some(&field) = fields.get(&attribute_column(&child.name))
            {
                let basket = child.attr("BID").map(|b| self.basket_id(b));
                self.references.push(Reference { layer, field: field as u32, fid, tid: tid.into(), basket });
            }
            self.nested += child.children.iter().map(count_references).sum::<usize>();
        }
        Ok(())
    }
}

fn count_references(e: &Element) -> usize {
    usize::from(e.attr("REF").is_some()) + e.children.iter().map(count_references).sum::<usize>()
}

/// The temporary file of a layer, which every reader of it shares.
type Spooled = Arc<Mutex<Box<dyn super::Spill>>>;

/// Reads a [`Spooled`] file from its own position.
struct SpoolReader {
    file: Spooled,
    at: u64,
}

impl Read for SpoolReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let mut file = self.file.lock().unwrap_or_else(|e| e.into_inner());
        file.seek(SeekFrom::Start(self.at))?;
        let n = file.read(buf)?;
        self.at += n as u64;
        Ok(n)
    }
}

/// The features of a layer, read back from its temporary file.
pub(crate) struct Features {
    input: std::io::BufReader<SpoolReader>,
    fields: Arc<[(String, bool)]>,
    count: u64,
    fid: u64,
}

impl Features {
    fn new(file: Spooled, fields: Arc<[(String, bool)]>, count: u64) -> Self {
        Self { input: std::io::BufReader::new(SpoolReader { file, at: 0 }), fields, count, fid: 0 }
    }

    /// The same features from the first one.
    pub(crate) fn reopen(&self) -> Self {
        Self::new(self.input.get_ref().file.clone(), self.fields.clone(), self.count)
    }

    /// The next features: at most `max`, and no more once they hold about `bytes`; none after the
    /// last.
    pub(crate) fn next_features(&mut self, max: usize, bytes: usize) -> Result<Vec<Feature>> {
        let (mut out, mut held) = (Vec::new(), 0usize);
        let base = std::mem::size_of::<Feature>().saturating_add(self.fields.len().saturating_mul(std::mem::size_of::<FieldValue>()));
        while out.len() < max && self.fid < self.count && (out.is_empty() || held < bytes) {
            let row = read_row(&mut self.input)?;
            let feature = feature(self.fid, row, &self.fields);
            let text: usize = feature
                .attributes
                .iter()
                .map(|v| match v {
                    FieldValue::Text(s) => s.len(),
                    _ => 0,
                })
                .sum();
            let coords = feature.geometry.as_ref().map_or(0, crate::vector::coord_count).saturating_mul(std::mem::size_of::<Coord>());
            held = held.saturating_add(base).saturating_add(text).saturating_add(coords);
            out.push(feature);
            self.fid += 1;
        }
        Ok(out)
    }
}

/// The largest XTF object a streamed reading holds at once (256 MiB).
const MAX_OBJECT_BYTES: u64 = 256 * 1024 * 1024;

/// Reads an XTF file once and returns its layers as streams.
pub(crate) fn open_stream(path: &str) -> Result<Vec<LayerStream>> {
    let (reader, _) = open(path)?;
    streams(scan(reader, Some(MAX_OBJECT_BYTES), None)?)
}

/// [`open_stream`], with the objects and references of the file.
#[cfg_attr(not(all(feature = "sqlite", not(all(target_arch = "wasm32", target_os = "unknown")))), allow(dead_code))]
pub(crate) fn open_indexed(path: &str) -> Result<(Vec<LayerStream>, Index)> {
    let (reader, _) = open(path)?;
    let mut index = Index::default();
    let layers = streams(scan(reader, Some(MAX_OBJECT_BYTES), Some(&mut index))?)?;
    Ok((layers, index))
}

/// [`read_bytes`], with the objects and references of the file.
#[cfg_attr(not(feature = "sqlite"), allow(dead_code))]
pub(crate) fn read_indexed(bytes: &[u8]) -> Result<(Vec<Layer>, Index)> {
    check_size(bytes.len())?;
    reserve(bytes.len() as u64)?;
    let mut index = Index::default();
    let layers = scan(bytes, None, Some(&mut index))?.into_iter().map(Collected::into_layer).collect();
    Ok((layers, index))
}

fn streams(collected: Vec<Collected>) -> Result<Vec<LayerStream>> {
    collected
        .into_iter()
        .map(|c| {
            let layer = c.schema();
            let spatial = c.geometry.is_some();
            let Rows::Spool { out, count } = c.rows else {
                return Err(invalid("the layer was not spooled"));
            };
            let file = out.into_inner().map_err(|e| e.into_error())?;
            Ok(LayerStream { layer, features: Features::new(Arc::new(Mutex::new(file)), c.fields.into(), count), spatial })
        })
        .collect()
}

fn write_len(w: &mut impl Write, n: usize) -> Result<()> {
    let n = u32::try_from(n).map_err(|_| Error::ResourceLimit("INTERLIS: a value is larger than 4 GiB".into()))?;
    Ok(w.write_all(&n.to_le_bytes())?)
}

fn read_len(r: &mut impl Read) -> Result<usize> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    Ok(u32::from_le_bytes(b) as usize)
}

fn read_byte(r: &mut impl Read) -> Result<u8> {
    let mut b = [0u8; 1];
    r.read_exact(&mut b)?;
    Ok(b[0])
}

fn write_coords(w: &mut impl Write, coords: &[Coord]) -> Result<()> {
    write_len(w, coords.len())?;
    for c in coords {
        // A missing height is NaN: the coordinates read are finite.
        for v in [c.x, c.y, c.z.unwrap_or(f64::NAN)] {
            w.write_all(&v.to_le_bytes())?;
        }
    }
    Ok(())
}

fn read_coords(r: &mut impl Read) -> Result<Vec<Coord>> {
    let n = read_len(r)?;
    let mut out = Vec::with_capacity(n);
    let mut b = [0u8; 8];
    for _ in 0..n {
        let mut v = [0.0f64; 3];
        for x in &mut v {
            r.read_exact(&mut b)?;
            *x = f64::from_le_bytes(b);
        }
        out.push(if v[2].is_nan() { Coord::xy(v[0], v[1]) } else { Coord::xyz(v[0], v[1], v[2]) });
    }
    Ok(out)
}

fn write_curve(w: &mut impl Write, curve: &Curve) -> Result<()> {
    match curve {
        Curve::LineString(coords) => {
            w.write_all(&[0])?;
            write_coords(w, coords)
        }
        Curve::CircularString(coords) => {
            w.write_all(&[1])?;
            write_coords(w, coords)
        }
        Curve::CompoundCurve(segments) => {
            w.write_all(&[2])?;
            write_len(w, segments.len())?;
            for seg in segments {
                match seg {
                    CurveSegment::LineString(coords) => {
                        w.write_all(&[0])?;
                        write_coords(w, coords)?;
                    }
                    CurveSegment::CircularString(coords) => {
                        w.write_all(&[1])?;
                        write_coords(w, coords)?;
                    }
                }
            }
            Ok(())
        }
    }
}

fn read_curve(r: &mut impl Read) -> Result<Curve> {
    let damaged = || invalid("the temporary file is damaged");
    match read_byte(r)? {
        0 => Ok(Curve::LineString(read_coords(r)?)),
        1 => Ok(Curve::CircularString(read_coords(r)?)),
        2 => {
            let n = read_len(r)?;
            let mut segs = Vec::with_capacity(n);
            for _ in 0..n {
                segs.push(match read_byte(r)? {
                    0 => CurveSegment::LineString(read_coords(r)?),
                    1 => CurveSegment::CircularString(read_coords(r)?),
                    _ => return Err(damaged()),
                });
            }
            Ok(Curve::CompoundCurve(segs))
        }
        _ => Err(damaged()),
    }
}

/// A row as bytes: the values (field index, JSON flag and text), then the geometry parts.
fn write_row(w: &mut impl Write, (parts, values): &Row) -> Result<()> {
    write_len(w, values.len())?;
    for (i, v, json) in values {
        write_len(w, *i)?;
        w.write_all(&[u8::from(*json)])?;
        write_len(w, v.len())?;
        w.write_all(v.as_bytes())?;
    }
    write_len(w, parts.len())?;
    for part in parts {
        match part {
            Part::Point(c) => {
                w.write_all(&[0])?;
                write_coords(w, std::slice::from_ref(c))?;
            }
            Part::Line(line) => {
                w.write_all(&[1])?;
                write_curve(w, line)?;
            }
            Part::Surface(rings) => {
                w.write_all(&[2])?;
                write_len(w, rings.len())?;
                for ring in rings {
                    write_curve(w, ring)?;
                }
            }
        }
    }
    Ok(())
}

fn read_row(r: &mut impl Read) -> Result<Row> {
    let damaged = || invalid("the temporary file is damaged");
    let mut values = Vec::new();
    for _ in 0..read_len(r)? {
        let i = read_len(r)?;
        let json = read_byte(r)? != 0;
        let mut text = vec![0u8; read_len(r)?];
        r.read_exact(&mut text)?;
        values.push((i, String::from_utf8(text).map_err(|_| damaged())?, json));
    }
    let mut parts = Vec::new();
    for _ in 0..read_len(r)? {
        parts.push(match read_byte(r)? {
            0 => Part::Point(read_coords(r)?.pop().ok_or_else(damaged)?),
            1 => Part::Line(read_curve(r)?),
            2 => Part::Surface((0..read_len(r)?).map(|_| read_curve(r)).collect::<Result<_>>()?),
            _ => return Err(damaged()),
        });
    }
    Ok((parts, values))
}

/// Collects the layers of a transfer. With `spool`, the rows go to temporary files, and an object
/// may not be larger than that many bytes.
fn scan<R: BufRead>(mut input: R, spool: Option<u64>, mut index: Option<&mut Index>) -> Result<Vec<Collected>> {
    if input.fill_buf()?.starts_with(b"\xef\xbb\xbf") {
        input.consume(3);
    }
    let mut reader = Reader::from_reader(input);
    let mut buf = Vec::new();
    // TRANSFER (depth 0) > DATASECTION > basket > object: an object opens at depth 3.
    let mut depth = 0usize;
    // The header (`HEADERSECTION > MODELS > MODEL`) is also three deep, but holds no objects.
    let mut in_header = false;
    let mut in_data = false;
    let mut rooted = false;
    let mut open: Vec<Element> = Vec::new();
    // Where the object in `open` starts.
    let mut object_at = 0;
    let mut layers: Vec<Collected> = Vec::new();
    // Baskets without objects are valid (manual 3.2.5).
    let mut baskets = 0usize;
    let mut by_name: HashMap<String, usize> = HashMap::new();
    loop {
        let before = reader.buffer_position();
        let event = reader.read_event_into(&mut buf).map_err(|e| invalid(format!("XML at byte {}: {e}", reader.buffer_position())))?;
        if depth == 0
            && let Event::Start(e) | Event::Empty(e) = &event
        {
            if rooted {
                return Err(invalid("there is more than one root element"));
            }
            if !is_transfer(e) {
                return Err(invalid("the root element is not the TRANSFER of INTERLIS 2.3"));
            }
            rooted = true;
        }
        // Checked after each event, so one huge token is buffered before it is refused.
        if let Some(limit) = spool {
            let start = if !open.is_empty() {
                Some(object_at)
            } else if in_data && depth == 3 && matches!(&event, Event::Start(_) | Event::Empty(_)) {
                Some(before)
            } else {
                None
            };
            if let Some(start) = start
                && reader.buffer_position().saturating_sub(start) > limit
            {
                return Err(Error::ResourceLimit(format!("INTERLIS: an object exceeds {limit} bytes")));
            }
        }
        if let Some(index) = index.as_deref_mut()
            && in_header
            && depth == 3
            && let Event::Start(e) | Event::Empty(e) = &event
            && e.local_name().into_inner() == "MODEL"
            // The name is a hint: a header attribute that is malformed does not refuse a file that was read without it.
            && let Some(name) = xml::element(e, false)?.attr("NAME")
        {
            index.models.push(name.to_string());
        }
        match &event {
            // The coding is UTF-8 (manual 3.3.3).
            Event::Decl(d) if d.encoding().is_some_and(|e| !e.is_ok_and(|e| e.eq_ignore_ascii_case("UTF-8"))) => {
                return Err(invalid("only UTF-8 files are supported"));
            }
            Event::Start(e) => {
                if depth >= MAX_DEPTH {
                    return Err(invalid(format!("elements nest deeper than {} levels", MAX_DEPTH)));
                }
                if depth == 1 {
                    let local = e.local_name().into_inner();
                    if !matches!(local, "HEADERSECTION" | "DATASECTION") {
                        return Err(invalid(format!("unexpected {local} in TRANSFER")));
                    }
                    in_header = local == "HEADERSECTION";
                    in_data = local == "DATASECTION";
                }
                if in_data && depth == 2 {
                    baskets += 1;
                    let basket = xml::element(e, true)?;
                    if basket.attr("TID").is_some() {
                        return Err(invalid("an object outside a basket"));
                    }
                    if basket.attr("KIND") == Some("UPDATE") {
                        return Err(incremental());
                    }
                    if let Some(index) = &mut index {
                        index.basket = index.basket_id(basket.attr("BID").unwrap_or_default());
                    }
                }
                if in_data && depth >= 3 {
                    if open.is_empty() {
                        object_at = before;
                    }
                    open.push(xml::element(e, true)?);
                }
                depth += 1;
            }
            Event::Empty(e) if depth == 1 => {
                let local = e.local_name().into_inner();
                if !matches!(local, "HEADERSECTION" | "DATASECTION") {
                    return Err(invalid(format!("unexpected {local} in TRANSFER")));
                }
            }
            Event::Empty(e) if in_data && depth == 2 => {
                baskets += 1;
                let basket = xml::element(e, true)?;
                if basket.attr("TID").is_some() {
                    return Err(invalid("an object outside a basket"));
                }
                if basket.attr("KIND") == Some("UPDATE") {
                    return Err(incremental());
                }
            }
            Event::Empty(e) if in_data && depth >= 3 => {
                let element = xml::element(e, true)?;
                match open.last_mut() {
                    Some(parent) => parent.children.push(element),
                    None => add_object(&mut layers, &mut by_name, &element, spool.is_some(), index.as_deref_mut())?,
                }
            }
            Event::End(_) => {
                depth = depth.saturating_sub(1);
                if depth == 1 {
                    in_header = false;
                    in_data = false;
                }
                if in_data && depth >= 3 {
                    let element = open.pop().ok_or_else(|| invalid("unbalanced elements"))?;
                    match open.last_mut() {
                        Some(parent) => parent.children.push(element),
                        None => add_object(&mut layers, &mut by_name, &element, spool.is_some(), index.as_deref_mut())?,
                    }
                }
            }
            Event::Text(_) | Event::CData(_) | Event::GeneralRef(_) => match open.last_mut() {
                Some(top) => xml::append_text(&mut top.text, &event, true)?,
                // Text outside an object (except in HEADERSECTION) is outside the coding: refused,
                // as it is inside one.
                None if !in_header && !matches!(&event, Event::Text(t) if t.as_bytes().iter().all(u8::is_ascii_whitespace)) => {
                    return Err(invalid("text outside an object"));
                }
                None => {}
            },
            Event::Eof => {
                if depth != 0 {
                    return Err(invalid("the file ends inside an element (truncated?)"));
                }
                break;
            }
            _ => {}
        }
        buf.clear();
    }
    // An indexed import may take a file of empty baskets (3.2.5); `begin` refuses it when no models are given. A reader of layers may not.
    if layers.is_empty() && !(index.is_some() && baskets > 0) {
        return Err(invalid("no objects found"));
    }
    if let Some(index) = index {
        index.classes =
            layers.iter().map(|l| ClassName { qualified: (!l.mixed).then(|| l.qualified.clone()), geometry: l.geometry.clone() }).collect();
    }
    Ok(layers)
}

/// Adds an object (`Model.Topic.Class`) to the layer of its class.
fn add_object(
    layers: &mut Vec<Collected>,
    by_name: &mut HashMap<String, usize>,
    object: &Element,
    spool: bool,
    index: Option<&mut Index>,
) -> Result<()> {
    if matches!(object.name.as_str(), "DELETE" | "SETORDERPOS") || object.attr("OPERATION").is_some_and(|o| o != "INSERT") {
        return Err(incremental());
    }
    check_text(object)?;
    let parts: Vec<&str> = object.name.split('.').collect();
    let name = if parts.len() >= 2 { parts[parts.len() - 2..].join(".") } else { object.name.clone() };
    let at = match by_name.get(&name) {
        Some(at) => *at,
        None => {
            layers.push(Collected::new(name.clone(), object.name.clone(), spool)?);
            by_name.insert(name, layers.len() - 1);
            layers.len() - 1
        }
    };
    let layer = &mut layers[at];
    layer.mixed |= layer.qualified != object.name;
    let mut geometry_parts = Vec::new();
    let mut attributes = Map::new();
    for attribute in &object.children {
        let mut found = Vec::new();
        if collect(attribute, &mut found)?
            && !found.is_empty()
            && attribute.attr("REF").is_none()
            && *layer.geometry.get_or_insert_with(|| attribute.name.clone()) == attribute.name
        {
            geometry_parts.append(&mut found);
        } else {
            insert(&mut attributes, attribute)?;
        }
    }
    let mut values = Vec::new();
    if let Some(tid) = object.attr("TID") {
        values.push((layer.field("TID", false), tid.to_string(), false));
    }
    for (attribute, value) in attributes {
        let name = attribute_column(&attribute);
        layer.claim(&name, &attribute)?;
        match value {
            Value::String(v) => values.push((layer.field(&name, false), v, false)),
            v => values.push((layer.field(&name, true), v.to_string(), true)),
        }
    }
    if let Some(index) = index {
        // Below the maximum, as the `fid` written is one more.
        let fid = u32::try_from(layer.len())
            .ok()
            .filter(|&n| n < u32::MAX)
            .ok_or_else(|| Error::ResourceLimit("INTERLIS: a class has over 4 billion objects".into()))?;
        index.add(at as u32, fid, object, &layer.index)?;
    }
    layer.push((geometry_parts, values))
}

/// The column of an attribute. `TID` is the identifier of the object, so an attribute of that name
/// gets another column instead of overwriting it.
pub(super) fn attribute_column(name: &str) -> String {
    if name.eq_ignore_ascii_case("TID") { format!("{name}_1") } else { name.to_string() }
}

fn incremental() -> Error {
    invalid("incremental transfers (UPDATE, DELETE, SETORDERPOS) are not supported")
}

/// Only an attribute without children, `REF` or `OID` holds text. Text anywhere else has no place in
/// the coding and would be lost, so it is refused; blank text is the file's indentation.
fn check_text(e: &Element) -> Result<()> {
    let holds_no_text = is_structure(e) || !e.children.is_empty() || e.attr("REF").is_some() || e.attr("OID").is_some();
    if holds_no_text && !e.text.trim().is_empty() {
        return Err(invalid(format!("unexpected text in {}", e.name)));
    }
    e.children.iter().try_for_each(check_text)
}

/// Refuses a child the coding doesn't put here, which would otherwise be dropped.
fn only(e: &Element, names: &[&str]) -> Result<()> {
    match e.children.iter().find(|c| !names.contains(&c.name.as_str())) {
        Some(other) => Err(invalid(format!("unexpected {} in {}", other.name, e.name))),
        None => Ok(()),
    }
}

/// A geometry as the file gives it: a point, a curve, or a surface as rings (outer first).
enum Part {
    Point(Coord),
    Line(crate::vector::Curve),
    Surface(Vec<crate::vector::Curve>),
}

/// A structure element is named `Model[.Topic].Structure`; attributes and roles have plain names.
fn is_structure(e: &Element) -> bool {
    e.name.contains('.')
}

fn is_geometry(e: &Element) -> bool {
    matches!(e.name.as_str(), "COORD" | "POLYLINE" | "SURFACE")
}

/// Collects the geometry of an attribute, and tells whether it holds geometry and nothing else.
fn collect(attribute: &Element, out: &mut Vec<Part>) -> Result<bool> {
    // Every sibling is visited, so that all geometry is checked, also what ends up as JSON.
    let mut only_geometry = !attribute.children.is_empty();
    for child in &attribute.children {
        match child.name.as_str() {
            "COORD" => out.push(Part::Point(coord(child)?)),
            "POLYLINE" => out.extend(polylines(child)?.into_iter().map(Part::Line)),
            "SURFACE" => {
                only(child, &["BOUNDARY", "CLIPPED"])?;
                // A clipped surface comes as several `CLIPPED` parts, each a polygon of its own.
                for part in std::iter::once(child).chain(child.children.iter().filter(|c| c.name == "CLIPPED")) {
                    if part.name == "CLIPPED" {
                        only(part, &["BOUNDARY"])?;
                    }
                    let rings: Vec<crate::vector::Curve> =
                        part.children.iter().filter(|c| c.name == "BOUNDARY").map(ring).collect::<Result<_>>()?;
                    if !rings.is_empty() {
                        out.push(Part::Surface(rings));
                    }
                }
            }
            _ if is_structure(child) && !child.children.is_empty() => {
                for inner in &child.children {
                    only_geometry &= collect(inner, out)?;
                }
            }
            _ => only_geometry = false,
        }
    }
    Ok(only_geometry)
}

fn curve_start_end(c: &crate::vector::Curve) -> Option<(&Coord, &Coord)> {
    use crate::vector::Curve;
    match c {
        Curve::LineString(cs) | Curve::CircularString(cs) => Some((cs.first()?, cs.last()?)),
        Curve::CompoundCurve(segs) => Some((segs.first()?.coords().first()?, segs.last()?.coords().last()?)),
    }
}

fn append_curve_segments(out: &mut Vec<crate::vector::CurveSegment>, c: crate::vector::Curve) {
    use crate::vector::{Curve, CurveSegment};
    let push_seg = |out: &mut Vec<CurveSegment>, seg: CurveSegment| match (out.last_mut(), seg) {
        (Some(CurveSegment::LineString(prev)), CurveSegment::LineString(cs)) => {
            let skip = usize::from(prev.last().zip(cs.first()).is_some_and(|(a, b)| same(a, b)));
            prev.extend(cs.into_iter().skip(skip));
        }
        (Some(CurveSegment::CircularString(prev)), CurveSegment::CircularString(cs)) => {
            let skip = usize::from(prev.last().zip(cs.first()).is_some_and(|(a, b)| same(a, b)));
            prev.extend(cs.into_iter().skip(skip));
        }
        (_, seg) => out.push(seg),
    };
    match c {
        Curve::LineString(cs) => push_seg(out, CurveSegment::LineString(cs)),
        Curve::CircularString(cs) => push_seg(out, CurveSegment::CircularString(cs)),
        Curve::CompoundCurve(segs) => {
            for seg in segs {
                push_seg(out, seg);
            }
        }
    }
}

fn collapse_curve(segs: Vec<crate::vector::CurveSegment>) -> Result<crate::vector::Curve> {
    use crate::vector::{Curve, CurveSegment};
    match segs.len() {
        0 => Err(invalid("a POLYLINE needs at least 2 points")),
        1 => Ok(match segs.into_iter().next().unwrap() {
            CurveSegment::LineString(cs) => Curve::LineString(cs),
            CurveSegment::CircularString(cs) => Curve::CircularString(cs),
        }),
        _ => Ok(Curve::CompoundCurve(segs)),
    }
}

/// The ring of a `BOUNDARY`, whose polylines are consecutive pieces of it.
fn ring(boundary: &Element) -> Result<crate::vector::Curve> {
    only(boundary, &["POLYLINE"])?;
    let mut segs: Vec<crate::vector::CurveSegment> = Vec::new();
    let mut last_end: Option<Coord> = None;
    for line in boundary.children.iter().filter(|c| c.name == "POLYLINE") {
        for piece in polylines(line)? {
            let Some((start, end)) = curve_start_end(&piece) else {
                return Err(invalid("a BOUNDARY has an empty polyline"));
            };
            if last_end.as_ref().is_some_and(|prev| !same(prev, start)) {
                return Err(invalid("the polylines of a BOUNDARY do not connect"));
            }
            last_end = Some(end.clone());
            append_curve_segments(&mut segs, piece);
        }
    }
    let curve = collapse_curve(segs)?;
    let Some((start, end)) = curve_start_end(&curve) else {
        return Err(invalid("a BOUNDARY does not close into a ring"));
    };
    if !same(start, end) {
        return Err(invalid("a BOUNDARY does not close into a ring"));
    }
    if let crate::vector::Curve::LineString(ref ring) = curve {
        if ring.len() < 4 {
            return Err(invalid("a BOUNDARY does not close into a ring"));
        }
        let first = &ring[0];
        let second = ring.iter().find(|p| !same(p, first));
        if second.is_none_or(|second| ring.iter().all(|p| same(p, first) || same(p, second))) {
            return Err(invalid("a BOUNDARY needs at least 3 different positions"));
        }
    }
    Ok(curve)
}

fn same(a: &Coord, b: &Coord) -> bool {
    a.x == b.x && a.y == b.y && a.z == b.z
}

fn number(e: &Element, name: &str) -> Result<Option<f64>> {
    match e.child_text(name).map(str::trim).filter(|t| !t.is_empty()) {
        Some(t) => match t.parse::<f64>() {
            Ok(v) if v.is_finite() => Ok(Some(v)),
            _ => Err(invalid(format!("{name} is not a finite number: {t}"))),
        },
        None => Ok(None),
    }
}

fn coord(e: &Element) -> Result<Coord> {
    only(e, &["C1", "C2", "C3"])?;
    let mut seen = [false; 3];
    for c in &e.children {
        let slot = match c.name.as_str() {
            "C1" => 0,
            "C2" => 1,
            _ => 2,
        };
        if std::mem::replace(&mut seen[slot], true) {
            return Err(invalid("a COORD repeats a component"));
        }
    }
    let x = number(e, "C1")?.ok_or_else(|| invalid("COORD without C1"))?;
    let y = number(e, "C2")?.ok_or_else(|| invalid("COORD without C2"))?;
    Ok(match number(e, "C3")? {
        Some(z) => Coord::xyz(x, y, z),
        None => Coord::xy(x, y),
    })
}

fn arc(e: &Element, prev_z: Option<f64>) -> Result<(Coord, Coord)> {
    only(e, &["C1", "C2", "C3", "A1", "A2", "R"])?;
    let mut seen = [false; 6];
    for c in &e.children {
        let slot = match c.name.as_str() {
            "C1" => 0,
            "C2" => 1,
            "C3" => 2,
            "A1" => 3,
            "A2" => 4,
            _ => 5,
        };
        if std::mem::replace(&mut seen[slot], true) {
            return Err(invalid("an ARC repeats a component"));
        }
    }
    let x = number(e, "C1")?.ok_or_else(|| invalid("ARC without C1"))?;
    let y = number(e, "C2")?.ok_or_else(|| invalid("ARC without C2"))?;
    let z = number(e, "C3")?;
    let a1 = number(e, "A1")?.ok_or_else(|| invalid("ARC without A1"))?;
    let a2 = number(e, "A2")?.ok_or_else(|| invalid("ARC without A2"))?;
    let _r = number(e, "R")?;
    let mid_z = match (prev_z, z) {
        (Some(z0), Some(z1)) => Some(0.5 * (z0 + z1)),
        (Some(z0), None) => Some(z0),
        (None, Some(z1)) => Some(z1),
        (None, None) => None,
    };
    let mid = Coord { x: a1, y: a2, z: mid_z, m: None };
    let end = Coord { x, y, z, m: None };
    Ok((mid, end))
}

/// The curves of a `POLYLINE`: one, or one for each of its `CLIPPED` parts.
fn polylines(e: &Element) -> Result<Vec<crate::vector::Curve>> {
    let clipped: Vec<&Element> = e.children.iter().filter(|c| c.name == "CLIPPED").collect();
    if clipped.is_empty() {
        return Ok(vec![segments(e)?]);
    }
    if clipped.len() != e.children.iter().filter(|c| c.name != "LINEATTR").count() {
        return Err(invalid("a POLYLINE mixes CLIPPED parts and segments"));
    }
    clipped.into_iter().map(segments).collect()
}

/// The curve of a segment sequence (`COORD` and `ARC` segments, SN 612031 §3.3.11.7).
fn segments(e: &Element) -> Result<crate::vector::Curve> {
    use crate::vector::CurveSegment;
    let mut segs: Vec<CurveSegment> = Vec::new();
    let mut prev: Option<Coord> = None;
    for c in e.children.iter().filter(|c| c.name != "LINEATTR") {
        match c.name.as_str() {
            "COORD" => {
                let pt = coord(c)?;
                if let Some(p0) = prev.take() {
                    match segs.last_mut() {
                        Some(CurveSegment::LineString(cs)) => cs.push(pt.clone()),
                        _ => segs.push(CurveSegment::LineString(vec![p0, pt.clone()])),
                    }
                }
                prev = Some(pt);
            }
            "ARC" => {
                let Some(p0) = prev.take() else {
                    return Err(invalid("an ARC segment needs a preceding vertex"));
                };
                let (mid, end) = arc(c, p0.z)?;
                match segs.last_mut() {
                    Some(CurveSegment::CircularString(cs)) => {
                        cs.push(mid);
                        cs.push(end.clone());
                    }
                    _ => segs.push(CurveSegment::CircularString(vec![p0, mid, end.clone()])),
                }
                prev = Some(end);
            }
            other => return Err(invalid(format!("unsupported line segment: {other}"))),
        }
    }
    collapse_curve(segs)
}

/// The geometry of the parts of one attribute: homogeneous parts as the multi-part type.
fn combine(parts: Vec<Part>) -> Geometry {
    use crate::vector::{Curve, Surface};
    let (mut points, mut lines, mut surfaces) = (Vec::new(), Vec::new(), Vec::new());
    for part in parts {
        match part {
            Part::Point(c) => points.push(c),
            Part::Line(l) => lines.push(l),
            Part::Surface(rings) => surfaces.push(rings),
        }
    }
    let mut geometries = Vec::new();
    match points.len() {
        0 => {}
        1 => geometries.push(Geometry::Point(points.remove(0))),
        _ => geometries.push(Geometry::MultiPoint(points)),
    }
    if !lines.is_empty() {
        if lines.iter().all(|c| matches!(c, Curve::LineString(_))) {
            geometries.push(Geometry::MultiLineString(
                lines
                    .into_iter()
                    .map(|c| match c {
                        Curve::LineString(cs) => cs,
                        _ => unreachable!(),
                    })
                    .collect(),
            ));
        } else {
            geometries.push(Geometry::MultiCurve(lines));
        }
    }
    if !surfaces.is_empty() {
        let all_linear = surfaces.iter().all(|rs| rs.iter().all(|r| matches!(r, Curve::LineString(_))));
        if all_linear {
            geometries.push(Geometry::MultiPolygon(
                surfaces
                    .into_iter()
                    .map(|mut rings| {
                        let ext = match rings.remove(0) {
                            Curve::LineString(cs) => open_ring(cs),
                            _ => unreachable!(),
                        };
                        let ints = rings
                            .into_iter()
                            .map(|r| match r {
                                Curve::LineString(cs) => open_ring(cs),
                                _ => unreachable!(),
                            })
                            .collect();
                        (ext, ints)
                    })
                    .collect(),
            ));
        } else {
            geometries.push(Geometry::MultiSurface(
                surfaces
                    .into_iter()
                    .map(|mut rings| {
                        let is_lin = rings.iter().all(|r| matches!(r, Curve::LineString(_)));
                        if is_lin {
                            let ext = match rings.remove(0) {
                                Curve::LineString(cs) => open_ring(cs),
                                _ => unreachable!(),
                            };
                            let ints = rings
                                .into_iter()
                                .map(|r| match r {
                                    Curve::LineString(cs) => open_ring(cs),
                                    _ => unreachable!(),
                                })
                                .collect();
                            Surface::Polygon { exterior: ext, interiors: ints }
                        } else {
                            let exterior = rings.remove(0);
                            Surface::CurvePolygon { exterior, interiors: rings }
                        }
                    })
                    .collect(),
            ));
        }
    }
    if geometries.len() == 1 { geometries.remove(0) } else { Geometry::GeometryCollection(geometries) }
}

fn string(s: &str) -> Value {
    Value::String(s.to_string())
}

/// The value of an attribute or of an embedded role (manual 3.3.9 and 3.3.11).
fn value(e: &Element) -> Result<Value> {
    if let Some(reference) = e.attr("REF") {
        let (bid, position) = (e.attr("BID"), e.attr("ORDER_POS"));
        if bid.is_none() && position.is_none() && e.children.is_empty() {
            return Ok(string(reference));
        }
        let mut map = Map::from_iter([("REF".to_string(), string(reference))]);
        map.extend(bid.map(|v| ("BID".to_string(), string(v))));
        map.extend(position.map(|v| ("ORDER_POS".to_string(), string(v))));
        for link in &e.children {
            if !is_structure(link) {
                return Err(invalid(format!("{} is not an association of {}", link.name, e.name)));
            }
            if map.insert(link.name.clone(), structure(link)?).is_some() {
                return Err(invalid(format!("{} appears twice", link.name)));
            }
        }
        return Ok(Value::Object(map));
    }
    if e.attr("BID").is_some() || e.attr("ORDER_POS").is_some() {
        return Err(invalid(format!("{} has BID or ORDER_POS without REF", e.name)));
    }
    match e.children.as_slice() {
        [] => Ok(string(e.attr("OID").unwrap_or(&e.text))),
        [blackbox] if blackbox.name == "BINBLBOX" => Ok(string(&blackbox.text)),
        all if all.iter().all(is_structure) => {
            let member = |s: &Element| Ok(Value::Object(Map::from_iter([(s.name.clone(), structure(s)?)])));
            Ok(Value::Array(all.iter().map(member).collect::<Result<_>>()?))
        }
        all if all.iter().all(is_geometry) => Ok(raw(e)),
        _ => Err(invalid(format!("the content of {} is not an XTF attribute value", e.name))),
    }
}

/// A structure value as an object of its attributes.
fn structure(e: &Element) -> Result<Value> {
    // A reference is an attribute of a structure, not the structure itself (manual 3.3.11.14).
    if e.attr("REF").is_some() || e.attr("BID").is_some() || e.attr("ORDER_POS").is_some() {
        return Err(invalid(format!("the structure {} has a reference attribute", e.name)));
    }
    let mut map = Map::new();
    for attribute in &e.children {
        insert(&mut map, attribute)?;
    }
    Ok(Value::Object(map))
}

/// Adds an attribute to those of its object or structure. A `BAG` or `LIST` is one element holding
/// its structures (manual 3.3.11.10), but files in use also repeat the element: their members join.
fn insert(map: &mut Map<String, Value>, attribute: &Element) -> Result<()> {
    let value = value(attribute)?;
    match (map.get_mut(&attribute.name), value) {
        (None, value) => {
            map.insert(attribute.name.clone(), value);
        }
        (Some(Value::Array(list)), Value::Array(more)) => list.extend(more),
        _ => return Err(invalid(format!("{} appears twice", attribute.name))),
    }
    Ok(())
}

/// A geometry that is not the layer's, element by element: each child name holds an array.
fn raw(e: &Element) -> Value {
    if e.children.is_empty() {
        return string(&e.text);
    }
    let mut map = Map::new();
    for child in &e.children {
        if let Value::Array(list) = map.entry(child.name.clone()).or_insert_with(|| Value::Array(Vec::new())) {
            list.push(raw(child));
        }
    }
    Value::Object(map)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reads whole and as a stream, which must give the same layers or the same error.
    fn parse(bytes: &[u8]) -> Result<Vec<Layer>> {
        let whole_read = whole(bytes);
        let spooled = scan(bytes, Some(u64::MAX), None).and_then(streams);
        match (&whole_read, spooled) {
            (Ok(layers), Ok(spooled)) => {
                assert_eq!(layers.len(), spooled.len());
                for (layer, mut stream) in layers.iter().zip(spooled) {
                    assert_eq!(layer.name, stream.layer.name);
                    let fields = |l: &Layer| l.schema.fields().iter().map(|f| (f.name.clone(), f.field_type)).collect::<Vec<_>>();
                    assert_eq!(fields(layer), fields(&stream.layer));
                    // One feature a batch, then all of them from a reopened reader.
                    let mut again = stream.features.reopen();
                    let mut features = Vec::new();
                    loop {
                        let batch = stream.features.next_features(usize::MAX, 0).unwrap();
                        if batch.is_empty() {
                            break;
                        }
                        features.extend(batch);
                    }
                    for features in [features, again.next_features(usize::MAX, usize::MAX).unwrap()] {
                        assert_eq!(features.len(), layer.features.len());
                        for (a, b) in features.iter().zip(&layer.features) {
                            assert_eq!((a.fid, &a.geometry, &a.attributes), (b.fid, &b.geometry, &b.attributes));
                        }
                    }
                }
            }
            (Err(a), Err(b)) => assert_eq!(a.to_string(), b.to_string()),
            (a, b) => panic!("whole and streamed readings differ: {:?} / {:?}", a.is_ok(), b.is_ok()),
        }
        whole_read
    }

    #[test]
    fn xtf_stream_refuses_an_object_over_the_limit() {
        let obj = r#"<M.T.A TID="1"><N>0123456789</N></M.T.A>"#;
        let xtf = data(obj);
        assert!(scan(xtf.as_bytes(), Some(obj.len() as u64), None).is_ok());
        assert!(matches!(scan(xtf.as_bytes(), Some(obj.len() as u64 - 1), None), Err(Error::ResourceLimit(_))));

        // Opening tags and self-closing objects count toward the limit too.
        let wide_open = format!(r#"<M.T.A TID="{}"><N>x</N></M.T.A>"#, "a".repeat(64));
        let open_only = format!(r#"<M.T.A TID="{}">"#, "a".repeat(64));
        assert!(scan(data(&wide_open).as_bytes(), Some(wide_open.len() as u64), None).is_ok());
        assert!(matches!(scan(data(&wide_open).as_bytes(), Some(open_only.len() as u64 - 1), None), Err(Error::ResourceLimit(_))));

        let empty = format!(r#"<M.T.A TID="{}"/>"#, "a".repeat(64));
        assert!(scan(data(&empty).as_bytes(), Some(empty.len() as u64), None).is_ok());
        assert!(matches!(scan(data(&empty).as_bytes(), Some(empty.len() as u64 - 1), None), Err(Error::ResourceLimit(_))));
    }

    #[test]
    fn xtf_stream_wide_schema_batch_splits_early() {
        let mut wide = String::from(r#"<M.T.A TID="0">"#);
        for i in 0..200 {
            wide.push_str(&format!("<F{i}>x</F{i}>"));
        }
        wide.push_str("</M.T.A>");
        for j in 1..=20 {
            wide.push_str(&format!(r#"<M.T.A TID="{j}"/>"#));
        }
        let xtf = data(&wide);
        let mut layer = streams(scan(xtf.as_bytes(), Some(MAX_OBJECT_BYTES), None).unwrap()).unwrap().remove(0);
        let field_count = layer.layer.schema.fields().len();
        assert_eq!(field_count, 201);
        let per_feature = std::mem::size_of::<Feature>() + field_count * std::mem::size_of::<FieldValue>();
        // Budget fits about 3 dense feature vectors, well above all stored string bytes (~220 B).
        let budget = per_feature * 3;
        let mut batches = Vec::new();
        loop {
            let batch = layer.features.next_features(100, budget).unwrap();
            if batch.is_empty() {
                break;
            }
            batches.push(batch.len());
        }
        assert!(batches.len() > 1, "expected wide schema to split batches early, got {batches:?}");
        assert!(batches.iter().all(|&n| n <= 3), "each batch should stop once budget is met, got {batches:?}");
        assert_eq!(batches.iter().sum::<usize>(), 21);

        // First-feature exception: a budget smaller than one feature still makes progress.
        let mut again = layer.features.reopen();
        let mut count = 0;
        loop {
            let batch = again.next_features(100, 1).unwrap();
            if batch.is_empty() {
                break;
            }
            assert_eq!(batch.len(), 1);
            count += 1;
        }
        assert_eq!(count, 21);
    }

    const XTF: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<TRANSFER xmlns="http://www.interlis.ch/INTERLIS2.3"><HEADERSECTION VERSION="2.3"><MODELS><MODEL NAME="M" VERSION="1" URI="u"/></MODELS></HEADERSECTION><DATASECTION>
<M.T><M.T.Persona TID="p1"><Nombre>Ana &amp; Co</Nombre></M.T.Persona>
<M.T.Predio TID="a1">
  <Numero>001</Numero>
  <Propietario REF="p1"/>
  <Direccion><M.Ext><Via>Calle 1</Via></M.Ext><M.Ext><Via>Calle 2</Via></M.Ext></Direccion>
  <Geometria><ISO.GM_MultiSurface3D><geometry><ISO.GM_Surface3DListValue><value><SURFACE>
    <BOUNDARY><POLYLINE><COORD><C1>0</C1><C2>0</C2><C3>5</C3></COORD><COORD><C1>10</C1><C2>0</C2><C3>5</C3></COORD>
      <COORD><C1>10</C1><C2>10</C2><C3>5</C3></COORD><COORD><C1>0</C1><C2>0</C2><C3>5</C3></COORD></POLYLINE></BOUNDARY>
    <BOUNDARY><POLYLINE><COORD><C1>1</C1><C2>1</C2><C3>5</C3></COORD><COORD><C1>2</C1><C2>1</C2><C3>5</C3></COORD>
      <COORD><C1>2</C1><C2>2</C2><C3>5</C3></COORD><COORD><C1>1</C1><C2>1</C2><C3>5</C3></COORD></POLYLINE></BOUNDARY>
  </SURFACE></value></ISO.GM_Surface3DListValue></geometry></ISO.GM_MultiSurface3D></Geometria>
</M.T.Predio></M.T></DATASECTION></TRANSFER>"#;

    #[test]
    fn xtf_objects_become_one_layer_per_class_keeping_references_structures_and_surfaces() {
        let layers = parse(XTF.as_bytes()).unwrap();
        assert_eq!(layers.iter().map(|l| l.name.as_str()).collect::<Vec<_>>(), ["T.Persona", "T.Predio"]);
        let persona = &layers[0].features[0];
        assert_eq!(persona.attributes[1], FieldValue::Text("Ana & Co".into()));
        let predio = &layers[1];
        let names: Vec<&str> = predio.schema.fields().iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["TID", "Numero", "Propietario", "Direccion"]);
        let row = &predio.features[0];
        assert_eq!(row.attributes[2], FieldValue::Text("p1".into()));
        assert_eq!(row.attributes[3], FieldValue::Text(r#"[{"M.Ext":{"Via":"Calle 1"}},{"M.Ext":{"Via":"Calle 2"}}]"#.into()));
        let Some(Geometry::MultiPolygon(polygons)) = &row.geometry else { panic!("expected a MultiPolygon") };
        assert_eq!(polygons.len(), 1);
        assert_eq!(polygons[0].0.0.len(), 3, "the closing vertex is dropped");
        assert_eq!(polygons[0].1.len(), 1, "the second boundary is a hole");
        assert_eq!(polygons[0].0.0[0].z, Some(5.0));
    }

    fn data(body: &str) -> String {
        format!(r#"<TRANSFER xmlns="http://www.interlis.ch/INTERLIS2.3"><DATASECTION><M.T>{body}</M.T></DATASECTION></TRANSFER>"#)
    }

    fn square(c: [(f64, f64); 4]) -> String {
        let point = |(x, y): (f64, f64)| format!("<COORD><C1>{x}</C1><C2>{y}</C2></COORD>");
        c.iter().map(|p| point(*p)).collect()
    }

    #[test]
    fn xtf_boundary_polylines_join_into_one_ring() {
        let a = "<POLYLINE>".to_string() + &square([(0., 0.), (4., 0.), (4., 4.), (0., 4.)]) + "</POLYLINE>";
        let b = "<POLYLINE><COORD><C1>0</C1><C2>4</C2></COORD><COORD><C1>0</C1><C2>0</C2></COORD></POLYLINE>";
        let xtf = data(&format!(r#"<M.T.A TID="1"><G><SURFACE><BOUNDARY>{a}{b}</BOUNDARY></SURFACE></G></M.T.A>"#));
        let layers = parse(xtf.as_bytes()).unwrap();
        let Some(Geometry::MultiPolygon(polygons)) = &layers[0].features[0].geometry else { panic!("expected a MultiPolygon") };
        assert!(polygons[0].1.is_empty(), "two pieces of one boundary are not a hole");
        assert_eq!(polygons[0].0.0.len(), 4, "the shared vertex is not repeated and the closing one is dropped");
    }

    #[test]
    fn xtf_degenerate_or_non_finite_geometry_is_an_error() {
        let ring = |inner: &str| {
            data(&format!(r#"<M.T.A TID="1"><G><SURFACE><BOUNDARY><POLYLINE>{inner}</POLYLINE></BOUNDARY></SURFACE></G></M.T.A>"#))
        };
        assert!(parse(ring(&square([(0., 0.), (1., 0.), (1., 1.), (0., 0.)])).as_bytes()).is_ok());
        assert!(parse(ring("<COORD><C1>0</C1><C2>0</C2></COORD>").as_bytes()).is_err(), "one point is no line");
        assert!(
            parse(ring("<COORD><C1>0</C1><C2>0</C2></COORD><COORD><C1>1</C1><C2>1</C2></COORD>").as_bytes()).is_err(),
            "two points are no ring"
        );
        let nan = data(r#"<M.T.A TID="1"><G><COORD><C1>NaN</C1><C2>0</C2></COORD></G></M.T.A>"#);
        assert!(parse(nan.as_bytes()).is_err());
        let inf = data(r#"<M.T.A TID="1"><G><COORD><C1>1e999</C1><C2>0</C2></COORD></G></M.T.A>"#);
        assert!(parse(inf.as_bytes()).is_err());
    }

    #[test]
    fn xtf_truncated_hostile_or_foreign_input_is_an_error_not_a_crash() {
        let whole = data(r#"<M.T.A TID="1"><N>x</N></M.T.A>"#);
        assert!(parse(whole.as_bytes()).is_ok());
        assert!(parse(&whole.as_bytes()[..whole.len() - 30]).is_err(), "a cut file is not accepted as complete");
        assert!(parse(b"".as_slice()).is_err(), "an empty file has no objects");
        assert!(parse(b"<other><DATASECTION><a><b TID=\"1\"/></a></DATASECTION></other>".as_slice()).is_err(), "the root must be TRANSFER");
        let deep = format!("{}{}", "<a>".repeat(5000), "</a>".repeat(5000));
        assert!(parse(data(&format!(r#"<M.T.A TID="1">{deep}</M.T.A>"#)).as_bytes()).is_err(), "nesting is bounded");
    }

    #[test]
    fn xtf_nesting_up_to_the_limit_fits_a_small_stack() {
        let nested =
            |levels: usize| data(&format!(r#"<M.T.A TID="1">{}{}</M.T.A>"#, "<a><M.S>".repeat(levels), "</M.S></a>".repeat(levels)));
        let (deepest, deeper) = (nested((MAX_DEPTH - 4) / 2), nested(MAX_DEPTH / 2));
        let thread = std::thread::Builder::new().stack_size(1 << 20);
        let read = thread.spawn(move || (parse(deepest.as_bytes()).is_ok(), parse(deeper.as_bytes()).is_err())).unwrap();
        assert_eq!(read.join().unwrap(), (true, true));
        assert!(matches!(reserve(u64::MAX), Err(Error::ResourceLimit(_))));
    }

    #[test]
    fn xtf_is_recognised_by_its_transfer_root_and_namespace() {
        assert!(looks_like(data("").as_bytes()));
        assert!(looks_like(b"\xef\xbb\xbf<?xml version=\"1.0\"?>\n<TRANSFER xmlns=\"http://www.interlis.ch/INTERLIS2.3\">"));
        let late = format!("<!--{}-->{}", " ".repeat(10_000), data(""));
        assert!(looks_like(late.as_bytes()), "the root may come after a long comment");
        assert!(!looks_like(b"<TRANSFER xmlns=\"http://www.interlis.ch/xtf/2.4/INTERLIS\">"));
        assert!(!looks_like(b"<TRANSFER xmlns=\"http://www.interlis.ch/INTERLIS2.2\">"));
        assert!(!looks_like(b"<TRANSFER foo=\"http://www.interlis.ch/INTERLIS2.3\">"));
        assert!(!looks_like(b"<?xml version=\"1.0\"?><!-- http://www.interlis.ch/INTERLIS2.3 --><gml:FeatureCollection/>"));
        assert!(!looks_like(b"{\"type\": \"FeatureCollection\"}"));
    }

    fn text(layer: &Layer, field: &str, row: usize) -> String {
        let at = layer.schema.fields().iter().position(|f| f.name == field).unwrap();
        let FieldValue::Text(value) = &layer.features[row].attributes[at] else { panic!("{field} is not text") };
        value.clone()
    }

    #[test]
    fn xtf_values_have_one_json_shape() {
        let xtf = data(concat!(
            r#"<M.T.A TID="1"><R REF="p1"/><O OID="o1"/><N>  Ana  </N><S><M.S><V> x </V></M.S></S>"#,
            r#"<E REF="p2"><M.T.As><Note>n</Note></M.T.As></E><B><BINBLBOX>QUJD</BINBLBOX></B>"#,
            r#"<L><M.A><V>1</V></M.A><M.B><Q REF="q" BID="b2" ORDER_POS="1"/></M.B></L></M.T.A>"#,
            r#"<M.T.A TID="2"><R REF="p3" BID="b2"/></M.T.A>"#
        ));
        let layers = parse(xtf.as_bytes()).unwrap();
        let a = &layers[0];
        assert_eq!(text(a, "R", 0), r#""p1""#, "a plain value in a Json column is a JSON string");
        assert_eq!(text(a, "R", 1), r#"{"REF":"p3","BID":"b2"}"#);
        assert_eq!(text(a, "O", 0), "o1");
        assert_eq!(text(a, "N", 0), "  Ana  ");
        assert_eq!(text(a, "B", 0), "QUJD");
        assert_eq!(text(a, "S", 0), r#"[{"M.S":{"V":" x "}}]"#);
        let repeated = data(r#"<M.T.A TID="1"><L><M.A><V>1</V></M.A></L><L><M.A><V>2</V></M.A></L></M.T.A>"#);
        assert_eq!(text(&parse(repeated.as_bytes()).unwrap()[0], "L", 0), r#"[{"M.A":{"V":"1"}},{"M.A":{"V":"2"}}]"#);
        assert_eq!(text(a, "E", 0), r#"{"REF":"p2","M.T.As":{"Note":"n"}}"#);
        assert_eq!(text(a, "L", 0), r#"[{"M.A":{"V":"1"}},{"M.B":{"Q":{"REF":"q","BID":"b2","ORDER_POS":"1"}}}]"#);
        for bad in [
            r#"<M.T.A TID="1"><R BID="b2"/></M.T.A>"#,
            r#"<M.T.A TID="1"><R ORDER_POS="1"/></M.T.A>"#,
            r#"<M.T.A TID="1"><L><M.S BID="b2"/></L></M.T.A>"#,
        ] {
            assert!(parse(data(bad).as_bytes()).is_err(), "BID/ORDER_POS without REF must be refused: {bad}");
        }
        let basket_bid = r#"<TRANSFER xmlns="http://www.interlis.ch/INTERLIS2.3"><DATASECTION><M.T BID="b1"><M.T.A TID="1" BID="b1"><N>x</N></M.T.A></M.T></DATASECTION></TRANSFER>"#;
        assert!(parse(basket_bid.as_bytes()).is_ok(), "basket and object BID remain accepted");
    }

    #[test]
    fn xtf_geometry_is_one_attribute_and_a_structure_with_data_is_not_geometry() {
        let point = |x: u8| format!("<COORD><C1>{x}</C1><C2>0</C2></COORD>");
        let (one, two) = (point(1), point(2));
        let xtf = data(&format!(
            r#"<M.T.A TID="1"><P>{one}</P><Q>{two}</Q><S><M.S><G>{one}</G><V>x</V></M.S></S></M.T.A><M.T.A TID="2"><Q>{two}</Q></M.T.A>"#
        ));
        let layers = parse(xtf.as_bytes()).unwrap();
        let a = &layers[0];
        assert!(matches!(&a.features[0].geometry, Some(Geometry::Point(c)) if c.x == 1.0));
        assert!(a.features[1].geometry.is_none(), "another attribute does not stand in for the geometry");
        assert_eq!(text(a, "Q", 1), r#"{"COORD":[{"C1":["2"],"C2":["0"]}]}"#);
        assert_eq!(text(a, "S", 0), r#"[{"M.S":{"G":{"COORD":[{"C1":["1"],"C2":["0"]}]},"V":"x"}}]"#);
        let hidden = r#"<M.T.A TID="1"><S><M.S><V>x</V><G><COORD><C1>NaN</C1><C2>0</C2></COORD></G></M.S></S></M.T.A>"#;
        assert!(parse(data(hidden).as_bytes()).is_err(), "geometry after other data is still checked");
        let empty = parse(data(r#"<M.T.A TID="1"><N></N></M.T.A>"#).as_bytes()).unwrap();
        assert_eq!(text(&empty[0], "N", 0), "", "an empty value keeps its column");
        let cut = "<CLIPPED><COORD><C1>0</C1><C2>0</C2></COORD><COORD><C1>1</C1><C2>0</C2></COORD></CLIPPED>";
        let layers = parse(data(&format!(r#"<M.T.A TID="1"><G><POLYLINE>{cut}{cut}</POLYLINE></G></M.T.A>"#)).as_bytes()).unwrap();
        assert!(matches!(&layers[0].features[0].geometry, Some(Geometry::MultiLineString(l)) if l.len() == 2));
        let mixed = data(&format!(r#"<M.T.A TID="1"><G><POLYLINE>{one}{cut}</POLYLINE></G></M.T.A>"#));
        assert!(parse(mixed.as_bytes()).is_err(), "points beside CLIPPED parts are not dropped");
    }

    #[test]
    fn xtf_changes_and_content_outside_the_coding_are_refused() {
        for body in [
            r#"<DELETE TID="1"/>"#,
            r#"<SETORDERPOS TID="1"/>"#,
            r#"<M.T.A TID="1" OPERATION="DELETE"/>"#,
            r#"<M.T.A TID="1"><N>x</N><N>y</N></M.T.A>"#,
            r#"<M.T.A TID="1"><S><M.S><V>x</V><V>y</V></M.S></S></M.T.A>"#,
            r#"<M.T.A TID="1"><S><V>x</V></S></M.T.A>"#,
            r#"<M.T.A TID="1"><B><XMLBLBOX><a/></XMLBLBOX></B></M.T.A>"#,
            r#"<M.T.A TID="1"><R REF="p"><M.T.As/><M.T.As/></R></M.T.A>"#,
            r#"<M.T.A TID="1"><L><M.T.B REF="p"/></L></M.T.A>"#,
            r#"<M.T.A TID="1"><R REF="p"><N>x</N></R></M.T.A>"#,
            r#"<M.T.A TID="1"><R REF="p">x</R></M.T.A>"#,
            r#"<M.T.A TID="1"><S><M.S>x</M.S></S></M.T.A>"#,
            r#"<M.T.A TID="1">x<N>1</N></M.T.A>"#,
            r#"<M.T.A TID="1"><S>x<M.S/></S></M.T.A>"#,
            r#"<M.T.A TID="1"><G><COORD><C1>0</C1><C2>0</C2><C2>1</C2></COORD></G></M.T.A>"#,
            r#"<M.T.A TID="1"><G><COORD><C1>0</C1><C2>0</C2><H>1</H></COORD></G></M.T.A>"#,
            r#"<M.T.A TID="1"><G><SURFACE><POLYLINE/></SURFACE></G></M.T.A>"#,
            r#"<M.T.A TID="1"><G><SURFACE><BOUNDARY><COORD/></BOUNDARY></SURFACE></G></M.T.A>"#,
            r#"junk<M.T.A TID="1"/>"#,
            r#"<![CDATA[x]]><M.T.A TID="1"/>"#,
            r#"&amp;<M.T.A TID="1"/>"#,
        ] {
            assert!(parse(data(body).as_bytes()).is_err(), "{body}");
        }
        let many_c1 = format!("<M.T.A TID=\"1\"><G><COORD>{}</COORD></G></M.T.A>", "<C1>0</C1>".repeat(5_000));
        assert!(parse(data(&many_c1).as_bytes()).is_err(), "repeated COORD components are refused in linear time");
        let in_datasection = data(r#"<M.T.A TID="1"/>"#).replace("<DATASECTION>", "<DATASECTION>junk");
        assert!(parse(in_datasection.as_bytes()).is_err(), "text directly inside DATASECTION");
        let in_transfer = data(r#"<M.T.A TID="1"/>"#).replace("<DATASECTION>", "junk<DATASECTION>");
        assert!(parse(in_transfer.as_bytes()).is_err(), "text directly inside TRANSFER before DATASECTION");
        let trailing = format!("{}garbage", data(r#"<M.T.A TID="1"/>"#));
        assert!(parse(trailing.as_bytes()).is_err(), "trailing text after TRANSFER");
        let leading = format!("garbage{}", data(r#"<M.T.A TID="1"/>"#));
        assert!(parse(leading.as_bytes()).is_err(), "leading text before TRANSFER");
        let with_header_and_bom = "\u{feff}<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<TRANSFER xmlns=\"http://www.interlis.ch/INTERLIS2.3\">\n  <HEADERSECTION VERSION=\"2.3\"><COMMENT>free text in header</COMMENT></HEADERSECTION>\n  <DATASECTION>\n    <M.T>\n      <M.T.A TID=\"1\"/>\n    </M.T>\n  </DATASECTION>\n</TRANSFER>\n";
        assert!(parse(with_header_and_bom.as_bytes()).is_ok(), "BOM, XML decl, header text, and indentation pass");
        let indented = r#"<TRANSFER xmlns="http://www.interlis.ch/INTERLIS2.3"><DATASECTION>  <M.T>  <M.T.A TID="1"/>  </M.T>  </DATASECTION></TRANSFER>"#;
        assert!(parse(indented.as_bytes()).is_ok(), "whitespace indentation in DATASECTION and basket passes");
        let update = data(r#"<M.T.A TID="1"/>"#).replace("<M.T>", r#"<M.T KIND="UPDATE">"#);
        assert!(parse(update.as_bytes()).is_err());
        let latin1 = format!(r#"<?xml version="1.0" encoding="ISO-8859-1"?>{}"#, data(r#"<M.T.A TID="1"/>"#));
        assert!(parse(latin1.as_bytes()).is_err());
        let mut bytes = data(r#"<M.T.A TID="1"><N>x</N></M.T.A>"#).into_bytes();
        let at = bytes.windows(3).position(|w| w == b">x<").unwrap();
        bytes[at + 1] = 0xf1;
        assert!(parse(bytes.as_slice()).is_err(), "bytes that are not UTF-8 are not guessed");
    }

    #[test]
    fn xtf_surfaces_keep_clipped_parts_skip_line_attributes_and_refuse_broken_rings() {
        let line = |points: &str| format!("<POLYLINE>{points}</POLYLINE>");
        let surface = |inner: &str| data(&format!(r#"<M.T.A TID="1"><G><SURFACE>{inner}</SURFACE></G></M.T.A>"#));
        let closed = square([(0., 0.), (1., 0.), (1., 1.), (0., 0.)]);
        let clipped = format!("<CLIPPED><BOUNDARY>{}</BOUNDARY></CLIPPED>", line(&format!("<LINEATTR/>{closed}")));
        let layers = parse(surface(&clipped.repeat(2)).as_bytes()).unwrap();
        let Some(Geometry::MultiPolygon(polygons)) = &layers[0].features[0].geometry else { panic!("expected a MultiPolygon") };
        assert_eq!(polygons.len(), 2);
        let refused = |lines: String| assert!(parse(surface(&format!("<BOUNDARY>{lines}</BOUNDARY>")).as_bytes()).is_err(), "{lines}");
        refused(line(&square([(0., 0.), (1., 0.), (1., 1.), (0., 1.)])));
        refused(line(&square([(0., 0.), (1., 0.), (0., 0.), (0., 0.)])));
        refused(line(&square([(0., 0.), (0., 0.), (0., 0.), (0., 0.)])));
        let wall: String = [(0, 0), (10, 0), (10, 5), (0, 5), (0, 0)]
            .iter()
            .map(|(x, z)| format!("<COORD><C1>{x}</C1><C2>0</C2><C3>{z}</C3></COORD>"))
            .collect();
        assert!(parse(surface(&format!("<BOUNDARY>{}</BOUNDARY>", line(&wall))).as_bytes()).is_ok(), "a vertical wall");
        let apart = "<COORD><C1>5</C1><C2>5</C2></COORD><COORD><C1>0</C1><C2>0</C2></COORD>";
        refused(line("<COORD><C1>0</C1><C2>0</C2></COORD><COORD><C1>1</C1><C2>0</C2></COORD>") + &line(apart));
    }

    #[test]
    fn xtf_has_one_root_and_only_a_real_root_is_recognised() {
        let whole = data(r#"<M.T.A TID="1"><N>x</N></M.T.A>"#);
        for extra in ["<x/>", "<TRANSFER></TRANSFER>"] {
            assert!(parse(format!("{whole}{extra}").as_bytes()).is_err(), "{extra}");
        }
        assert!(!looks_like(b"<gpx><!-- <TRANSFER xmlns=\"http://www.interlis.ch/INTERLIS2.3\"> --></gpx>"));
        assert!(!looks_like(b"<a><TRANSFER xmlns=\"http://www.interlis.ch/INTERLIS2.3\"/></a>"));
    }

    #[test]
    fn xtf_reads_from_memory_as_from_a_path() {
        let file = std::env::temp_dir().join(format!("terrio-interlis-{}.xtf", std::process::id()));
        std::fs::write(&file, XTF).unwrap();
        let from_path = read(file.to_str().unwrap());
        std::fs::remove_file(&file).unwrap();
        assert_eq!(from_path.unwrap().len(), 2);
        assert_eq!(read_bytes(XTF.as_bytes()).unwrap().len(), 2);
        assert!(check_size(super::super::citygml::MAX_INPUT_BYTES).is_ok());
        assert!(matches!(check_size(super::super::citygml::MAX_INPUT_BYTES + 1), Err(Error::ResourceLimit(_))));
    }

    #[test]
    fn xtf_non_xml_file_fails_as_invalid_data() {
        let file = std::env::temp_dir().join(format!("terrio-interlis-sonar-{}.xtf", std::process::id()));
        // Triton sonar XTF header starts with FileFormat = 123 (0x7B), not XML `<`.
        std::fs::write(&file, [0x7b, 0x00, 0x00, 0x00]).unwrap();
        let err = read(file.to_str().unwrap()).unwrap_err();
        std::fs::remove_file(&file).unwrap();
        assert!(matches!(err, Error::InvalidData(_)), "expected InvalidData, got {err:?}");
    }

    #[test]
    fn xtf_an_attribute_named_tid_keeps_the_identifier_and_never_merges_with_another_column() {
        let wrap = |o: &str| {
            format!(r#"<TRANSFER xmlns="http://www.interlis.ch/INTERLIS2.3"><DATASECTION><M.T BID="b">{o}</M.T></DATASECTION></TRANSFER>"#)
        };
        let layers = parse(wrap(r#"<M.T.A TID="abc"><TID>42</TID></M.T.A>"#).as_bytes()).unwrap();
        let names: Vec<&str> = layers[0].schema.fields().iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["TID", "TID_1"]);
        let e = parse(wrap(r#"<M.T.A TID="abc"><TID>1</TID><TID_1>2</TID_1></M.T.A>"#).as_bytes()).err().unwrap().to_string();
        assert!(e.contains("TID_1"), "{e}");
        // The same when the two attributes are in different objects of the layer, in either order.
        for (first, second) in [("TID", "TID_1"), ("TID_1", "TID")] {
            let xtf = wrap(&format!(r#"<M.T.A TID="a"><{first}>1</{first}></M.T.A><M.T.A TID="b"><{second}>2</{second}></M.T.A>"#));
            let e = parse(xtf.as_bytes()).err().unwrap().to_string();
            assert!(e.contains("TID_1"), "{e}");
        }
    }

    #[test]
    fn xtf_arc_segments_are_parsed_and_invalid_leading_arc_refused() {
        let bad = r#"<TRANSFER xmlns="http://www.interlis.ch/INTERLIS2.3"><DATASECTION><M.T><M.T.A TID="1"><G><SURFACE><BOUNDARY><POLYLINE><ARC/></POLYLINE></BOUNDARY></SURFACE></G></M.T.A></M.T></DATASECTION></TRANSFER>"#;
        assert!(parse(bad.as_bytes()).is_err());

        let xtf = r#"<TRANSFER xmlns="http://www.interlis.ch/INTERLIS2.3"><DATASECTION><M.T>
            <M.T.Line TID="1"><G><POLYLINE>
                <COORD><C1>0</C1><C2>0</C2></COORD>
                <COORD><C1>10</C1><C2>0</C2></COORD>
                <ARC><C1>20</C1><C2>0</C2><A1>15</A1><A2>5</A2></ARC>
            </POLYLINE></G></M.T.Line>
            <M.T.Parcel TID="2"><G><SURFACE><BOUNDARY><POLYLINE>
                <COORD><C1>0</C1><C2>0</C2></COORD>
                <COORD><C1>4</C1><C2>0</C2></COORD>
                <ARC><C1>4</C1><C2>2</C2><A1>5</A1><A2>1</A2></ARC>
                <COORD><C1>0</C1><C2>2</C2></COORD>
                <COORD><C1>0</C1><C2>0</C2></COORD>
            </POLYLINE></BOUNDARY></SURFACE></G></M.T.Parcel>
        </M.T></DATASECTION></TRANSFER>"#;
        let layers = parse(xtf.as_bytes()).unwrap();
        let line_layer = layers.iter().find(|l| l.name == "T.Line").unwrap();
        assert!(matches!(
            &line_layer.features[0].geometry,
            Some(Geometry::MultiCurve(cs)) if matches!(&cs[0], crate::vector::Curve::CompoundCurve(segs) if segs.len() == 2)
        ));
        let parcel_layer = layers.iter().find(|l| l.name == "T.Parcel").unwrap();
        assert!(matches!(
            &parcel_layer.features[0].geometry,
            Some(Geometry::MultiSurface(ss)) if matches!(&ss[0], crate::vector::Surface::CurvePolygon { exterior: crate::vector::Curve::CompoundCurve(segs), .. } if segs.len() == 3)
        ));
    }

    #[test]
    fn xtf_unexpected_top_level_sections_in_transfer_are_refused() {
        let with_section = r#"<TRANSFER xmlns="http://www.interlis.ch/INTERLIS2.3"><FOO><M.T.A TID="1"/></FOO><DATASECTION><M.T><M.T.A TID="2"/></M.T></DATASECTION></TRANSFER>"#;
        let err = parse(with_section.as_bytes()).unwrap_err();
        assert!(matches!(err, Error::InvalidData(_)), "expected InvalidData, got {err:?}");
        assert!(err.to_string().contains("unexpected FOO in TRANSFER"), "{err}");

        let with_empty = r#"<TRANSFER xmlns="http://www.interlis.ch/INTERLIS2.3"><FOO/><DATASECTION><M.T><M.T.A TID="2"/></M.T></DATASECTION></TRANSFER>"#;
        let err = parse(with_empty.as_bytes()).unwrap_err();
        assert!(matches!(err, Error::InvalidData(_)), "expected InvalidData, got {err:?}");
        assert!(err.to_string().contains("unexpected FOO in TRANSFER"), "{err}");

        let with_empty_header = r#"<TRANSFER xmlns="http://www.interlis.ch/INTERLIS2.3"><HEADERSECTION/><DATASECTION><M.T><M.T.A TID="2"/></M.T></DATASECTION></TRANSFER>"#;
        assert!(parse(with_empty_header.as_bytes()).is_ok());
    }

    #[test]
    fn xtf_objects_directly_inside_datasection_are_refused() {
        for stray in [r#"<M.T.A TID="1"/>"#, r#"<M.T.A TID="1"><N>x</N></M.T.A>"#] {
            let xtf = format!(
                r#"<TRANSFER xmlns="http://www.interlis.ch/INTERLIS2.3"><DATASECTION>{stray}<M.T><M.T.A TID="2"/></M.T></DATASECTION></TRANSFER>"#
            );
            let err = parse(xtf.as_bytes()).unwrap_err();
            assert!(matches!(err, Error::InvalidData(_)), "expected InvalidData for {stray}, got {err:?}");
            assert!(err.to_string().contains("an object outside a basket"), "{err}");
        }
    }

    #[test]
    fn xtf_reference_attribute_with_geometry_link_keeps_ref_and_is_not_layer_geometry() {
        let xtf = data(
            r#"<M.T.A TID="1"><R REF="p"><M.T.As><G><COORD><C1>1</C1><C2>2</C2></COORD></G></M.T.As></R><P><COORD><C1>3</C1><C2>4</C2></COORD></P></M.T.A>"#,
        );
        let layers = parse(xtf.as_bytes()).unwrap();
        let a = &layers[0];
        assert_eq!(text(a, "R", 0), r#"{"REF":"p","M.T.As":{"G":{"COORD":[{"C1":["1"],"C2":["2"]}]}}}"#);
        assert!(matches!(&a.features[0].geometry, Some(Geometry::Point(c)) if c.x == 3.0 && c.y == 4.0));

        let ref_only = data(r#"<M.T.A TID="1"><R REF="p"><M.T.As><G><COORD><C1>1</C1><C2>2</C2></COORD></G></M.T.As></R></M.T.A>"#);
        let layers = parse(ref_only.as_bytes()).unwrap();
        assert!(layers[0].features[0].geometry.is_none());
        assert_eq!(text(&layers[0], "R", 0), r#"{"REF":"p","M.T.As":{"G":{"COORD":[{"C1":["1"],"C2":["2"]}]}}}"#);

        let bad_link_coord = data(r#"<M.T.A TID="1"><R REF="p"><M.T.As><G><COORD><C1>NaN</C1><C2>2</C2></COORD></G></M.T.As></R></M.T.A>"#);
        assert!(parse(bad_link_coord.as_bytes()).is_err(), "geometry inside a REF link is still validated");
    }
}
