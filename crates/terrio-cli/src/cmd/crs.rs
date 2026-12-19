// Written to match the behavior of:
//   GDAL v3.13.3:
//     doc/source/programs/gdaltransform.rst
//   PROJ 9.8.1:
//     docs/source/apps/projinfo.rst (--list-crs)
// No code is translated from these sources.

//! `terrio crs` and `terrio list-crs`.

use clap::builder::TypedValueParser;
use serde::Serialize;
use std::io::Write;
use terrio::crs::{AUTHORITIES, AxisInfo, AxisOrder, CrsKind, CrsQuery, ProjParams, SpatialRef, TransformOptions, Transformer, list_crs};

#[derive(clap::Args)]
pub struct Args {
    /// The CRS: `EPSG:4326`, `IAU_2015:49900`, `EPSG:4326+5773` (compound), WKT, PROJJSON, PROJ, or a file
    /// holding one.
    crs: String,
    /// Print the WKT definition.
    #[arg(long)]
    wkt: bool,
    /// Print the CRS description as JSON (`label`, `authority`, `code`, `name`, `geographic`,
    /// `geocentric`, `has_height`, `axis_order`, `body`, `method`, `vertical_axis`, `axes`, and
    /// `wkt` when `--wkt` is given).
    #[arg(
        long,
        conflicts_with_all = ["to", "projjson", "proj4", "proj4_gdal", "wkt1_strict", "coords", "dimension", "transform_options", "s_coord_epoch", "t_coord_epoch"]
    )]
    json: bool,
    /// Print only the PROJJSON definition, so that the output is a PROJJSON file (refused for a CRS
    /// it would describe wrongly).
    #[arg(long, conflicts_with_all = ["to", "wkt", "proj4", "wkt1_strict", "coords", "dimension", "transform_options", "s_coord_epoch", "t_coord_epoch"])]
    projjson: bool,
    /// Print only the PROJ string, as `projinfo -o PROJ` writes it (an error for a CRS PROJ has
    /// none for, such as an engineering CRS). It leaves out what a PROJ string cannot hold, such as
    /// the datum transformation of an EPSG CRS: keep the code or WKT to keep the CRS.
    #[arg(long, conflicts_with_all = ["to", "wkt", "wkt1_strict", "coords", "dimension", "transform_options", "s_coord_epoch", "t_coord_epoch"])]
    proj4: bool,
    /// Print only the PROJ string GDAL 3.13.3 writes (`gdalsrsinfo -o proj4`, `OSRExportToProj4`):
    /// that of `--proj4` without `+type=crs`, and for an EPSG or ESRI code (or a WKT whose root
    /// names one) with GDAL's `+towgs84` (where PROJ finds a single transformation to WGS 84) and
    /// a compound CRS's geoid model.
    #[arg(
        long,
        conflicts_with_all = ["to", "wkt", "projjson", "proj4", "wkt1_strict", "coords", "dimension", "transform_options", "s_coord_epoch", "t_coord_epoch"]
    )]
    proj4_gdal: bool,
    /// Print only the WKT 1 without GDAL's PROJ4 extension, for formats whose readers ignore it
    /// (a `.prj` file), as PROJ's `WKT1_GDAL` (an error where WKT 1 needs the extension, such as a
    /// datum grid, or PROJ writes no WKT 1, such as a geographic 3D CRS).
    #[arg(long, conflicts_with_all = ["to", "wkt", "coords", "dimension", "transform_options", "s_coord_epoch", "t_coord_epoch"])]
    wkt1_strict: bool,
    /// Transform coordinates into this CRS. Reads `x y` pairs from the arguments, or lines of
    /// `x y`, `x y z` or `x y z t` (t: a decimal year) from standard input when none are given,
    /// as `gdaltransform` does (printing `transformation failed.` for a point that fails).
    /// Heights go through geoid models between CRSs with heights (geographic 3D and compound
    /// CRSs).
    #[arg(long, value_name = "CRS")]
    to: Option<String>,
    /// The coordinate epoch of the source coordinates (a decimal year), for a dynamic source CRS,
    /// as `gdaltransform -s_coord_epoch`.
    #[arg(long = "s_coord_epoch", visible_alias = "s-coord-epoch", value_name = "YEAR")]
    s_coord_epoch: Option<f64>,
    /// The coordinate epoch of the target coordinates, for a dynamic target CRS, as
    /// `gdaltransform -t_coord_epoch`.
    #[arg(long = "t_coord_epoch", visible_alias = "t-coord-epoch", value_name = "YEAR")]
    t_coord_epoch: Option<f64>,
    /// Coordinate operation options: ALLOW_BALLPARK=YES|NO, ONLY_BEST=YES|NO, PROMOTE_TO_3D=YES|NO.
    #[arg(long = "ct-opt", visible_aliases = ["to-option", "ct_opt"], value_name = "KEY=VALUE")]
    transform_options: Vec<String>,
    /// Number of ordinates per positional point (2: XY, 3: XYZ, 4: XYZ and epoch).
    #[arg(long = "dim", default_value_t = 2, value_parser = clap::value_parser!(u8).range(2..=4))]
    dimension: u8,
    /// Coordinates to transform, grouped according to --dim (XY by default).
    #[arg(allow_negative_numbers = true)]
    coords: Vec<f64>,
}

pub fn run(a: Args) -> terrio::Result<()> {
    let (src, definition) = SpatialRef::parse_with_definition(&a.crs)?;
    if a.projjson {
        println!("{}", src.to_projjson()?);
        return Ok(());
    }
    if a.wkt1_strict {
        let wkt = src
            .to_wkt1_strict()
            .ok_or_else(|| terrio::Error::InvalidArgument(format!("{} has no WKT 1 without the PROJ4 extension", src.label())))?;
        println!("{}", terrio::crs::escape_nul(&wkt));
        return Ok(());
    }
    if a.proj4 {
        let proj = src.to_proj4().ok_or_else(|| terrio::Error::InvalidArgument(format!("{} has no PROJ string", src.label())))?;
        println!("{proj}");
        return Ok(());
    }
    if a.proj4_gdal {
        let proj = src.to_proj4_gdal().ok_or_else(|| terrio::Error::InvalidArgument(format!("{} has no PROJ string", src.label())))?;
        println!("{proj}");
        return Ok(());
    }
    let Some(to) = a.to else {
        let desc = describe_crs(&src, &definition, a.wkt, a.json);
        if a.json {
            let json = serde_json::to_string_pretty(&desc).map_err(|e| terrio::Error::InvalidData(e.to_string()))?;
            println!("{json}");
            return Ok(());
        }
        print_crs_text(&desc);
        return Ok(());
    };
    let dst = SpatialRef::parse(&to)?;
    let opts = TransformOptions {
        source_coordinate_epoch: a.s_coord_epoch,
        target_coordinate_epoch: a.t_coord_epoch,
        ..super::vector_opts::coordinate_options(&a.transform_options)?
    };
    let t = Transformer::with_options(&src, &dst, &opts)?;
    let print = |nums: &[f64]| -> terrio::Result<()> {
        match nums {
            [x, y] => {
                let (tx, ty) = t.transform(*x, *y)?;
                println!("{tx} {ty}");
            }
            [x, y, z] => {
                let (tx, ty, tz) = t.transform_3d(*x, *y, *z)?;
                println!("{tx} {ty} {tz}");
            }
            [x, y, z, time, ..] => {
                let (tx, ty, tz) = t.transform_4d(*x, *y, *z, *time)?;
                println!("{tx} {ty} {tz}");
            }
            _ => {}
        }
        Ok(())
    };
    if !a.coords.is_empty() {
        let dimension = usize::from(a.dimension);
        if !a.coords.len().is_multiple_of(dimension) {
            return Err(terrio::Error::InvalidArgument(format!("coordinates come in groups of {dimension} ordinates")));
        }
        for p in a.coords.chunks(dimension) {
            print(p)?;
        }
        return Ok(());
    }
    // As gdaltransform: a point that fails prints "transformation failed." and the others go on.
    for line in std::io::stdin().lines() {
        let line = line?;
        let nums: Vec<f64> = line.split([' ', ',', '\t']).filter(|s| !s.is_empty()).filter_map(|s| s.parse().ok()).collect();
        if nums.len() >= 2 && print(&nums).is_err() {
            println!("transformation failed.");
        }
    }
    Ok(())
}

#[derive(Serialize)]
struct CrsDescription {
    label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    authority: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    code: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    geographic: bool,
    geocentric: bool,
    has_height: bool,
    axis_order: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    body: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    method: Option<ProjectionDescription>,
    #[serde(skip_serializing_if = "Option::is_none")]
    vertical_axis: Option<VerticalAxisDescription>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    axes: Vec<AxisDescription>,
    #[serde(skip_serializing_if = "Option::is_none")]
    wkt: Option<String>,
}

#[derive(Serialize)]
struct ProjectionDescription {
    method: String,
    lon_0: f64,
    lat_0: f64,
    k_0: f64,
    x_0: f64,
    y_0: f64,
    prime_meridian: f64,
    a: f64,
    b: f64,
    to_meter: f64,
}

impl From<ProjParams> for ProjectionDescription {
    fn from(p: ProjParams) -> Self {
        Self {
            method: p.method,
            lon_0: p.lon_0,
            lat_0: p.lat_0,
            k_0: p.k_0,
            x_0: p.x_0,
            y_0: p.y_0,
            prime_meridian: p.prime_meridian,
            a: p.a,
            b: p.b,
            to_meter: p.to_meter,
        }
    }
}

#[derive(Serialize)]
struct VerticalAxisDescription {
    #[serde(skip_serializing_if = "Option::is_none")]
    epsg: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    abbrev: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    unit_name: Option<String>,
    to_meter: f64,
    direction: &'static str,
    down: bool,
}

#[derive(Serialize)]
struct AxisDescription {
    name: String,
    abbrev: String,
    direction: String,
    unit_name: String,
    unit_conversion_factor: f64,
}

impl From<&AxisInfo> for AxisDescription {
    fn from(axis: &AxisInfo) -> Self {
        Self {
            name: axis.name.clone(),
            abbrev: axis.abbrev.clone(),
            direction: axis.direction.clone(),
            unit_name: axis.unit_name.clone(),
            unit_conversion_factor: axis.unit_conversion_factor,
        }
    }
}

fn axis_order_label(order: AxisOrder) -> &'static str {
    match order {
        AxisOrder::EastNorth => "east, north",
        AxisOrder::NorthEast => "north, east",
        AxisOrder::Other => "other",
        _ => "unknown",
    }
}

fn axis_order_from_axes(axes: &[AxisInfo]) -> AxisOrder {
    match (axes.first().map(|a| a.direction.as_str()), axes.get(1).map(|a| a.direction.as_str())) {
        (Some("east"), Some("north")) => AxisOrder::EastNorth,
        (Some("north"), Some("east")) => AxisOrder::NorthEast,
        (Some(_), _) => AxisOrder::Other,
        _ => AxisOrder::Unknown,
    }
}

fn vertical_direction_label(down: bool) -> &'static str {
    if down { "down" } else { "up" }
}

fn matching_vertical_axis_info(axes: &[AxisInfo], down: bool) -> Option<&AxisInfo> {
    let dir = vertical_direction_label(down);
    axes.last().filter(|ax| ax.direction == dir)
}

fn format_vertical_axis(v: &VerticalAxisDescription) -> String {
    let mut details = Vec::new();
    if let Some(code) = v.epsg {
        details.push(format!("EPSG:{code}"));
    }
    if v.name.is_some() {
        details.push(format!("direction={}", v.direction));
    }
    if let Some(unit) = v.unit_name.as_deref() {
        details.push(format!("unit={}", terrio::crs::escape_nul(unit)));
    }
    details.push(format!("metres per unit={}", v.to_meter));
    let head = match v.name.as_deref() {
        Some(n) => terrio::crs::escape_nul(n),
        None => std::borrow::Cow::Borrowed(v.direction),
    };
    format!("{head} ({})", details.join(", "))
}

fn print_crs_text(desc: &CrsDescription) {
    println!("{}", terrio::crs::escape_nul(&desc.label));
    if let Some(name) = desc.name.as_deref() {
        println!("Name: {}", terrio::crs::escape_nul(name));
    }
    println!("Geographic: {}", desc.geographic);
    if desc.geocentric {
        println!("Geocentric: true");
    }
    println!("Axis order: {}", desc.axis_order);
    if let Some(body) = desc.body {
        println!("Body: {body}");
    }
    if let Some(p) = &desc.method {
        println!(
            "Method: {} (lon_0={} lat_0={} k_0={} x_0={} y_0={} prime meridian={} a={} b={} metres per unit={})",
            p.method, p.lon_0, p.lat_0, p.k_0, p.x_0, p.y_0, p.prime_meridian, p.a, p.b, p.to_meter
        );
    }
    if let Some(v) = &desc.vertical_axis {
        println!("Vertical axis: {}", format_vertical_axis(v));
    }
    if let Some(w) = desc.wkt.as_deref() {
        println!("{}", terrio::crs::escape_nul(w));
    }
}

fn describe_crs(src: &SpatialRef, definition: &str, include_wkt: bool, definition_axis_order: bool) -> CrsDescription {
    let (authority, code) = src.authority().map_or((None, None), |(a, c)| (Some(a), Some(c)));
    let axes = src.axes_for_definition(definition);
    let axis_order = if definition_axis_order && axes != src.axes() { axis_order_from_axes(&axes) } else { src.axis_order() };
    let vertical_axis = src.vertical_axis().map(|v| {
        let info = matching_vertical_axis_info(&axes, v.down);
        let non_empty = |s: &str| (!s.is_empty()).then(|| s.to_string());
        VerticalAxisDescription {
            epsg: v.epsg,
            name: info.and_then(|a| non_empty(&a.name)),
            abbrev: info.and_then(|a| non_empty(&a.abbrev)),
            unit_name: info.and_then(|a| non_empty(&a.unit_name)),
            to_meter: v.to_meter,
            direction: vertical_direction_label(v.down),
            down: v.down,
        }
    });
    CrsDescription {
        label: src.label(),
        authority,
        code,
        name: src.name(),
        geographic: src.is_geographic(),
        geocentric: src.is_geocentric(),
        has_height: src.has_height(),
        axis_order: axis_order_label(axis_order),
        body: src.body(),
        method: src.projection_params().map(Into::into),
        vertical_axis,
        axes: axes.iter().map(Into::into).collect(),
        wkt: if include_wkt { src.to_wkt() } else { None },
    }
}

#[derive(clap::Args)]
pub struct ListArgs {
    /// Words the CRSs must match, whatever their case: each in the name, or beginning the code or
    /// `AUTHORITY:CODE` (`Albers`, `3577`, `EPSG:3577`, `gda94 albers`). Every CRS when none.
    text: Vec<String>,
    /// List only the CRSs of this authority (repeatable).
    #[arg(long, value_name = "AUTHORITY", value_parser = authority_parser(), ignore_case = true)]
    authority: Vec<String>,
    /// List only the CRSs of this kind (repeatable).
    #[arg(long, value_name = "KIND", value_parser = kind_parser(), ignore_case = true)]
    kind: Vec<CrsKind>,
    /// List deprecated CRSs too, marked `[deprecated]`.
    #[arg(long, visible_alias = "allow-deprecated")]
    include_deprecated: bool,
    /// Print JSON: an array of `{authority, code, name, kind, deprecated, replaced_by, area_name,
    /// bounds, projection_method, celestial_body}`, bounds being west, south, east and north in
    /// degrees, and replaced_by the codes of the CRSs that replace a deprecated EPSG CRS.
    #[arg(long)]
    json: bool,
}

/// The authorities `--authority` accepts, whatever their case.
fn authority_parser() -> impl TypedValueParser<Value = String> {
    clap::builder::PossibleValuesParser::new(AUTHORITIES).map(|a| a.to_string())
}

/// The kinds `--kind` accepts, whatever their case.
fn kind_parser() -> impl TypedValueParser<Value = CrsKind> {
    clap::builder::PossibleValuesParser::new(CrsKind::ALL.map(CrsKind::as_str))
        .try_map(|k: String| k.parse::<CrsKind>().map_err(|e| e.to_string()))
}

/// Lists registry CRSs, one per line as `projinfo --list-crs` prints them: `EPSG:3577 "GDA94 /
/// Australian Albers"`, then ` [deprecated]` for a deprecated CRS.
pub fn list(a: ListArgs) -> terrio::Result<()> {
    let query =
        CrsQuery { authorities: a.authority, kinds: a.kind, include_deprecated: a.include_deprecated, text: Some(a.text.join(" ")) };
    let entries = list_crs(&query);
    if a.json {
        let json = serde_json::to_string_pretty(&entries).map_err(|e| terrio::Error::InvalidData(e.to_string()))?;
        // As the listing below, a closed pipe (`| head`) ends the output.
        if let Err(error) = writeln!(std::io::stdout().lock(), "{json}")
            && error.kind() != std::io::ErrorKind::BrokenPipe
        {
            return Err(error.into());
        }
        return Ok(());
    }
    let mut out = std::io::stdout().lock();
    for e in entries {
        let deprecated = if e.deprecated { " [deprecated]" } else { "" };
        // A closed pipe (`| head`) ends the listing.
        if let Err(error) = writeln!(out, "{}:{} \"{}\"{deprecated}", e.authority, e.code, e.name) {
            if error.kind() == std::io::ErrorKind::BrokenPipe {
                break;
            }
            return Err(error.into());
        }
    }
    Ok(())
}
