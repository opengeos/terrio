// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! Polygons as the arrays of a CF-1.8 geometry container (section 7.5, "Geometries").

use super::{Coord, Geometry, Ring, open_ring};
use crate::{Error, Result};

/// Polygons and multipolygons as the flat arrays CF-1.8 stores them in: the vertices of every
/// ring, exterior rings anticlockwise and holes clockwise, each ring closed.
///
/// Only x and y are kept, and CF does not tell a multipolygon of one part from a polygon.
///
/// ```
/// use terrio::vector::{Geometry, cf::CfPolygons};
/// let zone = Geometry::from_wkt("POLYGON ((0 0, 4 0, 4 4, 0 0))")?;
/// let cf = CfPolygons::from_geometries([&zone])?;
/// assert_eq!((cf.node_count.as_slice(), cf.interior_ring.as_slice()), (&[4][..], &[0][..]));
/// assert_eq!(cf.to_geometries()?, [zone]);
/// # Ok::<(), terrio::Error>(())
/// ```
#[derive(Debug, Clone, PartialEq, Default)]
pub struct CfPolygons {
    /// The x of each vertex.
    pub x: Vec<f64>,
    /// The y of each vertex.
    pub y: Vec<f64>,
    /// The vertices of each geometry.
    pub node_count: Vec<i32>,
    /// The vertices of each ring (CF counts a hole as a part).
    pub part_node_count: Vec<i32>,
    /// Whether each ring is a hole: 1, or 0 for an exterior ring.
    pub interior_ring: Vec<i32>,
}

impl CfPolygons {
    /// The arrays of `geometries`.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] for a geometry that is empty or not a polygon, giving its
    /// position, or more than `i32::MAX` vertices in one.
    pub fn from_geometries<'a>(geometries: impl IntoIterator<Item = &'a Geometry>) -> Result<Self> {
        let mut out = Self::default();
        for (i, geometry) in geometries.into_iter().enumerate() {
            let before = out.x.len();
            match geometry {
                Geometry::Polygon { exterior, interiors } if !exterior.is_empty() => out.push_polygon(exterior, interiors)?,
                Geometry::MultiPolygon(parts) if !parts.is_empty() && parts.iter().all(|(e, _)| !e.is_empty()) => {
                    for (exterior, interiors) in parts {
                        out.push_polygon(exterior, interiors)?;
                    }
                }
                Geometry::Polygon { .. } | Geometry::MultiPolygon(_) => {
                    return Err(Error::InvalidArgument(format!("geometry {i} is empty: CF geometries cannot store it")));
                }
                _ => return Err(Error::InvalidArgument(format!("geometry {i} is not a polygon"))),
            }
            out.node_count.push(count(out.x.len() - before)?);
        }
        Ok(out)
    }

    fn push_polygon(&mut self, exterior: &Ring, holes: &[Ring]) -> Result<()> {
        for (ring, hole) in std::iter::once((exterior, false)).chain(holes.iter().filter(|h| !h.is_empty()).map(|h| (h, true))) {
            let mut coords: Vec<&Coord> = ring.coords().iter().collect();
            if (ring.signed_area() > 0.0) == hole {
                coords.reverse();
            }
            // terrio's rings are open: no closing vertex.
            if let (Some(first), Some(last)) = (coords.first(), coords.last())
                && (first.x, first.y) != (last.x, last.y)
            {
                coords.push(first);
            }
            self.x.extend(coords.iter().map(|c| c.x));
            self.y.extend(coords.iter().map(|c| c.y));
            self.part_node_count.push(count(coords.len())?);
            self.interior_ring.push(i32::from(hole));
        }
        Ok(())
    }

    /// The geometries: a polygon, or a multipolygon when it has several exterior rings.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] when the arrays do not fit together: lengths or counts that
    /// disagree, a ring across two geometries, or a geometry that does not start with an
    /// exterior ring.
    pub fn to_geometries(&self) -> Result<Vec<Geometry>> {
        let invalid = |why: &str| Error::InvalidArgument(format!("CF geometries: {why}"));
        if self.x.len() != self.y.len() {
            return Err(invalid("x and y differ in length"));
        }
        if self.part_node_count.len() != self.interior_ring.len() {
            return Err(invalid("part_node_count and interior_ring differ in length"));
        }
        let positive = |n: i32| usize::try_from(n).ok().filter(|&n| n > 0).ok_or_else(|| invalid("a count is not positive"));
        let mut rings = self.part_node_count.iter().zip(&self.interior_ring);
        let mut node = 0;
        let mut out = Vec::with_capacity(self.node_count.len());
        for &nodes in &self.node_count {
            let mut left = positive(nodes)?;
            let mut parts: Vec<(Ring, Vec<Ring>)> = Vec::new();
            while left > 0 {
                let (&n, &hole) = rings.next().ok_or_else(|| invalid("fewer rings than node_count needs"))?;
                let n = positive(n)?;
                left = left.checked_sub(n).ok_or_else(|| invalid("a ring crosses two geometries"))?;
                let (Some(x), Some(y)) = (self.x.get(node..node + n), self.y.get(node..node + n)) else {
                    return Err(invalid("fewer vertices than the counts need"));
                };
                node += n;
                let ring = open_ring(x.iter().zip(y).map(|(&x, &y)| Coord::xy(x, y)).collect());
                match (hole, parts.last_mut()) {
                    (0, _) => parts.push((ring, Vec::new())),
                    (1, Some((_, holes))) => holes.push(ring),
                    (1, None) => return Err(invalid("a geometry starts with an interior ring")),
                    _ => return Err(invalid("interior_ring is neither 0 nor 1")),
                }
            }
            out.push(match <[_; 1]>::try_from(parts) {
                Ok([(exterior, interiors)]) => Geometry::Polygon { exterior, interiors },
                Err(parts) => Geometry::MultiPolygon(parts),
            });
        }
        if rings.next().is_some() || node != self.x.len() {
            return Err(invalid("more rings or vertices than node_count needs"));
        }
        Ok(out)
    }
}

fn count(n: usize) -> Result<i32> {
    i32::try_from(n).map_err(|_| Error::InvalidArgument("too many vertices for CF geometries".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn geometry(wkt: &str) -> Geometry {
        Geometry::from_wkt(wkt).unwrap()
    }

    /// Holes, several parts and either ring direction come back; direction is normalized.
    #[test]
    fn polygons_come_back() {
        let zones = [
            geometry("POLYGON ((0 0, 9 0, 9 9, 0 9, 0 0), (1 1, 1 2, 2 2, 2 1, 1 1), (4 4, 4 5, 5 5, 4 4))"),
            geometry("MULTIPOLYGON (((0 0, 1 0, 1 1, 0 0)), ((5 5, 9 5, 9 9, 5 5), (6 5.5, 7 6, 7 5.5, 6 5.5)))"),
            geometry("POLYGON ((3 3, 4 3, 4 4, 3 3))"),
        ];
        let cf = CfPolygons::from_geometries(&zones).unwrap();
        assert_eq!(cf.node_count, [14, 12, 4]);
        assert_eq!(cf.interior_ring, [0, 1, 1, 0, 0, 1, 0]);
        assert_eq!(cf.to_geometries().unwrap(), zones);
        let clockwise = geometry("POLYGON ((3 3, 4 4, 4 3, 3 3))");
        let cf = CfPolygons::from_geometries([&clockwise]).unwrap();
        assert_eq!((cf.x, cf.y), (vec![4.0, 4.0, 3.0, 4.0], vec![3.0, 4.0, 3.0, 3.0]), "anticlockwise, closed");
        assert!(CfPolygons::from_geometries([]).unwrap().to_geometries().unwrap().is_empty());
    }

    #[test]
    fn geometries_cf_polygons_cannot_store_are_errors() {
        for wkt in ["POINT (1 2)", "LINESTRING (0 0, 1 1)", "POLYGON EMPTY", "MULTIPOLYGON EMPTY"] {
            let good = geometry("POLYGON ((3 3, 4 3, 4 4, 3 3))");
            let err = CfPolygons::from_geometries([&good, &geometry(wkt)]).unwrap_err().to_string();
            assert!(err.contains("geometry 1"), "{wkt}: {err}");
        }
    }

    #[test]
    fn arrays_that_do_not_fit_together_are_errors() {
        let good = CfPolygons::from_geometries([&geometry("POLYGON ((0 0, 9 0, 9 9, 0 0), (3 1, 4 2, 4 1, 3 1))")]).unwrap();
        type Change = fn(&mut CfPolygons);
        let broken: [(&str, Change); 10] = [
            ("differ in length", |c| c.y.truncate(3)),
            ("differ in length", |c| c.interior_ring.truncate(1)),
            ("not positive", |c| c.node_count[0] = -1),
            ("not positive", |c| c.part_node_count[0] = 0),
            ("fewer rings", |c| c.node_count[0] = 12),
            ("crosses", |c| c.node_count[0] = 6),
            ("fewer vertices", |c| {
                c.x.truncate(6);
                c.y.truncate(6);
            }),
            ("more rings", |c| c.node_count[0] = 4),
            ("starts with an interior", |c| c.interior_ring[0] = 1),
            ("neither 0 nor 1", |c| c.interior_ring[1] = i32::MIN),
        ];
        for (why, change) in broken {
            let mut cf = good.clone();
            change(&mut cf);
            let err = cf.to_geometries().unwrap_err().to_string();
            assert!(err.contains(why), "{why}: {err}");
        }
    }
}
