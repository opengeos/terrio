// Written to match the behavior of:
//   GDAL v3.13.3:
//     ogr/ogrspatialreference.cpp, ogr/ogrct.cpp
// No code is translated from these sources.

//! Coordinate reference systems and transformations between them.
//!
//! Coordinates follow GDAL's traditional GIS order. East/north geographic axes are
//! normalized to longitude/latitude; west-positive planetary systems retain their
//! declared axis order and directions.
//!
//! ```no_run
//! use terrio::crs::{SpatialRef, Transformer};
//!
//! let nad27 = SpatialRef::parse("EPSG:4267")?;
//! let utm = SpatialRef::parse("+proj=utm +zone=13 +datum=WGS84")?;
//! println!("{} -> {}", nad27.label(), utm.label());
//! let t = Transformer::new(&nad27, &utm)?;
//! let (x, y) = t.transform(-105.5, 39.5)?;
//! let bounds = t.transform_bounds((-106.0, 39.0, -105.0, 40.0))?;
//! println!("{}", utm.to_wkt().unwrap_or_default());
//! # Ok::<(), terrio::Error>(())
//! ```
//!
//! Datum shift grids (NTv2, GeoTIFF) and geoid models are used when they can be found, as GDAL
//! uses them (see [`register_grid`] and the grid directories and network access described in
//! the [CRS documentation](https://opengeos.github.io/terrio/crs/)). Compound CRSs (such as
//! `EPSG:4326+5773`) and geographic 3D CRSs transform heights with [`Transformer::transform_3d`];
//! time-dependent transformations between dynamic CRSs take the coordinate epoch of
//! [`TransformOptions`]:
//!
//! ```no_run
//! use terrio::crs::{SpatialRef, TransformOptions, Transformer};
//!
//! // Ellipsoidal heights (WGS 84) to EGM96 heights.
//! let t = Transformer::new(&SpatialRef::parse("EPSG:4979")?, &SpatialRef::parse("EPSG:4326+5773")?)?;
//! let (lon, lat, h) = t.transform_3d(-100.0, 40.0, 100.0)?;
//! // ITRF2014 coordinates at epoch 2010.0 to GDA2020.
//! let opts = TransformOptions { source_coordinate_epoch: Some(2010.0), ..Default::default() };
//! let t = Transformer::with_options(&SpatialRef::parse("EPSG:7912")?, &SpatialRef::parse("EPSG:7843")?, &opts)?;
//! let (lon, lat, h) = t.transform_3d(135.0, -25.0, 0.0)?;
//! # Ok::<(), terrio::Error>(())
//! ```

//! The implementation is shared with the standalone `terrio-crs` crate.

#[cfg(remote)]
use crate::Error;
use crate::Result;
use serde::Serialize;

pub(crate) use terrio_crs::{epsg_wkt, identify_epsg, is_esri_code, semi_major_axis, wkt_proj};

/// Starts loading the EPSG table in the background, on terrio's pool (see [`initialize`]), for
/// work that will need it once it has read its input.
pub(crate) fn prefetch() {
    initialize();
    terrio_crs::prefetch();
}

/// The bounds of the engine's WKT reader, which are GDAL's and PROJ's: other WKT readers of
/// terrio's take them.
pub(crate) mod wkt1 {
    pub(crate) use terrio_crs::{WKT_MAX_LEN as MAX_LEN, WKT_MAX_LEVELS as MAX_LEVELS};
}

/// Holds the engine's process-wide locks across a fork, for [`crate::par`]: the forking thread
/// takes them before the process is copied and lets them go after, so that the child never starts
/// with one held by a thread it does not have.
#[cfg(all(unix, not(target_family = "wasm")))]
pub(crate) fn hold_for_fork(held: &mut Vec<Box<dyn std::any::Any>>) {
    terrio_crs::hold_for_fork(held);
}

/// A coordinate reference system, known by an EPSG (or ESRI) code, a WKT definition, a PROJ
/// string or a combination of them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct SpatialRef {
    /// The EPSG code, when the CRS has (or was identified as having) one.
    pub epsg: Option<u32>,
    /// The WKT definition.
    pub wkt: Option<String>,
    /// The PROJ string definition.
    pub proj4: Option<String>,
    /// The code of PROJ's ESRI authority (`ESRI:54009`), when the CRS has (or was identified as
    /// having) one rather than an EPSG code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub esri: Option<u32>,
}

impl SpatialRef {
    /// The PROJ string, or else the WKT 1's `EXTENSION["PROJ4", ...]` as terrio reads it (see the
    /// standalone engine's `SpatialRef::proj4_or_extension`).
    #[doc(hidden)]
    pub fn proj4_or_extension(&self) -> Option<String> {
        terrio_crs::SpatialRef::from(self.clone()).proj4_or_extension()
    }
}

impl From<terrio_crs::SpatialRef> for SpatialRef {
    fn from(value: terrio_crs::SpatialRef) -> Self {
        Self { epsg: value.epsg, wkt: value.wkt, proj4: value.proj4, esri: value.esri }
    }
}

impl From<SpatialRef> for terrio_crs::SpatialRef {
    fn from(value: SpatialRef) -> Self {
        Self { epsg: value.epsg, wkt: value.wkt, proj4: value.proj4, esri: value.esri }
    }
}

impl std::fmt::Display for SpatialRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.as_core().fmt(f)
    }
}

/// A CRS described in one value: what the bindings report about it. See [`SpatialRef::summary`].
#[derive(Debug, Clone, PartialEq)]
pub struct CrsSummary {
    /// The EPSG code, when known.
    pub epsg: Option<u32>,
    /// The ESRI code, when known.
    pub esri: Option<u32>,
    /// The authority and code, as [`SpatialRef::authority`] gives them.
    pub authority: Option<(&'static str, u32)>,
    /// The CRS's name. When the name or WKT has an embedded NUL, the name of the CRS rebuilt from
    /// its EPSG code or WKT; if neither rebuild works, the name cut at the NUL.
    pub name: Option<String>,
    /// The WKT definition. When the name or WKT has an embedded NUL, the WKT of the rebuilt CRS; if
    /// neither rebuild works, the file WKT (each name cut at its NUL).
    pub wkt: Option<String>,
    /// The PROJ string; for a WKT definition with a PROJ4 extension, that extension. Cut at a NUL.
    pub proj4: Option<String>,
    /// The PROJJSON, for a known CRS that can be written as one; of the rebuilt CRS when the name or
    /// WKT has an embedded NUL, and `None` if neither rebuild works.
    pub projjson: Option<String>,
    /// Whether the CRS is geographic.
    pub is_geographic: bool,
    /// Whether the CRS (or horizontal component) is projected.
    pub is_projected: bool,
    /// Whether the CRS's stored WKT is WKT 2 (ISO 19162).
    pub is_wkt2: bool,
    /// Horizontal axis unit `(name, factor)` in metres or radians.
    pub horizontal_unit: Option<(String, f64)>,
    /// Horizontal datum or ensemble name from WKT, when present.
    pub datum_name: Option<String>,
    /// Whether the CRS definition carries an explicit bound transformation (`TOWGS84`, `BOUNDCRS`, `ABRIDGEDTRANSFORMATION`).
    pub has_explicit_transform: bool,
    /// Whether nothing is known about the CRS.
    pub is_unknown: bool,
    /// The coordinate-system axes, each text cut at a NUL.
    pub axes: Vec<AxisInfo>,
}

/// Whether `text` parses as a syntactically valid WKT 1 or WKT 2 tree.
pub fn is_valid_wkt(text: &str) -> bool {
    terrio_crs::is_valid_wkt(text)
}

impl SpatialRef {
    fn as_core(&self) -> terrio_crs::SpatialRef {
        self.clone().into()
    }
    /// A CRS from an EPSG code. Fails when the code is not in the EPSG registry terrio carries.
    /// The ESRI codes wbprojection holds as EPSG codes (54008, 54009 and 54030) give those ESRI
    /// CRSs; other ESRI codes are not EPSG codes, as in PROJ.
    pub fn from_epsg(code: u32) -> Result<Self> {
        initialize();
        terrio_crs::SpatialRef::from_epsg(code).map(Into::into).map_err(Into::into)
    }
    /// A CRS from a code of PROJ's ESRI authority, such as 54009 (World Mollweide), with the WKT
    /// GDAL writes for it. Fails when terrio does not know the code or cannot compute its
    /// projection.
    pub fn from_esri(code: u32) -> Result<Self> {
        initialize();
        terrio_crs::SpatialRef::from_esri(code).map(Into::into).map_err(Into::into)
    }
    /// A geographic or projected CRS from the versioned IAU_2015 registry.
    pub fn from_iau(code: u32) -> Result<Self> {
        initialize();
        terrio_crs::SpatialRef::from_iau(code).map(Into::into).map_err(Into::into)
    }
    /// A compound CRS from the EPSG codes of a horizontal and a vertical CRS, as GDAL builds
    /// `EPSG:4326+5773`.
    pub fn compound(horizontal: u32, vertical: u32) -> Result<Self> {
        initialize();
        terrio_crs::SpatialRef::compound(horizontal, vertical).map(Into::into).map_err(Into::into)
    }
    /// A CRS from a PROJ string such as `+proj=utm +zone=33 +datum=WGS84`.
    pub fn from_proj4(proj4: &str) -> Result<Self> {
        initialize();
        terrio_crs::SpatialRef::from_proj4(proj4).map(Into::into).map_err(Into::into)
    }
    /// A CRS from the supported PROJJSON v0.7 subset.
    pub fn from_projjson(text: &str) -> Result<Self> {
        initialize();
        terrio_crs::SpatialRef::from_projjson(text).map(Into::into).map_err(Into::into)
    }

    /// The PROJ string of the CRS as PROJ 9.8.1 writes it, `None` for a CRS PROJ has none for
    /// (see the standalone engine's `SpatialRef::to_proj4`, which lists what it leaves out).
    ///
    /// ```no_run
    /// use terrio::crs::SpatialRef;
    ///
    /// let crs = SpatialRef::from_epsg(2056)?;
    /// match crs.to_proj4() {
    ///     Some(proj) => println!("{proj}"),
    ///     None => println!("no PROJ string"),
    /// }
    /// # Ok::<(), terrio::Error>(())
    /// ```
    pub fn to_proj4(&self) -> Option<String> {
        initialize();
        self.as_core().to_proj4()
    }

    /// The PROJ string GDAL 3.13.3 writes for the CRS (`OSRExportToProj4`): [`Self::to_proj4`]
    /// without `+type=crs`, and for an EPSG or ESRI code's own definition with what GDAL adds, its
    /// `+towgs84` and a compound CRS's geoid model. `None` where [`Self::to_proj4`] is (see the
    /// standalone engine's `SpatialRef::to_proj4_gdal`, which lists where it differs from GDAL).
    ///
    /// ```no_run
    /// use terrio::crs::SpatialRef;
    ///
    /// let gk3 = SpatialRef::from_epsg(31467)?;
    /// assert!(gk3.to_proj4_gdal().is_some_and(|p| p.contains("+towgs84=598.1,73.7,418.2")));
    /// # Ok::<(), terrio::Error>(())
    /// ```
    pub fn to_proj4_gdal(&self) -> Option<String> {
        initialize();
        self.as_core().to_proj4_gdal()
    }

    /// The CRS in WKT 1 without GDAL's `EXTENSION["PROJ4", ...]`, for formats whose readers
    /// ignore it, as PROJ 9.8.1 exports `WKT1_GDAL`; `None` where WKT 1 needs the extension or
    /// PROJ writes no WKT 1 (see the standalone engine's `SpatialRef::to_wkt1_strict`).
    ///
    /// ```no_run
    /// use terrio::crs::SpatialRef;
    ///
    /// let crs = SpatialRef::parse("+proj=longlat +ellps=clrk66 +nadgrids=conus")?;
    /// match crs.to_wkt1_strict() {
    ///     Some(wkt) => std::fs::write("layer.prj", wkt)?,
    ///     None => println!("no WKT 1 without the PROJ4 extension: keep the CRS another way"),
    /// }
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn to_wkt1_strict(&self) -> Option<String> {
        initialize();
        self.as_core().to_wkt1_strict()
    }

    /// The CRS of a GeoTIFF GeoKey directory and its double and ASCII parameters, as GDAL reads
    /// them (see the standalone engine's `geokeys::read`). Fails when they give no CRS terrio
    /// reads.
    ///
    /// ```
    /// use terrio::crs::SpatialRef;
    ///
    /// let crs = SpatialRef::from_geokeys(&[1, 1, 0, 2, 1024, 0, 1, 1, 3072, 0, 1, 32633], &[], b"")?;
    /// assert_eq!(crs.epsg, Some(32633));
    /// # Ok::<(), terrio::Error>(())
    /// ```
    pub fn from_geokeys(directory: &[u16], doubles: &[f64], ascii: &[u8]) -> Result<Self> {
        initialize();
        terrio_crs::SpatialRef::from_geokeys(directory, doubles, ascii).map(Into::into).map_err(Into::into)
    }

    /// The GeoTIFF GeoKeys that define the CRS, as GDAL writes them (see the standalone engine's
    /// `SpatialRef::to_geokeys`), without the raster type (GTRasterTypeGeoKey, 1025, which a
    /// writer adds). Fails for an unknown CRS, and for one that needs an ESRI PE citation and has
    /// no WKT.
    ///
    /// ```
    /// use terrio::crs::SpatialRef;
    ///
    /// let tags = SpatialRef::from_epsg(32633)?.to_geokeys()?.encode()?;
    /// // GeoTIFF 1.0 (no vertical CRS), then GTModelTypeGeoKey 1 and ProjectedCSTypeGeoKey 32633.
    /// assert_eq!(tags.directory, [1, 1, 0, 2, 1024, 0, 1, 1, 3072, 0, 1, 32633]);
    /// assert!(tags.doubles.is_empty() && tags.ascii.is_empty());
    /// # Ok::<(), terrio::Error>(())
    /// ```
    pub fn to_geokeys(&self) -> Result<geokeys::GeoKeyValues> {
        initialize();
        self.as_core().to_geokeys().map_err(Into::into)
    }

    /// The GeoKeys of the CRS without its EPSG code: its projection method and parameters, named
    /// `name` (see the standalone engine's `geokeys::user_defined_keys`).
    pub(crate) fn user_defined_geokeys(&self, name: &str) -> Option<geokeys::GeoKeyValues> {
        initialize();
        geokeys::user_defined_keys(&self.as_core(), name)
    }

    /// The CRS of GeoKeys and the projection method left unread (see `geokeys::read`).
    pub(crate) fn read_geokeys(directory: &[u16], doubles: &[f64], ascii: &[u8]) -> geokeys::GeoKeysCrs {
        initialize();
        geokeys::read(directory, doubles, ascii)
    }

    /// The CRS as PROJJSON v0.7 (see the standalone engine's `SpatialRef::to_projjson`).
    pub fn to_projjson(&self) -> Result<String> {
        initialize();
        self.as_core().to_projjson().map_err(Into::into)
    }

    /// Parses a user-supplied CRS: `EPSG:4326`, `4326`, `urn:ogc:def:crs:EPSG::4326`, an OGC URL,
    /// `OGC:CRS84`, `WGS84`, `ESRI:54009` (or `urn:ogc:def:crs:ESRI::54009`), a WKT definition,
    /// a PROJ string, or the path of a file holding one of these (such as a shapefile's `.prj`).
    pub fn parse(s: &str) -> Result<Self> {
        initialize();
        terrio_crs::SpatialRef::parse(s).map(Into::into).map_err(Into::into)
    }
    /// Parses a CRS definition (literal or regular file) and returns both the parsed CRS and the
    /// effective literal definition text (the file's contents when read from a file).
    #[doc(hidden)]
    pub fn parse_with_definition(s: &str) -> Result<(Self, String)> {
        initialize();
        terrio_crs::SpatialRef::parse_with_definition(s).map(|(crs, def)| (crs.into(), def)).map_err(Into::into)
    }
    /// Parses a literal CRS definition without opening local files named by external metadata.
    pub fn parse_literal(s: &str) -> Result<Self> {
        initialize();
        terrio_crs::SpatialRef::parse_literal(s).map(Into::into).map_err(Into::into)
    }
    /// Identify a CRS from a WKT definition.
    pub fn from_wkt(wkt: &str) -> Self {
        initialize();
        terrio_crs::SpatialRef::from_wkt(wkt).into()
    }
    /// Whether nothing is known about the CRS.
    pub fn is_unknown(&self) -> bool {
        self.as_core().is_unknown()
    }
    /// The authority and code of the CRS: `("EPSG", 4326)`, or `("ESRI", 54009)` for a CRS of
    /// PROJ's ESRI authority; IAU codes use `("IAU_2015", code)`.
    pub fn authority(&self) -> Option<(&'static str, u32)> {
        self.as_core().authority()
    }
    /// The authority code as GDAL writes it: `EPSG:4326` or `ESRI:54009`.
    pub fn authority_code(&self) -> Option<String> {
        self.as_core().authority_code()
    }
    /// The WKT definition, built from the EPSG (or ESRI) code or PROJ string when no WKT is
    /// stored.
    pub fn to_wkt(&self) -> Option<String> {
        self.as_core().to_wkt()
    }
    /// The WKT written to a file or its metadata (a layer's or raster's CRS, a `.prj`, GeoPackage,
    /// GeoParquet, netCDF, VRT, EPT, a LAS WKT record...), whose readers end text at its first
    /// NUL, as GDAL does: [`to_wkt`](Self::to_wkt) with each name cut at a NUL (one a PROJJSON
    /// name gives), as PROJ 9.8.1 gives such a name, so that it reads back as this CRS. A cut
    /// name can change what the CRS is identified as by name, as in PROJ.
    pub(crate) fn to_file_wkt(&self) -> Option<String> {
        self.to_wkt().map(|w| terrio_crs::wkt_for_files(&w).into_owned())
    }
    /// The CRS as PROJJSON, as GDAL (3.12.1, with PROJ 9.7.1) writes it: with `database`, for the
    /// CRS GDAL builds from the CRS's EPSG code (`CRS.from_epsg`), else for the one it reads from
    /// the CRS's WKT (a dataset's CRS, `CRS.from_wkt`). Fails for a CRS this writer does not model.
    /// (`to_projjson` writes terrio's own PROJJSON, for more kinds of CRS, with documented
    /// differences from PROJ's.)
    pub fn to_gdal_projjson(&self, database: bool) -> Result<serde_json::Value> {
        initialize();
        self.as_core().to_gdal_projjson(database).map_err(Into::into)
    }
    /// The CRS's name, such as `WGS 84 / UTM zone 33N`.
    pub fn name(&self) -> Option<String> {
        self.as_core().name()
    }
    /// A short label: `EPSG:4326` (or `ESRI:54009`) when the code is known, otherwise the name.
    pub fn label(&self) -> String {
        self.as_core().label()
    }
    /// The EPSG codes of the horizontal and the vertical CRS of a compound CRS (see the standalone
    /// CRS engine's `compound_parts` method).
    pub(crate) fn compound_parts(&self) -> Option<(u32, u32)> {
        self.as_core().compound_parts()
    }
    /// Whether the enabled engines recognize a geographic (longitude/latitude) CRS.
    /// Unrecognized definitions return `false`, as do projected CRSs.
    pub fn is_geographic(&self) -> bool {
        self.as_core().is_geographic()
    }
    /// One longitude revolution in the geographic CRS's native angular units.
    pub(crate) fn longitude_period(&self) -> Option<f64> {
        self.as_core().longitude_period()
    }
    /// Whether horizontal axes are declared north then east, requiring a GML XY swap.
    pub(crate) fn has_north_east_axis_order(&self) -> bool {
        self.as_core().has_north_east_axis_order()
    }
    /// Whether the CRS has geocentric Cartesian X/Y/Z coordinates.
    pub fn is_geocentric(&self) -> bool {
        self.as_core().is_geocentric()
    }
    /// The order of the first two axes, as PROJ 9.8.1 reads the CRS (see the standalone engine's
    /// `SpatialRef::axis_order`).
    ///
    /// ```
    /// use terrio::crs::{AxisOrder, SpatialRef};
    ///
    /// assert_eq!(SpatialRef::from_epsg(4326)?.axis_order(), AxisOrder::NorthEast);
    /// assert_eq!(SpatialRef::from_epsg(32633)?.axis_order(), AxisOrder::EastNorth);
    /// # Ok::<(), terrio::Error>(())
    /// ```
    pub fn axis_order(&self) -> AxisOrder {
        self.as_core().axis_order()
    }
    /// The axes of this CRS's coordinate system, in authority or definition order (see the
    /// standalone engine's `SpatialRef::axes`).
    ///
    /// ```
    /// use terrio::crs::SpatialRef;
    ///
    /// let axes = SpatialRef::from_epsg(4326)?.axes();
    /// assert_eq!(axes.len(), 2);
    /// assert_eq!(axes[0].abbrev, "Lat");
    /// assert_eq!(axes[1].abbrev, "Lon");
    /// # Ok::<(), terrio::Error>(())
    /// ```
    pub fn axes(&self) -> Vec<AxisInfo> {
        self.as_core().axes()
    }
    /// The coordinate-system axes for a parsed CRS together with its original `definition` string,
    /// preserving longitude-first axis order for `OGC:CRS84` aliases.
    pub fn axes_for_definition(&self, definition: &str) -> Vec<AxisInfo> {
        self.as_core().axes_for_definition(definition)
    }

    /// Describes the CRS in one value. `definition` is the text the CRS was parsed from, if any: it
    /// decides which PROJ string is reported (the extension of a WKT definition) and the axis
    /// order of aliases such as `OGC:CRS84`. A name or WKT with an embedded NUL is rebuilt from
    /// the CRS's EPSG code, else from its WKT, as the R bindings do, so that neither holds a NUL: a
    /// name ends at it, and one outside the WKT's quoted names is dropped.
    pub fn summary(&self, definition: Option<&str>) -> CrsSummary {
        let (mut name, mut wkt) = (self.name(), self.to_wkt());
        // The CRS whose name, WKT and PROJJSON are reported: a rebuilt one for a NUL, none when
        // no rebuild works (then no PROJJSON, which would hold the whole name).
        let mut described = Some(self.clone());
        let has_nul = |t: &Option<String>| t.as_deref().is_some_and(|t| t.contains('\0'));
        if !self.is_unknown() && (has_nul(&name) || has_nul(&wkt)) {
            let info = self.to_crs_info();
            let rebuilt = info
                .epsg
                .and_then(|code| Self::from_epsg(code).ok())
                .or_else(|| info.wkt.as_deref().and_then(|w| Self::parse_literal(w).ok()));
            if let Some(r) = rebuilt {
                (name, wkt) = (r.name(), r.to_wkt());
                described = Some(r);
            } else {
                described = None;
                // Neither rebuild works: the file WKT (`to_file_wkt` cuts each name at its NUL).
                wkt = info.wkt;
            }
            // Whichever CRS is reported, neither its name nor its WKT holds a NUL.
            name = name.map(|n| n.split('\0').next().unwrap_or_default().to_owned());
            wkt = wkt.map(|w| terrio_crs::wkt_for_files(&w).into_owned());
        }
        let mut axes = definition.map_or_else(|| self.axes(), |d| self.axes_for_definition(d));
        // The texts of the axes end at a NUL too.
        for text in axes.iter_mut().flat_map(|a| [&mut a.name, &mut a.abbrev, &mut a.direction, &mut a.unit_name]) {
            text.truncate(text.find('\0').unwrap_or(text.len()));
        }
        let wkt_given = definition.is_some_and(|d| d.contains(['[', '(']) && !d.trim_start().starts_with('+'));
        CrsSummary {
            epsg: self.epsg,
            esri: self.esri,
            authority: self.authority(),
            name,
            wkt,
            // A PROJ string ends at a NUL too, so that no value of the summary holds one.
            proj4: (if wkt_given { self.proj4_or_extension() } else { self.proj4.clone() })
                .map(|p| p.split('\0').next().unwrap_or_default().to_owned()),
            projjson: if self.is_unknown() { None } else { described.as_ref().and_then(|d| d.to_projjson().ok()) },
            is_geographic: self.is_geographic(),
            is_projected: self.as_core().is_projected(),
            is_wkt2: self.as_core().is_wkt2(),
            horizontal_unit: self
                .as_core()
                .horizontal_unit()
                .map(|(name, factor)| (name.split('\0').next().unwrap_or_default().to_owned(), factor)),
            datum_name: self.as_core().datum_name().map(|n| n.split('\0').next().unwrap_or_default().to_owned()),
            has_explicit_transform: self.as_core().has_explicit_transform(),
            is_unknown: self.is_unknown(),
            axes,
        }
    }

    /// The parameters of the CRS's conversion, as its PROJ string has them, with PROJ's defaults
    /// (see the standalone engine's `SpatialRef::projection_params`). `None` for a CRS terrio
    /// can't read, or reads only through wbprojection's WKT parser.
    ///
    /// ```
    /// use terrio::crs::SpatialRef;
    ///
    /// let p = SpatialRef::from_epsg(2056)?.projection_params().unwrap();
    /// assert_eq!((p.method.as_str(), p.x_0, p.y_0), ("somerc", 2600000.0, 1200000.0));
    /// # Ok::<(), terrio::Error>(())
    /// ```
    pub fn projection_params(&self) -> Option<ProjParams> {
        self.as_core().projection_params()
    }
    /// The celestial body the CRS is on, as PROJ 9.8.1 names it (`Earth`, `Mars`; see the
    /// standalone engine's `SpatialRef::body`).
    pub fn body(&self) -> Option<&'static str> {
        self.as_core().body()
    }
    /// Whether the CRS is on the Earth.
    pub fn is_earth(&self) -> bool {
        self.as_core().is_earth()
    }
    /// Whether coordinates have a height that transformations change: a compound CRS (with a
    /// vertical CRS), a geographic 3D or a geocentric CRS.
    pub fn has_height(&self) -> bool {
        self.as_core().has_height()
    }
    /// The unit and direction of the CRS's gravity-related height (or depth) axis: that of a
    /// vertical CRS, or of a compound CRS's vertical CRS, as PROJ 9.9.0 reads
    /// `proj_crs_get_sub_crs(crs, 1)` (see the standalone engine's `SpatialRef::vertical_axis`).
    ///
    /// `None` for a CRS without a vertical CRS (2D CRSs, and geographic 3D or geocentric CRSs
    /// whose heights are ellipsoidal rather than gravity-related).
    ///
    /// ```
    /// use terrio::crs::SpatialRef;
    ///
    /// let axis = SpatialRef::parse("EPSG:4326+6360")?.vertical_axis().unwrap();
    /// assert_eq!((axis.epsg, axis.down), (Some(6360), false));
    /// assert!((axis.to_meter - 1200.0 / 3937.0).abs() < 1e-15);
    /// assert!(SpatialRef::from_epsg(5715)?.vertical_axis().unwrap().down);
    /// assert_eq!(SpatialRef::from_epsg(4979)?.vertical_axis(), None);
    /// # Ok::<(), terrio::Error>(())
    /// ```
    pub fn vertical_axis(&self) -> Option<VerticalAxis> {
        initialize();
        self.as_core().vertical_axis()
    }
    /// Whether this is a rotated-pole grid (PROJ's `+proj=ob_tran`, CF's
    /// `rotated_latitude_longitude`): its coordinates are in degrees but are not longitudes and
    /// latitudes, so it is not geographic.
    pub fn is_rotated_pole(&self) -> bool {
        self.as_core().is_rotated_pole()
    }
    /// The WKT of the geographic CRS this CRS is based on (its own when geographic): from the
    /// EPSG table for an EPSG CRS, else the `GEOGCS` node of its WKT 1. `None` when neither is
    /// known.
    pub(crate) fn geographic_wkt(&self) -> Option<String> {
        self.as_core().geographic_wkt()
    }
    /// Metres per unit of the CRS's coordinates, as GDAL reckons them for tile matrix sets: the
    /// linear unit of a projected CRS, the length of a degree on the semi-major axis of a
    /// geographic one (1 when unknown).
    pub(crate) fn metres_per_unit(&self) -> f64 {
        self.as_core().metres_per_unit()
    }
    /// Whether coordinates are in degrees: a geographic CRS or a rotated-pole grid.
    pub(crate) fn is_angular(&self) -> bool {
        self.as_core().is_angular()
    }
    /// See the standalone CRS engine's `rotated_pole_parameters` method.
    pub(crate) fn rotated_pole_parameters(&self) -> Option<([f64; 3], f64, f64)> {
        self.as_core().rotated_pole_parameters()
    }
    /// Whether these definitions describe the same CRS.
    pub fn same_as(&self, other: &Self) -> bool {
        self.as_core().same_as(&other.as_core())
    }
    /// Whether these definitions are semantically equivalent (GDAL 3.12.1 `OSRIsSameEx`),
    /// optionally ignoring axis order.
    pub fn is_same(&self, other: &Self, ignore_axis_order: bool) -> bool {
        self.as_core().is_same(&other.as_core(), ignore_axis_order)
    }
    /// Whether two literal CRS definition strings are semantically equivalent (GDAL 3.12.1
    /// `OSRIsSameEx`), optionally ignoring axis order.
    pub fn is_same_definitions(a: &str, b: &str, ignore_axis_order: bool) -> Result<bool> {
        terrio_crs::SpatialRef::is_same_definitions(a, b, ignore_axis_order).map_err(Into::into)
    }
    /// The ESRI authority only when retained parameters agree with its registry definition.
    pub(crate) fn trusted_esri(&self) -> Option<u32> {
        self.as_core().trusted_esri()
    }
    pub(crate) fn with_esri(self) -> Self {
        let core: terrio_crs::SpatialRef = self.into();
        core.with_esri().into()
    }
    #[cfg(feature = "crs-fallback")]
    pub(crate) fn to_wbp(&self) -> Result<wbprojection::Crs> {
        self.as_core().to_wbp().map_err(Into::into)
    }
    pub(crate) fn from_raster_crs(c: &crate::raster::CrsInfo) -> Self {
        // A raster's WKT is a file's text, or terrio's (`to_crs_info`, without a NUL): it ends
        // at its first NUL, as GDAL reads it, and one the NUL cuts inside a name or a node is no
        // CRS (`file_wkt`).
        let wkt = raster_crs_wkt(c).as_deref().and_then(file_wkt);
        let mut s = Self { epsg: c.epsg, wkt, proj4: c.proj4.clone(), esri: None };
        // An operation is no CRS, whatever is stored beside it.
        if s.proj4.as_deref().is_some_and(terrio_crs::is_proj_operation)
            || s.wkt.as_deref().is_some_and(terrio_crs::has_operation_extension)
        {
            return s.with_esri();
        }
        // A WKT with a PROJ4 extension is identified only as a code it converts as (the extension
        // wins over a loose match of its nodes), as `terrio_crs::SpatialRef::from_wkt` does.
        if s.epsg.is_none()
            && s.proj4.is_none()
            && let Some(w) = s.wkt.as_deref().filter(|w| terrio_crs::has_proj4_extension(w))
        {
            return terrio_crs::SpatialRef::from_wkt(w).into();
        }
        // A WKT made from a PROJ string is not identified: it can describe less than the PROJ
        // string (the registry's loose matches took a Robinson on another meridian for ESRI's).
        if s.epsg.is_none()
            && s.proj4.is_none()
            && let Some(w) = &s.wkt
        {
            s.epsg = identify_epsg(w);
        }
        if s.proj4.is_none() {
            return s.with_esri();
        }
        // Nor is it identified as an ESRI CRS, but a pseudo-EPSG ESRI code is not kept as EPSG's.
        s.epsg = s.epsg.filter(|c| !is_esri_code(*c));
        s
    }

    /// The CRS as the raster model stores it. Its WKT is the one terrio writes to every file and
    /// its metadata (raster, layer, `.prj`, GeoPackage, GeoParquet, netCDF, VRT, EPT, LAS...): a
    /// name with a NUL (from a PROJJSON name) is cut there, as PROJ 9.8.1 gives such a name, so
    /// that it reads back as this CRS. A cut name can change what the CRS is identified as by
    /// name, as in PROJ.
    pub fn to_crs_info(&self) -> crate::raster::CrsInfo {
        let wkt = self.to_file_wkt();
        crate::raster::CrsInfo { epsg: self.epsg, wkt, proj4: self.proj4.clone() }
    }

    /// The CRS a vector layer declares. Its WKT is read up to its first NUL, as GDAL reads a
    /// file's text (a `.prj`, a GeoPackage's definition): a WKT with a NUL inside a name, which
    /// GDAL refuses, gives no CRS (no WKT, so none is written back); a definition only padded with
    /// NULs is the text before them. WKT terrio wrote, by [`SpatialRef::apply_to_layer`] or to
    /// any file, has no NUL (a name with one, from a PROJJSON name, is cut there, as PROJ 9.8.1
    /// gives the name), so it reads back as the CRS. A raster's CRS is read so too.
    pub fn from_layer(layer: &crate::vector::Layer) -> Self {
        let wkt = layer.crs_wkt().and_then(file_wkt);
        let mut s = Self { epsg: layer.crs_epsg(), wkt, ..Default::default() };
        if s.epsg.is_none()
            && let Some(w) = &s.wkt
        {
            s.epsg = identify_epsg(w);
        }
        s.with_esri()
    }

    /// Sets a vector layer's CRS to this one. Its WKT is the one terrio writes to every file
    /// (see [`SpatialRef::to_crs_info`]): a name with a NUL (from a PROJJSON name) is cut there,
    /// as PROJ 9.8.1 gives the name, so that [`SpatialRef::from_layer`] and a file written from
    /// the layer read back as this CRS.
    pub fn apply_to_layer(&self, layer: &mut crate::vector::Layer) {
        layer.set_crs_epsg(self.epsg);
        layer.set_crs_wkt(self.to_file_wkt());
    }
}

/// A CRS definition read from a file, as GDAL reads it: up to its first NUL (a C string). A WKT
/// that the NUL cuts inside a quoted name or a node (an open quote or bracket left, which GDAL
/// refuses with "missing , or ]") is no CRS, so that it isn't written back as that text either.
/// Only the syntax decides: a definition padded with NULs is kept as the text before them,
/// whatever terrio reads of it (a `DERIVEDPROJCRS`, a PROJ string).
fn file_wkt(text: &str) -> Option<String> {
    let cut = terrio_crs::until_nul(text);
    if cut.len() < text.len() && cut_inside_wkt(cut) {
        return None;
    }
    Some(cut.to_string())
}

/// Whether WKT text ends inside a quoted string or a node: an open quote, or more `[`/`(` than
/// `]`/`)` outside quotes. A doubled quote inside a string is a quote of it.
fn cut_inside_wkt(text: &str) -> bool {
    let (mut quoted, mut depth) = (false, 0i64);
    for c in text.chars() {
        match c {
            '"' => quoted = !quoted,
            '[' | '(' if !quoted => depth += 1,
            ']' | ')' if !quoted => depth -= 1,
            _ => {}
        }
    }
    quoted || depth > 0
}

/// Text for a terminal or a text report: a NUL (in a name a PROJJSON gives) written `\u0000`, as
/// JSON escapes it, rather than sent as it is.
#[doc(hidden)]
pub fn escape_nul(text: &str) -> std::borrow::Cow<'_, str> {
    if text.contains('\0') { text.replace('\0', "\\u0000").into() } else { text.into() }
}

/// The WKT of a raster CRS, as stored; the registry's when it is that of its EPSG code up to its
/// first NUL (a tag padded with NULs is still the registry's WKT).
pub(crate) fn raster_crs_wkt(c: &crate::raster::CrsInfo) -> Option<String> {
    let wkt = c.wkt.as_deref()?;
    let registry = c.epsg.and_then(|code| crate::raster::CrsInfo::from_epsg(code).wkt);
    Some(registry.filter(|r| r == terrio_crs::until_nul(wkt)).unwrap_or_else(|| wkt.to_string()))
}

/// Options of a [`Transformer`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TransformOptions {
    /// The coordinate epoch of the source coordinates, as a decimal year (`2010.5`), for a
    /// dynamic source CRS (GDAL's `-s_coord_epoch`).
    pub source_coordinate_epoch: Option<f64>,
    /// The coordinate epoch of the target coordinates, for a dynamic target CRS (GDAL's
    /// `-t_coord_epoch`).
    pub target_coordinate_epoch: Option<f64>,
    /// Allow approximate datum operations. `None` uses GDAL's default (yes).
    pub allow_ballpark: Option<bool>,
    /// Require the best operation assuming all grids were available (GDAL's ONLY_BEST).
    pub only_best: bool,
    /// Take the heights of 2D CRSs as ellipsoidal heights, so that datum transformations change
    /// them, as GDAL does after `PromoteTo3D` on both CRSs. Off by default, as in GDAL.
    pub promote_to_3d: bool,
}

impl From<&TransformOptions> for terrio_crs::TransformOptions {
    fn from(value: &TransformOptions) -> Self {
        Self {
            source_coordinate_epoch: value.source_coordinate_epoch,
            target_coordinate_epoch: value.target_coordinate_epoch,
            allow_ballpark: value.allow_ballpark,
            only_best: value.only_best,
            promote_to_3d: value.promote_to_3d,
        }
    }
}
impl From<terrio_crs::TransformOptions> for TransformOptions {
    fn from(value: terrio_crs::TransformOptions) -> Self {
        Self {
            source_coordinate_epoch: value.source_coordinate_epoch,
            target_coordinate_epoch: value.target_coordinate_epoch,
            allow_ballpark: value.allow_ballpark,
            only_best: value.only_best,
            promote_to_3d: value.promote_to_3d,
        }
    }
}
impl TransformOptions {
    /// Validates option values, rejecting non-finite coordinate epochs.
    pub fn validate(&self) -> Result<()> {
        terrio_crs::TransformOptions::from(self).validate().map_err(Into::into)
    }
    /// Parse dedicated coordinate-operation options, rejecting unknown keys.
    pub fn from_strict_options<K: AsRef<str>, V: AsRef<str>>(items: &[(K, V)]) -> Result<Self> {
        terrio_crs::TransformOptions::from_strict_options(items).map(Into::into).map_err(Into::into)
    }
    /// Parse GDAL coordinate-operation options, ignoring unrelated keys.
    pub fn from_options<K: AsRef<str>, V: AsRef<str>>(items: &[(K, V)]) -> Result<Self> {
        terrio_crs::TransformOptions::from_options(items).map(Into::into).map_err(Into::into)
    }
}

/// GeoTIFF GeoKeys, the standalone engine's module (its `read`, `GeoKeyValues` and `GeoKeyTags`):
/// see [`SpatialRef::from_geokeys`] and [`SpatialRef::to_geokeys`].
pub use terrio_crs::geokeys;
pub use terrio_crs::{AUTHORITIES, CrsEntry, CrsKind, CrsQuery, EPSG_VERSION, check_authorities};
/// The order of a CRS's first two axes, the vertical axis of a vertical or compound CRS, and the
/// parameters of its conversion: see [`SpatialRef::axis_order`], [`SpatialRef::vertical_axis`]
/// and [`SpatialRef::projection_params`].
pub use terrio_crs::{AxisInfo, AxisOrder, ProjParams, VerticalAxis};
pub use terrio_crs::{CoordinateOperation, GridUse};

/// Recognized boolean PROJ parameters, normalized by the shared CRS parser.
pub fn proj_boolean_parameters(definition: &str) -> Result<Vec<(String, bool)>> {
    terrio_crs::proj_boolean_parameters(definition).map_err(Into::into)
}

/// The CRSs of the registries terrio carries (EPSG [`EPSG_VERSION`], ESRI and IAU_2015) that a
/// query selects, for searchable CRS pickers, as GDAL's `OSRGetCRSInfoListFromDatabase` describes
/// them: name, kind, deprecation, area of use, projection method and celestial body. Needs no
/// network and no PROJ installation; [`SpatialRef::parse`] resolves each one's
/// [`CrsEntry::authority_code`] (see the standalone engine's `list_crs`).
///
/// ```
/// use terrio::crs::{CrsKind, CrsQuery, list_crs};
///
/// let query = CrsQuery { kinds: vec![CrsKind::Projected], text: Some("Albers".into()), ..Default::default() };
/// assert!(list_crs(&query).iter().any(|e| e.authority_code() == "EPSG:3577"));
/// ```
pub fn list_crs(query: &CrsQuery) -> Vec<CrsEntry> {
    initialize();
    terrio_crs::list_crs(query)
}

/// Looks up a single registry CRS by authority (`EPSG`, `ESRI`, `IAU_2015`, whatever its case)
/// and code, including deprecated CRSs, without scanning or building entries for the rest of
/// the catalog (see [`terrio_crs::lookup_crs`]).
pub fn lookup_crs(authority: &str, code: u32) -> Option<CrsEntry> {
    initialize();
    terrio_crs::lookup_crs(authority, code)
}

/// A coordinate transformer backed by the shared standalone engine.
pub struct Transformer {
    inner: terrio_crs::Transformer,
    geocentric: bool,
    promote_to_3d: bool,
}
impl Transformer {
    /// Create a transformer with default coordinate-operation options.
    pub fn new(src: &SpatialRef, dst: &SpatialRef) -> Result<Self> {
        Self::with_options(src, dst, &TransformOptions::default())
    }
    /// Create a transformer with coordinate epochs and operation-selection policy.
    pub fn with_options(src: &SpatialRef, dst: &SpatialRef, opts: &TransformOptions) -> Result<Self> {
        initialize();
        let geocentric = src.is_geocentric() || dst.is_geocentric();
        terrio_crs::Transformer::with_options(&src.as_core(), &dst.as_core(), &opts.into())
            .map(|t| Self { inner: t.with_warning_handler(crate::warnings::warn), geocentric, promote_to_3d: opts.promote_to_3d })
            .map_err(Into::into)
    }
    /// This transformer, as GDAL's warper runs its reverse transformation (see
    /// [`terrio_crs::Transformer::with_reverse_degree_division`]).
    pub(crate) fn with_reverse_degree_division(self) -> Self {
        Self { inner: self.inner.with_reverse_degree_division(), geocentric: self.geocentric, promote_to_3d: self.promote_to_3d }
    }
    /// Transform an x/y coordinate pair.
    pub fn transform(&self, x: f64, y: f64) -> Result<(f64, f64)> {
        self.inner.transform(x, y).map_err(Into::into)
    }
    /// Transform an x/y coordinate pair, returning `Ok(None)` when the point is outside the
    /// projection domain (`terrio_crs::Error::Crs`) while propagating strict policy errors
    /// (`ONLY_BEST=YES`, `ALLOW_BALLPARK=NO`) and I/O errors.
    pub fn transform_domain(&self, x: f64, y: f64) -> Result<Option<(f64, f64)>> {
        match self.inner.transform(x, y) {
            Ok(p) => Ok(Some(p)),
            Err(terrio_crs::Error::Crs(_)) => Ok(None),
            Err(err) => Err(err.into()),
        }
    }
    /// Transform an x/y/z coordinate, returning `Ok(None)` when the point is outside the
    /// projection domain (`terrio_crs::Error::Crs`) while propagating strict policy errors
    /// (`ONLY_BEST=YES`, `ALLOW_BALLPARK=NO`) and I/O errors.
    pub fn transform_3d_domain(&self, x: f64, y: f64, z: f64) -> Result<Option<(f64, f64, f64)>> {
        match self.inner.transform_3d(x, y, z) {
            Ok(p) => Ok(Some(p)),
            Err(terrio_crs::Error::Crs(_)) => Ok(None),
            Err(err) => Err(err.into()),
        }
    }
    /// Transform points in place, stopping at the first that fails (see
    /// [`terrio_crs::Transformer::transform_slice`]).
    pub fn transform_slice(&self, xy: &mut [(f64, f64)]) -> Result<()> {
        self.inner.transform_slice(xy).map_err(Into::into)
    }
    /// Transform points in place, setting those that fail to `(NaN, NaN)` as PROJ's
    /// `proj_trans_generic` marks them, and return how many there were (see
    /// [`terrio_crs::Transformer::transform_slice_or_nan`]).
    pub fn transform_slice_or_nan(&self, xy: &mut [(f64, f64)]) -> Result<usize> {
        self.inner.transform_slice_or_nan(xy).map_err(Into::into)
    }
    /// The transformer of the other direction, with the same options, the coordinate epochs
    /// swapped and Terrio's warning sink (see [`terrio_crs::Transformer::inverse`]).
    pub fn inverse(&self) -> Result<Self> {
        self.inner.inverse().map(|inner| Self { inner, geocentric: self.geocentric, promote_to_3d: self.promote_to_3d }).map_err(Into::into)
    }
    /// Transform an x/y/z coordinate.
    pub fn transform_3d(&self, x: f64, y: f64, z: f64) -> Result<(f64, f64, f64)> {
        self.inner.transform_3d(x, y, z).map_err(Into::into)
    }
    /// Transform a coordinate with its observation epoch.
    pub fn transform_4d(&self, x: f64, y: f64, z: f64, t: f64) -> Result<(f64, f64, f64)> {
        self.inner.transform_4d(x, y, z, t).map_err(Into::into)
    }
    pub(crate) fn transform_geometry_unchecked(&self, geometry: &crate::Geometry) -> Result<crate::Geometry> {
        let mut out = geometry.clone();
        crate::vector::map_coords(&mut out, &mut |c| {
            if self.geocentric || self.promote_to_3d {
                let keep_z = self.geocentric || c.z.is_some();
                let (x, y, z) = self.transform_3d(c.x, c.y, c.z.unwrap_or(0.0))?;
                c.x = x;
                c.y = y;
                if keep_z {
                    c.z = Some(z);
                }
            } else if let Some(z) = c.z {
                let (x, y, z) = self.transform_3d(c.x, c.y, z)?;
                c.x = x;
                c.y = y;
                c.z = Some(z);
            } else {
                let (x, y) = self.transform(c.x, c.y)?;
                c.x = x;
                c.y = y;
            }
            Ok(())
        })?;
        Ok(out)
    }
    /// Transforms every coordinate (including circular-arc control points) of `geometry`,
    /// returning the transformed geometry.
    ///
    /// Preserves curve types, measures, and 2D/3D dimensionality (geocentric endpoints retain
    /// output Z; `promote_to_3d` transforms heights while keeping 2D geometries 2D). Emits any
    /// new transformation warnings and enforces strict coordinate-operation policy.
    pub fn transform_geometry(&self, geometry: &crate::Geometry) -> Result<crate::Geometry> {
        let before = self.inner.diagnostic_snapshot();
        let out = match self.transform_geometry_unchecked(geometry) {
            Ok(out) => out,
            Err(err) => {
                self.inner.restore_diagnostics_on_error(before);
                return Err(err);
            }
        };
        // Every coordinate call above propagates `ONLY_BEST=YES` / `ALLOW_BALLPARK=NO` directly;
        // avoid `check_policy()` here so a concurrent failing call on a shared `Transformer`
        // cannot spuriously fail this call via shared diagnostic bits.
        self.flush_warnings();
        Ok(out)
    }
    /// The coordinate operation [`Transformer::transform_3d`] uses for a point (see the
    /// standalone engine's `Transformer::operation_at`); `None` when it needs none.
    pub fn operation_at(&self, x: f64, y: f64, z: f64) -> Result<Option<CoordinateOperation>> {
        self.inner.operation_at(x, y, z).map_err(Into::into)
    }
    /// The grids [`Transformer::transform`] needs at a point when every grid is present, missing
    /// ones included, with where to download them (see [`terrio_crs::Transformer::best_operation_grids_at`]).
    /// Grid discovery inspects candidate routes without recording transformation diagnostics.
    pub fn best_operation_grids_at(&self, x: f64, y: f64, z: f64) -> Result<Vec<GridUse>> {
        self.inner.best_operation_grids_at(x, y, z).map_err(Into::into)
    }
    /// The grids [`Transformer::transform_3d`] needs at a point when every grid is present,
    /// including geoid models and horizontal routes through a geoid model's CRS (see
    /// [`terrio_crs::Transformer::best_operation_grids_3d_at`]).
    pub fn best_operation_grids_3d_at(&self, x: f64, y: f64, z: f64) -> Result<Vec<GridUse>> {
        self.inner.best_operation_grids_3d_at(x, y, z).map_err(Into::into)
    }
    /// Transform a bounding box, densifying its edges.
    pub fn transform_bounds(&self, bounds: (f64, f64, f64, f64)) -> Result<(f64, f64, f64, f64)> {
        self.inner.transform_bounds(bounds).map_err(Into::into)
    }
    /// Transform bounds with `densify` interior points per edge, including interior poles.
    pub fn transform_bounds_densified(&self, bounds: (f64, f64, f64, f64), densify: usize) -> Result<(f64, f64, f64, f64)> {
        self.inner.transform_bounds_densified(bounds, densify).map_err(Into::into)
    }
    /// Transform a bounding box while propagating strict operation errors at its edge samples.
    pub(crate) fn transform_bounds_domain(&self, bounds: (f64, f64, f64, f64), densify: usize) -> Result<Option<(f64, f64, f64, f64)>> {
        match self.inner.transform_bounds_densified_checked(bounds, densify) {
            Ok(bounds) => Ok(Some(bounds)),
            Err(terrio_crs::Error::Crs(_)) => Ok(None),
            Err(err) => Err(err.into()),
        }
    }

    /// Emit new diagnostics on this thread through Terrio's warning sink.
    pub fn flush_warnings(&self) {
        self.inner.flush_warnings();
    }
    /// Snapshot currently recorded diagnostic bits before a compound operation.
    pub(crate) fn diagnostic_snapshot(&self) -> u8 {
        self.inner.diagnostic_snapshot()
    }
    /// Restore diagnostic bits to `before` when a compound operation aborts with an error.
    pub(crate) fn restore_diagnostics_on_error(&self, before: u8) {
        self.inner.restore_diagnostics_on_error(before);
    }
    /// Suppress warnings on a one-shot transformer that is being dropped after an error.
    pub(crate) fn suppress_warnings_on_drop(&self) {
        self.inner.suppress_warnings_on_drop();
    }
    /// Whether the datum transformation may change between samples of a sparse lattice.
    pub(crate) fn position_dependent_datum_operation(&self) -> bool {
        self.inner.position_dependent_datum_operation()
    }

    /// Check strict coordinate-operation failures recorded by workers.
    pub fn check_policy(&self) -> Result<()> {
        self.inner.check_policy().map_err(Into::into)
    }
}

/// Register a grid in the shared engine, including WebAssembly callers.
pub fn register_grid(name: &str, bytes: Vec<u8>) {
    initialize();
    terrio_crs::register_grid(name, bytes);
}
/// The directories grids are looked up in when no search paths are set
/// ([`set_grid_search_paths`]), in search order (`TERRIO_GRID_DIR`, `PROJ_DATA`, `PROJ_LIB`,
/// PROJ's user directory and terrio's download cache; empty in WebAssembly).
pub fn default_grid_search_paths() -> Vec<std::path::PathBuf> {
    initialize();
    terrio_crs::default_grid_search_paths()
}
/// Override the shared engine's grid search paths. While they are set, grids named by a path in
/// a CRS definition (`+nadgrids=/data/a.gsb`) are treated as missing; see
/// [`terrio_crs::set_grid_search_paths`].
pub fn set_grid_search_paths(paths: Option<Vec<std::path::PathBuf>>) {
    initialize();
    terrio_crs::set_grid_search_paths(paths);
}
/// Confine grid names to the effective search directories, preserving host defaults.
/// See [`terrio_crs::confine_grid_search_paths`].
pub fn confine_grid_search_paths() {
    initialize();
    terrio_crs::confine_grid_search_paths();
}
/// Override shared grid network access.
pub fn set_network_enabled(enabled: Option<bool>) {
    initialize();
    terrio_crs::set_network_enabled(enabled);
}
/// Reset decoded grids in the shared engine.
pub fn reset_grid_cache() {
    initialize();
    terrio_crs::reset_grid_cache();
}

/// Makes the engine terrio's, once, before it is used: it reads terrio's configuration (options
/// scoped to the calling thread, then the environment: `TERRIO_NETWORK`, `PROJ_NETWORK` and the
/// CDN endpoint), runs its background work on terrio's pool, and registers terrio's fork handlers
/// before it first takes a process-wide lock, which those handlers hold across a fork (see
/// [`crate::par`]). Every entry point of this module that reaches the engine's locks or its
/// background work calls it first.
fn initialize() {
    static HOST: std::sync::Once = std::sync::Once::new();
    HOST.call_once(|| {
        terrio_crs::set_host(terrio_crs::Host {
            config: crate::config::get,
            #[cfg(not(target_family = "wasm"))]
            spawn: |job| crate::par::spawn(job),
            #[cfg(target_family = "wasm")]
            spawn: |job| job(),
            before_lock: crate::par::fork_safe,
        });
    });
    // Every unit-test entry point uses the same no-grid reference context. Do this
    // before constructing transformers, rather than changing shared state in
    // individual tests that may run alongside another transformation.
    #[cfg(test)]
    {
        static TEST_INIT: std::sync::Once = std::sync::Once::new();
        TEST_INIT.call_once(|| {
            terrio_crs::set_grid_search_paths(Some(Vec::new()));
            terrio_crs::set_network_enabled(Some(false));
        });
    }
    #[cfg(remote)]
    {
        static INIT: std::sync::Once = std::sync::Once::new();
        INIT.call_once(|| terrio_crs::network::set_default_grid_transport(std::sync::Arc::new(GridTransport)));
    }
}

#[cfg(remote)]
struct GridTransport;
#[cfg(remote)]
fn transport_error(error: Error) -> std::io::Error {
    // The HTTP layer currently exposes status errors as text. Match its terminal status,
    // not arbitrary text in a URL or a non-HTTP error. The local-server regression below
    // pins both open/download paths until HTTP errors carry a structured status.
    let kind = if matches!(&error, Error::Http(message) if message.ends_with(": status 404")) {
        std::io::ErrorKind::NotFound
    } else {
        std::io::ErrorKind::Other
    };
    std::io::Error::new(kind, error)
}
#[cfg(remote)]
impl terrio_crs::network::GridTransport for GridTransport {
    fn open(&self, url: &str) -> std::io::Result<Box<dyn terrio_crs::network::GridStream>> {
        crate::http::RangeReader::open(&crate::http::Remote::Url(url.to_string()))
            .map(|r| Box::new(r) as Box<dyn terrio_crs::network::GridStream>)
            .map_err(transport_error)
    }
    fn download(&self, url: &str, path: &std::path::Path) -> std::io::Result<()> {
        // Refuse a grid larger than the engine accepts before any of its body is written.
        let check = |_: &[u8], len: u64| {
            if len > terrio_crs::network::MAX_GRID_DOWNLOAD_BYTES {
                return Err(Error::Http(format!("grid is larger than {} bytes", terrio_crs::network::MAX_GRID_DOWNLOAD_BYTES)));
            }
            Ok(())
        };
        crate::http::download_checked(&crate::http::Remote::Url(url.to_string()), path, &check).map_err(transport_error)
    }
}

#[cfg(all(test, remote))]
mod transport_tests {
    use super::*;
    use std::io::{Read, Write};
    use terrio_crs::network::GridTransport as _;

    #[test]
    fn grid_transport_preserves_missing_http_status() {
        for (status, expected) in [(404, std::io::ErrorKind::NotFound), (403, std::io::ErrorKind::Other)] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}/grid.tif", listener.local_addr().unwrap());
            let server = std::thread::spawn(move || {
                for _ in 0..2 {
                    let (mut stream, _) = listener.accept().unwrap();
                    let mut request = [0; 4096];
                    let _ = stream.read(&mut request).unwrap();
                    write!(stream, "HTTP/1.1 {status} Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
                }
            });
            let error = GridTransport.open(&url).err().unwrap();
            assert_eq!(error.kind(), expected);
            let temporary = tempfile::tempdir().unwrap();
            let error = GridTransport.download(&url, &temporary.path().join("grid.tif")).unwrap_err();
            assert_eq!(error.kind(), expected);
            server.join().unwrap();
        }
        assert_eq!(transport_error(Error::Http("http://host/status 404: status 403".into())).kind(), std::io::ErrorKind::Other);
        assert_eq!(transport_error(Error::Crs("status 404".into())).kind(), std::io::ErrorKind::Other);
    }
}

#[cfg(all(test, unix, not(target_family = "wasm")))]
mod fork_tests {
    /// The engine's process-wide locks (the grids' settings, registered grids, files read, failed
    /// fetches, availability and grid sets, and the grid transport's) are held across a fork as
    /// terrio's own are: a child forked while another thread holds all of them does not start with
    /// one held, and resets, registers and configures grids. In a process of its own
    /// (`par::alone`), so that no other test delays the fork (another test holding the fork's
    /// locks would) until the locks are free anyway.
    #[test]
    fn a_child_never_starts_with_the_engines_locks_held() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::Duration;
        crate::par::alone(60, || {
            super::initialize();
            let holding = Arc::new(AtomicBool::new(false));
            let h = holding.clone();
            let holder = std::thread::spawn(move || {
                let mut held = Vec::new();
                terrio_crs::hold_for_fork(&mut held);
                h.store(true, Ordering::Release);
                std::thread::sleep(Duration::from_millis(300));
                drop(held);
            });
            while !holding.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(1));
            }
            let exit = crate::par::in_child(10, || {
                super::reset_grid_cache();
                super::register_grid("in_child.gtx", Vec::new());
                super::set_network_enabled(Some(false));
                #[cfg(remote)]
                terrio_crs::network::set_default_grid_transport(Arc::new(super::GridTransport));
                true
            });
            holder.join().is_ok() && exit == Some(0)
        });
    }
}

#[cfg(test)]
mod nul_tests {
    /// A raster's WKT ends at its first NUL, as GDAL reads a file's text (a C string): one
    /// padded with NULs is identified as without them (EPSG:32631, as GDAL 3.10.3 identifies
    /// this ESRI WKT).
    #[test]
    fn a_raster_wkt_padded_with_nuls_is_identified() {
        let wkt = "PROJCS[\"WGS_1984_UTM_Zone_31N\",GEOGCS[\"GCS_WGS_1984\",DATUM[\"D_WGS_1984\",SPHEROID[\"WGS_1984\",6378137.0,298.257223563]],PRIMEM[\"Greenwich\",0.0],UNIT[\"Degree\",0.0174532925199433]],PROJECTION[\"Transverse_Mercator\"],PARAMETER[\"False_Easting\",500000.0],PARAMETER[\"False_Northing\",0.0],PARAMETER[\"Central_Meridian\",3.0],PARAMETER[\"Scale_Factor\",0.9996],PARAMETER[\"Latitude_Of_Origin\",0.0],UNIT[\"Meter\",1.0]]\0\0";
        let info = crate::raster::CrsInfo { epsg: None, wkt: Some(wkt.to_string()), proj4: None };
        assert_eq!(super::SpatialRef::from_raster_crs(&info).epsg, Some(32631));
    }

    /// Every text of a CRS summary ends at its first NUL, the unit's name too.
    #[test]
    fn a_summary_cuts_the_unit_name_at_a_nul() {
        let wkt = "PROJCS[\"p\",GEOGCS[\"g\",DATUM[\"WGS_1984\",SPHEROID[\"WGS 84\",6378137,298.257223563]],PRIMEM[\"Greenwich\",0],UNIT[\"degree\",0.0174532925199433]],PROJECTION[\"Transverse_Mercator\"],PARAMETER[\"central_meridian\",3],UNIT[\"my\0unit\",2]]";
        let crs = super::SpatialRef { wkt: Some(wkt.into()), ..Default::default() };
        let unit = crs.summary(None).horizontal_unit.unwrap();
        assert_eq!((unit.0.as_str(), unit.1), ("my", 2.0));
    }

    /// A CRS read from PROJJSON with a NUL in its name (PROJ 9.8.1's PROJJSON of Mollweide, from
    /// terrio-crs's `wkt1_proj_reads` data) stores it in its WKT; its raster CRS (`to_crs_info`)
    /// has the name cut at the NUL, as PROJ 9.8.1 gives the name, so it reads back as the CRS.
    #[test]
    fn a_crs_with_a_nul_in_its_name_round_trips_through_a_raster() {
        let data: serde_json::Value = serde_json::from_str(include_str!("../../terrio-crs/tests/data/wkt1_proj_reads.json")).unwrap();
        let crs = super::SpatialRef::from_projjson(data["mollweide_projjson"]["projjson"].as_str().unwrap()).unwrap();
        assert!(crs.wkt.as_deref().is_some_and(|w| w.contains('\0')));
        let info = crs.to_crs_info();
        assert!(info.wkt.as_deref().is_some_and(|w| !w.contains('\0') && w.contains("\"Moll\"")), "{info:?}");
        let back = super::SpatialRef::from_raster_crs(&info);
        assert_eq!(back.to_proj4(), crs.to_proj4());
        let wgs84 = super::SpatialRef::from_epsg(4326).unwrap();
        assert!(super::Transformer::new(&back, &wgs84).is_ok());
    }

    /// A CRS's geographic CRS, taken from its stored WKT with a NUL in a name, reads as a whole
    /// geographic CRS (as warp's poles and the GRIB writer take it): its name is cut at the NUL, as
    /// PROJ 9.8.1 gives such a name.
    #[test]
    fn the_geographic_crs_of_a_stored_wkt_with_a_nul_in_a_name_reads() {
        use super::{SpatialRef, Transformer};
        let wkt = "PROJCS[\"WGS_1984_UTM_Zone_31N\",GEOGCS[\"GCS_WGS_1984\",DATUM[\"D_WGS_1984\",SPHEROID[\"WGS_1984\",6378137.0,298.257223563]],PRIMEM[\"Greenwich\",0.0],UNIT[\"Degree\",0.0174532925199433]],PROJECTION[\"Transverse_Mercator\"],PARAMETER[\"False_Easting\",500000.0],PARAMETER[\"False_Northing\",0.0],PARAMETER[\"Central_Meridian\",3.0],PARAMETER[\"Scale_Factor\",0.9996],PARAMETER[\"Latitude_Of_Origin\",0.0],UNIT[\"Meter\",1.0]]".replace("GCS_WGS_1984", "GCS_WGS\0_1984");
        let crs = SpatialRef { wkt: Some(wkt), ..Default::default() };
        let geographic = crs.geographic_wkt().unwrap();
        assert!(!geographic.contains('\0') && geographic.starts_with("GEOGCS[\"GCS_WGS\","), "{geographic}");
        let geographic = SpatialRef::from_wkt(&geographic);
        assert!(geographic.is_geographic());
        let (x, y) = Transformer::new(&geographic, &crs).unwrap().transform(3.0, 45.0).unwrap();
        assert!((x - 500_000.0).abs() < 1e-6 && y > 4_900_000.0, "{x} {y}");
    }

    /// A definition padded with NULs is the text before them, whatever terrio reads of it (a
    /// WKT 2 `DERIVEDPROJCRS`, a PROJ string); one the NUL cuts inside a name is no CRS.
    #[test]
    fn a_padded_definition_is_kept_and_one_cut_inside_a_name_is_dropped() {
        let derived = "DERIVEDPROJCRS[\"d\",BASEPROJCRS[\"b\",BASEGEOGCRS[\"g\",DATUM[\"x\",ELLIPSOID[\"e\",6378137,298.257223563]]],CONVERSION[\"c\",METHOD[\"m\"]]],DERIVINGCONVERSION[\"dc\",METHOD[\"m\"]],CS[Cartesian,2],AXIS[\"x\",east],AXIS[\"y\",north],LENGTHUNIT[\"metre\",1]]";
        assert_eq!(super::file_wkt(&format!("{derived}\0\0")).as_deref(), Some(derived));
        assert_eq!(super::file_wkt("+proj=utm +zone=31 +datum=WGS84\0").as_deref(), Some("+proj=utm +zone=31 +datum=WGS84"));
        assert_eq!(
            super::file_wkt(
                "PROJCS[\"WGS_1984_UTM\0_Zone_31N\",GEOGCS[\"GCS_WGS_1984\",DATUM[\"D_WGS_1984\",SPHEROID[\"WGS_1984\",6378137.0,298.257223563]],PRIMEM[\"Greenwich\",0.0],UNIT[\"Degree\",0.0174532925199433]],PROJECTION[\"Transverse_Mercator\"],PARAMETER[\"False_Easting\",500000.0],PARAMETER[\"False_Northing\",0.0],PARAMETER[\"Central_Meridian\",3.0],PARAMETER[\"Scale_Factor\",0.9996],PARAMETER[\"Latitude_Of_Origin\",0.0],UNIT[\"Meter\",1.0]]"
            ),
            None
        );
        assert_eq!(super::file_wkt("A[\"a\"\"b\0c\"]"), None);
        let mut layer = crate::vector::Layer::new("p");
        layer.set_crs_wkt(Some(format!("{derived}\0\0")));
        assert_eq!(super::SpatialRef::from_layer(&layer).wkt.as_deref(), Some(derived));
    }
}

#[cfg(test)]
mod summary_tests {
    use super::SpatialRef;

    #[test]
    fn summary_of_authority_crs_reports_codes_axes_and_projjson() {
        let crs = SpatialRef::from_epsg(4326).unwrap();
        let s = crs.summary(Some("EPSG:4326"));
        assert_eq!((s.epsg, s.esri, s.authority), (Some(4326), None, Some(("EPSG", 4326))));
        // An authority code keeps no PROJ string, as `crs_info` reported before.
        assert_eq!(s.proj4, None);
        assert_eq!(s.name.as_deref(), Some("WGS 84"));
        assert!(s.wkt.is_some() && s.projjson.is_some());
        assert!(s.is_geographic && !s.is_unknown);
        assert_eq!(s.axes, crs.axes_for_definition("EPSG:4326"));
        assert_eq!(crs.summary(None).axes, crs.axes());
    }

    #[test]
    fn summary_of_unknown_crs_is_empty() {
        let s = SpatialRef::default().summary(None);
        assert!(s.is_unknown && s.name.is_none() && s.wkt.is_none() && s.projjson.is_none());
        assert_eq!((s.epsg, s.esri, s.authority), (None, None, None));
    }

    #[test]
    fn summary_of_wkt_with_embedded_nul_is_truncated() {
        let data: serde_json::Value = serde_json::from_str(include_str!("../../terrio-crs/tests/data/wkt1_proj_reads.json")).unwrap();
        let crs = SpatialRef::from_projjson(data["mollweide_projjson"]["projjson"].as_str().unwrap()).unwrap();
        assert!(crs.to_wkt().is_some_and(|w| w.contains('\0')));
        let s = crs.summary(None);
        assert_eq!(s.name.as_deref(), Some("Moll"));
        let wkt = s.wkt.unwrap();
        assert!(!wkt.contains('\0'));
        assert!(wkt.starts_with(r#"PROJCRS["Moll",BASEGEOGCRS["unknown",DATUM["World Geodetic System 1984""#), "{wkt}");
        assert!(wkt.contains(r#"METHOD["Mollweide"]"#), "{wkt}");
    }

    #[test]
    fn summary_without_a_rebuild_still_ends_at_the_nul() {
        // No EPSG code, and the WKT before the NUL doesn't parse, so neither rebuild works.
        let crs = SpatialRef { wkt: Some("not wkt\0tail".into()), ..SpatialRef::default() };
        let s = crs.summary(None);
        assert!(!s.is_unknown, "the CRS should keep its WKT");
        assert!(s.name.as_deref().is_none_or(|n| !n.contains('\0')), "{:?}", s.name);
        assert!(s.wkt.as_deref().is_none_or(|w| !w.contains('\0')), "{:?}", s.wkt);
        assert_eq!(s.projjson, None, "a PROJJSON would hold the whole name");
        // A NUL inside a quoted name cuts the name, not the WKT.
        let crs = SpatialRef { wkt: Some("NOT_A_CRS[\"Moll\0weide\",1]".into()), ..SpatialRef::default() };
        assert_eq!(crs.summary(None).wkt.as_deref(), Some(r#"NOT_A_CRS["Moll",1]"#));
    }

    #[test]
    fn summary_opens_no_file_named_by_the_stored_wkt() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("other.prj");
        std::fs::write(&path, "EPSG:32633").unwrap();
        let path = path.to_str().unwrap();
        assert_eq!(SpatialRef::parse(path).unwrap().epsg, Some(32633), "a path `parse` reads");
        let crs = SpatialRef { wkt: Some(format!("{path}\0")), ..SpatialRef::default() };
        let s = crs.summary(None);
        assert_eq!((s.wkt.as_deref(), s.projjson), (Some(path), None));
    }

    #[test]
    fn summary_of_wkt_with_proj4_extension_keeps_extension() {
        let wkt = r#"GEOGCS["unknown",DATUM["unknown",SPHEROID["clrk80ign",6378249.2,293.466021293627]],PRIMEM["Paris",2.33722917],UNIT["degree",0.0174532925199433],EXTENSION["PROJ4","+proj=longlat +ellps=clrk80ign +pm=2d20'14.025""E +no_defs +type=crs"]]"#;
        let crs = SpatialRef::parse(wkt).unwrap();
        let s = crs.summary(Some(wkt));
        assert_eq!(s.proj4, crs.proj4_or_extension());
        assert!(s.proj4.is_some_and(|p| p.contains("+pm=")));
    }

    #[test]
    fn summary_axes_end_at_a_nul_in_their_names() {
        let mut json: serde_json::Value = serde_json::from_str(&SpatialRef::from_epsg(4326).unwrap().to_projjson().unwrap()).unwrap();
        json.as_object_mut().unwrap().remove("id");
        json["name"] = "custom".into();
        let axis = &mut json["coordinate_system"]["axis"][0];
        (axis["name"], axis["abbreviation"]) = ("Geodetic\0 latitude".into(), "La\0t".into());
        let text = json.to_string();
        let crs = SpatialRef::from_projjson(&text).unwrap();
        for definition in [None, Some(text.as_str())] {
            let axes = crs.summary(definition).axes;
            assert_eq!((axes.len(), axes[0].name.as_str(), axes[0].abbrev.as_str()), (2, "Geodetic", "La"));
        }
    }

    #[test]
    fn summary_of_proj4_with_embedded_nul_ends_at_it() {
        let crs = SpatialRef { epsg: None, wkt: None, proj4: Some("+proj=longlat +datum=WGS84\0 +no_defs".into()), esri: None };
        assert_eq!(crs.summary(None).proj4.as_deref(), Some("+proj=longlat +datum=WGS84"));
    }
}

#[cfg(test)]
mod vertical_axis_tests {
    use super::{AxisOrder, SpatialRef, VerticalAxis};

    const FT_US: f64 = 0.30480060960121924;
    const FT: f64 = 0.3048;

    fn assert_vertical_axis(crs: &SpatialRef, want_epsg: Option<u32>, want_to_meter: f64, want_down: bool, label: &str) {
        let VerticalAxis { epsg, to_meter, down, .. } = crs.vertical_axis().unwrap_or_else(|| panic!("{label}: missing vertical axis"));
        assert_eq!(epsg, want_epsg, "{label}: epsg");
        assert!((to_meter - want_to_meter).abs() <= 1e-12 * want_to_meter, "{label}: to_meter {to_meter} vs {want_to_meter}");
        assert_eq!(down, want_down, "{label}: down");
    }

    #[test]
    fn vertical_and_compound_codes_expose_vertical_axis() {
        let cases = [
            ("EPSG:7405", Some(5701), 1.0, false),
            ("EPSG:4326+6360", Some(6360), FT_US, false),
            ("EPSG:2263+6358", Some(6358), FT_US, true),
            ("EPSG:8228", Some(8228), FT, false),
            ("EPSG:5715", Some(5715), 1.0, true),
            ("EPSG:5773", Some(5773), 1.0, false),
        ];
        for (spec, epsg, to_meter, down) in cases {
            let crs = SpatialRef::parse(spec).unwrap();
            assert_vertical_axis(&crs, epsg, to_meter, down, spec);
        }
        let compound = SpatialRef::compound(4326, 6360).unwrap();
        assert_vertical_axis(&compound, Some(6360), FT_US, false, "SpatialRef::compound(4326, 6360)");
    }

    #[test]
    fn non_vertical_and_ellipsoidal_crss_have_no_vertical_axis() {
        for spec in ["EPSG:4326", "EPSG:32631", "EPSG:4979", "EPSG:4978"] {
            let crs = SpatialRef::parse(spec).unwrap();
            assert_eq!(crs.vertical_axis(), None, "{spec}");
        }
        assert_eq!(SpatialRef::default().vertical_axis(), None);
        assert!(SpatialRef::from_epsg(4979).unwrap().has_height());
        assert!(SpatialRef::from_epsg(4978).unwrap().has_height());
    }

    #[test]
    fn proj_string_beside_vertical_wkt_keeps_proj_precedence() {
        let crs = SpatialRef {
            epsg: None,
            wkt: Some(r#"VERT_CS["custom depth",VERT_DATUM["d",2005],UNIT["foot",0.3048],AXIS["Depth",DOWN]]"#.into()),
            proj4: Some("+proj=longlat +datum=WGS84 +geoidgrids=egm96_15.gtx +vunits=us-ft +type=crs".into()),
            esri: None,
        };
        assert_vertical_axis(&crs, None, FT_US, false, "proj4 beside vertical WKT");
        assert_eq!(crs.axis_order(), AxisOrder::EastNorth);
        assert_eq!(crs.body(), Some("Earth"));

        let mut coded = SpatialRef::from_epsg(5715).unwrap();
        coded.proj4 = Some("+proj=longlat +datum=WGS84".into());
        assert_eq!(coded.vertical_axis(), None);
        assert_eq!(coded.axis_order(), AxisOrder::EastNorth);
        assert_eq!(coded.body(), Some("Earth"));
    }

    #[test]
    fn raster_and_vector_layer_crs_round_trips_preserve_vertical_axis() {
        let compound = SpatialRef::parse("EPSG:2263+6358").unwrap();
        let raster_back = SpatialRef::from_raster_crs(&compound.to_crs_info());
        assert_vertical_axis(&raster_back, Some(6358), FT_US, true, "raster CRS round-trip");

        let mut layer = crate::vector::Layer::new("elevations");
        compound.apply_to_layer(&mut layer);
        let layer_back = SpatialRef::from_layer(&layer);
        assert_vertical_axis(&layer_back, Some(6358), FT_US, true, "vector layer CRS round-trip");

        let projjson_back = SpatialRef::from_projjson(&compound.to_projjson().unwrap()).unwrap();
        assert_vertical_axis(&projjson_back, Some(6358), FT_US, true, "PROJJSON round-trip");
    }

    #[test]
    fn transform_domain_propagates_strict_policy_refusals() {
        use super::{TransformOptions, Transformer};

        // Projection-domain failure yields Ok(None).
        let merc = Transformer::new(&SpatialRef::from_epsg(4326).unwrap(), &SpatialRef::from_epsg(3857).unwrap()).unwrap();
        assert_eq!(merc.transform_domain(0.0, 95.0).unwrap(), None);
        assert_eq!(merc.transform_3d_domain(0.0, 95.0, 10.0).unwrap(), None);

        // Per-point vertical ballpark refusal propagates as Err (outside NAVD88 coverage).
        let no_ballpark = TransformOptions { allow_ballpark: Some(false), ..Default::default() };
        let navd88 = SpatialRef::parse("EPSG:4326+5703").unwrap();
        let wgs84_3d = SpatialRef::from_epsg(4979).unwrap();
        let v_no_ballpark = Transformer::with_options(&navd88, &wgs84_3d, &no_ballpark).unwrap();
        let err = v_no_ballpark.transform_3d_domain(0.0, 0.0, 100.0).unwrap_err().to_string();
        assert!(err.contains("ALLOW_BALLPARK"), "unexpected error: {err}");

        // Per-point vertical ONLY_BEST refusal propagates as Err (outside NAVD88 coverage).
        let only_best = TransformOptions { only_best: true, ..Default::default() };
        let v_only_best = Transformer::with_options(&navd88, &wgs84_3d, &only_best).unwrap();
        let err = v_only_best.transform_3d_domain(0.0, 0.0, 100.0).unwrap_err().to_string();
        assert!(err.contains("ONLY_BEST"), "unexpected error: {err}");
    }
}
