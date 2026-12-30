// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! What terrio asks about EPSG codes, answered by terrio-crs's EPSG registry, and the identification
//! of WKT and PROJ strings, answered by wbprojection when terrio is built with the `crs-fallback`
//! feature (the default) and by the registry alone without it. Builds without the
//! feature write no GDAL-style WKT generated from a CRS's parameters (the stored WKT instead) and
//! no CF grid-mapping parameters in netCDF files but a rotated pole's (other CRSs only as WKT,
//! `crs_wkt` and `spatial_ref`, beside `long_name`); they identify no EPSG code loosely from WKT or PROJ strings the registry does
//! not match, and compute no projection only wbprojection implements.

use crate::crs::SpatialRef;

/// Whether an EPSG code is a CRS terrio's registry describes.
pub(crate) fn knows_epsg(code: u32) -> bool {
    SpatialRef::from_epsg(code).is_ok()
}

/// The EPSG code of a WKT: the one it declares when its content is that CRS (loosely, with
/// `crs-fallback`, also when terrio-crs cannot identify the content), else one identified loosely
/// by its content. Strict identification of a WKT that declares none: with `crs-fallback`,
/// wbprojection's match by parameters when no node has an EPSG identifier, which rejects a match
/// several codes share; without it, no code. None at all for a WKT whose `PROJ4` extension is a
/// coordinate operation.
pub(crate) fn wkt_epsg(wkt: &str, strict: bool) -> Option<u32> {
    // The code the WKT declares, or for a compound CRS without one, that of the registered compound
    // CRS of its two parts, or none: its horizontal CRS's would leave out the height. Else
    // wbprojection's match by parameters, or terrio-crs's. wbprojection's own search for a code
    // takes the last EPSG identifier in the text, whatever node holds it, and EPSG numbers
    // parameters apart from CRSs: 8807 is "False northing", and NAD83 / Alaska zone 5 + NAVD88
    // height.
    #[cfg(feature = "crs-fallback")]
    {
        let policy = if strict { wbprojection::EpsgIdentifyPolicy::Strict } else { wbprojection::EpsgIdentifyPolicy::Lenient };
        let own = terrio_crs::identify_epsg(wkt);
        if own.is_none() && terrio_crs::has_operation_extension(wkt) {
            return None;
        }
        let declared = terrio_crs::declared_epsg(wkt).filter(|c| own == Some(*c) || (!strict && own.is_none()));
        if declared.is_none() && compound_horizontal(wkt).is_some() {
            return own;
        }
        declared.or_else(|| {
            let report = wbprojection::identify_epsg_from_wkt_report(wkt, policy)?;
            match report.used_embedded_epsg {
                true if strict => None,
                true => own,
                false => report.resolved_code,
            }
        })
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

/// The horizontal CRS node of a compound CRS's WKT (`COMPD_CS`, `COMPOUNDCRS`): its first
/// projected or geographic CRS, brackets in quoted names left out of the nesting.
pub(crate) fn compound_horizontal(wkt: &str) -> Option<&str> {
    let upper = wkt.trim_start().to_ascii_uppercase();
    if !(upper.starts_with("COMPD_CS[") || upper.starts_with("COMPOUNDCRS[")) {
        return None;
    }
    let start = ["PROJCS[", "GEOGCS[", "PROJCRS[", "PROJECTEDCRS[", "GEOGCRS[", "GEOGRAPHICCRS[", "GEODCRS[", "GEODETICCRS["]
        .iter()
        .filter_map(|k| wkt.to_ascii_uppercase().find(k))
        .min()?;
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

/// The EPSG code of a PROJ string; none for a coordinate operation, of which wbprojection would read
/// one step as a CRS.
pub(crate) fn proj4_epsg(proj4: &str) -> Option<u32> {
    if terrio_crs::is_proj_operation(proj4) {
        return None;
    }
    #[cfg(feature = "crs-fallback")]
    return wbprojection::from_proj_string(proj4).ok().and_then(|crs| wbprojection::identify_epsg_from_crs(&crs));
    #[cfg(not(feature = "crs-fallback"))]
    return SpatialRef::from_proj4(proj4).ok().and_then(|s| s.epsg);
}

/// The name of an EPSG CRS (a vertical one included).
pub(crate) fn epsg_name(code: u32) -> Option<String> {
    SpatialRef::from_epsg(code).ok().and_then(|s| s.name())
}

/// Whether the registered CRS of `code` is of the kind a WKT names: projected for `projected`,
/// geographic for `geographic`, any but geocentric and vertical CRSs when it names neither.
pub(crate) fn registered_kind_matches(code: u32, projected: bool, geographic: bool) -> bool {
    // By the root node of the registry's WKT, a compound CRS's by its horizontal CRS's.
    let Some(wkt) = SpatialRef::from_epsg(code).ok().and_then(|s| s.wkt) else { return false };
    let wkt = compound_horizontal(&wkt).unwrap_or(&wkt);
    let head = wkt.split('[').next().unwrap_or_default().trim().to_ascii_uppercase();
    let is_projected = head.starts_with("PROJ");
    let is_geographic = head.starts_with("GEOG");
    let other = head.starts_with("GEOC") || head.starts_with("GEOD") || head.starts_with("VERT");
    !other && ((projected && is_projected) || (geographic && is_geographic) || (!projected && !geographic))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every EPSG code of the registry: a raster CRS made from it holds the registry's WKT, and a
    /// layer holding that WKT is written with its code.
    #[test]
    fn every_registered_code_has_the_registry_definition() {
        let query = crate::crs::CrsQuery { authorities: vec!["EPSG".into()], include_deprecated: true, ..Default::default() };
        let (mut wkts, mut codes) = (Vec::new(), Vec::new());
        for code in crate::crs::list_crs(&query).iter().map(|e| e.code) {
            let wkt = SpatialRef::from_epsg(code).unwrap().wkt;
            if crate::raster::CrsInfo::from_epsg(code).wkt != wkt {
                wkts.push(code);
            }
            let mut layer = crate::vector::Layer::new("layer");
            layer.set_crs_wkt(wkt);
            layer.set_crs_epsg(Some(code));
            if crate::drivers::vector::trusted_epsg(&layer) != Some(code) {
                codes.push(code);
            }
        }
        assert!(wkts.is_empty() && codes.is_empty(), "{} WKTs: {wkts:?}; {} codes: {codes:?}", wkts.len(), codes.len());
    }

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

    /// A WKT 2 without a code of its own is identified by its content, or not at all when strict,
    /// whatever its parameters' identifiers.
    #[test]
    fn a_parameter_code_is_not_the_crs_code() {
        let utm = |lon: &str, tail: &str| {
            format!(
                concat!(
                    r#"PROJCRS["custom TM",BASEGEOGCRS["WGS 84",DATUM["World Geodetic System 1984",ELLIPSOID["WGS 84",6378137,"#,
                    r#"298.257223563,LENGTHUNIT["metre",1]]],PRIMEM["Greenwich",0,ANGLEUNIT["degree",0.0174532925199433]]],"#,
                    r#"CONVERSION["unnamed",METHOD["Transverse Mercator",ID["EPSG",9807]],"#,
                    r#"PARAMETER["Latitude of natural origin",0,ANGLEUNIT["degree",0.0174532925199433],ID["EPSG",8801]],"#,
                    r#"PARAMETER["Longitude of natural origin",{},ANGLEUNIT["degree",0.0174532925199433],ID["EPSG",8802]],"#,
                    r#"PARAMETER["Scale factor at natural origin",0.9996,SCALEUNIT["unity",1],ID["EPSG",8805]],"#,
                    r#"PARAMETER["False easting",500000,LENGTHUNIT["metre",1],ID["EPSG",8806]],"#,
                    r#"PARAMETER["False northing",0,LENGTHUNIT["metre",1],ID["EPSG",8807]]],CS[Cartesian,2],"#,
                    r#"AXIS["easting",east,ORDER[1],LENGTHUNIT["metre",1]],AXIS["northing",north,ORDER[2],LENGTHUNIT["metre",1]]{}]"#
                ),
                lon, tail
            )
        };
        let codes = |wkt: &str| (wkt_epsg(wkt, false), wkt_epsg(wkt, true));
        assert_eq!(codes(&utm("-93.5", "")), (None, None));
        assert_eq!(codes(&utm("-93", "")), (Some(32615), None));
        assert_eq!(codes(&utm("-93", r#",ID["EPSG",32615]"#)), (Some(32615), Some(32615)));
        // A declared code whose CRS is not the content (UTM zone 16N) does not count.
        assert_eq!(codes(&utm("-93", r#",ID["EPSG",32616]"#)), (Some(32615), None));
        // A declared code whose content matches no registered CRS is refused when strict.
        assert_eq!(wkt_epsg(&utm("-93.5", r#",ID["EPSG",32615]"#), true), None);
    }

    /// British National Grid + ODN height without its own code is EPSG:7405, not EPSG:27700; with a
    /// height no registered compound CRS has, it has no code.
    #[cfg(feature = "crs-fallback")]
    #[test]
    fn a_compound_crs_without_a_code_is_the_registered_one_of_its_parts() {
        let part = |code| SpatialRef::from_epsg(code).unwrap().to_wkt().unwrap();
        let compound = |vertical| format!(r#"COMPD_CS["unnamed",{},{}]"#, part(27700), part(vertical));
        for strict in [false, true] {
            assert_eq!(wkt_epsg(&compound(5701), strict), Some(7405));
            assert_eq!(wkt_epsg(&compound(5703), strict), None);
        }
    }

    /// Without the CRS fallback, WKT is identified by terrio's EPSG registry and PROJ strings are
    /// kept as they are, as terrio-crs keeps them.
    #[cfg(not(feature = "crs-fallback"))]
    #[test]
    fn the_registry_identifies_wkt_alone() {
        let wkt = SpatialRef::from_epsg(32611).unwrap().wkt.unwrap();
        assert_eq!(wkt_epsg(&wkt, false), Some(32611));
        assert_eq!(wkt_epsg(&wkt, true), Some(32611));
        assert_eq!(proj4_epsg("+proj=utm +zone=11 +datum=WGS84 +units=m +no_defs"), None);
    }

    /// Strict identification takes the code a WKT declares, however its identifier is spelled,
    /// when the content is that CRS; never a code the content alone matches.
    #[cfg(not(feature = "crs-fallback"))]
    #[test]
    fn strict_identification_needs_the_declared_code_of_the_content() {
        let wkt = SpatialRef::from_epsg(32611).unwrap().wkt.unwrap();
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
