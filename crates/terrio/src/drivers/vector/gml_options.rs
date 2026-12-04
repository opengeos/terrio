// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

// Written to match the behavior of:
//   GDAL v3.12.1 (the version compared against in tests):
//     ogr/ogrsf_frmts/gml/ogrgmldatasource.cpp (SWAP_COORDINATES, INVERT_AXIS_ORDER_IF_LAT_LONG, XSD)
//     ogr/ogrsf_frmts/gml/gmlreader.cpp (GML_FIELDTYPES=ALWAYS_STRING)
//     ogr/ogrsf_frmts/gmlutils/gmlutils.cpp (GML_BuildOGRGeometryFromList, the coordinate swap)
// No code is translated from these sources.

//! The open options of the GML reader, by their GDAL names.

use crate::{Error, Result};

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
                    _ => match crate::tiles::parse_bool(&upper) {
                        Ok(true) => GmlSwapCoordinates::Yes,
                        Ok(false) => GmlSwapCoordinates::No,
                        Err(_) => return Err(Error::InvalidArgument(format!("{key} must be AUTO, YES or NO, not '{value}'"))),
                    },
                }
            }
            "INVERT_AXIS_ORDER_IF_LAT_LONG" | "GML_INVERT_AXIS_ORDER_IF_LAT_LONG" => {
                self.invert_axis_order_if_lat_long = crate::tiles::parse_bool(&upper)
                    .map_err(|_| Error::InvalidArgument(format!("{key} must be YES or NO, not '{value}'")))?;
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
        match self.swap_coordinates {
            GmlSwapCoordinates::Auto => authority_north_east && self.invert_axis_order_if_lat_long,
            GmlSwapCoordinates::Yes => true,
            GmlSwapCoordinates::No => false,
        }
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
}
