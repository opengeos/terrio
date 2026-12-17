// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! The CRS questions terrio answers with wbprojection when it is built with the `crs-fallback`
//! feature (the default), and with terrio-crs's EPSG registry alone without it. Builds without the
//! feature write no GDAL-style WKT generated from a CRS's parameters (the stored WKT instead) and
//! no CF grid-mapping parameters in netCDF files but a rotated pole's (other CRSs only as WKT,
//! `crs_wkt` and `spatial_ref`, beside `long_name`); they identify no EPSG code loosely from WKT or PROJ strings the registry does
//! not match, and compute no projection only wbprojection implements.

use crate::crs::SpatialRef;

/// The WKT the raster model stores for an EPSG code (`CrsInfo::from_epsg`): wbprojection's
/// generated WKT, or the registry's definition without the feature. `None` for a code neither knows.
pub(crate) fn model_epsg_wkt(code: u32) -> Option<String> {
    #[cfg(feature = "crs-fallback")]
    return wbprojection::to_ogc_wkt(code).ok();
    #[cfg(not(feature = "crs-fallback"))]
    return SpatialRef::from_epsg(code).ok().and_then(|s| s.wkt);
}

/// Whether an EPSG code is a CRS terrio can describe (see [`model_epsg_wkt`]).
pub(crate) fn knows_epsg(code: u32) -> bool {
    model_epsg_wkt(code).is_some()
}

/// The EPSG code of a WKT, identified loosely (by its parameters when it declares none). Strict
/// identification: with `crs-fallback`, wbprojection's, which rejects a match several codes
/// share; without it, only the code the WKT declares, so a WKT that declares none has no code.
pub(crate) fn wkt_epsg(wkt: &str, strict: bool) -> Option<u32> {
    #[cfg(feature = "crs-fallback")]
    {
        let policy = if strict { wbprojection::EpsgIdentifyPolicy::Strict } else { wbprojection::EpsgIdentifyPolicy::Lenient };
        wbprojection::identify_epsg_from_wkt_with_policy(wkt, policy)
    }
    // Strictly, only the code a WKT declares for itself (`terrio_crs::declared_epsg`: the root's
    // `AUTHORITY` or `ID`, spaced or holding a `URI`), and only when its content is that CRS: no
    // match of a WKT without one, nor of one whose content is another CRS.
    #[cfg(not(feature = "crs-fallback"))]
    {
        let code = terrio_crs::identify_epsg(wkt);
        if strict { code.filter(|c| terrio_crs::declared_epsg(wkt) == Some(*c)) } else { code }
    }
}

/// The EPSG code a layer's WKT is written with when it has none of its own (see
/// `drivers::vector::trusted_epsg`): wbprojection's registry match, or terrio-crs's. A compound
/// CRS without a code of its own gives its horizontal CRS's, as wbprojection matches it.
pub(crate) fn registry_epsg(wkt: &str) -> Option<u32> {
    #[cfg(feature = "crs-fallback")]
    return wbprojection::epsg::epsg_from_wkt(wkt);
    #[cfg(not(feature = "crs-fallback"))]
    return terrio_crs::identify_epsg(wkt).or_else(|| compound_horizontal(wkt).and_then(terrio_crs::identify_epsg));
}

/// The horizontal CRS node of a compound CRS's WKT (`COMPD_CS`, `COMPOUNDCRS`): its first
/// projected or geographic CRS, brackets in quoted names left out of the nesting.
#[cfg(not(feature = "crs-fallback"))]
fn compound_horizontal(wkt: &str) -> Option<&str> {
    let upper = wkt.trim_start().to_ascii_uppercase();
    if !(upper.starts_with("COMPD_CS[") || upper.starts_with("COMPOUNDCRS[")) {
        return None;
    }
    let start = ["PROJCS[", "GEOGCS[", "PROJCRS[", "GEOGCRS[", "GEODCRS["].iter().filter_map(|k| wkt.to_ascii_uppercase().find(k)).min()?;
    let (mut depth, mut quoted) = (0usize, false);
    for (i, c) in wkt[start..].char_indices() {
        match c {
            '"' => quoted = !quoted,
            '[' if !quoted => depth += 1,
            ']' if !quoted => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(&wkt[start..start + i + 1]);
                }
            }
            _ => {}
        }
    }
    None
}

/// The EPSG code of a PROJ string.
pub(crate) fn proj4_epsg(proj4: &str) -> Option<u32> {
    #[cfg(feature = "crs-fallback")]
    return wbprojection::from_proj_string(proj4).ok().and_then(|crs| wbprojection::identify_epsg_from_crs(&crs));
    #[cfg(not(feature = "crs-fallback"))]
    return SpatialRef::from_proj4(proj4).ok().and_then(|s| s.epsg);
}

/// The name of an EPSG CRS (a vertical one included).
pub(crate) fn epsg_name(code: u32) -> Option<String> {
    #[cfg(feature = "crs-fallback")]
    return wbprojection::epsg::epsg_info(code).map(|i| i.name.to_string());
    #[cfg(not(feature = "crs-fallback"))]
    return SpatialRef::from_epsg(code).ok().and_then(|s| s.name());
}

/// Whether the registered CRS of `code` is of the kind a WKT names: projected for `projected`,
/// geographic for `geographic`, any but geocentric and vertical CRSs when it names neither.
pub(crate) fn registered_kind_matches(code: u32, projected: bool, geographic: bool) -> bool {
    #[cfg(feature = "crs-fallback")]
    {
        let registered = SpatialRef::from_epsg(code).ok().and_then(|r| r.to_wbp().ok());
        registered.is_some_and(|r| {
            let kind = &r.projection.params().kind;
            let geocentric = matches!(kind, wbprojection::ProjectionKind::Geocentric | wbprojection::ProjectionKind::Vertical);
            !geocentric && ((projected && !r.is_geographic()) || (geographic && r.is_geographic()) || (!projected && !geographic))
        })
    }
    #[cfg(not(feature = "crs-fallback"))]
    {
        // By the root node of the registry's WKT, a compound CRS's by its horizontal CRS's, as
        // wbprojection takes a compound CRS for its horizontal one.
        let Some(wkt) = SpatialRef::from_epsg(code).ok().and_then(|s| s.wkt) else { return false };
        let wkt = compound_horizontal(&wkt).unwrap_or(&wkt);
        let head = wkt.split('[').next().unwrap_or_default().trim().to_ascii_uppercase();
        let is_projected = head.starts_with("PROJ");
        let is_geographic = head.starts_with("GEOG");
        let other = head.starts_with("GEOC") || head.starts_with("GEOD") || head.starts_with("VERT");
        !other && ((projected && is_projected) || (geographic && is_geographic) || (!projected && !geographic))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_codes_are_described() {
        assert!(knows_epsg(4326) && knows_epsg(32611) && !knows_epsg(1));
        assert_eq!(epsg_name(5703).as_deref(), Some("NAVD88 height"));
        assert!(registered_kind_matches(32611, true, false));
        assert!(registered_kind_matches(4326, false, true));
        assert!(!registered_kind_matches(32611, false, true));
        assert!(!registered_kind_matches(4978, false, false));
        // A compound CRS is of its horizontal CRS's kind: EPSG:7405 (British National Grid + ODN
        // height) projected, EPSG:5498 (NAD83 + NAVD88 height) geographic.
        assert!(registered_kind_matches(7405, true, false) && !registered_kind_matches(7405, false, true));
        assert!(registered_kind_matches(5498, false, true) && !registered_kind_matches(5498, true, false));
    }

    /// Without the CRS fallback, WKT is identified by terrio's EPSG registry; PROJ strings are
    /// kept as they are, as terrio-crs keeps them; a compound CRS without a code of its own is
    /// written with its horizontal CRS's.
    #[cfg(not(feature = "crs-fallback"))]
    #[test]
    fn the_registry_identifies_wkt_alone() {
        let wkt = model_epsg_wkt(32611).unwrap();
        assert_eq!(wkt_epsg(&wkt, false), Some(32611));
        assert_eq!(wkt_epsg(&wkt, true), Some(32611));
        assert_eq!(registry_epsg(&wkt), Some(32611));
        assert_eq!(proj4_epsg("+proj=utm +zone=11 +datum=WGS84 +units=m +no_defs"), None);
        let vertical = SpatialRef::from_epsg(5703).unwrap().to_wkt().unwrap();
        let compound = format!("COMPD_CS[\"WGS 84 / UTM zone 11N + NAVD88 height\",{wkt},{vertical}]");
        assert_eq!(registry_epsg(&compound), Some(32611));
    }

    /// Strict identification takes the code a WKT declares, however its identifier is spelled,
    /// when the content is that CRS; never a code the content alone matches.
    #[cfg(not(feature = "crs-fallback"))]
    #[test]
    fn strict_identification_needs_the_declared_code_of_the_content() {
        let wkt = model_epsg_wkt(32611).unwrap();
        let bare = wkt.strip_suffix(",AUTHORITY[\"EPSG\",\"32611\"]]").map(|w| format!("{w}]")).unwrap();
        assert_eq!(wkt_epsg(&bare, false), Some(32611));
        assert_eq!(wkt_epsg(&bare, true), None);
        let spaced = format!("{}, AUTHORITY[\"EPSG\", \"32611\"]]", bare.strip_suffix(']').unwrap());
        assert_eq!(wkt_epsg(&spaced, true), Some(32611));
        // The content is UTM zone 11N, the declared code WGS 84.
        let other = format!("{},AUTHORITY[\"EPSG\",\"4326\"]]", bare.strip_suffix(']').unwrap());
        assert_eq!(wkt_epsg(&other, true), None);
        let uri = concat!(
            r#"GEOGCRS["WGS 84",DATUM["World Geodetic System 1984",ELLIPSOID["WGS 84",6378137,298.257223563,"#,
            r#"LENGTHUNIT["metre",1]]],PRIMEM["Greenwich",0,ANGLEUNIT["degree",0.0174532925199433]],CS[ellipsoidal,2],"#,
            r#"AXIS["geodetic latitude (Lat)",north,ORDER[1],ANGLEUNIT["degree",0.0174532925199433]],"#,
            r#"AXIS["geodetic longitude (Lon)",east,ORDER[2],ANGLEUNIT["degree",0.0174532925199433]],"#,
            r#"ID["EPSG",4326,URI["urn:ogc:def:crs:EPSG::4326"]],REMARK["a remark"]]"#
        );
        assert_eq!(wkt_epsg(uri, true), Some(4326));
    }
}
