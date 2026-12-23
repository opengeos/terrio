// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//! `SpatialRef::to_proj4_gdal` writes the PROJ string GDAL 3.13.3 (PROJ 9.9.0) exports
//! (`osr.SpatialReference().SetFromUserInput(code).ExportToProj4()`, `OSR_USE_NON_DEPRECATED=NO`),
//! with its `+towgs84` and a compound CRS's geoid model: `data/gdal_proj4_export.tsv`
//! (`scripts/gen_gdal_towgs84.py`) holds GDAL's string for every fifth CRS GDAL adds either to,
//! every twentieth other one and the ones RustGIS asked about.

use terrio_crs::SpatialRef;

fn registry(code: &str) -> Option<SpatialRef> {
    let (authority, number) = code.split_once(':')?;
    let number = number.parse().ok()?;
    match authority {
        "EPSG" => SpatialRef::from_epsg(number).ok(),
        "ESRI" => SpatialRef::from_esri(number).ok(),
        _ => None,
    }
}

#[test]
fn registry_crss_are_written_as_gdal_exports_them() {
    let (mut compared, mut unread) = (0, Vec::new());
    for line in include_str!("data/gdal_proj4_export.tsv").lines() {
        let (code, gdal) = line.split_once('\t').unwrap();
        let Some(written) = registry(code).and_then(|s| s.to_proj4_gdal()) else {
            unread.push(code);
            continue;
        };
        assert_eq!(written, gdal, "{code}");
        compared += 1;
    }
    assert!(compared > 1250, "only {compared} compared");
    // The ESRI CRSs terrio does not carry: CRSs of other bodies.
    let expected = ["ESRI:104874", "ESRI:104910", "ESRI:104930", "ESRI:104950", "ESRI:104970"];
    assert_eq!(unread, expected);
}

#[test]
fn what_gdal_adds_only_to_a_codes_own_definition() {
    // The registry's own CRS has GDAL's `+towgs84`; the same CRS given by its PROJ string keeps
    // its own.
    let own = SpatialRef::from_epsg(2056).unwrap();
    assert!(own.to_proj4_gdal().unwrap().contains("+towgs84=674.374,15.056,405.346,0,0,0,0 "));
    let string = SpatialRef::from_proj4(&own.to_proj4().unwrap()).unwrap();
    assert_eq!(string.to_proj4_gdal(), Some(own.to_proj4().unwrap().replace(" +type=crs", "")));
    let bound = SpatialRef::from_proj4("+proj=longlat +ellps=bessel +towgs84=1,2,3,0,0,0,0 +no_defs").unwrap();
    assert_eq!(bound.to_proj4_gdal().as_deref(), Some("+proj=longlat +ellps=bessel +towgs84=1,2,3,0,0,0,0 +no_defs"));
    // WGS 84 and the datums a PROJ string names have none.
    for code in [4326, 4269, 4267, 27700] {
        assert!(!SpatialRef::from_epsg(code).unwrap().to_proj4_gdal().unwrap().contains("+towgs84"), "EPSG:{code}");
    }
}

#[test]
fn a_dms_prime_meridian_keeps_its_seconds_mark() {
    // A WKT's PROJ4 extension is written as given: a quote that does not follow `=` is DMS
    // seconds, not a quoted value, and `+type=crs` is still dropped.
    let wkt = r#"GEOGCS["unknown",DATUM["unknown",SPHEROID["clrk80ign",6378249.2,293.466021293627]],PRIMEM["Paris",2.33722917],UNIT["degree",0.0174532925199433],EXTENSION["PROJ4","+proj=longlat +ellps=clrk80ign +pm=2d20'14.025""E +no_defs +type=crs"]]"#;
    let written = SpatialRef::from_wkt(wkt).to_proj4_gdal();
    assert_eq!(written.as_deref(), Some(r#"+proj=longlat +ellps=clrk80ign +pm=2d20'14.025"E +no_defs"#));
}

#[test]
fn other_definitions_of_a_code_are_written_as_gdal_exports_them() {
    // GDAL binds a single CRS to WGS 84 by its root identifier: its WKT 1 and WKT 2 get the
    // code's additions, but a WKT 1 with a datum shift of its own keeps its shift; the WKT
    // without the identifier, ESRI's WKT and the PROJ string get none
    // (`data/gdal_proj4_export_inputs.tsv`, `scripts/gen_gdal_towgs84.py`). The known differences
    // are compound CRSs given by a definition, which GDAL writes case by case (a WKT 1, rooted or
    // not, with its horizontal part's `+towgs84` or its `PROJ4_GRIDS` geoid model), and EPSG:6871's
    // PROJ string, which terrio writes on its sphere (`+R`), GDAL with `+wktext`. ESRI's WKT of a
    // compound CRS (`PROJCS[...],VERTCS[...]`) is compound, with GDAL's `+vunits`.
    let known =
        ["EPSG:6871 wkt2", "EPSG:6871 wkt1-rootless", "EPSG:6871 esri", "EPSG:6871 proj", "EPSG:3901 wkt1", "EPSG:3901 wkt1-rootless"];
    let mut differ = Vec::new();
    for line in include_str!("data/gdal_proj4_export_inputs.tsv").lines() {
        let [code, kind, input, gdal] = line.split('\t').collect::<Vec<_>>()[..] else { panic!("{line}") };
        let crs = if kind == "proj" { SpatialRef::from_proj4(input).unwrap() } else { SpatialRef::from_wkt(input) };
        // A WKT with a datum shift of its own keeps its code: its shift wins over the code's
        // because the string has one, not because the code is lost.
        if kind == "wkt1-towgs84" {
            assert_eq!(crs.authority_code().as_deref(), Some(code), "{code} {kind}");
        }
        match crs.to_proj4_gdal() {
            Some(written) if written == gdal => {}
            Some(_) => differ.push(format!("{code} {kind}")),
            None => panic!("{code} {kind}: no PROJ string"),
        }
    }
    assert_eq!(differ, known);
}

#[test]
fn a_bare_code_is_bound_and_a_proj_string_over_a_wkt_is_not() {
    // A bare code is the code's definition. A PROJ string set over the code's WKT is what is
    // written, so the code's datum shift is not added to it.
    let bare = SpatialRef { epsg: Some(31467), ..Default::default() };
    assert_eq!(bare.to_proj4_gdal(), SpatialRef::from_epsg(31467).unwrap().to_proj4_gdal());
    let wkt = SpatialRef::from_epsg(31467).unwrap().to_wkt();
    let over = SpatialRef { epsg: Some(31467), wkt, proj4: Some("+proj=longlat +datum=WGS84 +no_defs".into()), ..Default::default() };
    assert_eq!(over.to_proj4_gdal().as_deref(), Some("+proj=longlat +datum=WGS84 +no_defs"));
}

#[test]
fn projected_methods_grads_and_unsupported_epsg_crss_match_gdal() {
    // Reference: GDAL 3.13.3 / PROJ 9.9.1 (`OSRExportToProj4`, network off). EPSG:2046 (Walvis
    // Bay) has no `+towgs84`: EPSG v13.108 limits Hartebeesthoek94 to WGS 84 (1) to South Africa.
    let expected = [
        (
            2056,
            "+proj=somerc +lat_0=46.9524055555556 +lon_0=7.43958333333333 +k_0=1 +x_0=2600000 +y_0=1200000 +ellps=bessel +towgs84=674.374,15.056,405.346,0,0,0,0 +units=m +no_defs",
        ),
        (
            3078,
            "+proj=omerc +no_uoff +lat_0=45.3091666666667 +lonc=-86 +alpha=337.25556 +gamma=337.25556 +k=0.9996 +x_0=2546731.496 +y_0=-4354009.816 +datum=NAD83 +units=m +no_defs",
        ),
        (
            2066,
            "+proj=cass +lat_0=11.2521786111111 +lon_0=-60.6860088888889 +x_0=37718.66159325 +y_0=36209.91512952 +a=6378293.64520876 +b=6356617.98767984 +to_meter=0.201166195164 +no_defs",
        ),
        (
            3139,
            "+proj=cass +hyperbolic +lat_0=-16.25 +lon_0=179.333333333333 +x_0=251727.9155424 +y_0=334519.953768 +a=6378306.3696 +b=6356571.996 +towgs84=51,391,-36,0,0,0,0 +units=link +no_defs",
        ),
        (2046, "+proj=tmerc +axis=wsu +lat_0=0 +lon_0=15 +k=1 +x_0=0 +y_0=0 +ellps=WGS84 +units=m +no_defs"),
        (6933, "+proj=cea +lat_ts=30 +lon_0=0 +x_0=0 +y_0=0 +datum=WGS84 +units=m +no_defs"),
        (8857, "+proj=eqearth +lon_0=0 +x_0=0 +y_0=0 +datum=WGS84 +units=m +no_defs"),
        (5472, "+proj=poly +lat_0=8.25 +lon_0=-81 +x_0=914391.7962 +y_0=999404.721715486 +ellps=clrk66 +to_meter=0.9143917962 +no_defs"),
        (27200, "+proj=nzmg +lat_0=-41 +lon_0=173 +x_0=2510000 +y_0=6023150 +ellps=intl +units=m +no_defs"),
        (
            31300,
            "+proj=lcc +lat_0=90 +lon_0=4.35693972222222 +lat_1=49.8333333333333 +lat_2=51.1666666666667 +x_0=150000.01256 +y_0=5400088.4378 +ellps=intl +units=m +no_defs",
        ),
        (
            27561,
            "+proj=lcc +lat_1=49.5 +lat_0=49.5 +lon_0=0 +k_0=0.999877341 +x_0=600000 +y_0=200000 +ellps=clrk80ign +pm=paris +towgs84=-168,-60,320,0,0,0,0 +units=m +no_defs",
        ),
        (9311, "+proj=laea +R_A +lat_0=45 +lon_0=-100 +x_0=0 +y_0=0 +datum=NAD27 +units=m +no_defs"),
    ];
    for (code, gdal) in expected {
        let crs = SpatialRef::from_epsg(code).unwrap();
        assert_eq!(crs.to_proj4_gdal().as_deref(), Some(gdal), "EPSG:{code}");
        let wkt = crs.to_wkt().unwrap();
        assert_eq!(SpatialRef::from_wkt(&wkt).to_proj4_gdal().as_deref(), Some(gdal), "EPSG:{code} via WKT");
    }
    // Polar Stereographic (variant C) is loaded in the default build and has no PROJ string.
    for variant_c in [2985, 2986] {
        let crs = SpatialRef::from_epsg(variant_c).unwrap();
        assert_eq!(crs.to_proj4_gdal(), None, "EPSG:{variant_c}");
    }
    // Unsupported methods carried only under `wbprojection-fallback` also export no PROJ string;
    // in the default build they are refused at load time.
    #[cfg(feature = "wbprojection-fallback")]
    for unsupported in [2218, 2963, 22300, 22700] {
        let crs = SpatialRef::from_epsg(unsupported).unwrap();
        assert_eq!(crs.to_proj4_gdal(), None, "EPSG:{unsupported}");
    }
    #[cfg(not(feature = "wbprojection-fallback"))]
    for unsupported in [2218, 2963, 22300, 22700] {
        assert!(SpatialRef::from_epsg(unsupported).is_err(), "EPSG:{unsupported}");
    }
}
