// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! INTERLIS 2.3 transfer files (XTF), read without the INTERLIS model (`.ili`).
//!
//! One layer per class, named `Topic.Class`, with one feature per object. Without the model the
//! values cannot be typed, so every simple attribute is `Text`; what the file shows is kept:
//!
//! - `TID`, the object's identifier, is the first field.
//! - A reference (`<cr_interesado REF="uuid"/>`) or an OID attribute is the identifier as text.
//!   Text is kept as written, spaces included.
//! - A structure or a list is JSON text (`Json` field): an object keyed by element name, or, when
//!   structures of different types are listed together, an array that keeps their order. The
//!   `TID`, `BID`, `OID`, `REF` and `ORDER_POS` of a nested element with content are keys of its
//!   object. The `BID` and `ORDER_POS` of a reference without content are not kept.
//! - The first geometry attribute (`SURFACE`, `POLYLINE` or `COORD` inside `GM_*` types) is the
//!   feature's geometry: surfaces as MultiPolygon, lines as MultiLineString, points as Point.
//!   Further geometry attributes are kept as JSON text.
//!
//! The file does not declare its CRS, so the layers have none. `ARC` segments are refused, not
//! flattened; the municipal exchange files of the IGAC have none. `LINEATTR` is skipped.
//!
//! Hostile or broken input is an error, never a crash: nesting is bounded as in the XML reader, a
//! file that ends inside an element or has a second root is refused, coordinates must be finite,
//! boundary pieces must connect into a closed ring, and degenerate lines and rings are refused.
//!
//! The whole dataset is held in memory. Input already in memory is limited to 256 MiB. A file read
//! from its path is not, and that includes the local copy of a remote one: municipal files are over
//! a gigabyte. A streaming reading (a feature at a time, as `gml_stream.rs`) is the next step.

use super::xml::{self, Element};
use crate::vector::open_ring;
use crate::{Error, Result};
use quick_xml::Reader;
use quick_xml::events::Event;
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::io::BufRead;
use wbvector::{Coord, Feature, FieldDef, FieldType, FieldValue, Geometry, Layer};

fn invalid(message: impl std::fmt::Display) -> Error {
    Error::InvalidData(format!("INTERLIS: {message}"))
}

/// Whether the start of a file is an INTERLIS 2 transfer: its root element is `TRANSFER` and
/// declares the INTERLIS 2 namespace. A mention in a comment or a deeper element does not count.
pub(crate) fn looks_like(head: &[u8]) -> bool {
    let text = String::from_utf8_lossy(&head[..head.len().min(4096)]);
    let mut reader = Reader::from_str(&text);
    loop {
        match reader.read_event() {
            Ok(Event::Start(e) | Event::Empty(e)) => {
                return e.local_name().into_inner() == "TRANSFER"
                    && e.attributes().flatten().any(|a| a.value.contains("www.interlis.ch/INTERLIS2"));
            }
            Ok(Event::Eof) | Err(_) => return false,
            Ok(_) => {}
        }
    }
}

/// Reads the layers of an XTF file.
pub(crate) fn read(path: &str) -> Result<Vec<Layer>> {
    parse(std::io::BufReader::with_capacity(1 << 20, std::fs::File::open(path)?))
}

/// Reads the layers of an XTF held in memory, which may come from anywhere: it is refused over the
/// size CityGML's reader accepts. A file read from its path is not limited.
pub(crate) fn read_bytes(bytes: &[u8]) -> Result<Vec<Layer>> {
    check_size(bytes.len())?;
    parse(bytes)
}

fn check_size(len: usize) -> Result<()> {
    if len > super::citygml::MAX_INPUT_BYTES {
        return Err(Error::ResourceLimit("INTERLIS: input in memory exceeds the 256 MiB XML limit".into()));
    }
    Ok(())
}

/// A feature being collected: its geometry and its values by field index, each flagged when it is
/// already JSON.
type Row = (Option<Geometry>, Vec<(usize, String, bool)>);

/// A layer being collected: its fields as they appear, and its rows.
#[derive(Default)]
struct Collected {
    name: String,
    /// The field names, and whether any value is a structure (JSON).
    fields: Vec<(String, bool)>,
    index: HashMap<String, usize>,
    rows: Vec<Row>,
}

impl Collected {
    fn field(&mut self, name: &str, json: bool) -> usize {
        let i = *self.index.entry(name.to_string()).or_insert_with(|| {
            self.fields.push((name.to_string(), false));
            self.fields.len() - 1
        });
        self.fields[i].1 |= json;
        i
    }

    fn into_layer(self) -> Layer {
        let mut layer = Layer::new(&self.name);
        for (name, json) in &self.fields {
            layer.add_field(FieldDef::new(name, if *json { FieldType::Json } else { FieldType::Text }));
        }
        for (fid, (geometry, values)) in self.rows.into_iter().enumerate() {
            let mut attributes = vec![FieldValue::Null; self.fields.len()];
            for (i, v, json) in values {
                // A plain value in a `Json` column has to be a JSON string.
                let v = if self.fields[i].1 && !json { Value::String(v).to_string() } else { v };
                attributes[i] = FieldValue::Text(v);
            }
            layer.push(Feature { fid: fid as u64, geometry, attributes });
        }
        layer
    }
}

fn parse<R: BufRead>(input: R) -> Result<Vec<Layer>> {
    let mut reader = Reader::from_reader(input);
    let mut buf = Vec::new();
    // TRANSFER (depth 0) > DATASECTION > basket > object: an object opens at depth 3.
    let mut depth = 0usize;
    // The header (`HEADERSECTION > MODELS > MODEL`) is also three deep, but holds no objects.
    let mut in_data = false;
    let mut rooted = false;
    let mut open: Vec<Element> = Vec::new();
    let mut layers: Vec<Collected> = Vec::new();
    let mut by_name: HashMap<String, usize> = HashMap::new();
    loop {
        let event = reader.read_event_into(&mut buf).map_err(|e| invalid(format!("XML at byte {}: {e}", reader.buffer_position())))?;
        if depth == 0
            && let Event::Start(e) | Event::Empty(e) = &event
        {
            if rooted {
                return Err(invalid("there is more than one root element"));
            }
            if e.local_name().into_inner() != "TRANSFER" {
                return Err(invalid("the root element is not TRANSFER"));
            }
            rooted = true;
        }
        match &event {
            Event::Start(e) => {
                if depth >= xml::MAX_DEPTH {
                    return Err(invalid(format!("elements nest deeper than {} levels", xml::MAX_DEPTH)));
                }
                if depth == 1 {
                    in_data = e.local_name().into_inner() == "DATASECTION";
                }
                if in_data && depth >= 3 {
                    open.push(xml::element(e, true)?);
                }
                depth += 1;
            }
            Event::Empty(e) if in_data && depth >= 3 => {
                let element = xml::element(e, true)?;
                match open.last_mut() {
                    Some(parent) => parent.children.push(element),
                    None => add_object(&mut layers, &mut by_name, &element)?,
                }
            }
            Event::End(_) => {
                depth = depth.saturating_sub(1);
                if in_data && depth >= 3 {
                    let element = open.pop().ok_or_else(|| invalid("unbalanced elements"))?;
                    match open.last_mut() {
                        Some(parent) => parent.children.push(element),
                        None => add_object(&mut layers, &mut by_name, &element)?,
                    }
                }
            }
            Event::Text(_) | Event::CData(_) | Event::GeneralRef(_) => {
                if let Some(top) = open.last_mut() {
                    xml::append_text(&mut top.text, &event, true)?;
                }
            }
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
    if layers.is_empty() {
        return Err(invalid("no objects found"));
    }
    Ok(layers.into_iter().map(Collected::into_layer).collect())
}

/// Adds an object (`Model.Topic.Class`) to the layer of its class.
fn add_object(layers: &mut Vec<Collected>, by_name: &mut HashMap<String, usize>, object: &Element) -> Result<()> {
    let parts: Vec<&str> = object.name.split('.').collect();
    let name = if parts.len() >= 2 { parts[parts.len() - 2..].join(".") } else { object.name.clone() };
    let at = *by_name.entry(name.clone()).or_insert_with(|| {
        layers.push(Collected { name, ..Default::default() });
        layers.len() - 1
    });
    let layer = &mut layers[at];
    let mut geometry = None;
    let mut values = Vec::new();
    if let Some(tid) = object.attr("TID") {
        values.push((layer.field("TID", false), tid.to_string(), false));
    }
    for attribute in &object.children {
        let mut found = Vec::new();
        for child in &attribute.children {
            collect(child, &mut found)?;
        }
        if !found.is_empty() && geometry.is_none() {
            geometry = Some(combine(found));
        } else if !attribute.children.is_empty() {
            values.push((layer.field(&attribute.name, true), to_json(attribute).to_string(), true));
        } else {
            let value = scalar(attribute);
            if !value.is_empty() {
                values.push((layer.field(&attribute.name, false), value.to_string(), false));
            }
        }
    }
    layer.rows.push((geometry, values));
    Ok(())
}

/// A geometry as the file gives it: a point, a line, or a surface as rings (outer first).
enum Part {
    Point(Coord),
    Line(Vec<Coord>),
    Surface(Vec<Vec<Coord>>),
}

/// Containers of geometry the INTERLIS geometry types wrap around `COORD`, `POLYLINE`, `SURFACE`.
fn wraps_geometry(e: &Element) -> bool {
    e.name.contains("GM_") || matches!(e.name.as_str(), "geometry" | "value" | "segments" | "sequence")
}

fn collect(e: &Element, out: &mut Vec<Part>) -> Result<()> {
    match e.name.as_str() {
        "COORD" => out.push(Part::Point(coord(e)?)),
        "POLYLINE" => out.push(Part::Line(polyline(e)?)),
        "SURFACE" => {
            // A clipped surface comes as several `CLIPPED` parts, each a polygon of its own.
            for part in std::iter::once(e).chain(e.children.iter().filter(|c| c.name == "CLIPPED")) {
                let rings: Vec<Vec<Coord>> = part.children.iter().filter(|c| c.name == "BOUNDARY").map(ring).collect::<Result<_>>()?;
                if !rings.is_empty() {
                    out.push(Part::Surface(rings));
                }
            }
        }
        _ if wraps_geometry(e) => {
            for child in &e.children {
                collect(child, out)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// The ring of a `BOUNDARY`, whose polylines are consecutive pieces of it.
fn ring(boundary: &Element) -> Result<Vec<Coord>> {
    let mut ring: Vec<Coord> = Vec::new();
    for line in boundary.children.iter().filter(|c| c.name == "POLYLINE") {
        let piece = polyline(line)?;
        if ring.last().is_some_and(|end| !same(end, &piece[0])) {
            return Err(invalid("the polylines of a BOUNDARY do not connect"));
        }
        let skip = usize::from(!ring.is_empty());
        ring.extend(piece.into_iter().skip(skip));
    }
    if ring.len() < 4 || !same(&ring[0], &ring[ring.len() - 1]) {
        return Err(invalid("a BOUNDARY does not close into a ring"));
    }
    let first = &ring[0];
    // In 3D: a vertical wall encloses an area although its points are in a line seen from above.
    let from_first = |p: &Coord| [p.x - first.x, p.y - first.y, p.z.unwrap_or(0.0) - first.z.unwrap_or(0.0)];
    let spans_area = ring.iter().map(from_first).find(|a| a.iter().any(|v| *v != 0.0)).is_some_and(|a| {
        ring.iter().map(from_first).any(|b| a[1] * b[2] != a[2] * b[1] || a[2] * b[0] != a[0] * b[2] || a[0] * b[1] != a[1] * b[0])
    });
    if !spans_area {
        return Err(invalid("a BOUNDARY encloses no area"));
    }
    Ok(ring)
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
    let x = number(e, "C1")?.ok_or_else(|| invalid("COORD without C1"))?;
    let y = number(e, "C2")?.ok_or_else(|| invalid("COORD without C2"))?;
    Ok(match number(e, "C3")? {
        Some(z) => Coord::xyz(x, y, z),
        None => Coord::xy(x, y),
    })
}

fn polyline(e: &Element) -> Result<Vec<Coord>> {
    let points: Vec<Coord> = e
        .children
        .iter()
        .filter(|c| c.name != "LINEATTR")
        .map(|c| match c.name.as_str() {
            "COORD" => coord(c),
            "ARC" => Err(invalid("ARC segments are not supported")),
            other => Err(invalid(format!("unexpected {other} in POLYLINE"))),
        })
        .collect::<Result<_>>()?;
    if points.iter().all(|p| same(p, &points[0])) {
        return Err(invalid("a POLYLINE needs at least 2 different points"));
    }
    Ok(points)
}

/// The geometry of the parts of one attribute: homogeneous parts as the multi-part type.
fn combine(parts: Vec<Part>) -> Geometry {
    let (mut points, mut lines, mut surfaces) = (Vec::new(), Vec::new(), Vec::new());
    for part in parts {
        match part {
            Part::Point(c) => points.push(c),
            Part::Line(l) => lines.push(l),
            Part::Surface(mut rings) => {
                let exterior = open_ring(rings.remove(0));
                surfaces.push((exterior, rings.into_iter().map(open_ring).collect()));
            }
        }
    }
    let mut geometries = Vec::new();
    match points.len() {
        0 => {}
        1 => geometries.push(Geometry::Point(points.remove(0))),
        _ => geometries.push(Geometry::MultiPoint(points)),
    }
    if !lines.is_empty() {
        geometries.push(Geometry::MultiLineString(lines));
    }
    if !surfaces.is_empty() {
        geometries.push(Geometry::MultiPolygon(surfaces));
    }
    if geometries.len() == 1 { geometries.remove(0) } else { Geometry::GeometryCollection(geometries) }
}

/// The value of an element without children: the identifier it refers to, or its text.
fn scalar(e: &Element) -> &str {
    e.attr("REF").or_else(|| e.attr("OID")).unwrap_or(&e.text)
}

/// An element as JSON. Without children it is its [`scalar`] value, or an object holding its `TID`
/// when that is all it has. With children it is an object, repeated children becoming a list;
/// structures of different types listed together become an array of one-key objects, which keeps
/// their order.
fn to_json(e: &Element) -> Value {
    if e.children.is_empty() {
        return match e.attr("TID") {
            Some(tid) if scalar(e).is_empty() => Value::Object(Map::from_iter([("TID".to_string(), Value::String(tid.to_string()))])),
            _ => Value::String(scalar(e).to_string()),
        };
    }
    let mut map = Map::new();
    for key in ["TID", "BID", "OID", "REF", "ORDER_POS"] {
        if let Some(value) = e.attr(key) {
            map.insert(key.to_string(), Value::String(value.to_string()));
        }
    }
    let names: HashSet<&str> = e.children.iter().map(|c| c.name.as_str()).collect();
    // Qualified names (`Model.Struct`) are the members of a list; plain ones are attributes.
    if names.len() > 1 && names.iter().all(|n| n.contains('.')) {
        let member = |c: &Element| Value::Object(Map::from_iter([(c.name.clone(), to_json(c))]));
        return Value::Array(e.children.iter().map(member).collect());
    }
    // A child's value may itself be a list, so what has become a list here is remembered.
    let mut lists = HashSet::new();
    for child in &e.children {
        let value = to_json(child);
        match map.get_mut(&child.name) {
            None => {
                map.insert(child.name.clone(), value);
            }
            Some(Value::Array(list)) if lists.contains(child.name.as_str()) => list.push(value),
            Some(first) => {
                *first = Value::Array(vec![first.take(), value]);
                lists.insert(child.name.as_str());
            }
        }
    }
    Value::Object(map)
}

#[cfg(test)]
mod tests {
    use super::*;

    const XTF: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<TRANSFER xmlns="http://www.interlis.ch/INTERLIS2.3"><HEADERSECTION VERSION="2.3"><MODELS><MODEL NAME="M" VERSION="1" URI="u"/></MODELS></HEADERSECTION><DATASECTION>
<M.T><M.T.Persona TID="p1"><Nombre>Ana &amp; Co</Nombre></M.T.Persona>
<M.T.Predio TID="a1">
  <Numero>001</Numero>
  <Propietario REF="p1"/>
  <Direccion><M.Ext><Via>Calle 1</Via><Via>Calle 2</Via></M.Ext></Direccion>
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
        assert_eq!(row.attributes[3], FieldValue::Text(r#"{"M.Ext":{"Via":["Calle 1","Calle 2"]}}"#.into()));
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
    fn xtf_is_recognised_by_its_transfer_root_not_by_a_mention_of_the_namespace() {
        assert!(looks_like(data("").as_bytes()));
        assert!(looks_like(b"<?xml version=\"1.0\"?>\n<TRANSFER xmlns=\"http://www.interlis.ch/INTERLIS2.3\">"));
        assert!(!looks_like(b"<?xml version=\"1.0\"?><!-- http://www.interlis.ch/INTERLIS2.3 --><gml:FeatureCollection/>"));
        assert!(!looks_like(b"<gpx version=\"1.1\"/>"));
    }

    fn text(layer: &Layer, field: &str, row: usize) -> String {
        let at = layer.schema.fields().iter().position(|f| f.name == field).unwrap();
        let FieldValue::Text(value) = &layer.features[row].attributes[at] else { panic!("{field} is not text") };
        value.clone()
    }

    #[test]
    fn xtf_identifiers_spaces_and_list_order_survive() {
        let xtf = data(concat!(
            r#"<M.T.A TID="1"><R REF="p1"/><O OID="o1"/><N>  Ana  </N><S><M.S TID="s1"><V> x </V></M.S></S>"#,
            r#"<E REF="p2"><Note>n</Note></E><L><M.A><V>1</V></M.A><M.B><V>2</V></M.B><M.A><V>3</V></M.A></L></M.T.A>"#,
            r#"<M.T.A TID="2"><R REF="p3"><Note>m</Note></R></M.T.A>"#
        ));
        let layers = parse(xtf.as_bytes()).unwrap();
        let a = &layers[0];
        assert_eq!(text(a, "R", 0), r#""p1""#, "a plain value in a Json column is a JSON string");
        assert_eq!(text(a, "R", 1), r#"{"REF":"p3","Note":"m"}"#);
        assert_eq!(text(a, "O", 0), "o1");
        assert_eq!(text(a, "N", 0), "  Ana  ");
        let mixed = data(r#"<M.T.A TID="1"><S><Via>A</Via><Via>B</Via><Numero>3</Numero></S></M.T.A>"#);
        assert_eq!(text(&parse(mixed.as_bytes()).unwrap()[0], "S", 0), r#"{"Via":["A","B"],"Numero":"3"}"#);
        let lists = "<L><M.A><V>1</V></M.A><M.B><V>2</V></M.B></L>";
        let twice = data(&format!(r#"<M.T.A TID="1"><S>{lists}{lists}</S></M.T.A>"#));
        let one = r#"[{"M.A":{"V":"1"}},{"M.B":{"V":"2"}}]"#;
        assert_eq!(text(&parse(twice.as_bytes()).unwrap()[0], "S", 0), format!(r#"{{"L":[{one},{one}]}}"#));
        assert_eq!(text(a, "S", 0), r#"{"M.S":{"TID":"s1","V":" x "}}"#);
        assert_eq!(text(a, "E", 0), r#"{"REF":"p2","Note":"n"}"#);
        assert_eq!(text(a, "L", 0), r#"[{"M.A":{"V":"1"}},{"M.B":{"V":"2"}},{"M.A":{"V":"3"}}]"#);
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
        refused(line(&square([(0., 0.), (1., 0.), (2., 0.), (0., 0.)])));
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
        assert_eq!(read_bytes(XTF.as_bytes()).unwrap().len(), 2);
        assert!(check_size(super::super::citygml::MAX_INPUT_BYTES).is_ok());
        assert!(matches!(check_size(super::super::citygml::MAX_INPUT_BYTES + 1), Err(Error::ResourceLimit(_))));
    }

    #[test]
    fn xtf_arc_segments_are_refused() {
        let xtf = r#"<TRANSFER><DATASECTION><M.T><M.T.A TID="1"><G><SURFACE><BOUNDARY><POLYLINE><ARC/></POLYLINE></BOUNDARY></SURFACE></G></M.T.A></M.T></DATASECTION></TRANSFER>"#;
        assert!(parse(xtf.as_bytes()).is_err());
    }
}
