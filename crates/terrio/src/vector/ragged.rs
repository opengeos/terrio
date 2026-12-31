// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! Geometries from one array of coordinates and the offsets that part it ("ragged arrays").

use super::{Coord, Geometry, GeometryType, Ring, open_ring};
use crate::{Error, Result};

/// The geometries of type `geometry_type` whose vertices are `coords`, `dims` values each (x and y,
/// or x, y and z), one after another.
///
/// `offsets` part them, from the vertices outwards, as in GeoArrow and in Shapely's
/// `from_ragged_array`: part `i` of a level holds the parts `offsets[i]..offsets[i + 1]` of the
/// level below, so a level of `n` parts has `n + 1` offsets, the first 0 and the last the length of
/// the level below.
///
/// | Type | Levels of `offsets` |
/// |---|---|
/// | Point | none |
/// | LineString, MultiPoint | geometries |
/// | Polygon | rings, polygons; or rings alone, each a polygon |
/// | MultiLineString | lines, geometries |
/// | MultiPolygon | rings, polygons, geometries |
///
/// The first ring of a polygon is its exterior, the others its holes. Rings may repeat their first
/// vertex at the end or not.
///
/// ```
/// use terrio::vector::{Geometry, GeometryType, ragged::geometries_from_ragged};
/// let coords = [0.0, 0.0, 4.0, 0.0, 4.0, 4.0, 5.0, 5.0, 6.0, 5.0, 6.0, 6.0];
/// let triangles = geometries_from_ragged(GeometryType::Polygon, &coords, 2, &[&[0, 3, 6]])?;
/// assert_eq!(triangles[1], Geometry::from_wkt("POLYGON ((5 5, 6 5, 6 6, 5 5))")?);
/// # Ok::<(), terrio::Error>(())
/// ```
///
/// # Errors
///
/// [`Error::InvalidArgument`] for another type, `dims` or number of levels, and for offsets that
/// decrease or do not cover the level below.
pub fn geometries_from_ragged(geometry_type: GeometryType, coords: &[f64], dims: usize, offsets: &[&[usize]]) -> Result<Vec<Geometry>> {
    use GeometryType as T;
    let invalid = |text: String| Err(Error::InvalidArgument(text));
    if !matches!(dims, 2 | 3) || !coords.len().is_multiple_of(dims) {
        return invalid(format!("coordinates take 2 or 3 values each, not {dims}, and {} values do not part so", coords.len()));
    }
    let levels: &[usize] = match geometry_type {
        T::Point => &[0],
        T::LineString | T::MultiPoint => &[1],
        T::Polygon => &[1, 2],
        T::MultiLineString => &[2],
        T::MultiPolygon => &[3],
        other => return invalid(format!("{} geometries are not made from arrays", other.as_str())),
    };
    if !levels.contains(&offsets.len()) {
        let wanted: Vec<String> = levels.iter().map(usize::to_string).collect();
        return invalid(format!("a {} takes {} arrays of offsets, not {}", geometry_type.as_str(), wanted.join(" or "), offsets.len()));
    }
    let mut below = coords.len() / dims;
    for (level, o) in offsets.iter().enumerate() {
        let (Some(&first), Some(&last)) = (o.first(), o.last()) else {
            return invalid(format!("offsets {level} are empty: n parts take n + 1 offsets"));
        };
        if let Some(i) = o.windows(2).position(|w| w[1] < w[0]) {
            return invalid(format!("offsets {level} decrease from {} to {} at {}", o[i], o[i + 1], i + 1));
        }
        if first != 0 || last != below {
            let what = if level == 0 { "coordinates" } else { "parts of the level below" };
            return invalid(format!("offsets {level} go from {first} to {last}: they must go from 0 to {below}, the number of {what}"));
        }
        below = o.len() - 1;
    }

    let line = |from: usize, to: usize| -> Vec<Coord> {
        let vertices = coords[from * dims..to * dims].chunks_exact(dims);
        vertices.map(|c| if dims == 3 { Coord::xyz(c[0], c[1], c[2]) } else { Coord::xy(c[0], c[1]) }).collect()
    };
    let part = |level: usize, i: usize| offsets[level][i]..offsets[level][i + 1];
    let ring = |i: usize| -> Ring {
        let r = part(0, i);
        open_ring(line(r.start, r.end))
    };
    let polygon = |rings: std::ops::Range<usize>| -> (Ring, Vec<Ring>) {
        let mut rings = rings.map(ring);
        (rings.next().unwrap_or_default(), rings.collect())
    };
    let geometry = |i: usize| -> Geometry {
        let vertices = |i: usize| {
            let r = part(0, i);
            line(r.start, r.end)
        };
        match geometry_type {
            T::Point => Geometry::Point(line(i, i + 1)[0].clone()),
            T::LineString => Geometry::LineString(vertices(i)),
            T::MultiPoint => Geometry::MultiPoint(vertices(i)),
            T::MultiLineString => Geometry::MultiLineString(part(1, i).map(vertices).collect()),
            T::MultiPolygon => Geometry::MultiPolygon(part(2, i).map(|p| polygon(part(1, p))).collect()),
            _ => {
                let (exterior, interiors) = polygon(if offsets.len() == 1 { i..i + 1 } else { part(1, i) });
                Geometry::Polygon { exterior, interiors }
            }
        }
    };
    Ok((0..below).map(geometry).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wkt(t: GeometryType, coords: &[f64], dims: usize, offsets: &[&[usize]]) -> Vec<Geometry> {
        geometries_from_ragged(t, coords, dims, offsets).unwrap()
    }

    #[test]
    fn each_type_takes_its_levels_of_offsets() {
        let g = |s: &str| Geometry::from_wkt(s).unwrap();
        let line = [0., 0., 1., 0., 1., 1., 5., 5., 6., 5.];
        assert_eq!(wkt(GeometryType::Point, &line[..4], 2, &[]), [g("POINT (0 0)"), g("POINT (1 0)")]);
        assert_eq!(wkt(GeometryType::Point, &[1., 2., 3.], 3, &[]), [g("POINT Z (1 2 3)")]);
        assert_eq!(wkt(GeometryType::LineString, &line, 2, &[&[0, 3, 5]]), [g("LINESTRING (0 0, 1 0, 1 1)"), g("LINESTRING (5 5, 6 5)")]);
        assert_eq!(wkt(GeometryType::MultiPoint, &line, 2, &[&[0, 3, 5]]), [g("MULTIPOINT (0 0, 1 0, 1 1)"), g("MULTIPOINT (5 5, 6 5)")]);
        assert_eq!(
            wkt(GeometryType::MultiLineString, &line, 2, &[&[0, 3, 5], &[0, 2]]),
            [g("MULTILINESTRING ((0 0, 1 0, 1 1), (5 5, 6 5))")]
        );

        // A square with a hole, closed, and a triangle, open.
        let coords = [0., 0., 9., 0., 9., 9., 0., 9., 0., 0., 1., 1., 1., 2., 2., 2., 1., 1., 20., 0., 21., 0., 21., 1.];
        let holed = "((0 0, 9 0, 9 9, 0 9, 0 0), (1 1, 1 2, 2 2, 1 1))";
        let triangle = "((20 0, 21 0, 21 1, 20 0))";
        let rings: &[usize] = &[0, 5, 9, 12];
        assert_eq!(
            wkt(GeometryType::Polygon, &coords, 2, &[rings, &[0, 2, 3]]),
            [g(&format!("POLYGON {holed}")), g(&format!("POLYGON {triangle}"))]
        );
        assert_eq!(
            wkt(GeometryType::MultiPolygon, &coords, 2, &[rings, &[0, 2, 3], &[0, 2]]),
            [g(&format!("MULTIPOLYGON ({holed}, {triangle})"))]
        );
        // One ring a polygon; none of them holes.
        assert_eq!(wkt(GeometryType::Polygon, &coords, 2, &[rings]).len(), 3);
        // Parts without vertices or rings.
        let empty = wkt(GeometryType::Polygon, &coords[..10], 2, &[&[0, 5], &[0, 0, 1, 1]]);
        assert_eq!(empty.iter().map(Geometry::is_empty).collect::<Vec<_>>(), [true, false, true]);
        assert!(wkt(GeometryType::Polygon, &[], 2, &[&[0]]).is_empty());
    }

    #[test]
    fn offsets_that_do_not_part_the_coordinates_are_refused() {
        let refused = |t, dims, offsets: &[&[usize]], text: &str| {
            let error = geometries_from_ragged(t, &[0.; 12], dims, offsets).unwrap_err().to_string();
            assert!(error.contains(text), "{error}");
        };
        refused(GeometryType::Polygon, 2, &[&[0, 3]], "from 0 to 6");
        refused(GeometryType::Polygon, 2, &[&[3, 6]], "from 0 to 6");
        refused(GeometryType::Polygon, 2, &[&[0, 7]], "from 0 to 6");
        refused(GeometryType::Polygon, 2, &[&[0, 7, 6]], "decrease from 7 to 6");
        refused(GeometryType::Polygon, 2, &[&[0, 3, 6], &[0, 1]], "from 0 to 2");
        refused(GeometryType::Polygon, 2, &[&[]], "empty");
        refused(GeometryType::Polygon, 2, &[], "takes 1 or 2 arrays of offsets, not 0");
        refused(GeometryType::Point, 2, &[&[0, 6]], "takes 0 arrays of offsets, not 1");
        refused(GeometryType::Point, 5, &[], "2 or 3 values");
        refused(GeometryType::CurvePolygon, 2, &[&[0, 6]], "not made from arrays");
    }
}
