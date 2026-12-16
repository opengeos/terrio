// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//
// Written to match the behavior of:
//   GDAL 3.12.1 / PROJ 9.7.1:
//     OSRIsSameEx / CRS::isEquivalentTo
// No code is translated from these sources.

//! Semantic CRS equality matching GDAL 3.12.1 (`OSRIsSameEx` with
//! `IGNORE_DATA_AXIS_TO_SRS_AXIS_MAPPING=NO` by default, or `=YES` when ignoring axis order).
//!
//! Two CRSs are compared by their resolved kind, dimension, ellipsoid (within PROJ's `1e-10`
//! relative tolerance on semi-major axis, semi-minor axis, and inverse flattening), datum
//! semantics, prime meridian, units, coordinate conversion parameters (within `1e-10` relative /
//! `1e-9` absolute tolerance and sub-millimetre forward projection agreement), explicit datum
//! shifts, and axis order.

use crate::def::{self, Def};
use crate::fits::Datums;
use crate::params::Params;
use crate::{SpatialRef, epsg, keywords, wkt1};

/// Symmetric relative measure comparison matching PROJ `Measure::_isEquivalentTo` (`1e-10`).
fn same_measure_rel(a: f64, b: f64) -> bool {
    a.is_finite() && b.is_finite() && (a - b).abs() <= 1e-10 * a.abs().max(b.abs())
}

/// Symmetric numeric parameter comparison with `1e-10` relative tolerance and `1e-9` absolute
/// floor for values near zero (e.g. `lat_0=0`, `x_0=0`), matching GDAL `OSRIsSameEx`.
fn same_param_value(a: f64, b: f64) -> bool {
    a.is_finite() && b.is_finite() && (a - b).abs() <= (1e-10 * a.abs().max(b.abs())).max(1e-9)
}

/// Symmetric angle comparison in radians (`1e-10` rad ≈ `5.73e-9`°).
fn same_angle_rad(a: f64, b: f64) -> bool {
    a.is_finite() && b.is_finite() && (a - b).abs() <= 1e-10 * a.abs().max(b.abs()).max(1.0)
}

/// Symmetric ellipsoid comparison matching PROJ `Ellipsoid::_isEquivalentTo`: semi-major axis,
/// semi-minor axis, and (for non-spheres) inverse flattening each within `1e-10` relative error.
fn same_ellipsoid_sym(a: &crate::math::Ell, b: &crate::math::Ell) -> bool {
    let semi_minor = |e: &crate::math::Ell| e.a * (1.0 - e.es).sqrt();
    let inv_flat = |es: f64| (1.0 + (1.0 - es).sqrt()) / es;
    same_measure_rel(a.a, b.a)
        && same_measure_rel(semi_minor(a), semi_minor(b))
        && (a.es == 0.0 || b.es == 0.0 || same_measure_rel(inv_flat(a.es), inv_flat(b.es)))
}

/// Whether raw input text is an OGC CRS84 alias (WGS 84 in longitude/latitude, east-north order),
/// distinct from `EPSG:4326` and `WGS84` (latitude/longitude, north-east order).
pub(crate) fn is_crs84_reference(raw: Option<&str>) -> bool {
    let Some(raw) = raw else { return false };
    let upper = crate::until_nul(raw).trim().to_ascii_uppercase();
    matches!(upper.as_str(), "OGC:CRS84" | "CRS84" | "URN:OGC:DEF:CRS:OGC:1.3:CRS84" | "URN:OGC:DEF:CRS:OGC::CRS84")
        || upper.ends_with("/OGC/1.3/CRS84")
}

/// Axis signature used when axis order is significant (`ignore_axis_order == false`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AxisSig {
    /// Two orthogonal cardinal directions (`[b'e', b'n']`, `[b'n', b'e']`, `[b'w', b's']`, ...).
    Standard([u8; 2]),
    /// Polar projection with easting-first axes (e.g. EPSG:3031, 3413, 3976, 5041, `+proj=stere`).
    PolarEN,
    /// Polar projection with northing-first axes (e.g. EPSG:32661, 32761).
    PolarNE,
    /// Geocentric, vertical, or non-cardinal axes.
    Other,
}

fn effective_axes(raw: Option<&str>, s: &SpatialRef, def: &Def) -> AxisSig {
    if is_crs84_reference(raw) {
        return AxisSig::Standard(*b"en");
    }
    if def.is_geocentric() {
        return AxisSig::Other;
    }
    let polar = def.params().is_some_and(|p| matches!(p.method.as_str(), "stere" | "laea") && (p.lat_0.abs() - 90.0).abs() < 1e-10);
    let iau = s.wkt.as_deref().and_then(crate::iau::declared).is_some();
    let extension = s.wkt.as_deref().and_then(crate::proj4_extension).is_some();
    if !s.registry_entry() && !iau && (s.proj4.is_some() || extension) {
        if polar {
            return AxisSig::PolarEN;
        }
        let [a, b] = def.axis_directions();
        return AxisSig::Standard([a.to_ascii_lowercase(), b.to_ascii_lowercase()]);
    }
    let Some(root) = s.to_wkt().as_deref().and_then(crate::horizontal_root) else {
        return if polar { AxisSig::PolarEN } else { AxisSig::Standard(*b"en") };
    };
    let dir_byte = |axis: &wkt1::Node| match axis.args.get(1) {
        Some(wkt1::Arg::Ident(d)) if d.eq_ignore_ascii_case("north") => Some(b'n'),
        Some(wkt1::Arg::Ident(d)) if d.eq_ignore_ascii_case("south") => Some(b's'),
        Some(wkt1::Arg::Ident(d)) if d.eq_ignore_ascii_case("east") => Some(b'e'),
        Some(wkt1::Arg::Ident(d)) if d.eq_ignore_ascii_case("west") => Some(b'w'),
        _ => None,
    };
    let mut axes = root.children("AXIS");
    match (axes.next(), axes.next()) {
        (Some(first), Some(second)) => match (dir_byte(first), dir_byte(second)) {
            (Some(a), Some(b)) if matches!(a, b'e' | b'w') != matches!(b, b'e' | b'w') => AxisSig::Standard([a, b]),
            (Some(_), Some(_)) if polar => polar_axis_sig(first),
            _ if polar => polar_axis_sig(first),
            _ => AxisSig::Other,
        },
        _ if polar => AxisSig::PolarEN,
        _ => {
            // A WKT 1 GEOGCS without AXIS nodes inherits its declared EPSG code's axis order
            // (so GEOGCS[..., AUTHORITY["EPSG","4326"]] is NorthEast, while an untagged GEOGCS
            // defaults to EastNorth), matching GDAL / PROJ.
            if root.key.eq_ignore_ascii_case("GEOGCS")
                && s.wkt.is_some()
                && let Some(code) = root.epsg()
            {
                let reg = SpatialRef { epsg: Some(code), ..Default::default() };
                if let Ok(rdef) = Def::shared(&reg) {
                    return effective_axes(None, &reg, &rdef);
                }
            }
            AxisSig::Standard(*b"en")
        }
    }
}

fn polar_axis_sig(first: &wkt1::Node) -> AxisSig {
    let name = first.name().unwrap_or_default().to_ascii_lowercase();
    if name.starts_with("northing") || name.contains("(n)") || name == "n" || name == "y" {
        AxisSig::PolarNE
    } else if name.starts_with("easting") || name.contains("(e)") || name == "e" || name == "x" {
        AxisSig::PolarEN
    } else {
        AxisSig::Other
    }
}

/// Normalized alphanumeric key for datum name comparison (stripping ESRI's `D_` prefix).
fn norm_name(name: &str) -> String {
    let trimmed = name.strip_prefix("D_").or_else(|| name.strip_prefix("d_")).unwrap_or(name);
    trimmed.bytes().filter(u8::is_ascii_alphanumeric).map(|b| b.to_ascii_lowercase() as char).collect()
}

/// Whether a WKT datum name is the wildcard `unknown` placeholder (`unknown`, `D_unknown`, any case).
fn is_wildcard_datum_name(name: &str) -> bool {
    let stripped = name.strip_prefix("D_").or_else(|| name.strip_prefix("d_")).unwrap_or(name).trim();
    stripped.eq_ignore_ascii_case("unknown")
}

/// Whether a WKT datum name is a PROJ/GDAL synthetic ellipsoid-only datum
/// (`Unknown based on <ellipsoid> ellipsoid`).
fn is_ellipsoid_only_datum_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    lower.starts_with("unknown based on ")
}

/// Whether a CRS is Web Mercator (EPSG:3857, ESRI:102100, or GDAL's spherical Mercator with
/// `+nadgrids=@null`).
fn is_web_mercator_crs(s: &SpatialRef) -> bool {
    if matches!(s.epsg, Some(3857 | 3785 | 900913)) || s.esri == Some(102100) {
        return true;
    }
    s.proj4_or_extension().as_deref().is_some_and(|p| {
        let parsed = Params::parse(p);
        let proj = parsed.str("proj");
        if proj == Some("webmerc") {
            return true;
        }
        proj == Some("merc")
            && parsed.str("nadgrids") == Some("@null")
            && parsed.f64("a").is_some_and(|a| (a - 6378137.0).abs() < 1e-6)
            && parsed.f64("b").is_some_and(|b| (b - 6378137.0).abs() < 1e-6)
            && parsed.f64("k").or_else(|| parsed.f64("k_0")).unwrap_or(1.0) == 1.0
    })
}

#[derive(Debug, Clone, PartialEq)]
enum ExplicitShift {
    Towgs84(Vec<f64>),
    Nadgrids(String),
}

/// Explicit datum transformation attached to a CRS (`+towgs84`, `+nadgrids`, WKT1 `TOWGS84`,
/// WKT2 `BOUNDCRS`), excluding Web Mercator's synthetic `@null` spherical convention while
/// keeping any user-supplied transformations.
fn explicit_shift(s: &SpatialRef) -> Option<ExplicitShift> {
    let is_wm = is_web_mercator_crs(s);
    if let Some(p) = s.proj4_or_extension() {
        let parsed = Params::parse(&p);
        if let Some(grids) = parsed.str("nadgrids")
            && !(is_wm && grids == "@null")
        {
            return Some(ExplicitShift::Nadgrids(grids.to_string()));
        }
        if let Some(vals) = parsed.list("towgs84").filter(|v| v.len() == 3 || v.len() == 7) {
            return Some(ExplicitShift::Towgs84(vals));
        }
        return None;
    }
    let wkt = s.wkt.as_deref()?;
    let upper = wkt.to_ascii_uppercase();
    if !["TOWGS84", "ABRIDGEDTRANSFORMATION", "NADGRIDS"].iter().any(|k| upper.contains(k)) {
        return None;
    }
    let proj = crate::wkt_proj(wkt)?;
    let parsed = Params::parse(&proj);
    if let Some(grids) = parsed.str("nadgrids")
        && !(is_wm && grids == "@null")
    {
        return Some(ExplicitShift::Nadgrids(grids.to_string()));
    }
    if let Some(mut vals) = parsed.list("towgs84").filter(|v| v.len() == 3 || v.len() == 7) {
        // `wkt_proj` always serializes WKT1 `TOWGS84` and WKT2 `ABRIDGEDTRANSFORMATION` as 7
        // numbers. GDAL 3.12.1 treats WKT1 `TOWGS84[dx,dy,dz,0,0,0,0]` and WKT2 3-parameter
        // Geocentric translations as a 3-parameter shift, while WKT2 7-parameter Helmert methods
        // (classified from the parsed `ABRIDGEDTRANSFORMATION` node) stay 7-parameter even when
        // rotation and scale are zero.
        if vals.len() == 7 && !crate::wkt2::is_seven_param_bound_crs(wkt) && vals[3..].iter().all(|&v| v == 0.0) {
            vals.truncate(3);
        }
        return Some(ExplicitShift::Towgs84(vals));
    }
    None
}

fn same_explicit_shift(a: &Option<ExplicitShift>, b: &Option<ExplicitShift>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(ExplicitShift::Nadgrids(ga)), Some(ExplicitShift::Nadgrids(gb))) => ga == gb,
        (Some(ExplicitShift::Towgs84(va)), Some(ExplicitShift::Towgs84(vb))) => {
            va.len() == vb.len()
                && va
                    .iter()
                    .zip(vb)
                    .all(|(&x, &y)| x.is_finite() && y.is_finite() && (x - y).abs() <= 1e-10 * x.abs().max(y.abs()).max(1.0))
        }
        _ => false,
    }
}

#[derive(Debug)]
enum DatumKind {
    Wildcard,
    EllipsoidOnly,
    Iau(u32),
    Named { codes: Vec<u32>, others: &'static [u32], name: String },
}

fn classify_datum(s: &SpatialRef, def: &Def) -> DatumKind {
    if let Some(iau) = def.iau_datum() {
        return DatumKind::Iau(iau);
    }
    if is_web_mercator_crs(s) {
        return DatumKind::Named { codes: vec![6326], others: &[], name: "WGS_1984".into() };
    }
    if !s.registry_entry()
        && let Some(p) = s.proj4_or_extension()
    {
        let parsed = Params::parse(&p);
        if let Some(code) = def.datum_code() {
            return DatumKind::Named { codes: vec![code], others: &[], name: epsg::datum_name(code).unwrap_or_default().to_string() };
        }
        if let Some(dname) = parsed.str("datum") {
            let codes = epsg::datums_named(dname);
            return DatumKind::Named { codes, others: epsg::datums_written_as(dname), name: dname.to_string() };
        }
        return DatumKind::EllipsoidOnly;
    }
    let wkt = s.to_wkt();
    let datums = wkt.as_deref().map(Datums::of).unwrap_or_default();
    let name = datums.name.clone().unwrap_or_default();
    let mut codes = datums.codes;
    if let Some(c) = def.datum_code()
        && !codes.contains(&c)
    {
        codes.push(c);
    }
    if codes.is_empty() {
        if is_wildcard_datum_name(&name) {
            return DatumKind::Wildcard;
        }
        if is_ellipsoid_only_datum_name(&name) {
            return DatumKind::EllipsoidOnly;
        }
    }
    DatumKind::Named { codes, others: datums.others, name }
}

fn same_datum_semantic(a: &SpatialRef, da: &Def, b: &SpatialRef, db: &Def) -> bool {
    let sa = explicit_shift(a);
    let sb = explicit_shift(b);
    if !same_explicit_shift(&sa, &sb) {
        return false;
    }
    match (classify_datum(a, da), classify_datum(b, db)) {
        (DatumKind::Wildcard, _) | (_, DatumKind::Wildcard) => true,
        (DatumKind::EllipsoidOnly, DatumKind::EllipsoidOnly) => true,
        (DatumKind::EllipsoidOnly, DatumKind::Named { .. }) | (DatumKind::Named { .. }, DatumKind::EllipsoidOnly) => false,
        (DatumKind::Iau(xa), DatumKind::Iau(xb)) => xa == xb,
        (DatumKind::Iau(_), _) | (_, DatumKind::Iau(_)) => false,
        (DatumKind::Named { codes: ca, others: oa, name: na }, DatumKind::Named { codes: cb, others: ob, name: nb }) => {
            if !ca.is_empty() && !cb.is_empty() {
                ca.iter().any(|d| cb.contains(d) || ob.contains(d)) || cb.iter().any(|d| oa.contains(d))
            } else {
                !na.is_empty() && norm_name(&na) == norm_name(&nb)
            }
        }
    }
}

/// Compare projection-specific numeric parameters exported in PROJ strings (e.g. `lat_1`, `lat_2`,
/// `lat_ts`, `k`/`k_0`, `alpha`, `gamma`, `lonc`, `h`) within `1e-10` relative / `1e-9` absolute
/// tolerance when both CRSs use the same projection method.
fn same_projected_params(a: &SpatialRef, b: &SpatialRef) -> bool {
    let (Some(pa), Some(pb)) = (a.to_proj4(), b.to_proj4()) else { return true };
    let (ma, mb) = (Params::parse(&pa), Params::parse(&pb));
    let (Some(proj_a), Some(proj_b)) = (ma.str("proj"), mb.str("proj")) else { return true };
    if proj_a != proj_b {
        return true;
    }
    // Conic / cylindrical projections with interchangeable standard parallels (lat_1, lat_2).
    if matches!(proj_a, "lcc" | "aea" | "eqdc")
        && let (Some(a1), Some(a2), Some(b1), Some(b2)) = (ma.f64("lat_1"), ma.f64("lat_2"), mb.f64("lat_1"), mb.f64("lat_2"))
    {
        let (alo, ahi) = if a1 <= a2 { (a1, a2) } else { (a2, a1) };
        let (blo, bhi) = if b1 <= b2 { (b1, b2) } else { (b2, b1) };
        if !same_param_value(alo, blo) || !same_param_value(ahi, bhi) {
            return false;
        }
    }
    for key in ["lat_ts", "alpha", "gamma", "lonc", "h", "lat_0", "lon_0"] {
        if let (Some(va), Some(vb)) = (ma.f64(key), mb.f64(key))
            && !same_param_value(va, vb)
        {
            return false;
        }
    }
    let ka = ma.f64("k").or_else(|| ma.f64("k_0"));
    let kb = mb.f64("k").or_else(|| mb.f64("k_0"));
    if let (Some(va), Some(vb)) = (ka, kb)
        && !same_param_value(va, vb)
    {
        return false;
    }
    // Flags that alter projection semantics (e.g. +south, +no_uoff, +hyperbolic, +R_A).
    for flag in ["south", "no_uoff", "hyperbolic", "R_A"] {
        if ma.has(flag) != mb.has(flag) {
            return false;
        }
    }
    true
}

#[derive(Debug)]
struct VerticalInfo {
    code: Option<u32>,
    datum: Option<String>,
    to_meter: f64,
    down: bool,
    grids: Option<String>,
}

impl VerticalInfo {
    fn from_epsg(code: u32) -> Option<Self> {
        let v = epsg::vertical(code)?;
        let datum = crate::parsed::tree(&v.wkt).and_then(|r| r.child_in(keywords::VERTICAL_DATUM).and_then(|d| d.name()).map(norm_name));
        Some(Self { code: Some(code), datum, to_meter: v.to_meter, down: v.down, grids: None })
    }

    fn from_wkt(wkt: &str) -> Option<Self> {
        let v = def::vertical_from_wkt(wkt)?;
        let datum = crate::parsed::tree(wkt).and_then(|r| r.child_in(keywords::VERTICAL_DATUM).and_then(|d| d.name()).map(norm_name));
        let grids = def::wkt_geoid_grids(wkt);
        Some(Self { code: v.code, datum, to_meter: v.to_meter, down: v.down, grids })
    }

    fn same_as(&self, other: &Self) -> bool {
        if self.down != other.down || !same_measure_rel(self.to_meter, other.to_meter) || self.grids != other.grids {
            return false;
        }
        match (self.code, other.code) {
            (Some(a), Some(b)) if a == b => true,
            _ => match (&self.datum, &other.datum) {
                (Some(a), Some(b)) => a == b,
                (None, None) => self.code == other.code,
                _ => false,
            },
        }
    }
}

fn split_compound_srs(s: &SpatialRef) -> Option<(SpatialRef, VerticalInfo)> {
    if let Some(c) = s.epsg.and_then(epsg::compound) {
        let h = if let Some((hw, _)) = s.wkt.as_deref().and_then(def::split_compound) {
            SpatialRef::from_wkt_text(&hw)
        } else {
            SpatialRef::from_epsg(c.horizontal).ok()?
        };
        let v = VerticalInfo::from_epsg(c.vertical)?;
        return Some((h, v));
    }
    let (hw, vw) = s.wkt.as_deref().and_then(def::split_compound)?;
    let h = SpatialRef::from_wkt_text(&hw);
    let v = VerticalInfo::from_wkt(&vw)?;
    Some((h, v))
}

fn vertical_only_info(s: &SpatialRef) -> Option<VerticalInfo> {
    if let Some(code) = s.epsg.filter(|&c| epsg::vertical(c).is_some()) {
        return VerticalInfo::from_epsg(code);
    }
    let wkt = s.wkt.as_deref()?;
    if keywords::is(keywords::root_key(wkt), keywords::VERTICAL_CRS) {
        return VerticalInfo::from_wkt(wkt);
    }
    None
}

/// Whether two CRSs are semantically equivalent, matching GDAL 3.12.1 (`OSRIsSameEx`).
///
/// `raw_a` / `raw_b` carry the caller's original text when parsed from a definition string so
/// longitude-first aliases such as `OGC:CRS84` retain their east-north axis order.
pub(crate) fn is_same(raw_a: Option<&str>, a: &SpatialRef, raw_b: Option<&str>, b: &SpatialRef, ignore_axis_order: bool) -> bool {
    if a.is_unknown() || b.is_unknown() {
        return a.is_unknown() == b.is_unknown();
    }

    // Compound CRSs.
    match (split_compound_srs(a), split_compound_srs(b)) {
        (Some((ha, va)), Some((hb, vb))) => {
            return va.same_as(&vb) && is_same(None, &ha, None, &hb, ignore_axis_order);
        }
        (Some(_), None) | (None, Some(_)) => return false,
        (None, None) => {}
    }

    // Standalone vertical CRSs.
    match (vertical_only_info(a), vertical_only_info(b)) {
        (Some(va), Some(vb)) => return va.same_as(&vb),
        (Some(_), None) | (None, Some(_)) => return false,
        (None, None) => {}
    }

    // Parse both into `Def` for semantic comparison; fall back to authority/WKT for engineering or
    // unsupported CRSs that `Def` does not model.
    let (Ok(da), Ok(db)) = (Def::shared(a), Def::shared(b)) else {
        if Def::shared(a).is_ok() || Def::shared(b).is_ok() {
            return false;
        }
        if let (Some(aa), Some(ab)) = (a.authority(), b.authority()) {
            return aa == ab;
        }
        return a.to_wkt().is_some() && a.to_wkt() == b.to_wkt();
    };

    // Kind & dimension must match.
    if da.is_geocentric() != db.is_geocentric()
        || da.is_geographic() != db.is_geographic()
        || da.is_rotated_pole() != db.is_rotated_pole()
        || da.ocentric() != db.ocentric()
        || da.has_height() != db.has_height()
        || da.over() != db.over()
    {
        return false;
    }

    // Geoid-grid vertical components attached via PROJ strings (+geoidgrids / +vunits).
    match (da.vertical(), db.vertical()) {
        (Some(va), Some(vb)) => {
            if va.down != vb.down || !same_measure_rel(va.to_meter, vb.to_meter) || va.code != vb.code {
                return false;
            }
            let grids_of = |s: &SpatialRef| s.proj4_or_extension().and_then(|p| Params::parse(&p).str("geoidgrids").map(str::to_string));
            if grids_of(a) != grids_of(b) {
                return false;
            }
        }
        (Some(_), None) | (None, Some(_)) => return false,
        (None, None) => {}
    }

    // Axis order when significant.
    if !ignore_axis_order && effective_axes(raw_a, a, &da) != effective_axes(raw_b, b, &db) {
        return false;
    }

    // Ellipsoid (skip sphere-vs-ellipsoid mismatch when both are Web Mercator).
    if !(is_web_mercator_crs(a) && is_web_mercator_crs(b)) && !same_ellipsoid_sym(&da.ell, &db.ell) {
        return false;
    }

    // Datum semantics (wildcard `unknown`, ellipsoid-only vs named datum, explicit shifts).
    if !same_datum_semantic(a, &da, b, &db) {
        return false;
    }

    // Prime meridian.
    if !same_angle_rad(da.pm(), db.pm()) {
        return false;
    }

    if da.is_geocentric() {
        return da.z_down() == db.z_down()
            && same_measure_rel(da.to_meter(), db.to_meter())
            && (ignore_axis_order || da.axis_directions() == db.axis_directions());
    }

    if da.is_geographic() {
        return same_measure_rel(da.to_deg(), db.to_deg()) && same_angle_rad(da.lam0(), db.lam0());
    }

    if da.is_rotated_pole() {
        return same_measure_rel(da.to_deg(), db.to_deg())
            && same_angle_rad(da.lam0(), db.lam0())
            && match (da.rotated_pole(), db.rotated_pole()) {
                (Some(ra), Some(rb)) => ra.into_iter().zip(rb).all(|(x, y)| same_param_value(x, y)),
                _ => false,
            };
    }

    // Projected CRS: units, origin, false easting/northing, projection parameters and sub-mm
    // forward projection agreement.
    if !same_measure_rel(da.to_meter(), db.to_meter()) {
        return false;
    }
    if !same_angle_rad(da.lam0(), db.lam0()) || !same_angle_rad(da.phi0(), db.phi0()) {
        return false;
    }
    if !same_param_value(da.x0(), db.x0()) || !same_param_value(da.y0(), db.y0()) {
        return false;
    }
    if !same_projected_params(a, b) {
        return false;
    }
    // Verify the actual forward projection agrees within 1 mm around the origin (also handles
    // equivalent representations such as UTM vs Transverse Mercator or Mercator 1SP vs 2SP).
    da.same_conversion_within(&db, 1e-3)
}

#[cfg(test)]
mod tests {
    use super::*;

    const LAEA_BASE: &str = r#"PROJCS["Custom LAEA",GEOGCS["ETRS89",DATUM["European_Terrestrial_Reference_System_1989",SPHEROID["GRS 1980",6378137,298.257222101]],PRIMEM["Greenwich",0],UNIT["degree",0.0174532925199433]],PROJECTION["Lambert_Azimuthal_Equal_Area"],PARAMETER["latitude_of_center",48],PARAMETER["longitude_of_center",9],PARAMETER["false_easting",0],PARAMETER["false_northing",0],UNIT["metre",1]]"#;

    #[test]
    fn float_tolerance_ellipsoid_and_datum_semantics() {
        let base = SpatialRef::from_wkt(LAEA_BASE);
        let rf13 = SpatialRef::from_wkt(&LAEA_BASE.replace("298.257222101", "298.2572221010042"));
        assert!(base.is_same(&rf13, false));

        let lat_close = SpatialRef::from_wkt(&LAEA_BASE.replace(r#""latitude_of_center",48"#, r#""latitude_of_center",48.0000000001"#));
        assert!(base.is_same(&lat_close, false));

        let lat_far = SpatialRef::from_wkt(&LAEA_BASE.replace(r#""latitude_of_center",48"#, r#""latitude_of_center",48.001"#));
        assert!(!base.is_same(&lat_far, false));

        let lat_1e5 = SpatialRef::from_wkt(&LAEA_BASE.replace(r#""latitude_of_center",48"#, r#""latitude_of_center",48.00001"#));
        assert!(!base.is_same(&lat_1e5, false));

        let unknown_datum = SpatialRef::from_wkt(&LAEA_BASE.replace("European_Terrestrial_Reference_System_1989", "unknown"));
        assert!(base.is_same(&unknown_datum, false));
        assert!(unknown_datum.is_same(&base, false));

        let ellps_only =
            SpatialRef::from_wkt(&LAEA_BASE.replace("European_Terrestrial_Reference_System_1989", "Unknown based on GRS 1980 ellipsoid"));
        assert!(!base.is_same(&ellps_only, false));

        let named_intl =
            SpatialRef::from_proj4("+proj=tmerc +lat_0=0 +lon_0=16 +k=0.9996 +x_0=500000 +y_0=0 +ellps=intl +units=m +no_defs").unwrap();
        let axes_intl =
            SpatialRef::from_proj4("+proj=tmerc +lat_0=0 +lon_0=16 +k=0.9996 +x_0=500000 +y_0=0 +a=6378388 +rf=297 +units=m +no_defs")
                .unwrap();
        assert!(named_intl.is_same(&axes_intl, false));

        let wgs_datum = SpatialRef::from_proj4("+proj=longlat +datum=WGS84").unwrap();
        let wgs_ellps = SpatialRef::from_proj4("+proj=longlat +ellps=WGS84").unwrap();
        assert!(!wgs_datum.is_same(&wgs_ellps, false));
        assert!(!wgs_datum.is_same(&wgs_ellps, true));
    }

    #[test]
    fn axis_order_respects_ignore_flag() {
        assert!(!SpatialRef::is_same_definitions("EPSG:4326", "OGC:CRS84", false).unwrap());
        assert!(SpatialRef::is_same_definitions("EPSG:4326", "OGC:CRS84", true).unwrap());
        assert!(!SpatialRef::is_same_definitions("EPSG:4326", "urn:ogc:def:crs:OGC::CRS84", false).unwrap());
        assert!(SpatialRef::is_same_definitions("OGC:CRS84", "urn:ogc:def:crs:OGC::CRS84", false).unwrap());
        assert!(SpatialRef::is_same_definitions("EPSG:4326", "urn:ogc:def:crs:OGC::CRS84", true).unwrap());
        assert!(!SpatialRef::is_same_definitions("EPSG:4326", "+proj=longlat +datum=WGS84", false).unwrap());
        assert!(SpatialRef::is_same_definitions("EPSG:4326", "+proj=longlat +datum=WGS84", true).unwrap());
        assert!(SpatialRef::is_same_definitions("OGC:CRS84", "+proj=longlat +datum=WGS84", false).unwrap());
        assert!(!SpatialRef::is_same_definitions("EPSG:32661", "EPSG:5041", false).unwrap());
        assert!(SpatialRef::is_same_definitions("EPSG:32661", "EPSG:5041", true).unwrap());
    }

    #[test]
    fn bound_crs_wkt2_matches_wkt1_and_proj() {
        let proj = "+proj=tmerc +lat_0=0 +lon_0=11 +k=1 +x_0=3500000 +y_0=0 +ellps=bessel +towgs84=598.1,73.7,418.2,0.202,0.045,-2.455,6.7 +units=m +no_defs";
        let wkt2 = r#"BOUNDCRS[SOURCECRS[PROJCRS["unknown",BASEGEOGCRS["unknown",DATUM["Unknown based on Bessel 1841 ellipsoid using towgs84=598.1,73.7,418.2,0.202,0.045,-2.455,6.7",ELLIPSOID["Bessel 1841",6377397.155,299.1528128,LENGTHUNIT["metre",1,ID["EPSG",9001]]]],PRIMEM["Greenwich",0,ANGLEUNIT["degree",0.0174532925199433],ID["EPSG",8901]]],CONVERSION["unknown",METHOD["Transverse Mercator",ID["EPSG",9807]],PARAMETER["Latitude of natural origin",0,ANGLEUNIT["degree",0.0174532925199433],ID["EPSG",8801]],PARAMETER["Longitude of natural origin",11,ANGLEUNIT["degree",0.0174532925199433],ID["EPSG",8802]],PARAMETER["Scale factor at natural origin",1,SCALEUNIT["unity",1],ID["EPSG",8805]],PARAMETER["False easting",3500000,LENGTHUNIT["metre",1],ID["EPSG",8806]],PARAMETER["False northing",0,LENGTHUNIT["metre",1],ID["EPSG",8807]]],CS[Cartesian,2],AXIS["(E)",east,ORDER[1],LENGTHUNIT["metre",1,ID["EPSG",9001]]],AXIS["(N)",north,ORDER[2],LENGTHUNIT["metre",1,ID["EPSG",9001]]]]],TARGETCRS[GEOGCRS["WGS 84",DATUM["World Geodetic System 1984",ELLIPSOID["WGS 84",6378137,298.257223563,LENGTHUNIT["metre",1]]],PRIMEM["Greenwich",0,ANGLEUNIT["degree",0.0174532925199433]],CS[ellipsoidal,2],AXIS["latitude",north,ORDER[1],ANGLEUNIT["degree",0.0174532925199433]],AXIS["longitude",east,ORDER[2],ANGLEUNIT["degree",0.0174532925199433]],ID["EPSG",4326]]],ABRIDGEDTRANSFORMATION["Transformation from unknown to WGS84",METHOD["Position Vector transformation (geog2D domain)",ID["EPSG",9606]],PARAMETER["X-axis translation",598.1,ID["EPSG",8605]],PARAMETER["Y-axis translation",73.7,ID["EPSG",8606]],PARAMETER["Z-axis translation",418.2,ID["EPSG",8607]],PARAMETER["X-axis rotation",0.202,ID["EPSG",8608]],PARAMETER["Y-axis rotation",0.045,ID["EPSG",8609]],PARAMETER["Z-axis rotation",-2.455,ID["EPSG",8610]],PARAMETER["Scale difference",1.0000067,ID["EPSG",8611]]]]"#;
        let wkt1 = r#"PROJCS["unknown",GEOGCS["unknown",DATUM["Unknown based on Bessel 1841 ellipsoid using towgs84=598.1,73.7,418.2,0.202,0.045,-2.455,6.7",SPHEROID["Bessel 1841",6377397.155,299.1528128],TOWGS84[598.1,73.7,418.2,0.202,0.045,-2.455,6.7]],PRIMEM["Greenwich",0,AUTHORITY["EPSG","8901"]],UNIT["degree",0.0174532925199433,AUTHORITY["EPSG","9122"]]],PROJECTION["Transverse_Mercator"],PARAMETER["latitude_of_origin",0],PARAMETER["central_meridian",11],PARAMETER["scale_factor",1],PARAMETER["false_easting",3500000],PARAMETER["false_northing",0],UNIT["metre",1,AUTHORITY["EPSG","9001"]],AXIS["Easting",EAST],AXIS["Northing",NORTH]]"#;
        assert!(SpatialRef::is_same_definitions(wkt2, wkt1, false).unwrap());
        assert!(SpatialRef::is_same_definitions(wkt2, proj, false).unwrap());
        assert!(SpatialRef::is_same_definitions(wkt1, proj, false).unwrap());

        // Explicit Web Mercator +towgs84 shifts are preserved while synthetic @null is ignored.
        assert!(
            !SpatialRef::is_same_definitions(
                "+proj=webmerc +datum=WGS84 +towgs84=1,2,3 +units=m",
                "+proj=webmerc +datum=WGS84 +towgs84=4,5,6 +units=m",
                false,
            )
            .unwrap()
        );
        // Lowercase WKT towgs84 keywords are detected and distinguished.
        let lower_a = r#"GEOGCS["test",DATUM["D_test",SPHEROID["Bessel 1841",6377397.155,299.1528128],towgs84[1,2,3,0,0,0,0]],PRIMEM["Greenwich",0],UNIT["degree",0.0174532925199433]]"#;
        let lower_b = r#"GEOGCS["test",DATUM["D_test",SPHEROID["Bessel 1841",6377397.155,299.1528128],towgs84[4,5,6,0,0,0,0]],PRIMEM["Greenwich",0],UNIT["degree",0.0174532925199433]]"#;
        assert!(!SpatialRef::is_same_definitions(lower_a, lower_b, false).unwrap());
    }

    #[test]
    fn wkt1_padded_towgs84_matches_three_param_proj_like_gdal() {
        let proj3 = "+proj=laea +lat_0=52 +lon_0=10 +ellps=intl +towgs84=10,20,30 +units=m +no_defs";
        let proj7 = "+proj=laea +lat_0=52 +lon_0=10 +ellps=intl +towgs84=10,20,30,0,0,0,0 +units=m +no_defs";
        let wkt1 = r#"PROJCS["unknown",GEOGCS["unknown",DATUM["Unknown based on International 1924 (Hayford 1909, 1910) ellipsoid using towgs84=10,20,30",SPHEROID["International 1924 (Hayford 1909, 1910)",6378388,297],TOWGS84[10,20,30,0,0,0,0]],PRIMEM["Greenwich",0,AUTHORITY["EPSG","8901"]],UNIT["degree",0.0174532925199433,AUTHORITY["EPSG","9122"]]],PROJECTION["Lambert_Azimuthal_Equal_Area"],PARAMETER["latitude_of_center",52],PARAMETER["longitude_of_center",10],PARAMETER["false_easting",0],PARAMETER["false_northing",0],UNIT["metre",1,AUTHORITY["EPSG","9001"]],AXIS["Easting",EAST],AXIS["Northing",NORTH]]"#;
        // A quoted WKT1 CRS name containing WKT2 keywords must not suppress WKT1 normalization.
        let wkt1_quoted = wkt1.replacen(r#"PROJCS["unknown""#, r#"PROJCS["ABRIDGEDTRANSFORMATION 9606""#, 1);
        assert!(SpatialRef::is_same_definitions(wkt1, proj3, false).unwrap());
        assert!(SpatialRef::is_same_definitions(&wkt1_quoted, wkt1, false).unwrap());
        assert!(SpatialRef::is_same_definitions(&wkt1_quoted, proj3, false).unwrap());
        assert!(!SpatialRef::is_same_definitions(wkt1, proj7, false).unwrap());
        assert!(!SpatialRef::is_same_definitions(proj3, proj7, false).unwrap());

        // WKT2 7-parameter methods (including EPSG:1033) stay 7-parameter even with zero
        // rotation and unity scale, matching proj7 and not proj3.
        let wkt2_1033 = r#"BOUNDCRS[SOURCECRS[PROJCRS["unknown",BASEGEOGCRS["unknown",DATUM["Unknown based on International 1924 (Hayford 1909, 1910) ellipsoid using towgs84=10,20,30,0,0,0,0",ELLIPSOID["International 1924 (Hayford 1909, 1910)",6378388,297,LENGTHUNIT["metre",1,ID["EPSG",9001]]]],PRIMEM["Greenwich",0,ANGLEUNIT["degree",0.0174532925199433],ID["EPSG",8901]]],CONVERSION["unknown",METHOD["Lambert Azimuthal Equal Area",ID["EPSG",9820]],PARAMETER["Latitude of natural origin",52,ANGLEUNIT["degree",0.0174532925199433],ID["EPSG",8801]],PARAMETER["Longitude of natural origin",10,ANGLEUNIT["degree",0.0174532925199433],ID["EPSG",8802]],PARAMETER["False easting",0,LENGTHUNIT["metre",1],ID["EPSG",8806]],PARAMETER["False northing",0,LENGTHUNIT["metre",1],ID["EPSG",8807]]],CS[Cartesian,2],AXIS["(E)",east,ORDER[1],LENGTHUNIT["metre",1,ID["EPSG",9001]]],AXIS["(N)",north,ORDER[2],LENGTHUNIT["metre",1,ID["EPSG",9001]]]]],TARGETCRS[GEOGCRS["WGS 84",DATUM["World Geodetic System 1984",ELLIPSOID["WGS 84",6378137,298.257223563,LENGTHUNIT["metre",1]]],PRIMEM["Greenwich",0,ANGLEUNIT["degree",0.0174532925199433]],CS[ellipsoidal,2],AXIS["latitude",north,ORDER[1],ANGLEUNIT["degree",0.0174532925199433]],AXIS["longitude",east,ORDER[2],ANGLEUNIT["degree",0.0174532925199433]],ID["EPSG",4326]]],ABRIDGEDTRANSFORMATION["Transformation from unknown to WGS84",METHOD["custom",ID["EPSG",1033]],PARAMETER["X-axis translation",10,ID["EPSG",8605]],PARAMETER["Y-axis translation",20,ID["EPSG",8606]],PARAMETER["Z-axis translation",30,ID["EPSG",8607]],PARAMETER["X-axis rotation",0,ID["EPSG",8608]],PARAMETER["Y-axis rotation",0,ID["EPSG",8609]],PARAMETER["Z-axis rotation",0,ID["EPSG",8610]],PARAMETER["Scale difference",1,ID["EPSG",8611]]]]"#;
        assert!(SpatialRef::is_same_definitions(wkt2_1033, proj7, false).unwrap());
        assert!(!SpatialRef::is_same_definitions(wkt2_1033, proj3, false).unwrap());
    }
}
