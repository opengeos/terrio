//! Well-known binary geometries, decoded straight from the bytes.

#[cfg(feature = "sqlite")]
use crate::vector::cursor::DecodeBudget;
use crate::vector::{Coord, Curve, CurveSegment, GeoError, Geometry, Ring, Surface, VectorResult};

/// Returns the OGC/ISO SQL/MM name for known WKB base geometry type codes (13..=17) that terrio
/// recognizes as valid ISO WKB types but does not represent in [`Geometry`].
pub(crate) fn unsupported_wkb_type_name(base: u32) -> Option<&'static str> {
    match base {
        13 => Some("Curve"),
        14 => Some("Surface"),
        15 => Some("PolyhedralSurface"),
        16 => Some("TIN"),
        17 => Some("Triangle"),
        _ => None,
    }
}

/// Decodes supported WKB and EWKB directly, allocating coordinate vectors at their final size.
/// Unlike `Geometry::from_wkb`, this skips EWKB SRIDs and rejects reserved type bits explicitly.
pub(crate) fn from_wkb(b: &[u8]) -> Option<Geometry> {
    from_wkb_result(b, true).ok()
}

/// Decodes supported WKB and EWKB, distinguishing known unsupported ISO WKB geometry types
/// (such as `PolyhedralSurface`, `TIN`, and `Triangle`) from malformed bytes, and optionally
/// suppressing the non-closed ring warning.
pub(crate) fn from_wkb_result(b: &[u8], warn_unclosed_ring: bool) -> VectorResult<Geometry> {
    let mut reader = Wkb {
        b,
        pos: 0,
        depth: 0,
        exact: false,
        strict_order: false,
        unclosed_ring: false,
        dimensions: (false, false),
        srid: None,
        unsupported_type: None,
        #[cfg(feature = "sqlite")]
        budget: None,
        #[cfg(feature = "sqlite")]
        budget_error: None,
    };
    let Some(geom) = reader.geometry() else {
        if let Some(code) = reader.unsupported_type {
            return Err(GeoError::UnsupportedWkbType(code));
        }
        return Err(GeoError::InvalidWkb { offset: 0, msg: "invalid or unsupported WKB geometry".into() });
    };
    if warn_unclosed_ring && reader.unclosed_ring {
        crate::warnings::warn("WKB: non-closed ring detected".into());
    }
    Ok(geom)
}

/// Decodes little-endian or big-endian ISO WKB or PostGIS EWKB, returning `(geometry, srid)`,
/// optionally suppressing the non-closed ring warning.
///
/// Rejects invalid byte-order markers and trailing bytes. `srid` is `Some(srid)` when the
/// outermost EWKB header sets the SRID flag (`0x2000_0000`), and `None` for ISO WKB or EWKB
/// without an embedded SRID.
pub(crate) fn from_ewkb_result(b: &[u8], warn_unclosed_ring: bool) -> VectorResult<(Geometry, Option<i32>)> {
    let mut reader = Wkb {
        b,
        pos: 0,
        depth: 0,
        exact: false,
        strict_order: true,
        unclosed_ring: false,
        dimensions: (false, false),
        srid: None,
        unsupported_type: None,
        #[cfg(feature = "sqlite")]
        budget: None,
        #[cfg(feature = "sqlite")]
        budget_error: None,
    };
    let Some(geom) = reader.geometry() else {
        if let Some(code) = reader.unsupported_type {
            return Err(GeoError::UnsupportedWkbType(code));
        }
        return Err(GeoError::InvalidWkb { offset: 0, msg: "invalid or unsupported EWKB geometry".into() });
    };
    if reader.pos != b.len() {
        return Err(GeoError::InvalidWkb { offset: reader.pos, msg: "invalid or unsupported EWKB geometry".into() });
    }
    if warn_unclosed_ring && reader.unclosed_ring {
        crate::warnings::warn("WKB: non-closed ring detected".into());
    }
    Ok((geom, reader.srid))
}

/// Appends a geometry as little-endian ISO WKB (OGC 06-103r4): type codes 1..=7 (and 8..=12 for
/// ISO SQL/MM curves) for 2D, +1000 for Z, +2000 for M, and +3000 for ZM.
///
/// Dimensions follow all coordinates in the geometry (missing Z or M ordinates in mixed
/// coordinate sequences, including GeometryCollection members, are encoded as `0.0`). Polygon
/// rings are closed when their first and last vertices differ in spatial position (X, Y, Z), and
/// empty polygons are written with zero rings.
pub(crate) fn write_iso_wkb(out: &mut Vec<u8>, geometry: &Geometry) {
    let (z, m) = crate::vector::geometry_dims(geometry);
    write_wkb_dims(out, geometry, z, m, false, None);
}

/// Appends a geometry as little-endian ISO WKB with curves linearized, Z preserved, and M stripped
/// (matching GDAL/pyogrio's non-measured WKB export).
pub(crate) fn write_iso_wkb_2d_or_z(out: &mut Vec<u8>, geometry: &Geometry) {
    let linear = geometry.as_linear();
    let z = crate::vector::geometry_has_z(linear.as_ref());
    write_wkb_dims(out, linear.as_ref(), z, false, false, None);
}

/// Appends a geometry as little-endian PostGIS EWKB: base type codes 1..=12 with high-bit flags
/// `0x8000_0000` (Z), `0x4000_0000` (M), and (on the outermost geometry header only when `srid`
/// is `Some`) `0x2000_0000` followed by the 4-byte little-endian SRID.
pub(crate) fn write_ewkb(out: &mut Vec<u8>, geometry: &Geometry, srid: Option<i32>) {
    let (z, m) = crate::vector::geometry_dims(geometry);
    write_wkb_dims(out, geometry, z, m, true, srid);
}

fn write_wkb_dims(out: &mut Vec<u8>, geometry: &Geometry, z: bool, m: bool, ewkb: bool, srid: Option<i32>) {
    fn count(out: &mut Vec<u8>, n: usize) {
        out.extend_from_slice(&(n as u32).to_le_bytes());
    }
    fn header(out: &mut Vec<u8>, kind: u32, z: bool, m: bool, ewkb: bool, srid: Option<i32>) {
        out.push(1);
        let code = if ewkb {
            kind | if z { 0x8000_0000 } else { 0 } | if m { 0x4000_0000 } else { 0 } | if srid.is_some() { 0x2000_0000 } else { 0 }
        } else {
            kind + 1000 * u32::from(z) + 2000 * u32::from(m)
        };
        out.extend_from_slice(&code.to_le_bytes());
        if ewkb && let Some(s) = srid {
            out.extend_from_slice(&s.to_le_bytes());
        }
    }
    fn coord(out: &mut Vec<u8>, c: &Coord, z: bool, m: bool) {
        out.extend_from_slice(&c.x.to_le_bytes());
        out.extend_from_slice(&c.y.to_le_bytes());
        if z {
            out.extend_from_slice(&c.z.unwrap_or(0.0).to_le_bytes());
        }
        if m {
            out.extend_from_slice(&c.m.unwrap_or(0.0).to_le_bytes());
        }
    }
    fn line(out: &mut Vec<u8>, cs: &[Coord], z: bool, m: bool) {
        count(out, cs.len());
        for c in cs {
            coord(out, c, z, m);
        }
    }
    fn ring(out: &mut Vec<u8>, r: &Ring, z: bool, m: bool) {
        let close = crate::vector::ring_needs_closing(&r.0);
        count(out, r.0.len() + usize::from(close));
        for c in &r.0 {
            coord(out, c, z, m);
        }
        if close {
            coord(out, &r.0[0], z, m);
        }
    }
    fn polygon(out: &mut Vec<u8>, shell: &Ring, holes: &[Ring], z: bool, m: bool) {
        if shell.0.is_empty() && holes.iter().all(|r| r.0.is_empty()) {
            count(out, 0);
            return;
        }
        count(out, 1 + holes.len());
        ring(out, shell, z, m);
        for hole in holes {
            ring(out, hole, z, m);
        }
    }
    fn write_segment(out: &mut Vec<u8>, seg: &CurveSegment, z: bool, m: bool, ewkb: bool) {
        match seg {
            CurveSegment::LineString(cs) => {
                header(out, 2, z, m, ewkb, None);
                line(out, cs, z, m);
            }
            CurveSegment::CircularString(cs) => {
                header(out, 8, z, m, ewkb, None);
                line(out, cs, z, m);
            }
        }
    }
    fn write_curve(out: &mut Vec<u8>, c: &Curve, z: bool, m: bool, ewkb: bool) {
        match c {
            Curve::LineString(cs) => {
                header(out, 2, z, m, ewkb, None);
                line(out, cs, z, m);
            }
            Curve::CircularString(cs) => {
                header(out, 8, z, m, ewkb, None);
                line(out, cs, z, m);
            }
            Curve::CompoundCurve(segs) => {
                header(out, 9, z, m, ewkb, None);
                count(out, segs.len());
                for seg in segs {
                    write_segment(out, seg, z, m, ewkb);
                }
            }
        }
    }
    fn write_curve_polygon(out: &mut Vec<u8>, exterior: &Curve, interiors: &[Curve], z: bool, m: bool, ewkb: bool) {
        if exterior.is_empty() && interiors.iter().all(Curve::is_empty) {
            count(out, 0);
            return;
        }
        count(out, 1 + interiors.len());
        write_curve(out, exterior, z, m, ewkb);
        for hole in interiors {
            write_curve(out, hole, z, m, ewkb);
        }
    }
    header(out, geometry.geom_type().wkb_type(), z, m, ewkb, srid);
    match geometry {
        Geometry::Point(c) => coord(out, c, z, m),
        Geometry::LineString(cs) | Geometry::CircularString(cs) => line(out, cs, z, m),
        Geometry::Polygon { exterior, interiors } => polygon(out, exterior, interiors, z, m),
        Geometry::MultiPoint(cs) => {
            count(out, cs.len());
            for c in cs {
                header(out, 1, z, m, ewkb, None);
                coord(out, c, z, m);
            }
        }
        Geometry::MultiLineString(lines) => {
            count(out, lines.len());
            for cs in lines {
                header(out, 2, z, m, ewkb, None);
                line(out, cs, z, m);
            }
        }
        Geometry::MultiPolygon(parts) => {
            count(out, parts.len());
            for (shell, holes) in parts {
                header(out, 3, z, m, ewkb, None);
                polygon(out, shell, holes, z, m);
            }
        }
        Geometry::GeometryCollection(children) => {
            count(out, children.len());
            for child in children {
                write_wkb_dims(out, child, z, m, ewkb, None);
            }
        }
        Geometry::CompoundCurve(segs) => {
            count(out, segs.len());
            for seg in segs {
                write_segment(out, seg, z, m, ewkb);
            }
        }
        Geometry::CurvePolygon { exterior, interiors } => write_curve_polygon(out, exterior, interiors, z, m, ewkb),
        Geometry::MultiCurve(curves) => {
            count(out, curves.len());
            for c in curves {
                write_curve(out, c, z, m, ewkb);
            }
        }
        Geometry::MultiSurface(surfaces) => {
            count(out, surfaces.len());
            for s in surfaces {
                match s {
                    Surface::Polygon { exterior, interiors } => {
                        header(out, 3, z, m, ewkb, None);
                        polygon(out, exterior, interiors, z, m);
                    }
                    Surface::CurvePolygon { exterior, interiors } => {
                        header(out, 10, z, m, ewkb, None);
                        write_curve_polygon(out, exterior, interiors, z, m, ewkb);
                    }
                }
            }
        }
    }
}

/// Decodes ISO WKB, preserving all ring vertices and the dimensions of empty geometries.
/// Collection members with different declared dimensions cannot be represented without losing
/// per-member dimension declarations, so they are refused.
#[cfg(feature = "sqlite")]
pub(super) fn from_wkb_exact(b: &[u8], budget: &mut DecodeBudget) -> crate::Result<Option<(Geometry, (bool, bool))>> {
    let mut reader = Wkb {
        b,
        pos: 0,
        depth: 0,
        exact: true,
        strict_order: false,
        unclosed_ring: false,
        dimensions: (false, false),
        srid: None,
        unsupported_type: None,
        budget: Some(budget),
        budget_error: None,
    };
    let geometry = reader.geometry();
    if let Some(error) = reader.budget_error {
        return Err(error);
    }
    Ok(geometry.filter(|_| reader.pos == b.len()).map(|geometry| (geometry, reader.dimensions)))
}

/// Collections nested deeper than this fail: each level recurses, and a crafted column of a few
/// bytes per level would otherwise overflow the stack (an abort in WebAssembly).
const MAX_DEPTH: u32 = 64;

/// A WKB reader.
struct Wkb<'a> {
    b: &'a [u8],
    pos: usize,
    /// Collections entered.
    depth: u32,
    exact: bool,
    strict_order: bool,
    unclosed_ring: bool,
    dimensions: (bool, bool),
    srid: Option<i32>,
    unsupported_type: Option<u32>,
    #[cfg(feature = "sqlite")]
    budget: Option<&'a mut DecodeBudget>,
    #[cfg(feature = "sqlite")]
    budget_error: Option<crate::Error>,
}

impl Wkb<'_> {
    #[cfg_attr(not(feature = "sqlite"), allow(unused_variables))]
    fn admit(&mut self, bytes: usize) -> Option<()> {
        #[cfg(feature = "sqlite")]
        if let Some(budget) = &mut self.budget
            && let Err(error) = budget.claim(bytes)
        {
            self.budget_error = Some(error);
            return None;
        }
        Some(())
    }

    fn bytes<const N: usize>(&mut self) -> Option<[u8; N]> {
        let v = self.b.get(self.pos..self.pos + N)?.try_into().ok()?;
        self.pos += N;
        Some(v)
    }

    fn u32(&mut self, le: bool) -> Option<u32> {
        let b = self.bytes::<4>()?;
        Some(if le { u32::from_le_bytes(b) } else { u32::from_be_bytes(b) })
    }

    fn f64(&mut self, le: bool) -> Option<f64> {
        let b = self.bytes::<8>()?;
        Some(if le { f64::from_le_bytes(b) } else { f64::from_be_bytes(b) })
    }

    fn coord(&mut self, le: bool, z: bool, m: bool) -> Option<Coord> {
        let x = self.f64(le)?;
        let y = self.f64(le)?;
        let z = if z { Some(self.f64(le)?) } else { None };
        let m = if m { Some(self.f64(le)?) } else { None };
        Some(Coord { x, y, z, m })
    }

    fn coords(&mut self, le: bool, z: bool, m: bool) -> Option<Vec<Coord>> {
        let n = self.u32(le)? as u64;
        let size = 16 + 8 * (z as u64 + m as u64);
        // Fewer bytes than the coordinates need: reading them would fail.
        if n.checked_mul(size)? > (self.b.len() - self.pos) as u64 {
            return None;
        }
        self.admit((n as usize).saturating_mul(size_of::<Coord>()))?;
        let mut cs = Vec::with_capacity(n as usize);
        for _ in 0..n {
            cs.push(self.coord(le, z, m)?);
        }
        Some(cs)
    }

    fn ring(&mut self, le: bool, z: bool, m: bool) -> Option<Ring> {
        let cs = self.coords(le, z, m)?;
        if !self.exact && crate::vector::ring_needs_closing(&cs) {
            self.unclosed_ring = true;
        }
        // The closing point is dropped unless exact coordinates are requested.
        Some(if self.exact { Ring::new(cs) } else { crate::vector::open_ring(cs) })
    }

    /// The members of a collection, each a WKB geometry, mapped by `f`.
    fn members<T>(&mut self, le: bool, f: impl Fn(Geometry) -> Option<T>) -> Option<Vec<T>> {
        let n = self.u32(le)? as usize;
        if self.depth == MAX_DEPTH {
            return None;
        }
        self.depth += 1;
        // Each member takes at least 5 bytes.
        let cap = n.min((self.b.len() - self.pos) / 5);
        if self.exact && cap != n {
            return None;
        }
        self.admit(cap.saturating_mul(size_of::<T>()))?;
        let mut out = Vec::with_capacity(cap);
        for _ in 0..n {
            out.push(f(self.geometry()?)?);
        }
        self.depth -= 1;
        Some(out)
    }

    fn geometry(&mut self) -> Option<Geometry> {
        let order = self.bytes::<1>()?[0];
        if (self.exact || self.strict_order) && order > 1 {
            return None;
        }
        let le = order == 1;
        let raw = self.u32(le)?;
        // ISO and EWKB type variants (including the EWKB SRID flag 0x2000_0000).
        if raw & 0x1FFF_0000 != 0 {
            return None;
        }
        let has_srid = raw & 0x2000_0000 != 0;
        let (mut z, mut m) = (raw & 0x8000_0000 != 0, raw & 0x4000_0000 != 0);
        let low = raw & 0x0000_FFFF;
        let base = if low > 3000 {
            z = true;
            m = true;
            low - 3000
        } else if low > 2000 {
            m = true;
            low - 2000
        } else if low > 1000 {
            z = true;
            low - 1000
        } else {
            low
        };
        if self.exact {
            if raw & 0xE000_0000 != 0 {
                return None;
            }
            if self.depth == 0 {
                self.dimensions = (z, m);
            } else if self.dimensions != (z, m) {
                return None;
            }
        }
        if has_srid {
            let srid = self.u32(le)?;
            if self.depth == 0 {
                self.srid = Some(srid as i32);
            }
        }
        Some(match base {
            1 => Geometry::Point(self.coord(le, z, m)?),
            2 => Geometry::LineString(self.coords(le, z, m)?),
            3 => {
                let n = self.u32(le)? as usize;
                if n == 0 {
                    return Some(Geometry::Polygon { exterior: Ring::default(), interiors: vec![] });
                }
                let exterior = self.ring(le, z, m)?;
                let cap = (n - 1).min((self.b.len() - self.pos) / 4);
                if self.exact && cap != n - 1 {
                    return None;
                }
                self.admit(cap.saturating_mul(size_of::<Ring>()))?;
                let mut interiors = Vec::with_capacity(cap);
                for _ in 1..n {
                    interiors.push(self.ring(le, z, m)?);
                }
                Geometry::Polygon { exterior, interiors }
            }
            4 => Geometry::MultiPoint(self.members(le, |g| match g {
                Geometry::Point(c) => Some(c),
                _ => None,
            })?),
            5 => Geometry::MultiLineString(self.members(le, |g| match g {
                Geometry::LineString(cs) => Some(cs),
                _ => None,
            })?),
            6 => Geometry::MultiPolygon(self.members(le, |g| match g {
                Geometry::Polygon { exterior, interiors } => Some((exterior, interiors)),
                _ => None,
            })?),
            7 => Geometry::GeometryCollection(self.members(le, Some)?),
            8 => {
                let cs = self.coords(le, z, m)?;
                if !crate::vector::curve::is_valid_circular_string_len(cs.len()) {
                    return None;
                }
                Geometry::CircularString(cs)
            }
            9 => Geometry::CompoundCurve(self.members(le, |g| match g {
                Geometry::LineString(cs) => Some(CurveSegment::LineString(cs)),
                Geometry::CircularString(cs) => Some(CurveSegment::CircularString(cs)),
                _ => None,
            })?),
            10 => {
                let rings = self.members(le, |g| match g {
                    Geometry::LineString(cs) => Some(Curve::LineString(cs)),
                    Geometry::CircularString(cs) => Some(Curve::CircularString(cs)),
                    Geometry::CompoundCurve(segs) => Some(Curve::CompoundCurve(segs)),
                    _ => None,
                })?;
                if !self.exact && rings.iter().any(|r| !r.is_closed()) {
                    self.unclosed_ring = true;
                }
                let mut iter = rings.into_iter();
                match iter.next() {
                    None => Geometry::CurvePolygon { exterior: Curve::LineString(Vec::new()), interiors: Vec::new() },
                    Some(exterior) => Geometry::CurvePolygon { exterior, interiors: iter.collect() },
                }
            }
            11 => Geometry::MultiCurve(self.members(le, |g| match g {
                Geometry::LineString(cs) => Some(Curve::LineString(cs)),
                Geometry::CircularString(cs) => Some(Curve::CircularString(cs)),
                Geometry::CompoundCurve(segs) => Some(Curve::CompoundCurve(segs)),
                _ => None,
            })?),
            12 => Geometry::MultiSurface(self.members(le, |g| match g {
                Geometry::Polygon { exterior, interiors } => Some(Surface::Polygon { exterior, interiors }),
                Geometry::CurvePolygon { exterior, interiors } => Some(Surface::CurvePolygon { exterior, interiors }),
                _ => None,
            })?),
            base if unsupported_wkb_type_name(base).is_some() => {
                self.unsupported_type = Some(base);
                return None;
            }
            _ => return None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "sqlite")]
    #[test]
    fn exact_wkb_bounds_collection_and_coordinate_allocations() {
        use crate::vector::cursor::CursorLimits;
        let members = 512u32;
        let mut collection = vec![1, 7, 0, 0, 0];
        collection.extend(members.to_le_bytes());
        for _ in 0..members {
            // Empty LineString children still require owned geometry slots.
            collection.extend([1, 2, 0, 0, 0, 0, 0, 0, 0]);
        }
        let limits = CursorLimits { max_batch_bytes: 16 << 10, ..Default::default() };
        let mut budget = limits.decode_budget(collection.len()).unwrap();
        assert!(matches!(from_wkb_exact(&collection, &mut budget), Err(crate::Error::ResourceLimit(_))));
        let mut line = vec![1, 2, 0, 0, 0];
        line.extend(members.to_le_bytes());
        line.resize(line.len() + members as usize * 16, 0);
        let mut budget = limits.decode_budget(line.len()).unwrap();
        assert!(matches!(from_wkb_exact(&line, &mut budget), Err(crate::Error::ResourceLimit(_))));
    }

    #[test]
    fn decodes_wkb_as_wbvector() {
        let ring = |o: f64| vec![Coord::xy(o, 0.0), Coord::xy(o + 1.0, 0.0), Coord::xy(o, 1.0), Coord::xy(o, 0.0)];
        let poly = Geometry::polygon(ring(0.0), vec![ring(0.2)]);
        let geoms = vec![
            Geometry::point(1.5, -2.0),
            Geometry::Point(Coord { x: 1.0, y: 2.0, z: Some(3.0), m: Some(4.0) }),
            Geometry::line_string(ring(5.0)),
            poly.clone(),
            Geometry::MultiPolygon(vec![(Ring::new(ring(0.0)), vec![]), (Ring::new(ring(3.0)), vec![Ring::new(ring(3.1))])]),
            Geometry::MultiPoint(vec![Coord::xy(1.0, 1.0), Coord { x: 2.0, y: 2.0, z: Some(1.0), m: None }]),
            Geometry::MultiLineString(vec![ring(1.0), vec![]]),
            Geometry::GeometryCollection(vec![poly, Geometry::point(0.0, 0.0)]),
            Geometry::Polygon { exterior: Ring::default(), interiors: vec![] },
        ];
        for g in &geoms {
            let wkb = g.to_wkb();
            assert_eq!(from_wkb(&wkb), Geometry::from_wkb(&wkb).ok(), "{g:?}");
            // Truncated and corrupted encodings fail (or not) alike.
            for cut in 0..wkb.len() {
                assert_eq!(from_wkb(&wkb[..cut]), Geometry::from_wkb(&wkb[..cut]).ok(), "{g:?} cut at {cut}");
            }
            let is_collection = matches!(
                g,
                Geometry::MultiPoint(_) | Geometry::MultiLineString(_) | Geometry::MultiPolygon(_) | Geometry::GeometryCollection(_)
            );
            for at in 0..wkb.len().min(16) {
                let mut bad = wkb.clone();
                bad[at] ^= 0xff;
                // Flipping bytes 3..=4 (outer type high bits) or 12..=13 (first member type high
                // bits in a Multi*/Collection) sets reserved EWKB bits (0x1FFF_0000) or the SRID
                // flag (0x2000_0000), which this parser rejects more strictly than wbvector 0.1.6.
                if (matches!(at, 3 | 4) || (is_collection && matches!(at, 12 | 13))) && Geometry::from_wkb(&bad).is_ok() {
                    assert_eq!(from_wkb(&bad), None, "{g:?} with reserved EWKB bits at {at}");
                    continue;
                }
                assert_eq!(from_wkb(&bad), Geometry::from_wkb(&bad).ok(), "{g:?} corrupted at {at}");
            }
        }
        // Big-endian and EWKB/ISO type codes.
        let mut be = vec![0u8];
        be.extend(1001u32.to_be_bytes());
        for v in [1.0f64, 2.0, 3.0] {
            be.extend(v.to_be_bytes());
        }
        assert_eq!(from_wkb(&be), Geometry::from_wkb(&be).ok());
        let mut ewkb = vec![1u8];
        ewkb.extend((0x8000_0001u32).to_le_bytes());
        for v in [1.0f64, 2.0, 3.0] {
            ewkb.extend(v.to_le_bytes());
        }
        assert_eq!(from_wkb(&ewkb), Geometry::from_wkb(&ewkb).ok());
    }

    #[test]
    fn deeply_nested_collections_fail_without_overflowing() {
        let nested = |levels: usize| {
            let mut b = Vec::new();
            for _ in 0..levels {
                b.extend([1, 7, 0, 0, 0, 1, 0, 0, 0]); // a collection of one member
            }
            b.extend([1, 1, 0, 0, 0]); // the point inside
            b.extend([0u8; 16]);
            b
        };
        assert!(from_wkb(&nested(MAX_DEPTH as usize)).is_some());
        assert_eq!(from_wkb(&nested(MAX_DEPTH as usize + 1)), None);
        assert_eq!(from_wkb(&nested(100_000)), None);
    }

    #[test]
    fn decodes_ewkb_with_srid() {
        // Little-endian EWKB Point with SRID 4326.
        let mut pt = vec![1u8];
        pt.extend((0x2000_0001u32).to_le_bytes());
        pt.extend(4326u32.to_le_bytes());
        pt.extend(12.5f64.to_le_bytes());
        pt.extend((-34.25f64).to_le_bytes());
        assert_eq!(from_wkb(&pt), Some(Geometry::point(12.5, -34.25)));

        // Big-endian EWKB PointZ with SRID 4326.
        let mut ptz = vec![0u8];
        ptz.extend((0xA000_0001u32).to_be_bytes());
        ptz.extend(4326u32.to_be_bytes());
        ptz.extend(1.0f64.to_be_bytes());
        ptz.extend(2.0f64.to_be_bytes());
        ptz.extend(3.0f64.to_be_bytes());
        assert_eq!(from_wkb(&ptz), Some(Geometry::Point(Coord::xyz(1.0, 2.0, 3.0))));

        // EWKB LineString with SRID 4326 and two points.
        let mut ls = vec![1u8];
        ls.extend((0x2000_0002u32).to_le_bytes());
        ls.extend(4326u32.to_le_bytes());
        ls.extend(2u32.to_le_bytes());
        for v in [0.0f64, 1.0, 2.0, 3.0] {
            ls.extend(v.to_le_bytes());
        }
        assert_eq!(from_wkb(&ls), Some(Geometry::LineString(vec![Coord::xy(0.0, 1.0), Coord::xy(2.0, 3.0)])));
    }

    #[test]
    fn encodes_iso_wkb_dimensions_for_all_geometry_types() {
        let mk =
            |x: f64, y: f64, z: bool, m: bool, offset: f64| Coord { x, y, z: z.then_some(10.0 + offset), m: m.then_some(100.0 + offset) };
        let ring =
            |z: bool, m: bool| vec![mk(0.0, 0.0, z, m, 1.0), mk(1.0, 0.0, z, m, 2.0), mk(0.0, 1.0, z, m, 3.0), mk(0.0, 0.0, z, m, 1.0)];
        for (z, m, dim_offset) in [(false, false, 0u32), (true, false, 1000), (false, true, 2000), (true, true, 3000)] {
            let line = vec![mk(0.0, 0.0, z, m, 1.0), mk(1.0, 2.0, z, m, 2.0)];
            let poly_ring = crate::vector::open_ring(ring(z, m));
            let poly = Geometry::Polygon { exterior: poly_ring.clone(), interiors: vec![] };
            let cases = [
                (1u32, Geometry::Point(mk(1.0, 2.0, z, m, 7.0))),
                (2, Geometry::LineString(line.clone())),
                (3, poly.clone()),
                (4, Geometry::MultiPoint(line.clone())),
                (5, Geometry::MultiLineString(vec![line.clone()])),
                (6, Geometry::MultiPolygon(vec![(poly_ring, vec![])])),
                (7, Geometry::GeometryCollection(vec![Geometry::Point(mk(1.0, 2.0, z, m, 7.0)), poly])),
            ];
            for (base, geom) in cases {
                let bytes = crate::vector::to_wkb(&geom);
                assert_eq!(bytes[0], 1, "little-endian");
                let code = u32::from_le_bytes(bytes[1..5].try_into().unwrap());
                assert_eq!(code, base + dim_offset, "z={z}, m={m}, base={base}");
                assert_eq!(from_wkb(&bytes), Some(geom), "round-trip z={z}, m={m}, base={base}");
            }
        }
    }

    #[test]
    fn encodes_empty_and_mixed_dimension_geometries() {
        // Empty geometries write 2D type codes with zero elements.
        for (base, geom) in [
            (2u32, Geometry::LineString(vec![])),
            (3, Geometry::Polygon { exterior: Ring::default(), interiors: vec![] }),
            (4, Geometry::MultiPoint(vec![])),
            (5, Geometry::MultiLineString(vec![])),
            (6, Geometry::MultiPolygon(vec![])),
            (7, Geometry::GeometryCollection(vec![])),
        ] {
            let bytes = crate::vector::to_wkb(&geom);
            assert_eq!(u32::from_le_bytes(bytes[1..5].try_into().unwrap()), base);
            assert_eq!(u32::from_le_bytes(bytes[5..9].try_into().unwrap()), 0);
            assert_eq!(from_wkb(&bytes), Some(geom));
        }

        // Mixed-dimension MultiPoint promotes all members to the combined dimensions (0.0 where absent).
        let mp =
            Geometry::MultiPoint(vec![Coord { x: 1.0, y: 2.0, z: Some(3.0), m: None }, Coord { x: 4.0, y: 5.0, z: None, m: Some(6.0) }]);
        let mp_wkb = crate::vector::to_wkb(&mp);
        assert_eq!(u32::from_le_bytes(mp_wkb[1..5].try_into().unwrap()), 3004);
        assert_eq!(
            from_wkb(&mp_wkb),
            Some(Geometry::MultiPoint(vec![
                Coord { x: 1.0, y: 2.0, z: Some(3.0), m: Some(0.0) },
                Coord { x: 4.0, y: 5.0, z: Some(0.0), m: Some(6.0) },
            ]))
        );

        // Mixed-dimension GeometryCollection promotes members to the collection's dimensions so
        // strict readers (GDAL, GeoPackage exact WKB cursor) accept the encoded bytes.
        let gc = Geometry::GeometryCollection(vec![
            Geometry::Point(Coord { x: 1.0, y: 2.0, z: None, m: Some(5.0) }),
            Geometry::Point(Coord { x: 3.0, y: 4.0, z: Some(10.0), m: None }),
        ]);
        let expected_gc = Geometry::GeometryCollection(vec![
            Geometry::Point(Coord { x: 1.0, y: 2.0, z: Some(0.0), m: Some(5.0) }),
            Geometry::Point(Coord { x: 3.0, y: 4.0, z: Some(10.0), m: Some(0.0) }),
        ]);
        let gc_wkb = crate::vector::to_wkb(&gc);
        assert_eq!(u32::from_le_bytes(gc_wkb[1..5].try_into().unwrap()), 3007);
        assert_eq!(from_wkb(&gc_wkb), Some(expected_gc.clone()));
        #[cfg(feature = "sqlite")]
        {
            let limits = crate::vector::cursor::CursorLimits::default();
            let mut budget = limits.decode_budget(gc_wkb.len()).unwrap();
            assert_eq!(from_wkb_exact(&gc_wkb, &mut budget).unwrap(), Some((expected_gc, (true, true))));
        }
    }

    #[test]
    fn rejects_circular_string_with_invalid_point_count() {
        // 2-point CircularString (WKB type 8, little-endian, 2 points) is invalid per ISO SQL/MM.
        let mut two_pts = vec![1u8];
        two_pts.extend_from_slice(&8u32.to_le_bytes());
        two_pts.extend_from_slice(&2u32.to_le_bytes());
        for v in [0.0f64, 0.0, 1.0, 1.0] {
            two_pts.extend_from_slice(&v.to_le_bytes());
        }
        assert_eq!(from_wkb(&two_pts), None);

        // 4-point CircularString is also invalid (even count).
        let mut four_pts = vec![1u8];
        four_pts.extend_from_slice(&8u32.to_le_bytes());
        four_pts.extend_from_slice(&4u32.to_le_bytes());
        for v in [0.0f64, 0.0, 1.0, 1.0, 2.0, 0.0, 3.0, 1.0] {
            four_pts.extend_from_slice(&v.to_le_bytes());
        }
        assert_eq!(from_wkb(&four_pts), None);
    }

    #[cfg(feature = "sqlite")]
    #[test]
    fn exact_wkb_decode_does_not_warn_on_unclosed_rings() {
        use crate::vector::cursor::CursorLimits;

        // Unclosed Polygon WKB: POLYGON ((0 0, 1 0, 1 1, 0 1)).
        let mut poly = vec![1u8];
        poly.extend_from_slice(&3u32.to_le_bytes());
        poly.extend_from_slice(&1u32.to_le_bytes());
        poly.extend_from_slice(&4u32.to_le_bytes());
        for (x, y) in [(0.0f64, 0.0f64), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)] {
            poly.extend_from_slice(&x.to_le_bytes());
            poly.extend_from_slice(&y.to_le_bytes());
        }
        let limits = CursorLimits::default();
        let mut budget = limits.decode_budget(poly.len()).unwrap();
        let _ = crate::warnings::take();
        let (decoded, dims) = from_wkb_exact(&poly, &mut budget).unwrap().unwrap();
        assert_eq!(dims, (false, false));
        assert!(crate::warnings::take().is_empty());
        assert!(matches!(decoded, Geometry::Polygon { ref exterior, .. } if exterior.0.len() == 4));

        // Unclosed CurvePolygon WKB: CURVEPOLYGON (COMPOUNDCURVE ((0 0, 1 0, 1 1, 0 1))).
        let cp_wkb = Geometry::from_wkt("CURVEPOLYGON (COMPOUNDCURVE ((0 0, 1 0, 1 1, 0 1)))").unwrap().to_wkb();
        let mut budget = limits.decode_budget(cp_wkb.len()).unwrap();
        let _ = crate::warnings::take();
        let (decoded_cp, _) = from_wkb_exact(&cp_wkb, &mut budget).unwrap().unwrap();
        assert!(crate::warnings::take().is_empty());
        assert!(matches!(decoded_cp, Geometry::CurvePolygon { .. }));
    }

    #[test]
    fn unsupported_iso_wkb_types_report_type_code_and_name() {
        let mut ring = Vec::new();
        ring.extend_from_slice(&4u32.to_le_bytes());
        for (x, y) in [(0.0f64, 0.0f64), (1.0, 0.0), (1.0, 1.0), (0.0, 0.0)] {
            ring.extend_from_slice(&x.to_le_bytes());
            ring.extend_from_slice(&y.to_le_bytes());
        }
        let mut triangle = vec![1u8];
        triangle.extend_from_slice(&17u32.to_le_bytes());
        triangle.extend_from_slice(&1u32.to_le_bytes());
        triangle.extend_from_slice(&ring);

        let mut tin = vec![1u8];
        tin.extend_from_slice(&16u32.to_le_bytes());
        tin.extend_from_slice(&1u32.to_le_bytes());
        tin.extend_from_slice(&triangle);

        let mut polyhedral = vec![1u8];
        polyhedral.extend_from_slice(&15u32.to_le_bytes());
        polyhedral.extend_from_slice(&1u32.to_le_bytes());
        polyhedral.push(1);
        polyhedral.extend_from_slice(&3u32.to_le_bytes());
        polyhedral.extend_from_slice(&1u32.to_le_bytes());
        polyhedral.extend_from_slice(&ring);

        for (wkb, expected_code, expected_msg) in [
            (&triangle, 17u32, "unsupported WKB geometry type 17 (Triangle)"),
            (&tin, 16, "unsupported WKB geometry type 16 (TIN)"),
            (&polyhedral, 15, "unsupported WKB geometry type 15 (PolyhedralSurface)"),
        ] {
            let err = Geometry::from_wkb(wkb).unwrap_err();
            assert!(matches!(err, GeoError::UnsupportedWkbType(c) if c == expected_code), "{err}");
            assert_eq!(err.to_string(), expected_msg);

            let ewkb_err = Geometry::from_ewkb(wkb).unwrap_err();
            assert!(matches!(ewkb_err, GeoError::UnsupportedWkbType(c) if c == expected_code), "{ewkb_err}");
            assert_eq!(ewkb_err.to_string(), expected_msg);
        }

        // Z/M/ZM ISO codes, EWKB SRID flag, and nested GeometryCollection members report the base type.
        let mut triangle_z = vec![1u8];
        triangle_z.extend_from_slice(&1017u32.to_le_bytes());
        let err_z = Geometry::from_wkb(&triangle_z).unwrap_err();
        assert!(matches!(err_z, GeoError::UnsupportedWkbType(17)), "{err_z}");

        let mut ewkb_tri = vec![1u8];
        ewkb_tri.extend_from_slice(&(0x2000_0000u32 | 17).to_le_bytes());
        ewkb_tri.extend_from_slice(&4326u32.to_le_bytes());
        let err_ewkb = Geometry::from_ewkb(&ewkb_tri).unwrap_err();
        assert!(matches!(err_ewkb, GeoError::UnsupportedWkbType(17)), "{err_ewkb}");

        let mut gc = vec![1u8];
        gc.extend_from_slice(&7u32.to_le_bytes());
        gc.extend_from_slice(&1u32.to_le_bytes());
        gc.extend_from_slice(&triangle);
        let err_gc = Geometry::from_wkb(&gc).unwrap_err();
        assert!(matches!(err_gc, GeoError::UnsupportedWkbType(17)), "{err_gc}");
        assert_eq!(err_gc.to_string(), "unsupported WKB geometry type 17 (Triangle)");

        // Malformed or unknown type codes still fail as InvalidWkb, not UnsupportedWkbType.
        let mut corrupt = vec![1u8];
        corrupt.extend_from_slice(&999u32.to_le_bytes());
        assert!(matches!(Geometry::from_wkb(&corrupt), Err(GeoError::InvalidWkb { .. })));
    }
}
