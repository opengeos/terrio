//! Well-known text geometries (OGC Simple Features and ISO SQL/MM curved geometries).

use crate::vector::{Coord, Curve, CurveSegment, Geometry, Ring, Surface};
use std::fmt::Write as _;

/// Formats a geometry as ISO WKT the way GDAL does: `POINT (1 2)`, `POLYGON Z ((...))`,
/// `CIRCULARSTRING (0 0,1 1,2 0)`, with closed rings.
pub fn format(g: &Geometry) -> String {
    let mut s = String::new();
    let (z, m) = crate::vector::geometry_dims(g);
    write_geometry(&mut s, g, z, m);
    s
}

fn dim_suffix(z: bool, m: bool) -> &'static str {
    match (z, m) {
        (false, false) => "",
        (true, false) => " Z",
        (false, true) => " M",
        (true, true) => " ZM",
    }
}

fn write_geometry(s: &mut String, g: &Geometry, z: bool, m: bool) {
    let name = match g {
        Geometry::Point(_) => "POINT",
        Geometry::LineString(_) => "LINESTRING",
        Geometry::Polygon { .. } => "POLYGON",
        Geometry::MultiPoint(_) => "MULTIPOINT",
        Geometry::MultiLineString(_) => "MULTILINESTRING",
        Geometry::MultiPolygon(_) => "MULTIPOLYGON",
        Geometry::GeometryCollection(_) => "GEOMETRYCOLLECTION",
        Geometry::CircularString(_) => "CIRCULARSTRING",
        Geometry::CompoundCurve(_) => "COMPOUNDCURVE",
        Geometry::CurvePolygon { .. } => "CURVEPOLYGON",
        Geometry::MultiCurve(_) => "MULTICURVE",
        Geometry::MultiSurface(_) => "MULTISURFACE",
    };
    s.push_str(name);
    if !matches!(g, Geometry::GeometryCollection(_)) {
        s.push_str(dim_suffix(z, m));
    }
    if g.is_empty() && !matches!(g, Geometry::Point(_)) {
        s.push_str(" EMPTY");
        return;
    }
    s.push(' ');
    match g {
        Geometry::Point(c) => write_coords(s, std::slice::from_ref(c), false, z, m),
        Geometry::LineString(cs) | Geometry::CircularString(cs) => write_coords(s, cs, false, z, m),
        Geometry::MultiPoint(cs) => {
            s.push('(');
            for (i, c) in cs.iter().enumerate() {
                if i > 0 {
                    s.push(',');
                }
                write_coords(s, std::slice::from_ref(c), false, z, m);
            }
            s.push(')');
        }
        Geometry::MultiLineString(ls) => {
            s.push('(');
            for (i, l) in ls.iter().enumerate() {
                if i > 0 {
                    s.push(',');
                }
                write_coords(s, l, false, z, m);
            }
            s.push(')');
        }
        Geometry::Polygon { exterior, interiors } => write_polygon(s, exterior, interiors, z, m),
        Geometry::MultiPolygon(ps) => {
            s.push('(');
            for (i, (e, h)) in ps.iter().enumerate() {
                if i > 0 {
                    s.push(',');
                }
                write_polygon(s, e, h, z, m);
            }
            s.push(')');
        }
        Geometry::GeometryCollection(gs) => {
            s.push('(');
            for (i, g) in gs.iter().enumerate() {
                if i > 0 {
                    s.push(',');
                }
                write_geometry(s, g, z, m);
            }
            s.push(')');
        }
        Geometry::CompoundCurve(segs) => write_compound_curve_body(s, segs, z, m),
        Geometry::CurvePolygon { exterior, interiors } => {
            s.push('(');
            write_curve_member(s, exterior, z, m);
            for hole in interiors {
                s.push(',');
                write_curve_member(s, hole, z, m);
            }
            s.push(')');
        }
        Geometry::MultiCurve(curves) => {
            s.push('(');
            for (i, c) in curves.iter().enumerate() {
                if i > 0 {
                    s.push(',');
                }
                write_curve_member(s, c, z, m);
            }
            s.push(')');
        }
        Geometry::MultiSurface(surfaces) => {
            s.push('(');
            for (i, surf) in surfaces.iter().enumerate() {
                if i > 0 {
                    s.push(',');
                }
                match surf {
                    Surface::Polygon { exterior, interiors } => {
                        if exterior.0.is_empty() {
                            s.push_str("POLYGON");
                            s.push_str(dim_suffix(z, m));
                            s.push_str(" EMPTY");
                        } else {
                            write_polygon(s, exterior, interiors, z, m);
                        }
                    }
                    Surface::CurvePolygon { exterior, interiors } => {
                        s.push_str("CURVEPOLYGON");
                        s.push_str(dim_suffix(z, m));
                        if exterior.is_empty() {
                            s.push_str(" EMPTY");
                        } else {
                            s.push_str(" (");
                            write_curve_member(s, exterior, z, m);
                            for hole in interiors {
                                s.push(',');
                                write_curve_member(s, hole, z, m);
                            }
                            s.push(')');
                        }
                    }
                }
            }
            s.push(')');
        }
    }
}

fn write_compound_curve_body(s: &mut String, segs: &[CurveSegment], z: bool, m: bool) {
    s.push('(');
    for (i, seg) in segs.iter().enumerate() {
        if i > 0 {
            s.push(',');
        }
        match seg {
            CurveSegment::LineString(cs) => {
                if cs.is_empty() {
                    s.push_str("LINESTRING");
                    s.push_str(dim_suffix(z, m));
                    s.push_str(" EMPTY");
                } else {
                    write_coords(s, cs, false, z, m);
                }
            }
            CurveSegment::CircularString(cs) => {
                s.push_str("CIRCULARSTRING");
                s.push_str(dim_suffix(z, m));
                if cs.is_empty() {
                    s.push_str(" EMPTY");
                } else {
                    s.push(' ');
                    write_coords(s, cs, false, z, m);
                }
            }
        }
    }
    s.push(')');
}

fn write_curve_member(s: &mut String, c: &Curve, z: bool, m: bool) {
    match c {
        Curve::LineString(cs) => {
            if cs.is_empty() {
                s.push_str("LINESTRING");
                s.push_str(dim_suffix(z, m));
                s.push_str(" EMPTY");
            } else {
                write_coords(s, cs, false, z, m);
            }
        }
        Curve::CircularString(cs) => {
            s.push_str("CIRCULARSTRING");
            s.push_str(dim_suffix(z, m));
            if cs.is_empty() {
                s.push_str(" EMPTY");
            } else {
                s.push(' ');
                write_coords(s, cs, false, z, m);
            }
        }
        Curve::CompoundCurve(segs) => {
            s.push_str("COMPOUNDCURVE");
            s.push_str(dim_suffix(z, m));
            if segs.is_empty() {
                s.push_str(" EMPTY");
            } else {
                s.push(' ');
                write_compound_curve_body(s, segs, z, m);
            }
        }
    }
}

fn write_polygon(s: &mut String, exterior: &Ring, interiors: &[Ring], z: bool, m: bool) {
    s.push('(');
    for (i, r) in std::iter::once(exterior).chain(interiors).enumerate() {
        if i > 0 {
            s.push(',');
        }
        write_coords(s, &r.0, true, z, m);
    }
    s.push(')');
}

fn write_coords(s: &mut String, cs: &[Coord], close: bool, z: bool, m: bool) {
    s.push('(');
    let first = (close && crate::vector::ring_needs_closing(cs)).then(|| &cs[0]);
    for (i, c) in cs.iter().chain(first).enumerate() {
        if i > 0 {
            s.push(',');
        }
        let _ = write!(s, "{} {}", c.x, c.y);
        if z {
            let _ = write!(s, " {}", c.z.unwrap_or(0.0));
        }
        if m {
            let _ = write!(s, " {}", c.m.unwrap_or(0.0));
        }
    }
    s.push(')');
}

/// The EWKT `SRID=n;` prefix of `text` (after leading whitespace), case-insensitive: `None`
/// without one, else the text between `SRID=` and the first `;`, and the text after that `;`
/// (`None` when there is no `;`). The parser and readers that take the SRID share this rule.
pub(crate) fn split_srid_prefix(text: &str) -> Option<(&str, Option<&str>)> {
    let text = text.trim_start();
    let rest = match text.get(..5) {
        Some(p) if p.eq_ignore_ascii_case("SRID=") => &text[5..],
        _ => return None,
    };
    Some(match rest.split_once(';') {
        Some((code, geometry)) => (code, Some(geometry)),
        None => (rest, None),
    })
}

/// Parses a WKT geometry such as `POINT (1 2)`, `MULTIPOLYGON Z (((...)))`, or
/// `CIRCULARSTRING (0 0, 1 1, 2 0)`, with an optional EWKT `SRID=4326;` prefix.
/// Returns `None` for empty geometries and text that is not WKT.
pub fn parse(text: &str) -> Option<Geometry> {
    let text = text.trim();
    let text = match split_srid_prefix(text) {
        Some((_, geometry)) => geometry?,
        None => text,
    };
    let mut p = Parser { s: text.as_bytes(), i: 0, depth: 0 };
    let g = p.geometry()?;
    p.skip_ws();
    (p.i == p.s.len()).then_some(g).flatten()
}

/// Parses a WKT geometry, preserving concrete empty geometries (such as `LINESTRING EMPTY`,
/// `POLYGON EMPTY`, `MULTIPOINT EMPTY`, `GEOMETRYCOLLECTION EMPTY`, and curved empty types) so
/// `WKB -> WKT -> Geometry` round-trips for every empty geometry `Geometry` can represent.
/// Returns `None` for malformed WKT and `POINT EMPTY` (which `Geometry::Point` cannot represent).
pub fn parse_including_empty(text: &str) -> Option<Geometry> {
    let text = text.trim();
    let text = match split_srid_prefix(text) {
        Some((_, geometry)) => geometry?,
        None => text,
    };
    let mut p = Parser { s: text.as_bytes(), i: 0, depth: 0 };
    let (tag, g) = p.geometry_typed()?;
    p.skip_ws();
    if p.i != p.s.len() {
        return None;
    }
    match g {
        Some(geom) => Some(geom),
        None => match tag.as_str() {
            "LINESTRING" => Some(Geometry::LineString(Vec::new())),
            "POLYGON" => Some(Geometry::Polygon { exterior: Ring::new(Vec::new()), interiors: Vec::new() }),
            "MULTIPOINT" => Some(Geometry::MultiPoint(Vec::new())),
            "MULTILINESTRING" => Some(Geometry::MultiLineString(Vec::new())),
            "MULTIPOLYGON" => Some(Geometry::MultiPolygon(Vec::new())),
            "GEOMETRYCOLLECTION" => Some(Geometry::GeometryCollection(Vec::new())),
            "CIRCULARSTRING" => Some(Geometry::CircularString(Vec::new())),
            "COMPOUNDCURVE" => Some(Geometry::CompoundCurve(Vec::new())),
            "CURVEPOLYGON" => Some(Geometry::CurvePolygon { exterior: Curve::LineString(Vec::new()), interiors: Vec::new() }),
            "MULTICURVE" => Some(Geometry::MultiCurve(Vec::new())),
            "MULTISURFACE" => Some(Geometry::MultiSurface(Vec::new())),
            _ => None,
        },
    }
}

const MAX_DEPTH: usize = 64;

struct Parser<'a> {
    s: &'a [u8],
    i: usize,
    depth: usize,
}

#[derive(Clone, Copy)]
struct Dims {
    z: bool,
    m: bool,
}

impl Parser<'_> {
    fn skip_ws(&mut self) {
        while self.i < self.s.len() && self.s[self.i].is_ascii_whitespace() {
            self.i += 1;
        }
    }

    fn word(&mut self) -> String {
        self.skip_ws();
        let start = self.i;
        while self.i < self.s.len() && self.s[self.i].is_ascii_alphabetic() {
            self.i += 1;
        }
        String::from_utf8_lossy(&self.s[start..self.i]).to_ascii_uppercase()
    }

    fn eat(&mut self, c: u8) -> bool {
        self.skip_ws();
        if self.s.get(self.i) == Some(&c) {
            self.i += 1;
            true
        } else {
            false
        }
    }

    fn peek(&mut self) -> Option<u8> {
        self.skip_ws();
        self.s.get(self.i).copied()
    }

    /// Parses a geometry. The outer `Option` fails on bad syntax; the inner is `None` for EMPTY.
    fn geometry(&mut self) -> Option<Option<Geometry>> {
        if self.depth >= MAX_DEPTH {
            return None;
        }
        self.depth += 1;
        let out = self.geometry_inner();
        self.depth -= 1;
        out
    }

    fn parse_dims_after_kind(&mut self, mut dims: Dims) -> Option<Option<Dims>> {
        let save = self.i;
        match self.word().as_str() {
            "ZM" => dims = Dims { z: true, m: true },
            "Z" => dims = Dims { z: true, m: false },
            "M" => dims = Dims { z: false, m: true },
            "EMPTY" => return Some(None),
            "" => self.i = save,
            _ => return None,
        }
        let save = self.i;
        if self.word() == "EMPTY" {
            return Some(None);
        }
        self.i = save;
        Some(Some(dims))
    }

    fn geometry_inner(&mut self) -> Option<Option<Geometry>> {
        self.geometry_typed().map(|(_, g)| g)
    }

    fn geometry_typed(&mut self) -> Option<(String, Option<Geometry>)> {
        let kind = self.word();
        let mut dims = Dims { z: false, m: false };
        let mut tag = kind;
        if !is_kind(&tag) {
            // Joined forms such as POINTZ or CIRCULARSTRINGZ.
            for suffix in ["ZM", "Z", "M"] {
                if let Some(base) = tag.strip_suffix(suffix)
                    && is_kind(base)
                {
                    dims = Dims { z: suffix.contains('Z'), m: suffix.contains('M') };
                    tag = base.to_string();
                    break;
                }
            }
        }
        if !is_kind(&tag) {
            return None;
        }
        let Some(dims) = self.parse_dims_after_kind(dims)? else {
            return Some((tag, None));
        };
        let g = match tag.as_str() {
            "POINT" => Geometry::Point(self.coords(dims)?.into_iter().next()?),
            "LINESTRING" => Geometry::LineString(self.coords(dims)?),
            "CIRCULARSTRING" => {
                let cs = self.coords(dims)?;
                if !crate::vector::curve::is_valid_circular_string_len(cs.len()) {
                    return None;
                }
                Geometry::CircularString(cs)
            }
            "POLYGON" => {
                let (exterior, interiors) = self.polygon(dims)?;
                Geometry::Polygon { exterior, interiors }
            }
            "MULTIPOINT" => {
                // Both MULTIPOINT (1 2, 3 4) and MULTIPOINT ((1 2), (3 4)).
                if !self.eat(b'(') {
                    return None;
                }
                let mut pts = Vec::new();
                loop {
                    if self.peek() == Some(b'(') {
                        pts.extend(self.coords(dims)?);
                    } else {
                        pts.push(self.coord(dims)?);
                    }
                    if !self.eat(b',') {
                        break;
                    }
                }
                if !self.eat(b')') {
                    return None;
                }
                Geometry::MultiPoint(pts)
            }
            "MULTILINESTRING" => Geometry::MultiLineString(self.list(|p| p.coords(dims))?),
            "MULTIPOLYGON" => Geometry::MultiPolygon(self.list(|p| p.polygon(dims))?),
            "GEOMETRYCOLLECTION" => Geometry::GeometryCollection(self.list(|p| p.geometry())?.into_iter().flatten().collect()),
            "COMPOUNDCURVE" => Geometry::CompoundCurve(self.compound_curve_segments(dims)?),
            "CURVEPOLYGON" => {
                let mut rings = self.list(|p| p.curve_member(dims))?.into_iter();
                let exterior = rings.next()?;
                Geometry::CurvePolygon { exterior, interiors: rings.collect() }
            }
            "MULTICURVE" => Geometry::MultiCurve(self.list(|p| p.curve_member(dims))?),
            "MULTISURFACE" => Geometry::MultiSurface(self.list(|p| p.surface_member(dims))?),
            _ => return None,
        };
        Some((tag, Some(g)))
    }

    fn compound_curve_segments(&mut self, dims: Dims) -> Option<Vec<CurveSegment>> {
        self.list(|p| {
            if p.peek() == Some(b'(') {
                return Some(CurveSegment::LineString(p.coords(dims)?));
            }
            match p.geometry_typed()? {
                (_, Some(Geometry::LineString(cs))) => Some(CurveSegment::LineString(cs)),
                (_, Some(Geometry::CircularString(cs))) => Some(CurveSegment::CircularString(cs)),
                (t, None) if t == "LINESTRING" => Some(CurveSegment::LineString(Vec::new())),
                (t, None) if t == "CIRCULARSTRING" => Some(CurveSegment::CircularString(Vec::new())),
                _ => None,
            }
        })
    }

    fn curve_member(&mut self, dims: Dims) -> Option<Curve> {
        if self.peek() == Some(b'(') {
            return Some(Curve::LineString(self.coords(dims)?));
        }
        match self.geometry_typed()? {
            (_, Some(Geometry::LineString(cs))) => Some(Curve::LineString(cs)),
            (_, Some(Geometry::CircularString(cs))) => Some(Curve::CircularString(cs)),
            (_, Some(Geometry::CompoundCurve(segs))) => Some(Curve::CompoundCurve(segs)),
            (t, None) if t == "LINESTRING" => Some(Curve::LineString(Vec::new())),
            (t, None) if t == "CIRCULARSTRING" => Some(Curve::CircularString(Vec::new())),
            (t, None) if t == "COMPOUNDCURVE" => Some(Curve::CompoundCurve(Vec::new())),
            _ => None,
        }
    }

    fn surface_member(&mut self, dims: Dims) -> Option<Surface> {
        if self.peek() == Some(b'(') {
            let (exterior, interiors) = self.polygon(dims)?;
            return Some(Surface::Polygon { exterior, interiors });
        }
        match self.geometry_typed()? {
            (_, Some(Geometry::Polygon { exterior, interiors })) => Some(Surface::Polygon { exterior, interiors }),
            (_, Some(Geometry::CurvePolygon { exterior, interiors })) => Some(Surface::CurvePolygon { exterior, interiors }),
            (t, None) if t == "POLYGON" => Some(Surface::Polygon { exterior: Ring::default(), interiors: Vec::new() }),
            (t, None) if t == "CURVEPOLYGON" => {
                Some(Surface::CurvePolygon { exterior: Curve::LineString(Vec::new()), interiors: Vec::new() })
            }
            _ => None,
        }
    }

    fn list<T>(&mut self, mut item: impl FnMut(&mut Self) -> Option<T>) -> Option<Vec<T>> {
        if !self.eat(b'(') {
            return None;
        }
        let mut out = Vec::new();
        loop {
            out.push(item(self)?);
            if !self.eat(b',') {
                break;
            }
        }
        self.eat(b')').then_some(out)
    }

    fn polygon(&mut self, dims: Dims) -> Option<(Ring, Vec<Ring>)> {
        let mut rings = self.list(|p| p.coords(dims))?.into_iter().map(crate::vector::open_ring);
        let exterior = rings.next()?;
        Some((exterior, rings.collect()))
    }

    fn coords(&mut self, dims: Dims) -> Option<Vec<Coord>> {
        self.list(|p| p.coord(dims))
    }

    fn number(&mut self) -> Option<f64> {
        self.skip_ws();
        let start = self.i;
        while self.i < self.s.len() && matches!(self.s[self.i], b'0'..=b'9' | b'.' | b'-' | b'+' | b'e' | b'E') {
            self.i += 1;
        }
        let t = std::str::from_utf8(&self.s[start..self.i]).ok()?;
        if t.is_empty() {
            let w = self.word();
            return (w == "NAN").then_some(f64::NAN);
        }
        t.parse().ok()
    }

    fn coord(&mut self, dims: Dims) -> Option<Coord> {
        let x = self.number()?;
        let y = self.number()?;
        let mut vals = Vec::new();
        while matches!(self.peek(), Some(b'0'..=b'9' | b'.' | b'-' | b'+' | b'N' | b'n')) {
            vals.push(self.number()?);
        }
        let (z, m) = match (dims.z, dims.m, vals.as_slice()) {
            (_, _, [z, m, ..]) => (Some(*z), Some(*m)),
            (false, true, [m]) => (None, Some(*m)),
            (_, _, [z]) => (Some(*z), None),
            _ => (None, None),
        };
        Some(Coord { x, y, z, m })
    }
}

/// Whether `text` has the shape of WKT (an optional `SRID=n;`, a geometry keyword, an optional
/// `Z`, `M` or `ZM`, then `(` or `EMPTY`), valid or not: a path or URL never has it.
pub fn looks_like(text: &str) -> bool {
    let mut t = text.trim_start();
    if let Some((_, geometry)) = split_srid_prefix(t) {
        let Some(rest) = geometry else { return false };
        t = rest.trim_start();
    }
    let word = t.split(|c: char| !c.is_ascii_alphabetic()).next().unwrap_or("");
    let upper = word.to_ascii_uppercase();
    // A dimension suffix may be joined to the keyword (`POINTZ`), as `parse` reads it.
    let joined = ["ZM", "Z", "M"].iter().find_map(|d| upper.strip_suffix(d).filter(|k| is_kind(k)).map(|_| ()));
    if !is_kind(&upper) && joined.is_none() {
        return false;
    }
    let mut rest = t[word.len()..].trim_start();
    for dims in ["ZM", "Z", "M"] {
        if rest.get(..dims.len()).is_some_and(|d| d.eq_ignore_ascii_case(dims))
            && !rest[dims.len()..].starts_with(|c: char| c.is_ascii_alphabetic())
        {
            rest = rest[dims.len()..].trim_start();
            break;
        }
    }
    rest.starts_with('(') || rest.get(..5).is_some_and(|e| e.eq_ignore_ascii_case("EMPTY"))
}

fn is_kind(s: &str) -> bool {
    matches!(
        s,
        "POINT"
            | "LINESTRING"
            | "POLYGON"
            | "MULTIPOINT"
            | "MULTILINESTRING"
            | "MULTIPOLYGON"
            | "GEOMETRYCOLLECTION"
            | "CIRCULARSTRING"
            | "COMPOUNDCURVE"
            | "CURVEPOLYGON"
            | "MULTICURVE"
            | "MULTISURFACE"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn joined_dimension_suffixes_look_like_wkt() {
        for text in [
            "POINTZ (1 2 3)",
            "LINESTRINGM (0 0 1, 1 1 2)",
            "polygonzm ((0 0 0 0, 1 0 0 0, 1 1 0 0, 0 0 0 0))",
            "POINTZ(1 2 3)",
            "CIRCULARSTRINGZ (0 0 1, 1 1 2, 2 0 3)",
            "COMPOUNDCURVE ((0 0, 1 0), CIRCULARSTRING (1 0, 2 1, 3 0))",
        ] {
            assert!(looks_like(text), "{text}");
        }
        assert!(!looks_like("POINTS (1 2)"));
    }

    #[test]
    fn parses_wkt() {
        assert_eq!(parse("POINT (1 2)"), Some(Geometry::point(1.0, 2.0)));
        assert_eq!(parse("point z (1 2 3)"), Some(Geometry::point_z(1.0, 2.0, 3.0)));
        assert_eq!(parse("POINTZ (1 2 3)"), Some(Geometry::point_z(1.0, 2.0, 3.0)));
        assert_eq!(parse("SRID=4326;POINT(1 2)"), Some(Geometry::point(1.0, 2.0)));
        assert_eq!(parse("MULTIPOINT ((1 2), (3 4))"), parse("MULTIPOINT (1 2, 3 4)"));
        let Some(Geometry::Polygon { exterior, interiors }) = parse("POLYGON ((0 0, 4 0, 4 4, 0 4, 0 0), (1 1, 2 1, 2 2, 1 1))") else {
            panic!("not a polygon")
        };
        assert_eq!((exterior.len(), interiors.len(), interiors[0].len()), (4, 1, 3));
        let Some(Geometry::MultiPolygon(ps)) = parse("MULTIPOLYGON (((0 0, 1 0, 1 1, 0 0)), ((5 5, 6 5, 6 6, 5 5)))") else {
            panic!("not a multipolygon")
        };
        assert_eq!(ps.len(), 2);
        let Some(Geometry::GeometryCollection(gs)) = parse("GEOMETRYCOLLECTION (POINT (1 2), LINESTRING (0 0, 1 1))") else {
            panic!("not a collection")
        };
        assert_eq!(gs.len(), 2);
        assert_eq!(parse("POINT EMPTY"), None);
        assert_eq!(parse("CIRCULARSTRING (0 0, 1 1)"), None);
        assert_eq!(parse("CIRCULARSTRING (0 0, 1 1, 2 0, 3 1)"), None);
        assert_eq!(parse("hello"), None);
        assert_eq!(parse("POINT (1 2) junk"), None);
        // What is written parses back.
        for wkt in [
            "MULTILINESTRING ((0 0,1 1),(2 2,3 3))",
            "POLYGON Z ((0 0 1,4 0 1,4 4 1,0 0 1))",
            "MULTIPOINT ((1 2),(3 4))",
            "GEOMETRYCOLLECTION (POINT (1 2),LINESTRING (0 0,1 1))",
            "CIRCULARSTRING (0 0,1 1,2 0)",
            "CIRCULARSTRING Z (0 0 10,1 1 20,2 0 30)",
            "COMPOUNDCURVE ((0 0,1 0),CIRCULARSTRING (1 0,2 1,3 0))",
            "CURVEPOLYGON (CIRCULARSTRING (0 0,2 0,0 0))",
            "CURVEPOLYGON (COMPOUNDCURVE ((0 0,4 0),CIRCULARSTRING (4 0,5 1,4 2),(4 2,0 2,0 0)),(1 0.5,2 0.5,2 1.5,1 1.5,1 0.5))",
            "MULTICURVE ((0 0,1 1),CIRCULARSTRING (1 1,2 2,3 1),COMPOUNDCURVE ((3 1,4 1),CIRCULARSTRING (4 1,5 2,6 1)))",
            "MULTICURVE (COMPOUNDCURVE EMPTY,CIRCULARSTRING EMPTY,LINESTRING EMPTY,(0 0,1 1))",
            "MULTISURFACE (((0 0,1 0,1 1,0 0)),CURVEPOLYGON (CIRCULARSTRING (10 0,12 0,10 0)))",
            "MULTISURFACE (POLYGON EMPTY,CURVEPOLYGON EMPTY,CURVEPOLYGON (CIRCULARSTRING (10 0,12 0,10 0)))",
        ] {
            let g = parse(wkt).unwrap();
            assert_eq!(format(&g), wkt);
        }
    }
}
