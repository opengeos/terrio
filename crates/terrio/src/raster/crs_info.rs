// SPDX-FileCopyrightText: Copyright (c) 2024 Whitebox Geospatial Inc.
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//
// Adapted from wbraster 0.2.1 src/crs_info.rs.

//! Lightweight spatial reference representation attached to [`super::Raster`].

#[cfg(feature = "crs-fallback")]
use wbprojection::EpsgIdentifyPolicy;

/// A spatial / coordinate reference system description.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CrsInfo {
    /// EPSG numeric authority code, if known (e.g. 4326 for WGS-84 geographic).
    pub epsg: Option<u32>,
    /// OGC Well-Known Text representation of the CRS.
    pub wkt: Option<String>,
    /// The projection string in PROJ4/PROJ format, if available.
    pub proj4: Option<String>,
}

impl CrsInfo {
    /// Create an empty `CrsInfo`.
    pub fn new() -> Self {
        Self::default()
    }

    /// Create from an EPSG code alone, with the WKT of terrio's EPSG registry, which GDAL 3.13 writes
    /// for the code. A code the registry does not know has no WKT. `proj4` is not set.
    pub fn from_epsg(code: u32) -> Self {
        Self { epsg: Some(code), wkt: crate::crs::SpatialRef::from_epsg(code).ok().and_then(|s| s.wkt), proj4: None }
    }

    /// Create from a WKT string.
    pub fn from_wkt(wkt: impl Into<String>) -> Self {
        Self::identified(wkt.into(), false)
    }

    /// Create from a WKT string with explicit identification policy, for the match by parameters
    /// of a WKT that declares no EPSG code: `Lenient` as [`from_wkt`](Self::from_wkt), `Strict` as
    /// [`from_wkt_strict`](Self::from_wkt_strict).
    #[cfg(feature = "crs-fallback")]
    #[cfg_attr(docsrs, doc(cfg(feature = "crs-fallback")))]
    pub fn from_wkt_with_policy(wkt: impl Into<String>, policy: EpsgIdentifyPolicy) -> Self {
        Self::identified(wkt.into(), policy == EpsgIdentifyPolicy::Strict)
    }

    /// Create from WKT with strict identification: the EPSG code the WKT declares for itself when
    /// its content is that CRS. For a WKT without any EPSG identifier, wbprojection's match by
    /// parameters with the `crs-fallback` feature, unless several codes share it; none without the
    /// feature.
    pub fn from_wkt_strict(wkt: impl Into<String>) -> Self {
        Self::identified(wkt.into(), true)
    }

    fn identified(wkt: String, strict: bool) -> Self {
        Self { epsg: crate::crs_fallback::wkt_epsg(&wkt, strict), wkt: Some(wkt), ..Default::default() }
    }

    /// Create from a PROJ4/PROJ string.
    pub fn from_proj4(proj4: impl Into<String>) -> Self {
        let proj4 = proj4.into();
        let epsg = crate::crs_fallback::proj4_epsg(&proj4);
        Self { epsg, wkt: epsg.and_then(|code| Self::from_epsg(code).wkt), proj4: Some(proj4) }
    }

    /// Returns `true` if no CRS information is stored.
    pub fn is_unknown(&self) -> bool {
        self.epsg.is_none() && self.wkt.is_none() && self.proj4.is_none()
    }
}

#[cfg(test)]
mod tests {
    use super::CrsInfo;

    #[test]
    fn from_epsg_populates_wkt_when_available() {
        let crs = CrsInfo::from_epsg(4326);
        assert_eq!(crs.epsg, Some(4326));
        assert!(crs.wkt.as_deref().is_some_and(|w| !w.is_empty()));
    }

    /// A PROJ operation is no CRS, though wbprojection reads one step of it as one.
    #[test]
    fn from_proj4_gives_an_operation_no_code() {
        let utm = "+proj=utm +zone=32 +datum=WGS84 +units=m +no_defs";
        #[cfg(feature = "crs-fallback")]
        assert_eq!(CrsInfo::from_proj4(utm).epsg, Some(32632));
        for operation in [format!("+proj=pipeline +step {utm} +step +proj=axisswap +order=2,1"), format!("{utm} +inv")] {
            let crs = CrsInfo::from_proj4(operation.as_str());
            assert_eq!((crs.epsg, crs.wkt), (None, None), "{operation}");
        }
    }

    /// wbprojection reads the code of a WKT whose content terrio-crs cannot read (no datum).
    #[cfg(feature = "crs-fallback")]
    #[test]
    fn from_wkt_infers_epsg_when_authority_present() {
        let wkt = "GEOGCS[\"WGS 84\",AUTHORITY[\"EPSG\",\"4326\"]]";
        let crs = CrsInfo::from_wkt(wkt);
        assert_eq!(crs.epsg, Some(4326));
        assert_eq!(crs.wkt.as_deref(), Some(wkt));
    }

    #[test]
    fn from_wkt_lenient_infers_legacy_epsg_without_authority() {
        let wkt = "PROJCS[\"NAD83_CSRS_UTM_zone_17N\",GEOGCS[\"GCS_NAD83(CSRS)\",DATUM[\"D_North_American_1983_CSRS\",SPHEROID[\"GRS_1980\",6378137,298.257222101]],PRIMEM[\"Greenwich\",0],UNIT[\"Degree\",0.017453292519943295]],PROJECTION[\"Transverse_Mercator\"],PARAMETER[\"latitude_of_origin\",0],PARAMETER[\"central_meridian\",-81],PARAMETER[\"scale_factor\",0.9996],PARAMETER[\"false_easting\",500000],PARAMETER[\"false_northing\",0],UNIT[\"Meter\",1]]";
        let crs = CrsInfo::from_wkt(wkt);
        assert_eq!(crs.epsg, Some(2958));
    }

    /// Without the CRS fallback, a WKT is identified by terrio's EPSG registry: strictly, only when
    /// it declares its code.
    #[cfg(not(feature = "crs-fallback"))]
    #[test]
    fn from_wkt_identifies_registry_wkt_and_strict_needs_a_declared_code() {
        let wkt = crate::crs::SpatialRef::from_epsg(32611).unwrap().wkt.unwrap();
        assert_eq!(CrsInfo::from_wkt(wkt.as_str()).epsg, Some(32611));
        assert_eq!(CrsInfo::from_wkt_strict(wkt.as_str()).epsg, Some(32611));
        assert_eq!(CrsInfo::from_epsg(32611).wkt.as_deref(), Some(wkt.as_str()));
    }

    #[test]
    fn from_wkt_strict_rejects_ambiguous_legacy_epsg_without_authority() {
        let wkt = "PROJCS[\"NAD83_CSRS_UTM_zone_17N\",GEOGCS[\"GCS_NAD83(CSRS)\",DATUM[\"D_North_American_1983_CSRS\",SPHEROID[\"GRS_1980\",6378137,298.257222101]],PRIMEM[\"Greenwich\",0],UNIT[\"Degree\",0.017453292519943295]],PROJECTION[\"Transverse_Mercator\"],PARAMETER[\"latitude_of_origin\",0],PARAMETER[\"central_meridian\",-81],PARAMETER[\"scale_factor\",0.9996],PARAMETER[\"false_easting\",500000],PARAMETER[\"false_northing\",0],UNIT[\"Meter\",1]]";
        let crs = CrsInfo::from_wkt_strict(wkt);
        assert_eq!(crs.epsg, None);
    }
}
