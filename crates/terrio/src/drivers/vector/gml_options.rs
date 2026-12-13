// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

// Written to match the behavior of:
//   GDAL v3.13.3:
//     ogr/ogrsf_frmts/gml/ogrgmldatasource.cpp (SWAP_COORDINATES, INVERT_AXIS_ORDER_IF_LAT_LONG, XSD, SRSNAME_FORMAT)
//     ogr/ogrsf_frmts/gml/gmlreader.cpp (GML_FIELDTYPES=ALWAYS_STRING)
//     ogr/ogrsf_frmts/gmlutils/gmlutils.cpp (GML_BuildOGRGeometryFromList, the coordinate swap)
//     ogr/ogr2gmlgeometry.cpp (OGR_G_ExportToGML: FORMAT=GML32, GMLID, NAMESPACE_DECL, SRSNAME_FORMAT)
// No code is translated from these sources.

//! Open, write and geometry-level options of the GML driver, by their GDAL names.

use crate::crs::SpatialRef;
use crate::{Error, Result};
use std::str::FromStr;

/// Whether the coordinates of GML geometries are swapped on reading: GDAL's `SWAP_COORDINATES`
/// open option (or `GML_SWAP_COORDINATES` configuration option).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum GmlSwapCoordinates {
    /// Swap when the `srsName` declares authority axis order (a URN or an OGC URL) and the CRS
    /// has north/east axes, unless [`GmlOpenOptions::invert_axis_order_if_lat_long`] is off.
    #[default]
    Auto,
    /// Swap the first two coordinates of every geometry, whatever its `srsName` says or lacks.
    Yes,
    /// Never swap: the coordinates are read in file order.
    No,
}

/// Parses GDAL-style boolean option values (`YES`/`TRUE`/`ON`/`1`, `NO`/`FALSE`/`OFF`/`0`),
/// expecting an already-trimmed uppercase string.
fn parse_gml_bool(upper: &str) -> Option<bool> {
    match upper {
        "YES" | "TRUE" | "ON" | "1" => Some(true),
        "NO" | "FALSE" | "OFF" | "0" => Some(false),
        _ => None,
    }
}

/// Shared axis-swap decision for both layer open options and standalone geometry read options.
fn swaps_with(mode: GmlSwapCoordinates, invert_axis_order_if_lat_long: bool, authority_north_east: bool) -> bool {
    match mode {
        GmlSwapCoordinates::Auto => authority_north_east && invert_axis_order_if_lat_long,
        GmlSwapCoordinates::Yes => true,
        GmlSwapCoordinates::No => false,
    }
}

impl GmlSwapCoordinates {
    /// Parses `AUTO`, `YES`/`TRUE`/`1` or `NO`/`FALSE`/`0`, case-insensitively.
    pub fn parse(value: &str) -> Result<Self> {
        let upper = value.trim().to_ascii_uppercase();
        match upper.as_str() {
            "AUTO" => Ok(Self::Auto),
            _ => match parse_gml_bool(&upper) {
                Some(true) => Ok(Self::Yes),
                Some(false) => Ok(Self::No),
                None => Err(Error::InvalidArgument(format!("SWAP_COORDINATES must be AUTO, YES or NO, not '{value}'"))),
            },
        }
    }
}

impl FromStr for GmlSwapCoordinates {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        Self::parse(s)
    }
}

/// How `srsName` is formatted when writing GML 3.2 geometries (GDAL's `SRSNAME_FORMAT`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum GmlSrsNameFormat {
    /// Short `AUTHORITY:CODE` form (such as `EPSG:25832` or `EPSG:4326`), keeping traditional
    /// GIS east/north coordinate order without axis swapping.
    Short,
    /// OGC URN (`urn:ogc:def:crs:EPSG::25832`), GDAL's GML 3.2 default. Swaps XY to north/east
    /// for CRSs whose authority defines north/east axis order.
    #[default]
    OgcUrn,
    /// OGC HTTP URL (`http://www.opengis.net/def/crs/EPSG/0/25832`). Swaps XY to north/east for
    /// CRSs whose authority defines north/east axis order.
    OgcUrl,
}

impl GmlSrsNameFormat {
    /// Parses `SHORT`, `OGC_URN` (or `OGC-URN`), or `OGC_URL` (or `OGC-URL`), case-insensitively.
    pub fn parse(value: &str) -> Result<Self> {
        match value.trim().to_ascii_uppercase().replace('-', "_").as_str() {
            "SHORT" => Ok(Self::Short),
            "OGC_URN" => Ok(Self::OgcUrn),
            "OGC_URL" => Ok(Self::OgcUrl),
            _ => Err(Error::InvalidArgument(format!("SRSNAME_FORMAT must be SHORT, OGC_URN or OGC_URL, not '{value}'"))),
        }
    }

    /// Whether this format declares authority axis order (and therefore swaps north/east CRSs on
    /// write).
    pub(crate) fn uses_authority_axis_order(self) -> bool {
        matches!(self, Self::OgcUrn | Self::OgcUrl)
    }

    /// Formats a recognized authority and code in this style.
    pub(crate) fn format_authority(self, authority: &str, code: u32) -> String {
        match self {
            Self::Short => format!("{authority}:{code}"),
            Self::OgcUrn => format!("urn:ogc:def:crs:{authority}::{code}"),
            Self::OgcUrl => {
                if let Some(version) = authority.strip_prefix("IAU_") {
                    format!("http://www.opengis.net/def/crs/IAU/{version}/{code}")
                } else {
                    format!("http://www.opengis.net/def/crs/{authority}/0/{code}")
                }
            }
        }
    }
}

impl FromStr for GmlSrsNameFormat {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        Self::parse(s)
    }
}

/// How [`Geometry::CompoundCurve`](crate::Geometry::CompoundCurve) and compound
/// [`CurvePolygon`](crate::Geometry::CurvePolygon) boundaries are encoded in GML 3.2.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum GmlCompoundCurve {
    /// `<gml:CompositeCurve>` of `<gml:curveMember>` elements (and `<gml:Ring>` of multiple
    /// `<gml:curveMember>`s on `CurvePolygon` boundaries), matching GDAL 3.13.3's default output.
    #[default]
    CompositeCurve,
    /// A single `<gml:Curve>` with `<gml:segments>` containing `<gml:LineStringSegment>` and
    /// `<gml:ArcString>` elements (and `<gml:Ring><gml:curveMember><gml:Curve><gml:segments>...</gml:segments></gml:Curve></gml:curveMember></gml:Ring>`
    /// on `CurvePolygon` boundaries).
    Curve,
}

impl GmlCompoundCurve {
    /// Parses `COMPOSITE_CURVE` (or `COMPOSITE-CURVE` / `COMPOSITECURVE`) or `CURVE`,
    /// case-insensitively.
    pub fn parse(value: &str) -> Result<Self> {
        match value.trim().to_ascii_uppercase().replace('-', "_").as_str() {
            "COMPOSITE_CURVE" | "COMPOSITECURVE" => Ok(Self::CompositeCurve),
            "CURVE" => Ok(Self::Curve),
            _ => Err(Error::InvalidArgument(format!("COMPOUND_CURVE must be COMPOSITE_CURVE or CURVE, not '{value}'"))),
        }
    }
}

impl FromStr for GmlCompoundCurve {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        Self::parse(s)
    }
}

/// Options for writing GML 3.2 layers.
///
/// ```
/// let mut options = terrio::GmlWriteOptions::default();
/// assert!(options.set("SRSNAME_FORMAT", "SHORT")?);
/// assert!(options.set("COMPOUND_CURVE", "CURVE")?);
/// assert_eq!(options.srs_name_format, terrio::GmlSrsNameFormat::Short);
/// assert_eq!(options.compound_curve, terrio::GmlCompoundCurve::Curve);
/// assert!(!options.set("NO_SUCH_OPTION", "1")?);
/// # Ok::<(), terrio::Error>(())
/// ```
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GmlWriteOptions {
    /// How `srsName` is formatted: `SHORT`, `OGC_URN` (default) or `OGC_URL`.
    pub srs_name_format: GmlSrsNameFormat,
    /// How `CompoundCurve` geometries and curved polygon boundaries are encoded:
    /// `COMPOSITE_CURVE` (default, matching GDAL 3.13.3) or `CURVE` (single `gml:Curve` with
    /// `gml:segments`).
    pub compound_curve: GmlCompoundCurve,
}

impl GmlWriteOptions {
    /// Sets a GML write option by name (`SRSNAME_FORMAT`, `COMPOUND_CURVE`), case-insensitively.
    /// Returns `false` for other names, and [`Error::InvalidArgument`] for an invalid value.
    pub fn set(&mut self, key: &str, value: &str) -> Result<bool> {
        match key.trim().to_ascii_uppercase().as_str() {
            "SRSNAME_FORMAT" => self.srs_name_format = GmlSrsNameFormat::parse(value)?,
            "COMPOUND_CURVE" => self.compound_curve = GmlCompoundCurve::parse(value)?,
            _ => return Ok(false),
        }
        Ok(true)
    }
}

/// Options for formatting a single [`Geometry`](crate::Geometry) as a GML 3.2 element
/// (`Geometry::to_gml`, matching GDAL 3.13.3's `OGR_G_ExportToGML` with `FORMAT=GML32`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GmlGeometryOptions {
    /// `gml:id` attribute of the root geometry element (GDAL's `GMLID`). Nested geometry and
    /// curve members receive `{id}.0`, `{id}.1`, ... . When `None`, `gml:id` attributes are
    /// omitted. Must be a valid XML NCName when supplied, or [`Error::InvalidArgument`] is returned.
    pub gml_id: Option<String>,
    /// Whether to emit `xmlns:gml="http://www.opengis.net/gml/3.2"` on the root element
    /// (GDAL's `NAMESPACE_DECL=YES`).
    pub namespace_decl: bool,
    /// Optional CRS of the geometry. When set, `srsName` is formatted according to
    /// [`srs_name_format`](Self::srs_name_format), and north/east authority CRSs swap coordinates
    /// for `OGC_URN` and `OGC_URL`.
    pub crs: Option<SpatialRef>,
    /// How `srsName` is formatted when [`crs`](Self::crs) is set (`SRSNAME_FORMAT`): `SHORT`,
    /// `OGC_URN` (default) or `OGC_URL`.
    pub srs_name_format: GmlSrsNameFormat,
    /// How `CompoundCurve` geometries and curved polygon boundaries are encoded:
    /// `CompositeCurve` (default) or `Curve` (single `gml:Curve` with `gml:segments`).
    pub compound_curve: GmlCompoundCurve,
}

/// Options for parsing a single GML geometry element (`Geometry::from_gml_with_options`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GmlGeometryReadOptions {
    /// `SWAP_COORDINATES`: `AUTO` (default), `YES` or `NO`.
    pub swap_coordinates: GmlSwapCoordinates,
    /// `INVERT_AXIS_ORDER_IF_LAT_LONG` (default `true`): with `SWAP_COORDINATES=AUTO`, whether a
    /// geometry whose `srsName` declares north/east authority order is swapped to east/north.
    /// Set to `false` (or `swap_coordinates: GmlSwapCoordinates::No`) to keep file-order
    /// coordinates, matching `OGR_G_CreateFromGML`.
    pub invert_axis_order_if_lat_long: bool,
    /// Whether non-closed polygon rings (`LinearRing` or curved `Ring` whose start and end
    /// positions differ) are accepted with a warning (default `true`, matching GDAL's
    /// `OGR_GEOMETRY_ACCEPT_UNCLOSED_RING=YES`). Set to `false` to reject unclosed rings with
    /// [`Error::InvalidData`].
    pub accept_unclosed_ring: bool,
}

impl Default for GmlGeometryReadOptions {
    fn default() -> Self {
        Self { swap_coordinates: GmlSwapCoordinates::Auto, invert_axis_order_if_lat_long: true, accept_unclosed_ring: true }
    }
}

impl GmlGeometryReadOptions {
    /// Whether coordinates are swapped, given whether the geometry's `srsName` declares
    /// north/east authority axis order.
    pub(crate) fn swaps(&self, authority_north_east: bool) -> bool {
        swaps_with(self.swap_coordinates, self.invert_axis_order_if_lat_long, authority_north_east)
    }
}

/// How the attributes of GML features are typed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum GmlFieldTypes {
    /// From the application schema, or inferred from the values without one.
    #[default]
    Auto,
    /// Every attribute is a String field holding the element's text exactly as the document
    /// gives it (`GML_FIELDTYPES=ALWAYS_STRING`).
    AlwaysString,
}

/// How GML documents are read: GDAL's GML open options.
///
/// ```
/// let mut options = terrio::GmlOpenOptions::default();
/// assert!(options.set("SWAP_COORDINATES", "YES")?);
/// assert!(options.set("GML_FIELDTYPES", "ALWAYS_STRING")?);
/// assert!(options.set("XSD", "parcels.xsd")?);
/// assert_eq!(options.swap_coordinates, terrio::GmlSwapCoordinates::Yes);
/// assert!(!options.set("NO_SUCH_OPTION", "1")?);
/// # Ok::<(), terrio::Error>(())
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GmlOpenOptions {
    /// `SWAP_COORDINATES`: `AUTO` (the default), `YES` or `NO`.
    pub swap_coordinates: GmlSwapCoordinates,
    /// `INVERT_AXIS_ORDER_IF_LAT_LONG` (default `YES`): with `SWAP_COORDINATES=AUTO`, whether a
    /// geometry whose `srsName` declares north/east authority order is swapped to east/north.
    /// With `NO`, coordinates keep the file's order. terrio layers always use the traditional
    /// GIS (east/north) axis order, so such a layer's CRS no longer describes its coordinates:
    /// assign or override it (`--s-srs`) before reprojecting.
    pub invert_axis_order_if_lat_long: bool,
    /// `GML_FIELDTYPES`: `AUTO` (the default) or `ALWAYS_STRING`.
    pub field_types: GmlFieldTypes,
    /// `XSD`: the application schema (a path or an HTTP(S) URL) used instead of the `.xsd` file
    /// next to the document.
    pub xsd: Option<String>,
}

impl Default for GmlOpenOptions {
    fn default() -> Self {
        Self {
            swap_coordinates: GmlSwapCoordinates::Auto,
            invert_axis_order_if_lat_long: true,
            field_types: GmlFieldTypes::Auto,
            xsd: None,
        }
    }
}

impl GmlOpenOptions {
    /// Sets an option by its GDAL name: `SWAP_COORDINATES` (or `GML_SWAP_COORDINATES`),
    /// `INVERT_AXIS_ORDER_IF_LAT_LONG` (or `GML_INVERT_AXIS_ORDER_IF_LAT_LONG`), `GML_FIELDTYPES`
    /// and `XSD`, case-insensitively. Returns `false` for another name, and
    /// [`Error::InvalidArgument`] for a value the option does not take.
    pub fn set(&mut self, key: &str, value: &str) -> Result<bool> {
        let upper = value.trim().to_ascii_uppercase();
        match key.trim().to_ascii_uppercase().as_str() {
            "SWAP_COORDINATES" | "GML_SWAP_COORDINATES" => {
                self.swap_coordinates = match upper.as_str() {
                    "AUTO" => GmlSwapCoordinates::Auto,
                    _ => match parse_gml_bool(&upper) {
                        Some(true) => GmlSwapCoordinates::Yes,
                        Some(false) => GmlSwapCoordinates::No,
                        None => return Err(Error::InvalidArgument(format!("{key} must be AUTO, YES or NO, not '{value}'"))),
                    },
                }
            }
            "INVERT_AXIS_ORDER_IF_LAT_LONG" | "GML_INVERT_AXIS_ORDER_IF_LAT_LONG" => {
                self.invert_axis_order_if_lat_long =
                    parse_gml_bool(&upper).ok_or_else(|| Error::InvalidArgument(format!("{key} must be YES or NO, not '{value}'")))?;
            }
            "GML_FIELDTYPES" => {
                self.field_types = match upper.as_str() {
                    "AUTO" | "" => GmlFieldTypes::Auto,
                    "ALWAYS_STRING" => GmlFieldTypes::AlwaysString,
                    _ => return Err(Error::InvalidArgument(format!("{key} must be AUTO or ALWAYS_STRING, not '{value}'"))),
                }
            }
            "XSD" => {
                // Only emptiness is judged on the trimmed value: the path is kept as given.
                self.xsd = (!value.trim().is_empty()).then(|| value.to_string());
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    /// Whether a layer's coordinates are swapped, as GDAL decides it. `authority_north_east`
    /// tells whether its `srsName` declares authority axis order for a north/east CRS.
    pub(crate) fn swaps(&self, authority_north_east: bool) -> bool {
        swaps_with(self.swap_coordinates, self.invert_axis_order_if_lat_long, authority_north_east)
    }

    /// Whether the axis convention declared by each geometry decides the swap, so that a layer
    /// mixing conventions cannot be read as one.
    pub(crate) fn follows_declared_axes(&self) -> bool {
        self.swap_coordinates == GmlSwapCoordinates::Auto && self.invert_axis_order_if_lat_long
    }

    /// The GDAL name of the first option set to other than its default, if any.
    pub(crate) fn first_set(&self) -> Option<&'static str> {
        let defaults = Self::default();
        [
            (self.swap_coordinates != defaults.swap_coordinates, "SWAP_COORDINATES"),
            (self.invert_axis_order_if_lat_long != defaults.invert_axis_order_if_lat_long, "INVERT_AXIS_ORDER_IF_LAT_LONG"),
            (self.field_types != defaults.field_types, "GML_FIELDTYPES"),
            (self.xsd.is_some(), "XSD"),
        ]
        .into_iter()
        .find_map(|(set, name)| set.then_some(name))
    }

    /// Whether every attribute is read as text.
    pub(crate) fn always_string(&self) -> bool {
        self.field_types == GmlFieldTypes::AlwaysString
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_set_names_a_non_default_option() {
        let mut options = GmlOpenOptions::default();
        assert_eq!(options.first_set(), None);
        options.set("GML_INVERT_AXIS_ORDER_IF_LAT_LONG", "no").unwrap();
        assert_eq!(options.first_set(), Some("INVERT_AXIS_ORDER_IF_LAT_LONG"));
        let options = GmlOpenOptions { xsd: Some("s.xsd".into()), ..GmlOpenOptions::default() };
        assert_eq!(options.first_set(), Some("XSD"));
    }

    #[test]
    fn options_parse_gdal_names_and_values() {
        let mut o = GmlOpenOptions::default();
        assert!(o.invert_axis_order_if_lat_long);
        assert!(o.set("swap_coordinates", "no").unwrap());
        assert_eq!(o.swap_coordinates, GmlSwapCoordinates::No);
        assert!(o.set("GML_SWAP_COORDINATES", "TRUE").unwrap());
        assert_eq!(o.swap_coordinates, GmlSwapCoordinates::Yes);
        assert!(o.set("SWAP_COORDINATES", "Auto").unwrap());
        assert_eq!(o.swap_coordinates, GmlSwapCoordinates::Auto);
        assert!(o.set("SWAP_COORDINATES", "sometimes").is_err());
        assert!(o.set("INVERT_AXIS_ORDER_IF_LAT_LONG", "NO").unwrap());
        assert!(!o.invert_axis_order_if_lat_long);
        assert!(o.set("INVERT_AXIS_ORDER_IF_LAT_LONG", "maybe").is_err());
        assert!(o.set("GML_FIELDTYPES", "always_string").unwrap());
        assert!(o.always_string());
        assert!(o.set("GML_FIELDTYPES", "ALWAYS_TEXT").is_err());
        assert!(o.set("XSD", "https://example.org/schema.xsd").unwrap());
        assert_eq!(o.xsd.as_deref(), Some("https://example.org/schema.xsd"));
        assert!(o.set("XSD", " named schema.xsd").unwrap());
        assert_eq!(o.xsd.as_deref(), Some(" named schema.xsd"));
        assert!(o.set("XSD", "  ").unwrap());
        assert_eq!(o.xsd, None);
        assert!(!o.set("FIELD_TYPES", "AUTO").unwrap());
    }

    #[test]
    fn swap_decisions_follow_gdal() {
        let auto = GmlOpenOptions::default();
        assert!(auto.swaps(true) && !auto.swaps(false));
        let no_invert = GmlOpenOptions { invert_axis_order_if_lat_long: false, ..Default::default() };
        assert!(!no_invert.swaps(true));
        let yes = GmlOpenOptions { swap_coordinates: GmlSwapCoordinates::Yes, invert_axis_order_if_lat_long: false, ..Default::default() };
        assert!(yes.swaps(true) && yes.swaps(false));
        let no = GmlOpenOptions { swap_coordinates: GmlSwapCoordinates::No, ..Default::default() };
        assert!(!no.swaps(true) && !no.swaps(false));
    }

    #[test]
    fn write_options_parse_srsname_format_and_compound_curve() {
        let mut o = GmlWriteOptions::default();
        assert_eq!(o.srs_name_format, GmlSrsNameFormat::OgcUrn);
        assert_eq!(o.compound_curve, GmlCompoundCurve::CompositeCurve);
        assert!(o.set("srsname_format", "short").unwrap());
        assert_eq!(o.srs_name_format, GmlSrsNameFormat::Short);
        assert!(o.set("SRSNAME_FORMAT", "ogc-url").unwrap());
        assert_eq!(o.srs_name_format, GmlSrsNameFormat::OgcUrl);
        assert!(o.set("SRSNAME_FORMAT", "OGC_URN").unwrap());
        assert_eq!(o.srs_name_format, GmlSrsNameFormat::OgcUrn);
        assert!(o.set("SRSNAME_FORMAT", "EPSG").is_err());

        assert!(o.set("compound_curve", "curve").unwrap());
        assert_eq!(o.compound_curve, GmlCompoundCurve::Curve);
        assert!(o.set("COMPOUND_CURVE", "composite-curve").unwrap());
        assert_eq!(o.compound_curve, GmlCompoundCurve::CompositeCurve);
        assert!(o.set("COMPOUND_CURVE", "compositecurve").unwrap());
        assert_eq!(o.compound_curve, GmlCompoundCurve::CompositeCurve);
        assert!(o.set("COMPOUND_CURVE", "ring").is_err());
        assert!(!o.set("OTHER", "1").unwrap());
    }
}
