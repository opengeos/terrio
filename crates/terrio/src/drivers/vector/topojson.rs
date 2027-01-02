// Written to match the behavior of:
//   GDAL v3.13.3 (the source read):
//     ogr/ogrsf_frmts/geojson/ogrtopojsonreader.cpp
//     ogr/ogrsf_frmts/geojson/ogrgeojsonreader.cpp (field typing, through the GeoJSON reader's)
//   Field types and values are validated against GDAL 3.13.2 (tests/data/geojson_lists).
// No code is translated from these sources.

//! TopoJSON, read as GDAL reads it and written without shared arcs.
//!
//! Each GeometryCollection object is a layer of its geometries; the other objects form a layer
//! named `TopoJSON`, as in GDAL, with the object's key as its `id`. Fields are `id` (a string)
//! and the properties, typed from their values as GDAL's GeoJSON reader types them, as GDAL's
//! TopoJSON reader does: arrays of integers, reals or strings are list fields (JSON text whose
//! OGR list type [`crate::VectorDataset::ogr_type`] reports), other arrays and objects JSON text.
//! The CRS is the one a GeoJSON 2008 `crs` member of the topology names, as GDAL reads it;
//! without one, EPSG:4326 when every coordinate is a longitude/latitude, and unknown otherwise.
//!
//! Writing names the layers' CRS in a `crs` member (TopoJSON has no default CRS, and GDAL, which
//! has no TopoJSON writer, reads the member): `urn:ogc:def:crs:OGC:1.3:CRS84` for EPSG:4326,
//! `urn:ogc:def:crs:EPSG::<code>` for the others.

use super::geojson::{SchemaScan, property_value};
use super::geojson_lists::State;
use crate::crs::SpatialRef;
use crate::vector::{Coord, Feature, FieldDef, FieldType, FieldValue, Geometry, Layer, Ring};
use crate::{Error, Result};
use serde_json::{Map, Value, json};

/// Reads a TopoJSON file.
pub fn read(path: &str) -> Result<Vec<Layer>> {
    parse(&std::fs::read(path)?)
}

/// Maximum bytes of emitted coordinates per TopoJSON parse (a fixed cap, independent of host memory).
const MAX_COORD_BYTES: usize = 256 * 1024 * 1024;

#[cfg(test)]
#[test]
fn atlas_fixtures_remain_below_the_expansion_limit() {
    let Ok(dir) = std::env::var("TERRIO_TEST_DATA") else { return };
    for (name, features) in [("world-110m.topojson", 178), ("us-states-10m.topojson", 57)] {
        let path = std::path::Path::new(&dir).join(name);
        let layers = read(path.to_str().unwrap()).unwrap();
        assert_eq!(layers.iter().map(Layer::len).sum::<usize>(), features, "{name}");
        let coords: usize = layers
            .iter()
            .flat_map(|layer| &layer.features)
            .filter_map(|feature| feature.geometry.as_ref())
            .map(crate::vector::coord_count)
            .sum();
        eprintln!("{name}: {coords} expanded coordinates");
        assert!(coords > 0 && coords <= MAX_COORD_BYTES / std::mem::size_of::<Coord>());
    }
}

struct Topology {
    arcs: Vec<Vec<Coord>>,
    transform: Option<([f64; 2], [f64; 2])>,
    coords: usize,
    max_coords: usize,
}

impl Topology {
    fn charge_coords(&mut self, n: usize) -> Result<()> {
        let next = self.coords.saturating_add(n);
        if next > self.max_coords {
            return Err(Error::ResourceLimit(format!("TopoJSON: expanded coordinates exceed the {} coordinate limit", self.max_coords)));
        }
        self.coords = next;
        Ok(())
    }

    fn position(&mut self, v: &Value) -> Result<Option<Coord>> {
        let Some(a) = v.as_array() else { return Ok(None) };
        let (Some(x), Some(y)) = (a.first().and_then(Value::as_f64), a.get(1).and_then(Value::as_f64)) else {
            return Ok(None);
        };
        self.charge_coords(1)?;
        let (x, y) = match self.transform {
            Some((s, t)) => (x * s[0] + t[0], y * s[1] + t[1]),
            None => (x, y),
        };
        Ok(Some(Coord { x, y, z: a.get(2).and_then(Value::as_f64), m: None }))
    }

    /// The coordinates of a line made of arcs (a negative index `~i` is arc `i` reversed).
    fn line(&mut self, arcs: &Value) -> Result<Vec<Coord>> {
        let mut out: Vec<Coord> = Vec::new();
        for i in arcs.as_array().into_iter().flatten().filter_map(Value::as_i64) {
            let (idx, reversed) = if i < 0 { ((!i) as usize, true) } else { (i as usize, false) };
            let Some(arc_len) = self.arcs.get(idx).map(Vec::len) else { continue };
            // Consecutive arcs share their end and start points.
            let skip = usize::from(!out.is_empty());
            let added = arc_len.saturating_sub(skip);
            self.charge_coords(added)?;
            let arc = &self.arcs[idx];
            if reversed {
                out.extend(arc.iter().rev().skip(skip).cloned());
            } else {
                out.extend(arc.iter().skip(skip).cloned());
            }
        }
        Ok(out)
    }

    fn ring(&mut self, arcs: &Value) -> Result<Ring> {
        Ok(crate::vector::open_ring(self.line(arcs)?))
    }

    /// A polygon's rings, without degenerate rings of fewer than three points (dropped by GDAL).
    fn polygon(&mut self, rings: &Value) -> Result<Option<(Ring, Vec<Ring>)>> {
        let Some(items) = rings.as_array() else { return Ok(None) };
        let mut exterior = None;
        let mut interiors = Vec::new();
        for r in items {
            let ring = self.ring(r)?;
            if ring.len() < 3 {
                continue;
            }
            if exterior.is_none() {
                exterior = Some(ring);
            } else {
                interiors.push(ring);
            }
        }
        Ok(exterior.map(|ext| (ext, interiors)))
    }

    fn geometry(&mut self, g: &Value) -> Result<Option<Geometry>> {
        let Some(kind) = g["type"].as_str() else { return Ok(None) };
        Ok(Some(match kind {
            "Point" => {
                let Some(p) = self.position(&g["coordinates"])? else { return Ok(None) };
                Geometry::Point(p)
            }
            "MultiPoint" => {
                let mut pts = Vec::new();
                for p in g["coordinates"].as_array().into_iter().flatten() {
                    if let Some(c) = self.position(p)? {
                        pts.push(c);
                    }
                }
                Geometry::MultiPoint(pts)
            }
            "LineString" => Geometry::LineString(self.line(&g["arcs"])?),
            "MultiLineString" => {
                let mut lines = Vec::new();
                for a in g["arcs"].as_array().into_iter().flatten() {
                    lines.push(self.line(a)?);
                }
                Geometry::MultiLineString(lines)
            }
            "Polygon" => {
                let Some((exterior, interiors)) = self.polygon(&g["arcs"])? else { return Ok(None) };
                Geometry::Polygon { exterior, interiors }
            }
            "MultiPolygon" => {
                let mut polys = Vec::new();
                for p in g["arcs"].as_array().into_iter().flatten() {
                    if let Some(poly) = self.polygon(p)? {
                        polys.push(poly);
                    }
                }
                Geometry::MultiPolygon(polys)
            }
            "GeometryCollection" => {
                let mut geoms = Vec::new();
                for p in g["geometries"].as_array().into_iter().flatten() {
                    if let Some(geom) = self.geometry(p)? {
                        geoms.push(geom);
                    }
                }
                Geometry::GeometryCollection(geoms)
            }
            _ => return Ok(None),
        }))
    }
}

/// A geometry object, with the key it has when it is a top-level object.
type Member<'a> = (Option<String>, &'a Value);

/// Parses TopoJSON text.
pub fn parse(bytes: &[u8]) -> Result<Vec<Layer>> {
    let doc: Value = serde_json::from_slice(bytes).map_err(|e| Error::InvalidData(format!("TopoJSON: {e}")))?;
    if doc["type"] != "Topology" {
        return Err(Error::InvalidData("TopoJSON: not a Topology".into()));
    }
    let transform = doc["transform"].as_object().and_then(|t| {
        let pair = |k: &str| -> Option<[f64; 2]> { Some([t.get(k)?.get(0)?.as_f64()?, t.get(k)?.get(1)?.as_f64()?]) };
        Some((pair("scale")?, pair("translate")?))
    });
    let crs = super::geojson::read_crs_member(doc.get("crs"), "TopoJSON")?;
    let max_coords = (MAX_COORD_BYTES / std::mem::size_of::<Coord>()).max(1);
    let mut topo = Topology { arcs: Vec::new(), transform, coords: 0, max_coords };
    // Quantized arcs are delta-encoded.
    for arc in doc["arcs"].as_array().into_iter().flatten() {
        let mut pts = Vec::new();
        let (mut x, mut y) = (0.0, 0.0);
        for p in arc.as_array().into_iter().flatten() {
            let (Some(dx), Some(dy)) = (p.get(0).and_then(Value::as_f64), p.get(1).and_then(Value::as_f64)) else { continue };
            let z = p.get(2).and_then(Value::as_f64);
            pts.push(match transform {
                Some((s, t)) => {
                    x += dx;
                    y += dy;
                    Coord { x: x * s[0] + t[0], y: y * s[1] + t[1], z, m: None }
                }
                None => Coord { x: dx, y: dy, z, m: None },
            });
        }
        topo.arcs.push(pts);
    }

    let mut groups: Vec<(String, Vec<Member>)> = Vec::new();
    let mut loose: Vec<Member> = Vec::new();
    for (key, obj) in doc["objects"].as_object().into_iter().flatten() {
        if obj["type"] == "GeometryCollection" {
            let members = obj["geometries"].as_array().into_iter().flatten().map(|g| (None, g)).collect();
            groups.push((key.clone(), members));
        } else {
            loose.push((Some(key.clone()), obj));
        }
    }
    if !loose.is_empty() {
        groups.push(("TopoJSON".into(), loose));
    }

    let mut layers = Vec::new();
    for (name, members) in groups {
        let mut layer = Layer::new(&name);
        layer.add_field(FieldDef::new("id", FieldType::Text));
        // GDAL's TopoJSON reader types properties with its GeoJSON reader's code.
        let mut scan = SchemaScan::topojson();
        for (_, g) in &members {
            if let Some(props) = g["properties"].as_object() {
                scan.add_properties(props);
            }
        }
        // The list type of each field that holds lists, by field index.
        let mut lists: Vec<Option<State>> = vec![None];
        let mut list_types = Vec::new();
        for (k, t, list) in scan.property_fields() {
            if layer.schema.field_index(k).is_none() {
                layer.add_field(FieldDef::new(k, t));
                lists.push(list);
                if let Some(ogr) = list.and_then(State::list_type) {
                    list_types.push((k.to_string(), ogr));
                }
            }
        }
        if !list_types.is_empty() {
            super::geojson::declare_list_types(&layer.name, list_types);
        }
        let mut lonlat = true;
        for (fid, (key, g)) in members.iter().enumerate() {
            let mut attrs = vec![FieldValue::Null; layer.schema.len()];
            let id = match &g["id"] {
                Value::String(s) => Some(s.clone()),
                Value::Null => key.clone(),
                v => Some(v.to_string()),
            };
            attrs[0] = id.map_or(FieldValue::Null, FieldValue::Text);
            let props: &Map<String, Value> = match g["properties"].as_object() {
                Some(p) => p,
                None => &Map::new(),
            };
            for (k, v) in props {
                if let Some(i) = layer.schema.field_index(k).filter(|&i| i > 0) {
                    attrs[i] = property_value(v, layer.schema.fields()[i].field_type, lists[i]);
                }
            }
            let geometry = topo.geometry(g)?;
            if let Some(b) = geometry.as_ref().and_then(|g| g.bbox()) {
                lonlat &= b.min_x >= -180.0 && b.max_x <= 180.0 && b.min_y >= -90.0 && b.max_y <= 90.0;
            }
            layer.push(Feature { fid: fid as u64, geometry, attributes: attrs });
        }
        if let Some(crs) = &crs {
            crs.apply_to_layer(&mut layer);
        } else if lonlat && layer.features.iter().any(|f| f.geometry.is_some()) {
            layer.set_crs_epsg(Some(4326));
        }
        layers.push(layer);
    }
    Ok(layers)
}

pub(super) fn json_type(v: &Value) -> Option<FieldType> {
    Some(match v {
        Value::Null => return None,
        Value::Bool(_) => FieldType::Boolean,
        Value::Number(n) if n.is_i64() || n.is_u64() => FieldType::Integer,
        Value::Number(_) => FieldType::Float,
        Value::String(_) => FieldType::Text,
        _ => FieldType::Json,
    })
}

/// Merges the type of a field with the type of another of its values (`None` for nulls).
pub(super) fn widen(a: Option<FieldType>, b: Option<FieldType>) -> Option<FieldType> {
    match (a, b) {
        (a, None) => a,
        (None, b) => b,
        (Some(a), Some(b)) if a == b => Some(a),
        (Some(FieldType::Integer), Some(FieldType::Float)) | (Some(FieldType::Float), Some(FieldType::Integer)) => Some(FieldType::Float),
        _ => Some(FieldType::Text),
    }
}

/// Writes a layer as TopoJSON: one GeometryCollection object named after the layer, each line and
/// ring an arc of its own (no shared topology, no quantization), in two dimensions.
pub fn write(layer: &Layer, path: &str) -> Result<()> {
    write_layers(std::slice::from_ref(layer), path)
}

/// Writes layers as TopoJSON, one GeometryCollection object per layer.
pub fn write_layers(layers: &[Layer], path: &str) -> Result<()> {
    std::fs::write(path, to_string(layers)?)?;
    Ok(())
}

/// Encodes layers as a TopoJSON topology.
pub fn to_string(layers: &[Layer]) -> Result<String> {
    let crs_name = crs_name(layers)?;
    let mut arcs: Vec<Value> = Vec::new();
    let mut add = |cs: &[Coord], close: bool| -> Value {
        let mut pts: Vec<Value> = cs.iter().map(position).collect();
        if close && crate::vector::ring_needs_closing_xy(cs) {
            pts.push(position(&cs[0]));
        }
        arcs.push(Value::Array(pts));
        json!(arcs.len() - 1)
    };
    let mut objects = Map::new();
    for layer in layers {
        let mut geometries = Vec::new();
        for f in &layer.features {
            let mut g = match &f.geometry {
                Some(g) => encode(g, &mut add),
                None => json!({"type": null}),
            };
            let mut props = Map::new();
            for (d, v) in layer.schema.fields().iter().zip(&f.attributes) {
                if d.name == "id" {
                    if !v.is_null() {
                        g["id"] = field_json(v, d.field_type);
                    }
                    continue;
                }
                props.insert(d.name.clone(), field_json(v, d.field_type));
            }
            g["properties"] = Value::Object(props);
            geometries.push(g);
        }
        objects.insert(layer.name.clone(), json!({"type": "GeometryCollection", "geometries": geometries}));
    }
    let mut doc = json!({"type": "Topology", "objects": objects, "arcs": arcs});
    if let Some(name) = crs_name {
        doc["crs"] = json!({"type": "name", "properties": {"name": name}});
    }
    Ok(doc.to_string())
}

/// Names one shared CRS using the GeoJSON authority rules, including WGS 84 explicitly.
fn crs_name(layers: &[Layer]) -> Result<Option<String>> {
    let mut names = layers.iter().map(|layer| {
        if SpatialRef::from_layer(layer).is_unknown() {
            return Ok(None);
        }
        super::geojson::GeoJsonOptions::default()
            .crs_name(layer)
            .map(|name| Some(name.unwrap_or_else(|| "urn:ogc:def:crs:OGC:1.3:CRS84".into())))
            .map_err(|_| Error::Unsupported("TopoJSON cannot name this layer's CRS: use a format that stores CRS definitions".into()))
    });
    let first = names.next().transpose()?.flatten();
    for name in names {
        if name? != first {
            return Err(Error::Unsupported("TopoJSON layers must share the same CRS".into()));
        }
    }
    Ok(first)
}

/// A position: x and y only, as TopoJSON readers (GDAL's among them) expect.
fn position(c: &Coord) -> Value {
    json!([c.x, c.y])
}

fn field_json(v: &FieldValue, t: FieldType) -> Value {
    match v {
        FieldValue::Null => Value::Null,
        FieldValue::Integer(x) => json!(x),
        FieldValue::Float(x) => json!(x),
        FieldValue::Boolean(b) => json!(b),
        FieldValue::Text(s) if t == FieldType::Json => serde_json::from_str(s).unwrap_or_else(|_| json!(s)),
        FieldValue::Text(s) | FieldValue::Date(s) | FieldValue::DateTime(s) => json!(s),
        FieldValue::Blob(b) => json!(b.iter().map(|x| format!("{x:02X}")).collect::<String>()),
    }
}

fn encode(g: &Geometry, add: &mut impl FnMut(&[Coord], bool) -> Value) -> Value {
    if g.is_curved() {
        return encode(&g.to_linear(), add);
    }
    let polygon = |e: &Ring, hs: &[Ring], add: &mut dyn FnMut(&[Coord], bool) -> Value| -> Value {
        Value::Array(std::iter::once(e).chain(hs).map(|r| json!([add(&r.0, true)])).collect())
    };
    match g {
        Geometry::Point(c) => json!({"type": "Point", "coordinates": position(c)}),
        Geometry::MultiPoint(cs) => json!({"type": "MultiPoint", "coordinates": cs.iter().map(position).collect::<Vec<_>>()}),
        Geometry::LineString(cs) => json!({"type": "LineString", "arcs": [add(cs, false)]}),
        Geometry::MultiLineString(ls) => {
            json!({"type": "MultiLineString", "arcs": ls.iter().map(|l| json!([add(l, false)])).collect::<Vec<_>>()})
        }
        Geometry::Polygon { exterior, interiors } => json!({"type": "Polygon", "arcs": polygon(exterior, interiors, add)}),
        Geometry::MultiPolygon(ps) => {
            json!({"type": "MultiPolygon", "arcs": ps.iter().map(|(e, h)| polygon(e, h, add)).collect::<Vec<_>>()})
        }
        Geometry::GeometryCollection(gs) => {
            json!({"type": "GeometryCollection", "geometries": gs.iter().map(|g| encode(g, add)).collect::<Vec<_>>()})
        }
        Geometry::CircularString(_)
        | Geometry::CompoundCurve(_)
        | Geometry::CurvePolygon { .. }
        | Geometry::MultiCurve(_)
        | Geometry::MultiSurface(_) => unreachable!("linearized above"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_quantized_topology() {
        let t = br#"{"type":"Topology","transform":{"scale":[0.5,0.5],"translate":[10,20]},
            "objects":{"a":{"type":"GeometryCollection","geometries":[
              {"type":"Polygon","id":"x","arcs":[[0,1]],"properties":{"n":1,"f":true}},
              {"type":"LineString","arcs":[-2],"properties":{"n":2.5}}]},
             "b":{"type":"Point","coordinates":[2,2]}},
            "arcs":[[[0,0],[2,0],[0,2]],[[2,2],[-2,0],[0,-2]]]}"#;
        let layers = parse(t).unwrap();
        assert_eq!(layers.iter().map(|l| l.name.as_str()).collect::<Vec<_>>(), ["a", "TopoJSON"]);
        let a = &layers[0];
        assert_eq!(
            a.schema.fields().iter().map(|f| (f.name.as_str(), f.field_type)).collect::<Vec<_>>(),
            [("id", FieldType::Text), ("n", FieldType::Float), ("f", FieldType::Boolean)]
        );
        let Some(Geometry::Polygon { exterior, .. }) = &a.features[0].geometry else { panic!("no polygon") };
        let xy: Vec<(f64, f64)> = exterior.0.iter().map(|c| (c.x, c.y)).collect();
        assert_eq!(xy, [(10.0, 20.0), (11.0, 20.0), (11.0, 21.0), (10.0, 21.0)]);
        let Some(Geometry::LineString(l)) = &a.features[1].geometry else { panic!("no line") };
        assert_eq!((l[0].x, l[0].y), (10.0, 20.0));
        assert_eq!(layers[1].features[0].attributes[0], FieldValue::Text("b".into()));
        assert_eq!(a.crs_epsg(), Some(4326));

        let text = to_string(std::slice::from_ref(a)).unwrap();
        // GDAL reads EPSG:4326 from the crs member (it assumes no CRS without one).
        assert!(text.contains(r#""crs":{"type":"name","properties":{"name":"urn:ogc:def:crs:OGC:1.3:CRS84"}}"#), "{text}");
        let back = parse(text.as_bytes()).unwrap();
        assert_eq!(back[0].features[0].geometry, a.features[0].geometry);
        assert_eq!(back[0].features[0].attributes, a.features[0].attributes);
        assert_eq!(back[0].crs_epsg(), Some(4326));
    }

    #[test]
    fn array_properties_are_list_fields() {
        use crate::ops::vector_schema::{OgrFieldSubType, OgrFieldType, OgrType};
        // The reproduction of opengeos/terrio#1462, and the same properties on top-level objects
        // (the `TopoJSON` layer); GDAL 3.13.2 types both layers alike.
        let props = [
            json!({"ints": [1, 2], "reals": [1.5, 2.5], "strs": ["a", "b"], "n": 1}),
            json!({"ints": [3], "reals": [3.5], "strs": ["c"], "n": 2}),
        ];
        let geometries: Vec<Value> = props.iter().map(|p| json!({"type": "Point", "coordinates": [1, 2], "properties": p})).collect();
        let doc = json!({"type": "Topology", "arcs": [], "objects": {
            "pts": {"type": "GeometryCollection", "geometries": geometries},
            "a": geometries[0], "b": geometries[1]}});
        let ds = crate::memory::open_vector_bytes(doc.to_string().into_bytes(), "lists.topojson", &Default::default()).unwrap();
        assert_eq!(ds.layers.iter().map(|l| l.name.as_str()).collect::<Vec<_>>(), ["pts", "TopoJSON"]);
        for layer in &ds.layers {
            let types: Vec<(&str, OgrType)> =
                (0..layer.schema.len()).map(|i| (layer.schema.fields()[i].name.as_str(), ds.ogr_type(layer, i))).collect();
            let t = |field_type| OgrType { field_type, subtype: OgrFieldSubType::None };
            assert_eq!(
                types,
                [
                    ("id", t(OgrFieldType::String)),
                    ("ints", t(OgrFieldType::IntegerList)),
                    ("reals", t(OgrFieldType::RealList)),
                    ("strs", t(OgrFieldType::StringList)),
                    ("n", t(OgrFieldType::Integer))
                ],
                "{}",
                layer.name
            );
            assert_eq!(layer.features.iter().map(|f| f.fid).collect::<Vec<_>>(), [0, 1]);
            let second = &layer.features[1].attributes;
            assert_eq!(
                second[1..],
                [
                    FieldValue::Text("[3]".into()),
                    FieldValue::Text("[3.5]".into()),
                    FieldValue::Text("[\"c\"]".into()),
                    FieldValue::Integer(2)
                ]
            );
        }
        assert_eq!(ds.layers[1].features[1].attributes[0], FieldValue::Text("b".into()));
    }

    #[test]
    fn integers_at_the_ends_of_the_64_bit_range_stay_integers() {
        use crate::ops::vector_schema::OgrFieldType;
        // GDAL 3.13.2's TopoJSON reader reads them as integers, where its GeoJSON reader takes
        // `i64::MIN` for a clamped real.
        let (min, max) = (i64::MIN, i64::MAX);
        let props =
            [json!({"min": min, "max": max, "mins": [min, 1], "maxs": [max]}), json!({"min": 1, "max": 1, "mins": [1], "maxs": [1]})];
        let geometries: Vec<Value> = props.iter().map(|p| json!({"type": "Point", "coordinates": [1, 2], "properties": p})).collect();
        let doc = json!({"type": "Topology", "arcs": [], "objects": {"pts": {"type": "GeometryCollection", "geometries": geometries}}});
        let ds = crate::memory::open_vector_bytes(doc.to_string().into_bytes(), "ends.topojson", &Default::default()).unwrap();
        let layer = &ds.layers[0];
        let types: Vec<OgrFieldType> = (1..layer.schema.len()).map(|i| ds.ogr_type(layer, i).field_type).collect();
        assert_eq!(types, [OgrFieldType::Integer64, OgrFieldType::Integer64, OgrFieldType::Integer64List, OgrFieldType::Integer64List]);
        assert_eq!(
            layer.features[0].attributes[1..],
            [
                FieldValue::Integer(min),
                FieldValue::Integer(max),
                FieldValue::Text(format!("[{min},1]")),
                FieldValue::Text(format!("[{max}]"))
            ]
        );
    }

    #[test]
    fn names_a_projected_crs() {
        let mut l = Layer::new("utm");
        l.add_field(FieldDef::new("id", FieldType::Text));
        l.push(Feature { fid: 0, geometry: Some(Geometry::point(500000.0, 4e6)), attributes: vec![FieldValue::Null] });
        l.set_crs_epsg(Some(32633));
        let text = to_string(std::slice::from_ref(&l)).unwrap();
        assert!(text.contains("urn:ogc:def:crs:EPSG::32633"), "{text}");
        assert_eq!(parse(text.as_bytes()).unwrap()[0].crs_epsg(), Some(32633));
        // Without a CRS, no member, and coordinates beyond longitudes and latitudes have none.
        l.set_crs_epsg(None);
        let text = to_string(std::slice::from_ref(&l)).unwrap();
        assert!(!text.contains("\"crs\""), "{text}");
        assert_eq!(parse(text.as_bytes()).unwrap()[0].crs_epsg(), None);
    }

    #[test]
    fn layers_with_different_crs_cannot_share_one_topology() {
        let mut first = Layer::new("first");
        first.set_crs_epsg(Some(32615));
        let mut second = Layer::new("second");
        second.set_crs_epsg(Some(32616));
        assert!(to_string(&[first.clone(), second.clone()]).is_err());
        second.set_crs_epsg(None);
        assert!(to_string(&[first, second.clone()]).is_err());
        assert!(to_string(&[Layer::new("unknown"), second]).is_ok());
    }

    #[test]
    fn multiplicative_arc_expansion_hits_coordinate_limit() {
        // 1 arc of 4,000 coords referenced 2,000 times = ~8M coords (~384 MiB > 256 MiB limit).
        let arc: Vec<[f64; 2]> = (0..4000).map(|i| [i as f64 * 0.001, 0.0]).collect();
        let refs = vec![0i64; 2000];
        let doc = json!({
            "type": "Topology",
            "arcs": [arc],
            "objects": {
                "expanded": {
                    "type": "LineString",
                    "arcs": refs
                }
            }
        });
        let bytes = serde_json::to_vec(&doc).unwrap();
        let Err(err) = parse(&bytes) else {
            panic!("expected ResourceLimit, got Ok");
        };
        assert!(matches!(err, Error::ResourceLimit(_)), "expected ResourceLimit, got: {err:?}");
    }

    /// TopoJSON arcs store X and Y only: a ring whose ends differ in Z alone is already closed.
    #[test]
    fn a_ring_that_closes_in_z_alone_gets_no_repeated_vertex() {
        let ring = [(0., 0., 1.), (4., 0., 2.), (4., 4., 3.), (0., 4., 4.), (0., 0., 5.)]
            .iter()
            .map(|&(x, y, z)| Coord { x, y, z: Some(z), m: None })
            .collect();
        let mut layer = Layer::new("ring");
        layer.add_feature(Some(Geometry::Polygon { exterior: Ring(ring), interiors: vec![] }), &[]).unwrap();
        let doc: Value = serde_json::from_str(&to_string(&[layer]).unwrap()).unwrap();
        assert_eq!(doc["arcs"][0].as_array().unwrap().len(), 5, "{doc}");
    }
}
