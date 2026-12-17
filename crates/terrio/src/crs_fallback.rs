// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! The CRS questions terrio answers with wbprojection when it is built with the `crs-fallback`
//! feature (the default), and with terrio-crs's EPSG registry alone without it. Builds without the
//! feature lose information only for CRSs the registry cannot describe: GDAL-style WKT generated
//! from a CRS's parameters, CF grid mappings of netCDF files, and EPSG codes identified loosely
//! from WKT or PROJ strings that the registry does not match.

use crate::crs::SpatialRef;

/// The WKT the raster model stores for an EPSG code (`CrsInfo::from_epsg`): wbprojection's
/// generated WKT, or the registry's definition without the feature. `None` for a code neither knows.
pub(crate) fn epsg_wkt(code: u32) -> Option<String> {
    #[cfg(feature = "crs-fallback")]
    return wbprojection::to_ogc_wkt(code).ok();
    #[cfg(not(feature = "crs-fallback"))]
    return SpatialRef::from_epsg(code).ok().and_then(|s| s.wkt);
}

/// Whether an EPSG code is a CRS terrio can describe (see [`epsg_wkt`]).
pub(crate) fn knows_epsg(code: u32) -> bool {
    epsg_wkt(code).is_some()
}

/// The EPSG code of a WKT, identified loosely (by its parameters when it declares none). Strict
/// identification rejects a WKT without an authority that matches several codes.
pub(crate) fn wkt_epsg(wkt: &str, strict: bool) -> Option<u32> {
    #[cfg(feature = "crs-fallback")]
    {
        let policy = if strict { wbprojection::EpsgIdentifyPolicy::Strict } else { wbprojection::EpsgIdentifyPolicy::Lenient };
        wbprojection::identify_epsg_from_wkt_with_policy(wkt, policy)
    }
    // Strictly, only a WKT that declares its code is identified, and only as a code its content
    // fits (no loose match of a WKT without an authority).
    #[cfg(not(feature = "crs-fallback"))]
    {
        let code = terrio_crs::identify_epsg(wkt);
        if strict { code.filter(|_| crate::drivers::common::root_epsg(wkt).is_some()) } else { code }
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
        // By the root node of the registry's WKT.
        let Some(wkt) = SpatialRef::from_epsg(code).ok().and_then(|s| s.wkt) else { return false };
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
    }

    /// Without the CRS fallback, WKT is identified by terrio's EPSG registry; PROJ strings are
    /// kept as they are, as terrio-crs keeps them; a compound CRS without a code of its own is
    /// written with its horizontal CRS's.
    #[cfg(not(feature = "crs-fallback"))]
    #[test]
    fn the_registry_identifies_wkt_alone() {
        let wkt = epsg_wkt(32611).unwrap();
        assert_eq!(wkt_epsg(&wkt, false), Some(32611));
        assert_eq!(wkt_epsg(&wkt, true), Some(32611));
        assert_eq!(registry_epsg(&wkt), Some(32611));
        assert_eq!(proj4_epsg("+proj=utm +zone=11 +datum=WGS84 +units=m +no_defs"), None);
        let vertical = SpatialRef::from_epsg(5703).unwrap().to_wkt().unwrap();
        let compound = format!("COMPD_CS[\"WGS 84 / UTM zone 11N + NAVD88 height\",{wkt},{vertical}]");
        assert_eq!(registry_epsg(&compound), Some(32611));
    }
}
