//! Coordinate system axis metadata (`name`, `abbrev`, `direction`, `unit_name`,
//! `unit_conversion_factor`) for every CRS `terrio-crs` understands, matching PROJ 9.9.0 /
//! pyproj `CRS.axis_info` and OSR axis order and axis count.

use crate::params::Params;
use crate::wkt1::{self, Arg, Node};
use crate::{Def, SpatialRef, epsg, keywords};

const DEGREE: f64 = std::f64::consts::PI / 180.0;

/// One axis of a CRS's coordinate system, in authority or definition order.
#[derive(Debug, Clone, PartialEq)]
pub struct AxisInfo {
    /// Human-readable axis name (for example `"Geodetic latitude"`, `"Easting"`, `"Northing"`,
    /// `"Ellipsoidal height"`, `"Gravity-related height"`).
    pub name: String,
    /// Axis abbreviation (for example `"Lat"`, `"Lon"`, `"E"`, `"N"`, `"X"`, `"Y"`, `"h"`, `"H"`).
    pub abbrev: String,
    /// Axis direction as PROJ spells it (for example `"north"`, `"east"`, `"south"`, `"west"`,
    /// `"up"`, `"down"`, `"geocentricX"`, `"geocentricY"`, `"geocentricZ"`).
    pub direction: String,
    /// Unit name (for example `"degree"`, `"metre"`, `"US survey foot"`).
    pub unit_name: String,
    /// Conversion factor from the axis unit to the SI base unit (radians for angular units,
    /// metres for linear units).
    pub unit_conversion_factor: f64,
}

impl AxisInfo {
    fn new(name: impl Into<String>, abbrev: impl Into<String>, direction: impl Into<String>, unit: (String, f64)) -> Self {
        Self { name: name.into(), abbrev: abbrev.into(), direction: direction.into(), unit_name: unit.0, unit_conversion_factor: unit.1 }
    }
}

/// Returns the coordinate-system axes for `definition`, preserving `OGC:CRS84`'s longitude-first
/// axis order before `SpatialRef::parse` normalizes it to EPSG:4326.
pub(crate) fn axes_for_definition(definition: &str, s: &SpatialRef) -> Vec<AxisInfo> {
    if crate::equality::is_crs84_reference(Some(definition)) {
        let deg = ("degree".to_string(), DEGREE);
        return vec![
            AxisInfo::new("Geodetic longitude", "Lon", "east", deg.clone()),
            AxisInfo::new("Geodetic latitude", "Lat", "north", deg),
        ];
    }
    axes(s)
}

/// Returns the coordinate-system axes of `s` in authority/definition order.
pub(crate) fn axes(s: &SpatialRef) -> Vec<AxisInfo> {
    if s.is_unknown() {
        return Vec::new();
    }
    // 1. Compound EPSG code (when not overridden by a different stored WKT).
    if let Some(code) = s.epsg {
        let declared = s.wkt.as_deref().is_none_or(|w| crate::declared_epsg(w) == Some(code));
        if let Some(c) = epsg::compound(code).filter(|_| declared) {
            let horizontal = SpatialRef::from_epsg(c.horizontal).map(|h| axes(&h)).unwrap_or_default();
            return horizontal_then_vertical(horizontal, vertical_code_axes(c.vertical));
        }
        if s.proj4.is_none() && epsg::vertical(code).is_some() && declared {
            return vertical_code_axes(code);
        }
    }

    let wkt = s.to_wkt();

    // 2. Compound WKT (WKT1 COMPD_CS, WKT2 COMPOUNDCRS, or ESRI horizontal+VERTCS).
    if let Some(w) = wkt.as_deref() {
        if let Some((h, v)) = crate::def::split_compound(w) {
            return horizontal_then_vertical(axes(&SpatialRef::from_wkt_text(&h)), vertical_wkt_axes(&v));
        }
        if w.as_bytes().windows(6).any(|win| win.eq_ignore_ascii_case(b"VERTCS"))
            && let Some((h_node, v_node)) = wkt1::esri_compound(w)
        {
            let h_text = w.split_once(",VERTCS[").or_else(|| w.split_once(",vertcs[")).map(|(h, _)| h);
            let mut out = h_text.map(|h| axes(&SpatialRef::from_wkt_text(h))).unwrap_or_else(|| axes_from_node(&h_node, None));
            let unit = length_unit_from_node(&v_node, 1.0);
            let down = esri_down(&v_node);
            if v_node.child("DATUM").is_some() {
                if out.len() == 2 {
                    out.push(AxisInfo::new("Ellipsoidal height", "h", if down { "down" } else { "up" }, unit));
                }
            } else {
                out = horizontal_then_vertical(out, vertical_node_axes(&v_node));
            }
            return out;
        }
    }

    // 3. Vertical WKT without an EPSG vertical code (unless a PROJ string defines the CRS).
    if s.proj4.is_none()
        && let Some(w) = wkt.as_deref()
        && keywords::is(keywords::root_key(w), keywords::VERTICAL_CRS)
    {
        return vertical_wkt_axes(w);
    }

    let def = Def::shared(s).ok();

    // 4. Geocentric CRS.
    if def.as_ref().is_some_and(|d| d.is_geocentric())
        || wkt.as_deref().is_some_and(|w| keywords::is(keywords::root_key(w), keywords::WKT1_GEOCENTRIC))
    {
        let fallback_to_meter = def.as_ref().map_or(1.0, |d| d.to_meter());
        let unit = if s.proj4.is_some() && !s.registry_entry() {
            length_unit_from_factor(fallback_to_meter)
        } else {
            wkt.as_deref()
                .and_then(wkt1::parse)
                .map(|root| length_unit_from_node(&root, fallback_to_meter))
                .unwrap_or_else(|| length_unit_from_factor(fallback_to_meter))
        };
        return vec![
            AxisInfo::new("Geocentric X", "X", "geocentricX", unit.clone()),
            AxisInfo::new("Geocentric Y", "Y", "geocentricY", unit.clone()),
            AxisInfo::new("Geocentric Z", "Z", "geocentricZ", unit),
        ];
    }

    // 5. Explicit non-registry PROJ string (or WKT carrying a PROJ4 extension with no explicit
    // AXIS nodes), where PROJ defaults to east/north (lon/lat) unless `+axis=` overrides it.
    let iau = wkt.as_deref().and_then(crate::iau::declared).is_some();
    let has_wkt_axes = wkt.as_deref().and_then(wkt1::parse).is_some_and(|parsed| unwrap_bound(&parsed).children("AXIS").next().is_some());
    let extension = (!has_wkt_axes).then(|| wkt.as_deref().and_then(crate::proj4_extension)).flatten();
    if !s.registry_entry()
        && !iau
        && let Some(proj_str) = s.proj4.as_deref().or(extension.as_deref())
    {
        let p = Params::parse(proj_str);
        // A rotated-pole grid (`+proj=ob_tran +o_proj=longlat`) is not a geographic CRS to
        // `Def::is_geographic`, but its coordinates are rotated longitudes and latitudes in
        // degrees, as PROJ 9.7.1 gives them (a derived geographic CRS).
        let rotated_pole = def.as_ref().is_some_and(|d| d.is_rotated_pole());
        let is_geog = def.as_ref().is_some_and(|d| d.is_geographic()) || rotated_pole || p.str("proj") == Some("longlat");
        let planetocentric = p.has("geoc");
        let dirs = proj_axis_directions(p.str("axis"));
        let height = def.as_ref().and_then(|d| proj_height_axis(s, d));
        if is_geog {
            let unit = ("degree".to_string(), DEGREE);
            let mut out: Vec<AxisInfo> = dirs.iter().map(|d| geographic_axis_from_dir(d, planetocentric, unit.clone())).collect();
            out.extend(height);
            return out;
        }
        let unit = length_unit_from_factor(def.as_ref().map_or(1.0, |d| d.to_meter()));
        let mut out: Vec<AxisInfo> = match def.as_ref().and_then(|d| polar_direction(d, p.str("axis"))) {
            Some(dir) => vec![AxisInfo::new("Easting", "E", dir, unit.clone()), AxisInfo::new("Northing", "N", dir, unit)],
            None => dirs.iter().map(|d| projected_axis_from_dir(d, unit.clone())).collect(),
        };
        out.extend(height);
        return out;
    }

    // 6. WKT-based CRS (registry EPSG/ESRI/IAU_2015 or user-supplied WKT1/WKT2).
    if let Some(w) = wkt.as_deref()
        && let Some(parsed) = wkt1::parse(w)
    {
        let root = unwrap_bound(&parsed);
        return axes_from_node(root, def.as_deref());
    }

    Vec::new()
}

/// A compound CRS's axes: its horizontal ones, then its vertical one. Empty when either part
/// has none, rather than a partial list.
fn horizontal_then_vertical(mut horizontal: Vec<AxisInfo>, vertical: Vec<AxisInfo>) -> Vec<AxisInfo> {
    if horizontal.is_empty() || vertical.is_empty() {
        return Vec::new();
    }
    horizontal.extend(vertical);
    horizontal
}

fn unwrap_bound(node: &Node) -> &Node {
    if node.key.eq_ignore_ascii_case("BOUNDCRS")
        && let Some(src) = node.child("SOURCECRS")
        && let Some(Arg::Node(inner)) = src.args.first()
    {
        return inner;
    }
    node
}

fn axes_from_node(root: &Node, def: Option<&Def>) -> Vec<AxisInfo> {
    // WKT2 GeodeticCRS with Cartesian CS is geocentric (X, Y, Z).
    if root.is(keywords::GEOGRAPHIC_OR_GEODETIC_CRS)
        && root.child("CS").is_some_and(|cs| {
            cs.args.first().is_some_and(|a| matches!(a, Arg::Ident(s) | Arg::Str(s) if s.eq_ignore_ascii_case("cartesian")))
        })
    {
        let unit = length_unit_from_node(root, def.map_or(1.0, Def::to_meter));
        return vec![
            AxisInfo::new("Geocentric X", "X", "geocentricX", unit.clone()),
            AxisInfo::new("Geocentric Y", "Y", "geocentricY", unit.clone()),
            AxisInfo::new("Geocentric Z", "Z", "geocentricZ", unit),
        ];
    }

    let is_geog =
        root.is(keywords::WKT1_GEOGRAPHIC) || root.is(keywords::GEOGRAPHIC_OR_GEODETIC_CRS) || def.is_some_and(Def::is_geographic);
    let planetocentric = spherical_cs(root);

    let default_unit = if is_geog { angular_unit_from_node(root) } else { length_unit_from_node(root, def.map_or(1.0, Def::to_meter)) };
    // A height axis without its own unit takes the CS's length unit (WKT 2's root `LENGTHUNIT`,
    // as PROJ 9.7.1 gives it for an engineering or 3D projected CRS); a geographic CRS's root unit
    // is angular, so its height is in metres unless a root `LENGTHUNIT` says otherwise.
    let height_unit = if is_geog {
        root.child("LENGTHUNIT")
            .and_then(|u| Some((u.name()?, u.num(1)?)))
            .filter(|(_, f)| f.is_finite() && *f > 0.0)
            .map_or_else(|| ("metre".to_string(), 1.0), |(name, f)| (normalize_unit_name(name, f), exact_unit_factor(name, f)))
    } else {
        default_unit.clone()
    };

    let mut raw_axes: Vec<(usize, &Node)> = root.children("AXIS").enumerate().collect();
    // Respect WKT2 ORDER[n] when present on every axis.
    if raw_axes.iter().all(|(_, a)| a.child("ORDER").and_then(|o| o.num(0)).is_some()) {
        raw_axes.sort_by_key(|(idx, a)| (a.child("ORDER").and_then(|o| o.num(0)).map_or(*idx, |n| n as usize), *idx));
    }

    if !raw_axes.is_empty() {
        let mut out = Vec::with_capacity(raw_axes.len());
        for (_, axis_node) in raw_axes {
            let raw_name = axis_node.name().unwrap_or("");
            let direction = axis_direction_str(axis_node);
            let is_vertical = matches!(direction.as_str(), "up" | "down");
            let unit =
                axis_unit_from_node(axis_node).unwrap_or_else(|| if is_vertical { height_unit.clone() } else { default_unit.clone() });
            let (name, abbrev) = parse_axis_name_and_abbrev(raw_name, &direction, is_geog, planetocentric);
            out.push(AxisInfo::new(name, abbrev, direction, unit));
        }
        return out;
    }

    // No explicit AXIS nodes in WKT.
    if is_geog {
        // WKT1 GEOGCS without AXIS inherits its declared EPSG code's axis order (Lat, Lon),
        // matching GDAL/PROJ; an untagged GEOGCS defaults to Lon, Lat.
        let north_first = root.epsg().and_then(epsg::get).is_some_and(|e| {
            wkt1::parse(&e.wkt).is_some_and(|n| {
                n.children("AXIS")
                    .next()
                    .and_then(|a| a.args.get(1))
                    .is_some_and(|d| matches!(d, Arg::Ident(s) | Arg::Str(s) if s.eq_ignore_ascii_case("north")))
            })
        });
        let mut out = if north_first {
            vec![
                geographic_axis_from_dir("north", planetocentric, default_unit.clone()),
                geographic_axis_from_dir("east", planetocentric, default_unit),
            ]
        } else {
            vec![
                geographic_axis_from_dir("east", planetocentric, default_unit.clone()),
                geographic_axis_from_dir("north", planetocentric, default_unit),
            ]
        };
        if def.is_some_and(Def::has_height) {
            out.push(implied_ellipsoidal_height());
        }
        out
    } else {
        let mut out =
            vec![AxisInfo::new("Easting", "E", "east", default_unit.clone()), AxisInfo::new("Northing", "N", "north", default_unit)];
        if def.is_some_and(Def::has_height) {
            out.push(implied_ellipsoidal_height());
        }
        out
    }
}

/// The ellipsoidal height of a 3D CRS whose WKT declares no axes: in metres whatever the
/// horizontal unit, as GDAL 3.12.1's `PromoteTo3D` and PROJ 9.7.1's `CRS.to_3d()` give it (EPSG:2227,
/// in US survey feet, gets a height in metres). A declared CS's height axis without its own unit
/// takes the CS's length unit instead (see `height_unit` in [`axes_from_node`]).
fn implied_ellipsoidal_height() -> AxisInfo {
    AxisInfo::new("Ellipsoidal height", "h", "up", ("metre".to_string(), 1.0))
}

fn vertical_code_axes(code: u32) -> Vec<AxisInfo> {
    let Some(v) = epsg::vertical(code) else {
        return Vec::new();
    };
    if let Some(root) = wkt1::parse(&v.wkt) {
        let out = vertical_node_axes(&root);
        if !out.is_empty() {
            return out;
        }
    }
    let unit = length_unit_from_factor(v.to_meter);
    if v.down {
        vec![AxisInfo::new("Gravity-related depth", "D", "down", unit)]
    } else {
        vec![AxisInfo::new("Gravity-related height", "H", "up", unit)]
    }
}

fn vertical_wkt_axes(wkt: &str) -> Vec<AxisInfo> {
    match wkt1::parse(wkt) {
        Some(root) => vertical_node_axes(&root),
        None => Vec::new(),
    }
}

fn vertical_node_axes(root: &Node) -> Vec<AxisInfo> {
    let default_unit = length_unit_from_node(root, 1.0);
    if let Some(axis_node) = root.children("AXIS").next() {
        let raw_name = axis_node.name().unwrap_or("");
        let direction = axis_direction_str(axis_node);
        let dir = if direction.is_empty() { if esri_down(root) { "down".to_string() } else { "up".to_string() } } else { direction };
        let unit = axis_unit_from_node(axis_node).unwrap_or(default_unit);
        let (name, abbrev) = parse_axis_name_and_abbrev(raw_name, &dir, false, false);
        return vec![AxisInfo::new(name, abbrev, dir, unit)];
    }
    if esri_down(root) {
        vec![AxisInfo::new("Gravity-related depth", "D", "down", default_unit)]
    } else {
        vec![AxisInfo::new("Gravity-related height", "H", "up", default_unit)]
    }
}

fn esri_down(v: &Node) -> bool {
    v.children("PARAMETER")
        .find(|p| p.name().is_some_and(|n| n.eq_ignore_ascii_case("Direction")))
        .and_then(|p| p.num(1))
        .is_some_and(|d| d < 0.0)
}

fn spherical_cs(root: &Node) -> bool {
    root.child("CS")
        .and_then(|cs| cs.args.first())
        .is_some_and(|a| matches!(a, Arg::Ident(s) | Arg::Str(s) if s.eq_ignore_ascii_case("spherical")))
}

fn proj_axis_directions(axis: Option<&str>) -> [&'static str; 2] {
    let Some(a) = axis.filter(|a| a.len() >= 2) else {
        return ["east", "north"];
    };
    let map = |b: u8| match b.to_ascii_lowercase() {
        b'w' => "west",
        b'n' => "north",
        b's' => "south",
        _ => "east",
    };
    [map(a.as_bytes()[0]), map(a.as_bytes()[1])]
}

/// The direction of both axes of a PROJ string's polar CRS: PROJ's Polar Stereographic and polar
/// Lambert azimuthal equal-area (`+proj=stere` or `+proj=laea`, `+lat_0` within 1e-10 of a pole)
/// have both axes along meridians, pointing `south` at the north pole and `north` at the south
/// pole, as `SpatialRef::axis_order` reads them (PROJ 9.7.1 `CRS.axis_info`). `None` for any
/// other CRS, or for a `+axis` other than the default `enu`.
fn polar_direction(def: &Def, axis: Option<&str>) -> Option<&'static str> {
    let p = def.params()?;
    let polar = matches!(p.method.as_str(), "stere" | "laea") && (p.lat_0.abs() - 90.0).abs() < 1e-10;
    let default_axes = axis.is_none_or(|a| a.to_ascii_lowercase().starts_with("en"));
    (polar && default_axes).then_some(if p.lat_0 > 0.0 { "south" } else { "north" })
}

/// The third axis of a PROJ string's CRS: the gravity-related height (or depth) of a
/// `+geoidgrids` vertical CRS in its `+vunits`, else the ellipsoidal height of a 3D CRS in metres,
/// as PROJ 9.7.1 gives them. `None` without one.
fn proj_height_axis(s: &SpatialRef, def: &Def) -> Option<AxisInfo> {
    if def.vertical().is_some()
        && let Some(v) = s.vertical_axis()
    {
        let unit = length_unit_from_factor(v.to_meter);
        return Some(if v.down {
            AxisInfo::new("Gravity-related depth", "D", "down", unit)
        } else {
            AxisInfo::new("Gravity-related height", "H", "up", unit)
        });
    }
    def.has_height().then(|| AxisInfo::new("Ellipsoidal height", "h", "up", ("metre".to_string(), 1.0)))
}

fn geographic_axis_from_dir(direction: &str, planetocentric: bool, unit: (String, f64)) -> AxisInfo {
    let (lat_name, lat_abbr, lon_name, lon_abbr) = if planetocentric {
        ("Planetocentric latitude", "U", "Planetocentric longitude", "V")
    } else {
        ("Geodetic latitude", "Lat", "Geodetic longitude", "Lon")
    };
    match direction {
        "north" | "south" => AxisInfo::new(lat_name, lat_abbr, direction, unit),
        _ => AxisInfo::new(lon_name, lon_abbr, direction, unit),
    }
}

fn projected_axis_from_dir(direction: &str, unit: (String, f64)) -> AxisInfo {
    let (name, abbr) = match direction {
        "north" => ("Northing", "N"),
        "south" => ("Southing", "S"),
        "west" => ("Westing", "W"),
        _ => ("Easting", "E"),
    };
    AxisInfo::new(name, abbr, direction, unit)
}

/// Normalizes an AXIS direction token to PROJ's spelling (`north`, `east`, `south`, `west`,
/// `up`, `down`, `northEast`, `southWest`, `geocentricX`, ...).
fn axis_direction_str(axis: &Node) -> String {
    let Some(raw) = axis.args.get(1).and_then(|a| match a {
        Arg::Ident(s) | Arg::Str(s) => Some(s.as_str()),
        _ => None,
    }) else {
        return String::new();
    };
    match raw.to_ascii_lowercase().as_str() {
        "north" => "north".into(),
        "south" => "south".into(),
        "east" => "east".into(),
        "west" => "west".into(),
        "up" => "up".into(),
        "down" => "down".into(),
        "northeast" => "northEast".into(),
        "northwest" => "northWest".into(),
        "southeast" => "southEast".into(),
        "southwest" => "southWest".into(),
        "northnortheast" => "northNorthEast".into(),
        "northnorthwest" => "northNorthWest".into(),
        "southsoutheast" => "southSouthEast".into(),
        "southsouthwest" => "southSouthWest".into(),
        "eastnortheast" => "eastNorthEast".into(),
        "eastsoutheast" => "eastSouthEast".into(),
        "westnorthwest" => "westNorthWest".into(),
        "westsouthwest" => "westSouthWest".into(),
        "geocentricx" => "geocentricX".into(),
        "geocentricy" => "geocentricY".into(),
        "geocentricz" => "geocentricZ".into(),
        other => other.into(),
    }
}

fn capitalize_first(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) => c.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

/// Parses an axis's `(name, abbrev)` from a WKT1 or WKT2 `AXIS["...", dir]` label.
fn parse_axis_name_and_abbrev(raw_name: &str, direction: &str, is_geog: bool, planetocentric: bool) -> (String, String) {
    let trimmed = raw_name.trim();
    // WKT2 embeds the abbreviation in trailing parentheses, e.g. `"northing (X)"`,
    // `"geodetic latitude (Lat)"`, `"(E)"`, `"ellipsoidal height (h)"`.
    if let Some(open) = trimmed.rfind('(')
        && trimmed.ends_with(')')
        && open + 1 < trimmed.len() - 1
    {
        let abbr = trimmed[open + 1..trimmed.len() - 1].trim();
        let prefix = trimmed[..open].trim();
        let name =
            if !prefix.is_empty() { capitalize_first(prefix) } else { name_from_abbrev_or_dir(abbr, direction, is_geog, planetocentric) };
        return (name, abbr.to_string());
    }

    match trimmed.to_ascii_lowercase().as_str() {
        "latitude" | "geodetic latitude" => {
            if planetocentric {
                ("Planetocentric latitude".into(), "U".into())
            } else {
                ("Geodetic latitude".into(), "Lat".into())
            }
        }
        "longitude" | "geodetic longitude" => {
            if planetocentric {
                ("Planetocentric longitude".into(), "V".into())
            } else {
                ("Geodetic longitude".into(), "Lon".into())
            }
        }
        "planetocentric latitude" => ("Planetocentric latitude".into(), "U".into()),
        "planetocentric longitude" => ("Planetocentric longitude".into(), "V".into()),
        "easting" => ("Easting".into(), "E".into()),
        "northing" => ("Northing".into(), "N".into()),
        "southing" => ("Southing".into(), "S".into()),
        "westing" => ("Westing".into(), "W".into()),
        "ellipsoidal height" => ("Ellipsoidal height".into(), "h".into()),
        "gravity-related height" => ("Gravity-related height".into(), "H".into()),
        "gravity-related depth" => ("Gravity-related depth".into(), "D".into()),
        "depth" => ("Depth".into(), "D".into()),
        "local depth" => ("Local depth".into(), "D".into()),
        "" => {
            let fallback = name_from_abbrev_or_dir("", direction, is_geog, planetocentric);
            let abbr = abbrev_from_dir(direction, is_geog, planetocentric);
            (fallback, abbr)
        }
        _ => {
            let abbr = if trimmed.len() <= 3 && trimmed.chars().all(|c| c.is_ascii_alphanumeric()) {
                trimmed.to_string()
            } else {
                abbrev_from_dir(direction, is_geog, planetocentric)
            };
            (trimmed.to_string(), abbr)
        }
    }
}

fn name_from_abbrev_or_dir(abbr: &str, direction: &str, is_geog: bool, planetocentric: bool) -> String {
    match abbr {
        "E" => "Easting".into(),
        "N" => "Northing".into(),
        "S" => "Southing".into(),
        "W" => "Westing".into(),
        "Lat" => "Geodetic latitude".into(),
        "Lon" => "Geodetic longitude".into(),
        "U" => "Planetocentric latitude".into(),
        "V" => "Planetocentric longitude".into(),
        "h" => "Ellipsoidal height".into(),
        "H" => "Gravity-related height".into(),
        "D" => "Depth".into(),
        _ => match direction {
            "north" if is_geog => {
                if planetocentric {
                    "Planetocentric latitude".into()
                } else {
                    "Geodetic latitude".into()
                }
            }
            "south" if is_geog => {
                if planetocentric {
                    "Planetocentric latitude".into()
                } else {
                    "Geodetic latitude".into()
                }
            }
            "east" | "west" if is_geog => {
                if planetocentric {
                    "Planetocentric longitude".into()
                } else {
                    "Geodetic longitude".into()
                }
            }
            "north" => "Northing".into(),
            "south" => "Southing".into(),
            "west" => "Westing".into(),
            "east" => "Easting".into(),
            "up" => "Height".into(),
            "down" => "Depth".into(),
            _ => abbr.to_string(),
        },
    }
}

fn abbrev_from_dir(direction: &str, is_geog: bool, planetocentric: bool) -> String {
    match direction {
        "north" | "south" if is_geog => if planetocentric { "U" } else { "Lat" }.into(),
        "east" | "west" if is_geog => if planetocentric { "V" } else { "Lon" }.into(),
        "north" => "N".into(),
        "south" => "S".into(),
        "west" => "W".into(),
        "east" => "E".into(),
        "up" => "H".into(),
        "down" => "D".into(),
        _ => String::new(),
    }
}

fn axis_unit_from_node(axis: &Node) -> Option<(String, f64)> {
    let u = axis.child("ANGLEUNIT").or_else(|| axis.child("LENGTHUNIT")).or_else(|| axis.child("UNIT"))?;
    let name = u.name()?.to_string();
    let factor = u.num(1).filter(|f| f.is_finite() && *f > 0.0)?;
    Some((normalize_unit_name(&name, factor), exact_unit_factor(&name, factor)))
}

fn angular_unit_from_node(root: &Node) -> (String, f64) {
    let unit = root
        .child("UNIT")
        .or_else(|| root.child("ANGLEUNIT"))
        .or_else(|| root.children("AXIS").find_map(|a| a.child("ANGLEUNIT").or_else(|| a.child("UNIT"))));
    match unit.and_then(|u| Some((u.name()?, u.num(1)?))) {
        Some((name, f)) if f.is_finite() && f > 0.0 => (normalize_unit_name(name, f), exact_unit_factor(name, f)),
        _ => ("degree".into(), DEGREE),
    }
}

fn length_unit_from_node(root: &Node, fallback_to_meter: f64) -> (String, f64) {
    let unit = root
        .child("UNIT")
        .or_else(|| root.child("LENGTHUNIT"))
        .or_else(|| root.children("AXIS").find_map(|a| a.child("LENGTHUNIT").or_else(|| a.child("UNIT"))));
    match unit.and_then(|u| Some((u.name()?, u.num(1)?))) {
        Some((name, f)) if f.is_finite() && f > 0.0 => (normalize_unit_name(name, f), exact_unit_factor(name, f)),
        _ => length_unit_from_factor(fallback_to_meter),
    }
}

fn length_unit_from_factor(to_meter: f64) -> (String, f64) {
    if (to_meter - 1.0).abs() < 1e-15 {
        ("metre".into(), 1.0)
    } else if (to_meter - 0.3048).abs() < 1e-15 {
        ("foot".into(), 0.3048)
    } else if (to_meter - 1200.0 / 3937.0).abs() < 1e-15 {
        ("US survey foot".into(), 1200.0 / 3937.0)
    } else {
        (format!("{to_meter} metre"), to_meter)
    }
}

fn normalize_unit_name(name: &str, factor: f64) -> String {
    if name.eq_ignore_ascii_case("meter") && (factor - 1.0).abs() < 1e-15 { "metre".into() } else { name.to_string() }
}

fn exact_unit_factor(name: &str, factor: f64) -> f64 {
    if name.eq_ignore_ascii_case("degree") && (factor - DEGREE).abs() < 1e-12 {
        return DEGREE;
    }
    if (factor - 1200.0 / 3937.0).abs() < 1e-12 {
        return 1200.0 / 3937.0;
    }
    if (factor - 0.3048).abs() < 1e-12 {
        return 0.3048;
    }
    factor
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn axes_cover_all_crs_kinds_and_kraftto_epsg_codes() {
        let abbrevs = |def: &str| {
            let s = SpatialRef::parse(def).unwrap();
            s.axes_for_definition(def).into_iter().map(|a| (a.name, a.abbrev, a.direction)).collect::<Vec<_>>()
        };

        assert_eq!(
            abbrevs("EPSG:25832"),
            vec![("Easting".into(), "E".into(), "east".into()), ("Northing".into(), "N".into(), "north".into())]
        );
        assert_eq!(
            abbrevs("EPSG:4326"),
            vec![("Geodetic latitude".into(), "Lat".into(), "north".into()), ("Geodetic longitude".into(), "Lon".into(), "east".into())]
        );
        assert_eq!(
            abbrevs("OGC:CRS84"),
            vec![("Geodetic longitude".into(), "Lon".into(), "east".into()), ("Geodetic latitude".into(), "Lat".into(), "north".into())]
        );
        assert_eq!(
            abbrevs("EPSG:31467"),
            vec![("Northing".into(), "N".into(), "north".into()), ("Easting".into(), "E".into(), "east".into())]
        );
        assert_eq!(
            abbrevs("EPSG:5482"),
            vec![("Northing".into(), "N".into(), "north".into()), ("Easting".into(), "E".into(), "north".into())]
        );
        assert_eq!(
            abbrevs("EPSG:32661"),
            vec![("Northing".into(), "N".into(), "south".into()), ("Easting".into(), "E".into(), "south".into())]
        );
        assert_eq!(
            abbrevs("EPSG:32761"),
            vec![("Northing".into(), "N".into(), "north".into()), ("Easting".into(), "E".into(), "north".into())]
        );
        assert_eq!(
            abbrevs("EPSG:9895"),
            vec![
                ("Northing".into(), "X".into(), "north".into()),
                ("Easting".into(), "Y".into(), "east".into()),
                ("Ellipsoidal height".into(), "h".into(), "up".into()),
            ]
        );
        // Dynamic CRS without PROJJSON still exposes its axes.
        assert_eq!(
            abbrevs("EPSG:4322"),
            vec![("Geodetic latitude".into(), "Lat".into(), "north".into()), ("Geodetic longitude".into(), "Lon".into(), "east".into())]
        );
        // Geocentric, 3D geographic, vertical, compound, and PROJ string CRSs.
        assert_eq!(
            abbrevs("EPSG:4978"),
            vec![
                ("Geocentric X".into(), "X".into(), "geocentricX".into()),
                ("Geocentric Y".into(), "Y".into(), "geocentricY".into()),
                ("Geocentric Z".into(), "Z".into(), "geocentricZ".into()),
            ]
        );
        assert_eq!(
            abbrevs("EPSG:4979"),
            vec![
                ("Geodetic latitude".into(), "Lat".into(), "north".into()),
                ("Geodetic longitude".into(), "Lon".into(), "east".into()),
                ("Ellipsoidal height".into(), "h".into(), "up".into()),
            ]
        );
        assert_eq!(abbrevs("EPSG:5703"), vec![("Gravity-related height".into(), "H".into(), "up".into())]);
        assert_eq!(
            abbrevs("EPSG:7405"),
            vec![
                ("Easting".into(), "E".into(), "east".into()),
                ("Northing".into(), "N".into(), "north".into()),
                ("Gravity-related height".into(), "H".into(), "up".into()),
            ]
        );
        assert_eq!(
            abbrevs("+proj=longlat +datum=WGS84"),
            vec![("Geodetic longitude".into(), "Lon".into(), "east".into()), ("Geodetic latitude".into(), "Lat".into(), "north".into())]
        );
        assert_eq!(
            abbrevs("+proj=longlat +datum=WGS84 +axis=neu"),
            vec![("Geodetic latitude".into(), "Lat".into(), "north".into()), ("Geodetic longitude".into(), "Lon".into(), "east".into())]
        );
        assert!(SpatialRef::default().axes().is_empty());
    }

    #[test]
    fn projjson_axes_match_epsg_for_polar_northing_first_and_3d_projected() {
        for (code, expected) in [
            (5482u32, vec!["N", "E"]),
            (32661, vec!["N", "E"]),
            (32761, vec!["N", "E"]),
            (9895, vec!["N", "E", "h"]),
            (3031, vec!["E", "N"]),
        ] {
            let pj: serde_json::Value = serde_json::from_str(&SpatialRef::from_epsg(code).unwrap().to_projjson().unwrap()).unwrap();
            let abbrs: Vec<&str> =
                pj["coordinate_system"]["axis"].as_array().unwrap().iter().map(|a| a["abbreviation"].as_str().unwrap()).collect();
            assert_eq!(abbrs, expected, "EPSG:{code}");
        }
    }

    /// `(name, abbrev, direction, unit_name, unit_conversion_factor)` of each axis of `def`.
    fn axis_rows(def: &str) -> Vec<(String, String, String, String, f64)> {
        let s = SpatialRef::parse(def).unwrap_or_else(|e| panic!("{def}: {e}"));
        s.axes_for_definition(def).into_iter().map(|a| (a.name, a.abbrev, a.direction, a.unit_name, a.unit_conversion_factor)).collect()
    }

    /// The directions of each axis of `def`.
    fn directions(def: &str) -> Vec<String> {
        axis_rows(def).into_iter().map(|a| a.2).collect()
    }

    #[test]
    fn polar_axes_keep_meridian_directions_where_projjson_writes_east_north() {
        // PROJ 9.7.1: `CRS.axis_info` gives both axes along meridians; terrio's PROJJSON writes
        // east and north in the CRS's order (a documented difference from PROJ).
        for (code, axes_dirs, projjson_dirs) in [
            (5482u32, ["north", "north"], ["north", "east"]),
            (32661, ["south", "south"], ["north", "east"]),
            (32761, ["north", "north"], ["north", "east"]),
        ] {
            let s = SpatialRef::from_epsg(code).unwrap();
            let dirs: Vec<String> = s.axes().into_iter().map(|a| a.direction).collect();
            assert_eq!(dirs, axes_dirs, "EPSG:{code} axes");
            let pj: serde_json::Value = serde_json::from_str(&s.to_projjson().unwrap()).unwrap();
            let pj_dirs: Vec<&str> =
                pj["coordinate_system"]["axis"].as_array().unwrap().iter().map(|a| a["direction"].as_str().unwrap()).collect();
            assert_eq!(pj_dirs, projjson_dirs, "EPSG:{code} PROJJSON");
        }
    }

    #[test]
    fn rotated_pole_proj_string_axes_are_angular_degrees() {
        // PROJ 9.7.1 gives a rotated-pole grid longitude east, latitude north, in degrees.
        let rows = axis_rows("+proj=ob_tran +o_proj=longlat +o_lat_p=45 +o_lon_p=0 +lon_0=0 +datum=WGS84");
        assert_eq!(rows.len(), 2);
        assert_eq!((rows[0].1.as_str(), rows[0].2.as_str()), ("Lon", "east"));
        assert_eq!((rows[1].1.as_str(), rows[1].2.as_str()), ("Lat", "north"));
        for row in &rows {
            assert_eq!(row.3, "degree");
            assert!((row.4 - DEGREE).abs() < 1e-15);
        }
    }

    #[test]
    fn polar_proj_strings_give_axes_along_meridians() {
        // PROJ 9.7.1 `CRS.axis_info`: Easting, Northing, both south at the north pole and both
        // north at the south pole, within 1e-10 of a pole only.
        for (def, want) in [
            ("+proj=stere +lat_0=90 +lat_ts=70 +lon_0=0 +datum=WGS84", ["south", "south"]),
            ("+proj=stere +lat_0=-90 +lat_ts=-71 +lon_0=0 +datum=WGS84", ["north", "north"]),
            ("+proj=laea +lat_0=90 +lon_0=0 +datum=WGS84", ["south", "south"]),
            ("+proj=laea +lat_0=-90 +datum=WGS84", ["north", "north"]),
            ("+proj=stere +lat_0=90 +lat_ts=70 +datum=WGS84 +axis=enu", ["south", "south"]),
            ("+proj=stere +lat_0=89.99 +lat_ts=70 +datum=WGS84", ["east", "north"]),
            ("+proj=utm +zone=32 +datum=WGS84", ["east", "north"]),
        ] {
            assert_eq!(directions(def), want, "{def}");
            let abbrevs: Vec<String> = axis_rows(def).into_iter().map(|a| a.1).collect();
            assert_eq!(abbrevs, ["E", "N"], "{def}");
        }
        let feet = axis_rows("+proj=stere +lat_0=90 +lat_ts=70 +datum=WGS84 +units=ft");
        assert!(feet.iter().all(|a| a.3 == "foot" && a.2 == "south"), "{feet:?}");
    }

    #[test]
    fn geoid_grid_proj_strings_give_gravity_related_height_in_vunits() {
        // PROJ 9.7.1 reads `+geoidgrids` as a compound CRS whose vertical axis is a
        // gravity-related height in `+vunits` (metres without it).
        let us_ft = 1200.0 / 3937.0;
        for (def, unit, factor, len) in [
            ("+proj=longlat +datum=WGS84 +geoidgrids=egm96_15.gtx +vunits=us-ft", "US survey foot", us_ft, 3),
            ("+proj=utm +zone=32 +datum=WGS84 +geoidgrids=egm96_15.gtx +vunits=us-ft", "US survey foot", us_ft, 3),
            ("+proj=longlat +datum=WGS84 +geoidgrids=egm96_15.gtx +vunits=ft", "foot", 0.3048, 3),
            ("+proj=utm +zone=32 +datum=WGS84 +geoidgrids=egm96_15.gtx", "metre", 1.0, 3),
        ] {
            let rows = axis_rows(def);
            assert_eq!(rows.len(), len, "{def}");
            let h = &rows[2];
            assert_eq!((h.0.as_str(), h.1.as_str(), h.2.as_str(), h.3.as_str()), ("Gravity-related height", "H", "up", unit), "{def}");
            assert!((h.4 - factor).abs() < 1e-15, "{def}: {}", h.4);
        }
    }

    #[test]
    fn height_axis_without_unit_inherits_root_length_unit() {
        // PROJ 9.7.1 gives all three axes the root LENGTHUNIT.
        let eng = r#"ENGCRS["s",EDATUM["d"],CS[Cartesian,3],AXIS["x",east],AXIS["y",north],AXIS["z",up],LENGTHUNIT["foot",0.3048]]"#;
        let projected = r#"PROJCRS["p",BASEGEOGCRS["WGS 84",DATUM["World Geodetic System 1984",ELLIPSOID["WGS 84",6378137,298.257223563]],ANGLEUNIT["degree",0.0174532925199433]],CONVERSION["UTM zone 32N",METHOD["Transverse Mercator",ID["EPSG",9807]],PARAMETER["Latitude of natural origin",0],PARAMETER["Longitude of natural origin",9],PARAMETER["Scale factor at natural origin",0.9996],PARAMETER["False easting",500000],PARAMETER["False northing",0]],CS[Cartesian,3],AXIS["easting",east],AXIS["northing",north],AXIS["ellipsoidal height",up],LENGTHUNIT["foot",0.3048]]"#;
        for wkt in [eng, projected] {
            let rows: Vec<(String, f64)> =
                SpatialRef::from_wkt(wkt).axes().into_iter().map(|a| (a.unit_name, a.unit_conversion_factor)).collect();
            assert_eq!(rows, vec![("foot".to_string(), 0.3048); 3], "{wkt}");
        }
        // The PROJJSON of the 3D projected CRS gives its height the same unit.
        let pj: serde_json::Value = serde_json::from_str(&SpatialRef::from_wkt(projected).to_projjson().unwrap()).unwrap();
        let axis = pj["coordinate_system"]["axis"].as_array().unwrap();
        assert_eq!(axis.len(), 3);
        assert_eq!(axis[2]["unit"], axis[0]["unit"]);
        assert_ne!(axis[2]["unit"], serde_json::json!("metre"));
    }

    #[test]
    fn compound_axes_are_empty_when_a_part_has_none() {
        let h = vec![AxisInfo::new("Easting", "E", "east", ("metre".into(), 1.0))];
        let v = vec![AxisInfo::new("Gravity-related height", "H", "up", ("metre".into(), 1.0))];
        assert!(horizontal_then_vertical(Vec::new(), v.clone()).is_empty());
        assert!(horizontal_then_vertical(h.clone(), Vec::new()).is_empty());
        assert_eq!(horizontal_then_vertical(h, v).len(), 2);
        // Registry compound CRSs give every horizontal axis and the vertical one.
        for (code, n) in [(7405u32, 3), (5498, 3), (6649, 3), (9705, 3)] {
            let axes = SpatialRef::from_epsg(code).unwrap().axes();
            assert_eq!(axes.len(), n, "EPSG:{code}: {axes:?}");
            assert!(matches!(axes[n - 1].direction.as_str(), "up" | "down"), "EPSG:{code}: {axes:?}");
        }
    }

    #[test]
    fn crs84_axes_are_longitude_first_only_with_its_definition() {
        let s = SpatialRef::parse("OGC:CRS84").unwrap();
        let abbrevs = |axes: Vec<AxisInfo>| axes.into_iter().map(|a| a.abbrev).collect::<Vec<_>>();
        assert_eq!(abbrevs(s.axes_for_definition("OGC:CRS84")), ["Lon", "Lat"]);
        assert_eq!(abbrevs(s.axes()), ["Lat", "Lon"]);
    }

    #[test]
    fn wkt_axis_nodes_take_precedence_over_proj4_extension() {
        // Matches GDAL 3.13.3 / PROJ 9.9.0 (and GDAL 3.12.1 / PROJ 9.7.1): explicit WKT AXIS nodes
        // keep north-first order even
        // when the WKT also carries EXTENSION["PROJ4", ...] without +axis=.
        let wkt = r#"PROJCS["Custom North-First",GEOGCS["WGS 84",DATUM["WGS_1984",SPHEROID["WGS 84",6378137,298.257223563]],PRIMEM["Greenwich",0],UNIT["degree",0.0174532925199433]],PROJECTION["Transverse_Mercator"],PARAMETER["latitude_of_origin",0],PARAMETER["central_meridian",9],PARAMETER["scale_factor",0.9996],PARAMETER["false_easting",500000],PARAMETER["false_northing",0],UNIT["metre",1],AXIS["Northing",NORTH],AXIS["Easting",EAST],EXTENSION["PROJ4","+proj=utm +zone=32 +datum=WGS84 +units=m +no_defs"]]"#;
        let dirs: Vec<String> = SpatialRef::from_wkt(wkt).axes().into_iter().map(|a| a.direction).collect();
        assert_eq!(dirs, ["north", "east"]);
    }

    #[test]
    fn implied_height_of_a_3d_crs_without_axes_is_in_metres() {
        // GDAL 3.12.1 PromoteTo3D and PROJ 9.7.1 to_3d of a CRS in feet: horizontal axes in
        // feet, ellipsoidal height in metres.
        let wkt = r#"PROJCS["p",GEOGCS["WGS 84",DATUM["WGS_1984",SPHEROID["WGS 84",6378137,298.257223563]],PRIMEM["Greenwich",0],UNIT["degree",0.0174532925199433]],PROJECTION["Transverse_Mercator"],PARAMETER["latitude_of_origin",0],PARAMETER["central_meridian",9],PARAMETER["scale_factor",0.9996],PARAMETER["false_easting",500000],PARAMETER["false_northing",0],UNIT["foot",0.3048]]"#;
        let mut def = Def::from_wkt(wkt).unwrap();
        def.promote_to_3d();
        let root = wkt1::parse(wkt).unwrap();
        let units: Vec<(String, String)> = axes_from_node(&root, Some(&def)).into_iter().map(|a| (a.abbrev, a.unit_name)).collect();
        assert_eq!(units, [("E".to_string(), "foot".to_string()), ("N".into(), "foot".into()), ("h".into(), "metre".into())]);
    }
}
