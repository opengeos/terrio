//! What writers learn from a layer's features before writing it: the field widths and value
//! ranges, geometry types, dimensions and extent that decide column types and headers.
//!
//! A writer of a whole layer computes the profile from its features ([`LayerProfile::of`]); a
//! streaming writer receives it from a first pass over the data ([`LayerProfile::add`] on each
//! chunk), so both make the same decisions.

use crate::vector::{Feature, FieldType, FieldValue, GeometryType, Layer};

/// What the values of one field hold.
#[derive(Debug, Clone, PartialEq)]
pub struct FieldProfile {
    /// The number of non-null values.
    pub non_null: usize,
    /// Every non-null value is an integer (or a real) in the range of a 32-bit integer.
    pub all_int32: bool,
    /// No value that converts to an integer falls outside the range of a 32-bit integer.
    pub no_int_beyond_int32: bool,
    /// The longest decimal representation of the values that convert to integers.
    pub longest_int: usize,
    /// The longest value as text (non-null values).
    pub longest_text: usize,
    /// Every non-null value is a `YYYY-MM-DD` date.
    pub all_dates: bool,
    /// Every non-null value is an ISO 8601 date-time.
    pub all_datetimes: bool,
    /// The number of non-null values that are date-times with a time zone offset.
    pub with_offset: usize,
}

impl Default for FieldProfile {
    fn default() -> Self {
        Self {
            non_null: 0,
            all_int32: true,
            no_int_beyond_int32: true,
            longest_int: 0,
            longest_text: 0,
            all_dates: true,
            all_datetimes: true,
            with_offset: 0,
        }
    }
}

/// The text of a value, as the Shapefile writer measures it.
pub(crate) fn text_len(v: &FieldValue) -> usize {
    match v {
        FieldValue::Text(s) | FieldValue::Date(s) | FieldValue::DateTime(s) => s.len(),
        FieldValue::Integer(x) => x.to_string().len(),
        FieldValue::Float(x) => x.to_string().len(),
        FieldValue::Boolean(b) => b.to_string().len(),
        FieldValue::Blob(b) => 2 * b.len(),
        FieldValue::Null => 0,
    }
}

/// The number of characters of an integer in decimal.
fn int_len(x: i64) -> usize {
    let digits = if x == 0 { 1 } else { x.unsigned_abs().ilog10() as usize + 1 };
    digits + usize::from(x < 0)
}

impl FieldProfile {
    /// Adds the profile of the values that follow.
    fn merge(&mut self, o: &FieldProfile) {
        self.non_null += o.non_null;
        self.all_int32 &= o.all_int32;
        self.no_int_beyond_int32 &= o.no_int_beyond_int32;
        self.longest_int = self.longest_int.max(o.longest_int);
        self.longest_text = self.longest_text.max(o.longest_text);
        self.all_dates &= o.all_dates;
        self.all_datetimes &= o.all_datetimes;
        self.with_offset += o.with_offset;
    }

    /// Adds a value of a field of type `t`. The text length is measured for the field types
    /// written as text (the others have fixed widths), and dates are parsed for date fields.
    fn add(&mut self, v: &FieldValue, t: FieldType) {
        if let Some(x) = v.as_i64() {
            self.no_int_beyond_int32 &= i32::try_from(x).is_ok();
            self.longest_int = self.longest_int.max(int_len(x));
        }
        if v.is_null() {
            return;
        }
        self.non_null += 1;
        self.all_int32 &= v.as_i64().is_some_and(|x| i32::try_from(x).is_ok());
        if !matches!(t, FieldType::Integer | FieldType::Float | FieldType::Boolean | FieldType::Date) {
            self.longest_text = self.longest_text.max(text_len(v));
        }
        if matches!(t, FieldType::Date | FieldType::DateTime) {
            let s = v.as_str();
            self.all_dates &= s.and_then(super::datetime::parse_date).is_some();
            self.all_datetimes &= s.and_then(super::datetime::parse_datetime).is_some();
            if s.is_some_and(super::datetime::has_offset) {
                self.with_offset += 1;
            }
        }
    }
}

/// Bitmask of OGC GeoPackage extended geometry types (`CIRCULARSTRING`, `COMPOUNDCURVE`,
/// `CURVEPOLYGON`, `MULTICURVE`, `MULTISURFACE`) appearing in `g` or any nested member.
pub(crate) fn extended_geom_mask(g: &crate::vector::Geometry) -> u8 {
    use crate::vector::{Curve, CurveSegment, Geometry, Surface};
    const CIRC: u8 = 1 << 0;
    const COMP: u8 = 1 << 1;
    const CPOLY: u8 = 1 << 2;
    const MCURVE: u8 = 1 << 3;
    const MSURF: u8 = 1 << 4;
    fn seg_mask(s: &CurveSegment) -> u8 {
        match s {
            CurveSegment::LineString(_) => 0,
            CurveSegment::CircularString(_) => CIRC,
        }
    }
    fn curve_mask(c: &Curve) -> u8 {
        match c {
            Curve::LineString(_) => 0,
            Curve::CircularString(_) => CIRC,
            Curve::CompoundCurve(segs) => segs.iter().fold(COMP, |m, s| m | seg_mask(s)),
        }
    }
    match g {
        Geometry::CircularString(_) => CIRC,
        Geometry::CompoundCurve(segs) => segs.iter().fold(COMP, |m, s| m | seg_mask(s)),
        Geometry::CurvePolygon { exterior, interiors } => interiors.iter().fold(CPOLY | curve_mask(exterior), |m, r| m | curve_mask(r)),
        Geometry::MultiCurve(cs) => cs.iter().fold(MCURVE, |m, c| m | curve_mask(c)),
        Geometry::MultiSurface(ss) => ss.iter().fold(MSURF, |m, s| {
            m | match s {
                Surface::Polygon { .. } => 0,
                Surface::CurvePolygon { exterior, interiors } => {
                    interiors.iter().fold(CPOLY | curve_mask(exterior), |acc, r| acc | curve_mask(r))
                }
            }
        }),
        Geometry::GeometryCollection(gs) => gs.iter().fold(0, |m, child| m | extended_geom_mask(child)),
        _ => 0,
    }
}

/// Names of the GeoPackage extended geometry types set in `mask`.
pub(crate) fn extended_geom_names(mask: u8) -> Vec<&'static str> {
    const NAMES: [&str; 5] = ["CIRCULARSTRING", "COMPOUNDCURVE", "CURVEPOLYGON", "MULTICURVE", "MULTISURFACE"];
    NAMES.iter().enumerate().filter_map(|(i, &name)| (mask & (1 << i) != 0).then_some(name)).collect()
}

/// The type two geometry types share, single and multi-part forms counting as the multi-part
/// type: `None` when they differ.
fn shared_type(a: GeometryType, b: GeometryType) -> Option<GeometryType> {
    use GeometryType as T;
    match (a, b) {
        (a, b) if a == b => Some(a),
        (T::Point | T::MultiPoint, T::Point | T::MultiPoint) => Some(T::MultiPoint),
        (T::LineString | T::MultiLineString, T::LineString | T::MultiLineString) => Some(T::MultiLineString),
        (T::Polygon | T::MultiPolygon, T::Polygon | T::MultiPolygon) => Some(T::MultiPolygon),
        (T::LineString | T::CircularString | T::CompoundCurve, T::CircularString | T::CompoundCurve)
        | (T::CircularString | T::CompoundCurve, T::LineString) => Some(T::CompoundCurve),
        (T::LineString | T::CircularString | T::CompoundCurve | T::MultiLineString | T::MultiCurve, T::MultiCurve)
        | (T::MultiCurve, T::LineString | T::CircularString | T::CompoundCurve | T::MultiLineString) => Some(T::MultiCurve),
        (T::Polygon, T::CurvePolygon) | (T::CurvePolygon, T::Polygon) => Some(T::CurvePolygon),
        (T::Polygon | T::CurvePolygon | T::MultiPolygon | T::MultiSurface, T::MultiSurface)
        | (T::MultiSurface, T::Polygon | T::CurvePolygon | T::MultiPolygon) => Some(T::MultiSurface),
        _ => None,
    }
}

/// Adds the name of a geometry type (`Polygon`, `Point Z`, `Point M`, `LineString ZM`) to `names`
/// when it is not there yet.
pub(crate) fn add_type_name(names: &mut Vec<String>, t: GeometryType, z: bool, m: bool) {
    let suffix = match (z, m) {
        (true, true) => " ZM",
        (true, false) => " Z",
        (false, true) => " M",
        (false, false) => "",
    };
    let base = t.as_str();
    if !names.iter().any(|n| n.strip_prefix(base) == Some(suffix)) {
        names.push(format!("{base}{suffix}"));
    }
}

/// What the geometries with bounds hold: those an empty geometry (no bounding box, written as
/// null by GeoParquet) is left out of.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct BoundedProfile {
    /// The type these geometries share (see [`GeometryProfile::shared`]).
    pub shared: Option<Option<GeometryType>>,
    /// Some coordinate has a Z value.
    pub any_z: bool,
    /// Some geometry has no Z values.
    pub missing_z: bool,
    /// Some coordinate has an M value.
    pub has_m: bool,
    /// Some geometry has no M values.
    pub missing_m: bool,
}

impl BoundedProfile {
    fn add(&mut self, t: GeometryType, z: bool, m: bool) {
        self.shared = Some(match self.shared {
            None => Some(t),
            Some(None) => None,
            Some(Some(a)) => shared_type(a, t),
        });
        self.any_z |= z;
        self.missing_z |= !z;
        self.has_m |= m;
        self.missing_m |= !m;
    }

    fn merge(&mut self, o: &BoundedProfile) {
        self.shared = match (self.shared, o.shared) {
            (None, s) => s,
            (s, None) => s,
            (Some(Some(a)), Some(Some(b))) => Some(shared_type(a, b)),
            _ => Some(None),
        };
        self.any_z |= o.any_z;
        self.missing_z |= o.missing_z;
        self.has_m |= o.has_m;
        self.missing_m |= o.missing_m;
    }
}

/// What the geometries of a layer hold.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct GeometryProfile {
    /// The number of features with a geometry.
    pub count: usize,
    /// The type of the first geometry, and whether every geometry has it.
    pub first: Option<(GeometryType, bool)>,
    /// The type the geometries share, single and multi-part forms counting as the multi-part
    /// type (see `features_type`): `None` before any geometry, `Some(None)` for mixed types.
    pub shared: Option<Option<GeometryType>>,
    /// Some geometry has Z coordinates.
    pub has_z: bool,
    /// Some coordinate has a Z value.
    pub any_z: bool,
    /// Some non-null geometry has no Z values.
    pub missing_z: bool,
    /// Some coordinate has an M value.
    pub has_m: bool,
    /// Some non-null geometry has no M values.
    pub missing_m: bool,
    /// Some geometry is not a point.
    pub non_point: bool,
    /// Some feature has no geometry, or an empty one (no bounding box).
    pub missing_bbox: bool,
    /// The geometry type names (`Polygon`, `Point Z`), in the order they first appear.
    pub type_names: Vec<String>,
    /// The extent `[min_x, min_y, max_x, max_y]`.
    pub bbox: Option<[f64; 4]>,
    /// Bitmask of GeoPackage extended curve geometry types present in the geometries.
    pub extended_geom_types: u8,
    /// What the geometries with bounds hold.
    pub bounded: BoundedProfile,
}

/// GeoPackage dimension declaration: prohibited (0), mandatory (1), optional (2).
#[cfg(feature = "sqlite")]
pub(crate) fn dimension_hint(present: bool, missing: bool) -> i64 {
    match (present, missing) {
        (false, _) => 0,
        (true, false) => 1,
        (true, true) => 2,
    }
}

// A concrete GeoPackage declaration permits its base type and subtypes (OGC GeoPackage 1.4).
#[cfg(feature = "sqlite")]
fn assignable(actual: &str, declared: GeometryType) -> bool {
    let actual = actual.strip_suffix(" ZM").or_else(|| actual.strip_suffix(" Z")).or_else(|| actual.strip_suffix(" M")).unwrap_or(actual);
    actual == declared.as_str()
        || match declared {
            GeometryType::GeometryCollection => {
                matches!(actual, "MultiPoint" | "MultiLineString" | "MultiPolygon" | "MultiCurve" | "MultiSurface")
            }
            GeometryType::CurvePolygon => matches!(actual, "Polygon" | "CurvePolygon"),
            GeometryType::MultiCurve => matches!(actual, "MultiLineString" | "MultiCurve"),
            GeometryType::MultiSurface => matches!(actual, "MultiPolygon" | "MultiSurface"),
            _ => false,
        }
}

#[cfg(feature = "sqlite")]
pub(crate) fn validate_geometry_type(declared: Option<GeometryType>, features: &[Feature]) -> crate::Result<()> {
    if let Some(declared) = declared {
        for f in features {
            if let Some(g) = &f.geometry
                && !assignable(g.geom_type().as_str(), declared)
            {
                return Err(crate::Error::InvalidArgument(format!(
                    "feature {} geometry type {} does not match declared {}",
                    f.fid,
                    g.geom_type().as_str(),
                    declared.as_str()
                )));
            }
        }
    }
    Ok(())
}

#[cfg(feature = "sqlite")]
pub(crate) fn validate_geometry_profile(schema: &Layer, profile: &LayerProfile) -> crate::Result<()> {
    if let Some(declared) = schema.geom_type {
        for name in &profile.geometry.type_names {
            if !assignable(name, declared) {
                return Err(crate::Error::InvalidArgument(format!(
                    "geometry type {name} does not match declared {} for layer {:?}",
                    declared.as_str(),
                    schema.name
                )));
            }
        }
    }
    Ok(())
}

/// What writers learn from a layer's features.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LayerProfile {
    /// The number of features.
    pub count: usize,
    /// Each field's profile, in schema order.
    pub fields: Vec<FieldProfile>,
    /// The geometries' profile.
    pub geometry: GeometryProfile,
    types: Vec<FieldType>,
    /// The columns a GeoParquet writer takes from the GeoParquet source instead of the features.
    #[cfg(feature = "parquet")]
    pub(crate) stored: Option<super::geoparquet_stored::StoredColumns>,
    /// Those of the last fields, joined from another GeoParquet file: the features have the number of
    /// their row there in the first of these fields.
    #[cfg(feature = "parquet")]
    pub(crate) joined: Option<super::geoparquet_stored::StoredColumns>,
}

impl LayerProfile {
    /// An empty profile for the features of `layer` (its fields; its features are not read).
    pub fn new(layer: &Layer) -> Self {
        Self::of_types(layer.schema.fields().iter().map(|f| f.field_type).collect())
    }

    fn of_types(types: Vec<FieldType>) -> Self {
        Self {
            count: 0,
            fields: vec![FieldProfile::default(); types.len()],
            geometry: GeometryProfile::default(),
            types,
            #[cfg(feature = "parquet")]
            stored: None,
            #[cfg(feature = "parquet")]
            joined: None,
        }
    }

    /// The profile of a layer's features.
    pub fn of(layer: &Layer) -> Self {
        let mut p = Self::new(layer);
        p.add(&layer.features);
        p
    }

    /// Adds features to the profile (large chunks in parallel, merged in order).
    pub fn add(&mut self, features: &[Feature]) {
        const PART: usize = 4096;
        if features.len() <= PART {
            return self.add_seq(features);
        }
        let parts = crate::par::map_range(features.len().div_ceil(PART), |i| {
            let mut p = Self::of_types(self.types.clone());
            p.add_seq(&features[i * PART..((i + 1) * PART).min(features.len())]);
            p
        });
        for p in &parts {
            self.merge(p);
        }
    }

    /// Adds the profile of the features that follow.
    fn merge(&mut self, o: &LayerProfile) {
        self.count += o.count;
        for (a, b) in self.fields.iter_mut().zip(&o.fields) {
            a.merge(b);
        }
        let (g, h) = (&mut self.geometry, &o.geometry);
        g.count += h.count;
        g.first = match (g.first, h.first) {
            (None, f) => f,
            (Some(f), None) => Some(f),
            (Some((t, same)), Some((u, same2))) => Some((t, same && same2 && t == u)),
        };
        g.shared = match (g.shared, h.shared) {
            (None, s) => s,
            (s, None) => s,
            (Some(Some(a)), Some(Some(b))) => Some(shared_type(a, b)),
            _ => Some(None),
        };
        g.has_z |= h.has_z;
        g.any_z |= h.any_z;
        g.missing_z |= h.missing_z;
        g.has_m |= h.has_m;
        g.missing_m |= h.missing_m;
        g.non_point |= h.non_point;
        g.missing_bbox |= h.missing_bbox;
        for n in &h.type_names {
            if !g.type_names.contains(n) {
                g.type_names.push(n.clone());
            }
        }
        g.bbox = match (g.bbox, h.bbox) {
            (Some(a), Some(b)) => Some([a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])]),
            (a, b) => a.or(b),
        };
        g.extended_geom_types |= h.extended_geom_types;
        g.bounded.merge(&h.bounded);
    }

    fn add_seq(&mut self, features: &[Feature]) {
        for f in features {
            self.count += 1;
            for ((fp, v), t) in self.fields.iter_mut().zip(&f.attributes).zip(&self.types) {
                fp.add(v, *t);
            }
            let g = &mut self.geometry;
            let Some(geom) = &f.geometry else {
                g.missing_bbox = true;
                continue;
            };
            g.count += 1;
            let t = geom.geom_type();
            g.first = Some(match g.first {
                None => (t, true),
                Some((first, same)) => (first, same && first == t),
            });
            g.shared = Some(match g.shared {
                None => Some(t),
                Some(None) => None,
                Some(Some(a)) => shared_type(a, t),
            });
            let z = crate::vector::geometry_has_z(geom);
            g.has_z |= z;
            let (az, am) = crate::vector::geometry_dims(geom);
            g.any_z |= az;
            g.missing_z |= !az;
            g.has_m |= am;
            g.missing_m |= !am;
            g.non_point |= !matches!(geom, crate::vector::Geometry::Point(_));
            g.extended_geom_types |= extended_geom_mask(geom);
            add_type_name(&mut g.type_names, t, az, am);
            match geom.bbox() {
                Some(b) => {
                    g.bounded.add(t, az, am);
                    g.bbox = Some(match g.bbox {
                        None => [b.min_x, b.min_y, b.max_x, b.max_y],
                        Some(a) => [a[0].min(b.min_x), a[1].min(b.min_y), a[2].max(b.max_x), a[3].max(b.max_y)],
                    });
                }
                None => g.missing_bbox = true,
            }
        }
    }

    /// The geometry type every feature has (see `uniform_type`).
    pub fn uniform_type(&self) -> Option<GeometryType> {
        self.geometry.first.filter(|(_, same)| *same).map(|(t, _)| t)
    }

    /// The type the geometries share, single and multi-part forms counting as the multi-part
    /// type; `None` when there are no geometries or they mix other types.
    pub fn features_type(&self) -> Option<GeometryType> {
        self.geometry.shared.flatten()
    }

    /// Whether no feature has a geometry.
    pub fn no_geometry(&self) -> bool {
        self.geometry.count == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vector::{FieldDef, FieldType, Geometry};

    #[test]
    fn profiles_match_whole_layer_decisions() {
        let mut l = Layer::new("t");
        l.add_field(FieldDef::new("i", FieldType::Integer));
        l.add_field(FieldDef::new("d", FieldType::Date));
        for (i, (v, g)) in [
            (FieldValue::Integer(3_000_000_000), Some(Geometry::point(1.0, 2.0))),
            (FieldValue::Integer(-5), Some(Geometry::multi_point(vec![crate::vector::Coord::xy(0.0, 0.0)]))),
            (FieldValue::Null, None),
        ]
        .into_iter()
        .enumerate()
        {
            l.push(Feature { fid: i as u64, geometry: g, attributes: vec![v, FieldValue::Date("2024-01-02".into())] });
        }
        let p = LayerProfile::of(&l);
        assert_eq!(p.count, 3);
        assert_eq!((int_len(0), int_len(-5), int_len(1000), int_len(i64::MIN)), (1, 2, 4, 20));
        assert!(!p.fields[0].all_int32 && !p.fields[0].no_int_beyond_int32);
        assert_eq!(p.fields[0].longest_int, 10);
        assert!(p.fields[1].all_dates);
        assert_eq!(p.features_type(), Some(GeometryType::MultiPoint));
        assert_eq!(p.uniform_type(), super::super::uniform_type(&l));
        assert_eq!(p.geometry.type_names, ["Point", "MultiPoint"]);
        assert!(p.geometry.missing_bbox);
        // Chunks add up to the whole.
        let mut q = LayerProfile::new(&l);
        q.add(&l.features[..1]);
        q.add(&l.features[1..]);
        assert_eq!(p, q);
    }

    /// Large chunks, profiled in parallel parts, give the profile of one sequential pass.
    #[test]
    fn parallel_profiles_match_sequential_ones() {
        let mut l = Layer::new("t");
        l.add_field(FieldDef::new("i", FieldType::Integer));
        l.add_field(FieldDef::new("d", FieldType::Date));
        l.add_field(FieldDef::new("s", FieldType::Text));
        for k in 0..20_000i64 {
            let geometry = match k % 7 {
                0 => None,
                1 | 2 => Some(Geometry::point(k as f64, -(k as f64))),
                3 => Some(Geometry::multi_point(vec![crate::vector::Coord::xyz(1.0, 2.0, k as f64)])),
                _ if k > 15_000 => {
                    Some(Geometry::line_string(vec![crate::vector::Coord::xy(0.0, 0.0), crate::vector::Coord::xy(k as f64, 1.0)]))
                }
                _ => Some(Geometry::point(0.5, 0.5)),
            };
            let i = if k == 12_345 { FieldValue::Integer(1 << 40) } else { FieldValue::Integer(k) };
            let d = if k == 19_000 { FieldValue::Date("not a date".into()) } else { FieldValue::Date("2024-01-02".into()) };
            let s = if k % 11 == 0 { FieldValue::Null } else { FieldValue::Text("x".repeat((k % 300) as usize)) };
            l.push(Feature { fid: k as u64, geometry, attributes: vec![i, d, s] });
        }
        let parallel = LayerProfile::of(&l);
        let mut sequential = LayerProfile::new(&l);
        sequential.add_seq(&l.features);
        assert_eq!(parallel, sequential);
        // From a part with no geometry on.
        let mut p = LayerProfile::new(&l);
        p.add(&l.features[..1]);
        p.add(&l.features[1..]);
        assert_eq!(p, sequential);
    }
}
