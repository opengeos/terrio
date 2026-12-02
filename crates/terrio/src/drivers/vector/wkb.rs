//! Well-known binary geometries, decoded straight from the bytes.

#[cfg(feature = "sqlite")]
use crate::vector::cursor::DecodeBudget;
use wbvector::{Coord, Geometry, Ring};

/// Decodes supported WKB and EWKB directly, allocating coordinate vectors at their final size.
/// Unlike `Geometry::from_wkb`, this skips EWKB SRIDs and rejects reserved type bits explicitly.
pub(crate) fn from_wkb(b: &[u8]) -> Option<Geometry> {
    Wkb {
        b,
        pos: 0,
        depth: 0,
        exact: false,
        dimensions: (false, false),
        #[cfg(feature = "sqlite")]
        budget: None,
        #[cfg(feature = "sqlite")]
        budget_error: None,
    }
    .geometry()
}

/// Decodes ISO WKB, preserving all ring vertices and the dimensions of empty geometries.
/// Collection members with different declared dimensions cannot be represented without losing
/// per-member dimension declarations, so they are refused.
#[cfg(feature = "sqlite")]
pub(super) fn from_wkb_exact(b: &[u8], budget: &mut DecodeBudget) -> crate::Result<Option<(Geometry, (bool, bool))>> {
    let mut reader = Wkb { b, pos: 0, depth: 0, exact: true, dimensions: (false, false), budget: Some(budget), budget_error: None };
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
    dimensions: (bool, bool),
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
        let mut cs = self.coords(le, z, m)?;
        // The closing point is dropped.
        if !self.exact && cs.len() > 1 && cs.first() == cs.last() {
            cs.pop();
        }
        Some(Ring::new(cs))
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
        if self.exact && order > 1 {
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
            let _srid = self.u32(le)?;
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
}
