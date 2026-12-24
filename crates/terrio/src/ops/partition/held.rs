// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! The features of many parts, held until each part is written: encoded in memory, and in a
//! temporary file beyond a limit.

use crate::drivers::vector::{Spill, spill};
use crate::vector::{Coord, Curve, CurveSegment, Feature, FieldValue, Geometry, Ring, Surface};
use crate::{Error, Result};
use std::io::{Read, Seek, SeekFrom, Write};
use std::sync::{Mutex, PoisonError};

/// The bytes of features held in memory, for all the parts.
const IN_MEMORY: usize = 16 << 20;

/// The bytes read back at once, and those of one part that go to the file by themselves.
pub(super) const PIECE: usize = 4 << 20;

/// The features of some parts, each in the order they were added.
#[derive(Default)]
pub(super) struct Held {
    parts: Vec<Part>,
    /// The bytes in memory.
    bytes: usize,
    file: Option<Mutex<Box<dyn Spill>>>,
    end: u64,
}

#[derive(Default)]
struct Part {
    /// Where its first features are in the file.
    pieces: Vec<(u64, usize)>,
    /// Its last features.
    buffer: Vec<u8>,
}

impl Held {
    pub(super) fn push(&mut self, part: usize, feature: &Feature) -> Result<()> {
        if self.parts.len() <= part {
            self.parts.resize_with(part + 1, Part::default);
        }
        let buffer = &mut self.parts[part].buffer;
        let before = buffer.len();
        feature.put(buffer);
        self.bytes += buffer.len() - before;
        if buffer.len() >= PIECE {
            self.spill_part(part)?;
        } else if self.bytes >= IN_MEMORY {
            for part in 0..self.parts.len() {
                self.spill_part(part)?;
            }
        }
        Ok(())
    }

    fn spill_part(&mut self, part: usize) -> Result<()> {
        let part = &mut self.parts[part];
        if part.buffer.is_empty() {
            return Ok(());
        }
        let file = match &mut self.file {
            Some(file) => file,
            None => self.file.insert(Mutex::new(spill()?)),
        };
        let buffer = std::mem::take(&mut part.buffer);
        let file = file.get_mut().unwrap_or_else(PoisonError::into_inner);
        file.seek(SeekFrom::Start(self.end))?;
        file.write_all(&buffer)?;
        part.pieces.push((self.end, buffer.len()));
        self.end += buffer.len() as u64;
        self.bytes -= buffer.len();
        Ok(())
    }

    /// The encoded bytes of a part.
    pub(super) fn size(&self, part: usize) -> usize {
        self.parts.get(part).map_or(0, |p| p.pieces.iter().map(|p| p.1).sum::<usize>() + p.buffer.len())
    }

    /// The next features of a part, about [`PIECE`] bytes of them; `None` after the last. `at` is 0
    /// at first, and moves on.
    pub(super) fn next(&self, part: usize, at: &mut usize) -> Result<Option<Vec<Feature>>> {
        let part = &self.parts[part];
        let mut bytes = Vec::new();
        while bytes.len() < PIECE && *at <= part.pieces.len() {
            match (part.pieces.get(*at), &self.file) {
                (Some(&(start, len)), Some(file)) => {
                    let before = bytes.len();
                    bytes.resize(before + len, 0);
                    let mut file = file.lock().unwrap_or_else(PoisonError::into_inner);
                    file.seek(SeekFrom::Start(start))?;
                    file.read_exact(&mut bytes[before..])?;
                }
                _ => bytes.extend_from_slice(&part.buffer),
            }
            *at += 1;
        }
        let mut rest = &bytes[..];
        let mut features = Vec::new();
        while !rest.is_empty() {
            features.push(Feature::take(&mut rest)?);
        }
        Ok((!features.is_empty()).then_some(features))
    }
}

/// A value written as bytes and read back the same. Not well-known binary, which closes rings and
/// gives every coordinate the same dimensions.
trait Stored: Sized {
    fn put(&self, out: &mut Vec<u8>);
    fn take(from: &mut &[u8]) -> Result<Self>;
}

fn bytes<'a>(from: &mut &'a [u8], n: usize) -> Result<&'a [u8]> {
    let (taken, rest) = from.split_at_checked(n).ok_or_else(damaged)?;
    *from = rest;
    Ok(taken)
}

fn damaged() -> Error {
    Error::InvalidData("the temporary file of the partitions is damaged".into())
}

macro_rules! numbers {
    ($($t:ty),*) => {$(
        impl Stored for $t {
            fn put(&self, out: &mut Vec<u8>) {
                out.extend_from_slice(&self.to_le_bytes());
            }
            fn take(from: &mut &[u8]) -> Result<Self> {
                let taken = bytes(from, size_of::<$t>())?;
                Ok(<$t>::from_le_bytes(taken.try_into().map_err(|_| damaged())?))
            }
        }
    )*};
}
numbers!(u8, u64, i64, f64);

impl<T: Stored> Stored for Vec<T> {
    fn put(&self, out: &mut Vec<u8>) {
        (self.len() as u64).put(out);
        self.iter().for_each(|v| v.put(out));
    }
    fn take(from: &mut &[u8]) -> Result<Self> {
        let n = u64::take(from)? as usize;
        // No value takes less than a byte.
        let mut out = Vec::with_capacity(n.min(from.len()));
        for _ in 0..n {
            out.push(T::take(from)?);
        }
        Ok(out)
    }
}

impl<A: Stored, B: Stored> Stored for (A, B) {
    fn put(&self, out: &mut Vec<u8>) {
        self.0.put(out);
        self.1.put(out);
    }
    fn take(from: &mut &[u8]) -> Result<Self> {
        Ok((A::take(from)?, B::take(from)?))
    }
}

impl Stored for String {
    fn put(&self, out: &mut Vec<u8>) {
        (self.len() as u64).put(out);
        out.extend_from_slice(self.as_bytes());
    }
    fn take(from: &mut &[u8]) -> Result<Self> {
        let n = u64::take(from)? as usize;
        String::from_utf8(bytes(from, n)?.to_vec()).map_err(|_| damaged())
    }
}

impl Stored for Coord {
    fn put(&self, out: &mut Vec<u8>) {
        out.push(u8::from(self.z.is_some()) | u8::from(self.m.is_some()) << 1);
        self.x.put(out);
        self.y.put(out);
        self.z.iter().chain(&self.m).for_each(|v| v.put(out));
    }
    fn take(from: &mut &[u8]) -> Result<Self> {
        let has = u8::take(from)?;
        let (x, y) = (f64::take(from)?, f64::take(from)?);
        let z = (has & 1 != 0).then(|| f64::take(from)).transpose()?;
        let m = (has & 2 != 0).then(|| f64::take(from)).transpose()?;
        Ok(Self { x, y, z, m })
    }
}

impl Stored for Ring {
    fn put(&self, out: &mut Vec<u8>) {
        self.0.put(out);
    }
    fn take(from: &mut &[u8]) -> Result<Self> {
        Ok(Self(Vec::take(from)?))
    }
}

/// The variants of an enum, each with a number and the fields it stores.
macro_rules! variants {
    ($t:ident { $($n:literal => $v:ident $(($f:ident))? $({ $($g:ident),+ })?),+ $(,)? }) => {
        impl Stored for $t {
            fn put(&self, out: &mut Vec<u8>) {
                match self {
                    $(Self::$v $(($f))? $({ $($g),+ })? => {
                        out.push($n);
                        $($f.put(out);)?
                        $($($g.put(out);)+)?
                    })+
                }
            }
            fn take(from: &mut &[u8]) -> Result<Self> {
                Ok(match u8::take(from)? {
                    $($n => {
                        $(let $f = Stored::take(from)?;)?
                        $($(let $g = Stored::take(from)?;)+)?
                        Self::$v $(($f))? $({ $($g),+ })?
                    })+
                    _ => return Err(damaged()),
                })
            }
        }
    };
}

variants!(CurveSegment { 0 => LineString(c), 1 => CircularString(c) });
variants!(Curve { 0 => LineString(c), 1 => CircularString(c), 2 => CompoundCurve(s) });
variants!(Surface { 0 => Polygon { exterior, interiors }, 1 => CurvePolygon { exterior, interiors } });
variants!(Geometry {
    0 => Point(c),
    1 => LineString(c),
    2 => Polygon { exterior, interiors },
    3 => MultiPoint(c),
    4 => MultiLineString(c),
    5 => MultiPolygon(p),
    6 => GeometryCollection(g),
    7 => CircularString(c),
    8 => CompoundCurve(s),
    9 => CurvePolygon { exterior, interiors },
    10 => MultiCurve(c),
    11 => MultiSurface(s),
});
variants!(FieldValue {
    0 => Null,
    1 => Integer(v),
    2 => Float(v),
    3 => Text(v),
    4 => Boolean(v),
    5 => Blob(v),
    6 => Date(v),
    7 => DateTime(v),
});

impl Stored for bool {
    fn put(&self, out: &mut Vec<u8>) {
        out.push(u8::from(*self));
    }
    fn take(from: &mut &[u8]) -> Result<Self> {
        Ok(u8::take(from)? != 0)
    }
}

impl Stored for Feature {
    fn put(&self, out: &mut Vec<u8>) {
        self.fid.put(out);
        self.geometry.is_some().put(out);
        self.geometry.iter().for_each(|g| g.put(out));
        self.attributes.put(out);
    }
    fn take(from: &mut &[u8]) -> Result<Self> {
        let fid = u64::take(from)?;
        let geometry = bool::take(from)?.then(|| Geometry::take(from)).transpose()?;
        Ok(Self { fid, geometry, attributes: Vec::take(from)? })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn features_read_back_are_those_added() {
        let c = |x: f64| Coord { x, y: -x, z: (x > 1.0).then_some(x * 2.0), m: (x > 2.0).then_some(0.5) };
        let (cs, ring) = (vec![c(0.0), c(1.5), c(3.0)], Ring(vec![c(0.0), c(1.0), c(5.0)]));
        let segments = vec![CurveSegment::LineString(cs.clone()), CurveSegment::CircularString(cs.clone())];
        let curves = vec![Curve::LineString(cs.clone()), Curve::CircularString(vec![]), Curve::CompoundCurve(segments.clone())];
        let (exterior, interiors) = (ring.clone(), vec![Ring(vec![]), ring.clone()]);
        let polygon = Geometry::Polygon { exterior: exterior.clone(), interiors: interiors.clone() };
        let surfaces = vec![
            Surface::Polygon { exterior: exterior.clone(), interiors: interiors.clone() },
            Surface::CurvePolygon { exterior: curves[0].clone(), interiors: curves.clone() },
        ];
        let geometries = [
            Geometry::Point(c(4.0)),
            Geometry::LineString(cs.clone()),
            polygon.clone(),
            Geometry::MultiPoint(vec![]),
            Geometry::MultiLineString(vec![cs.clone(), vec![]]),
            Geometry::MultiPolygon(vec![(exterior, interiors)]),
            Geometry::GeometryCollection(vec![polygon, Geometry::GeometryCollection(vec![])]),
            Geometry::CircularString(cs),
            Geometry::CompoundCurve(segments),
            Geometry::CurvePolygon { exterior: curves[2].clone(), interiors: vec![] },
            Geometry::MultiCurve(curves),
            Geometry::MultiSurface(surfaces),
        ];
        let values = vec![
            FieldValue::Null,
            FieldValue::Integer(i64::MIN),
            FieldValue::Float(-0.1),
            FieldValue::Text("é\0".into()),
            FieldValue::Boolean(true),
            FieldValue::Blob(vec![0, 255]),
            FieldValue::Date("2024-01-02".into()),
            FieldValue::DateTime(String::new()),
        ];
        let mut features: Vec<Feature> = geometries
            .into_iter()
            .enumerate()
            .map(|(i, g)| Feature { fid: u64::MAX - i as u64, geometry: Some(g), attributes: values.clone() })
            .collect();
        features.push(Feature { fid: 0, geometry: None, attributes: vec![] });
        // Larger than a piece, and more than is held in memory for all the parts.
        features.push(Feature { fid: 1, geometry: None, attributes: vec![FieldValue::Blob(vec![7; PIECE + 1])] });
        features.push(Feature { fid: 2, geometry: None, attributes: vec![FieldValue::Blob(vec![8; PIECE / 2])] });
        let mut held = Held::default();
        for _ in 0..3 {
            for f in &features {
                for part in 0..7 {
                    held.push(part, f).unwrap();
                    assert!(held.bytes < IN_MEMORY);
                }
            }
        }
        for part in 0..7 {
            assert!(held.size(part) > 3 * PIECE);
            let (mut at, mut read) = (0, Vec::new());
            while let Some(some) = held.next(part, &mut at).unwrap() {
                read.extend(some);
            }
            let same = |a: &Feature, b: &Feature| a.fid == b.fid && a.geometry == b.geometry && a.attributes == b.attributes;
            assert_eq!(read.len(), 3 * features.len());
            assert!(read.iter().zip(features.iter().cycle()).all(|(a, b)| same(a, b)), "part {part}");
        }
    }
}
