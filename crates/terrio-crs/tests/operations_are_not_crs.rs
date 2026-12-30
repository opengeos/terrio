//! PROJ strings of coordinate operations are refused where a CRS is expected, as PROJ 9.9.1 (GDAL
//! 3.13.3, `OGRSpatialReference::SetFromUserInput`) refuses them.

use terrio_crs::{SpatialRef, Transformer};

const UTM: &str = "+proj=utm +zone=32 +ellps=GRS80";

fn assert_operation(definition: &str) {
    let error = SpatialRef::parse(definition).expect_err(definition).to_string();
    assert!(error.contains("is a coordinate operation, not a CRS"), "{definition}: {error}");
}

/// Issue 2481: Lambert-93 to CH1903+ / LV95 as one string was read as a CRS of mixed parameters.
#[test]
fn a_pipeline_is_not_a_crs() {
    assert_operation(
        "+proj=pipeline +step +inv +proj=lcc +lat_0=46.5 +lon_0=3 +lat_1=49 +lat_2=44 +x_0=700000 +y_0=6600000 +ellps=GRS80 \
         +step +proj=cart +ellps=GRS80 +step +proj=helmert +x=-674.374 +y=-15.056 +z=-405.346 +step +inv +proj=cart +ellps=bessel \
         +step +proj=somerc +lat_0=46.9524055555556 +lon_0=7.43958333333333 +k_0=1 +x_0=2600000 +y_0=1200000 +ellps=bessel",
    );
    for definition in [
        format!("+proj=pipeline +step {UTM} +step +proj=noop"),
        format!("+proj=pipeline +step {UTM} +step +proj=noop +type=crs"),
        format!("+proj=pipeline +step +inv {UTM}"),
        format!("+proj=pipeline +inv +step {UTM}"),
        format!("+step +proj=pipeline +step {UTM}"),
        format!("+proj=pipeline +step +proj=pipeline +step {UTM}"),
        format!("+proj=longlat +proj=pipeline +step {UTM}"),
        format!("{UTM} +proj=pipeline"),
        "+proj=pipeline +ellps=GRS80".into(),
        "+proj=pipeline +step +init=epsg:32632 +step +proj=noop".into(),
    ] {
        assert_operation(&definition);
    }
}

#[test]
fn an_inverse_operation_is_not_a_crs() {
    for definition in [&format!("{UTM} +inv"), &format!("+inv {UTM}"), "+proj=longlat +ellps=GRS80 +inv", "+init=epsg:32632 +inv"] {
        assert_operation(definition);
    }
}

/// PROJ 9.9.1 keeps the definition of a WKT whose `PROJ4` extension is an operation, but refuses to
/// transform with it. Its code, declared or not, is not taken: it would transform as the nodes do.
#[test]
fn an_operation_in_a_wkt_extension_transforms_nothing() {
    let wkt = |proj4: &str| {
        format!(
            "PROJCS[\"x\",GEOGCS[\"g\",DATUM[\"d\",SPHEROID[\"GRS 1980\",6378137,298.257222101]],PRIMEM[\"Greenwich\",0],\
             UNIT[\"degree\",0.0174532925199433]],PROJECTION[\"Transverse_Mercator\"],PARAMETER[\"latitude_of_origin\",0],\
             PARAMETER[\"central_meridian\",9],PARAMETER[\"scale_factor\",0.9996],PARAMETER[\"false_easting\",500000],\
             PARAMETER[\"false_northing\",0],UNIT[\"metre\",1],EXTENSION[\"PROJ4\",\"{proj4}\"]]"
        )
    };
    let coded = |wkt: String| wkt.replace(",EXTENSION[", ",AUTHORITY[\"EPSG\",\"25832\"],EXTENSION[");
    let wgs84 = SpatialRef::from_epsg(4326).unwrap();
    let transform = |crs: &SpatialRef| Transformer::new(&wgs84, crs)?.transform(10.0, 45.0);
    assert!(transform(&SpatialRef::parse(&wkt(UTM)).unwrap()).is_ok());
    for operation in [format!("{UTM} +inv"), format!("+proj=pipeline +step +inv {UTM} +step +proj=merc")] {
        for text in [wkt(&operation), coded(wkt(&operation))] {
            assert_eq!(terrio_crs::identify_epsg(&text), None);
            let crs = SpatialRef::parse(&text).unwrap();
            assert_eq!((crs.epsg, crs.wkt.as_deref()), (None, Some(text.as_str())));
            let error = transform(&crs).unwrap_err().to_string();
            assert!(error.contains("is a coordinate operation, not a CRS"), "{error}");
        }
    }
}

/// Nor is an ESRI code found for such a WKT, or a code stored beside it used.
#[test]
fn an_operation_in_a_wkt_extension_has_no_esri_or_stored_code() {
    let mollweide = |extension: &str| {
        format!(
            "PROJCS[\"World_Mollweide\",GEOGCS[\"GCS_WGS_1984\",DATUM[\"D_WGS_1984\",SPHEROID[\"WGS_1984\",6378137.0,298.257223563]],\
             PRIMEM[\"Greenwich\",0.0],UNIT[\"Degree\",0.0174532925199433]],PROJECTION[\"Mollweide\"],PARAMETER[\"False_Easting\",0.0],\
             PARAMETER[\"False_Northing\",0.0],PARAMETER[\"Central_Meridian\",0.0],UNIT[\"Meter\",1.0]{extension}]"
        )
    };
    let proj4 = |proj4: &str| format!(",EXTENSION[\"PROJ4\",\"{proj4}\"]");
    let esri = ",AUTHORITY[\"ESRI\",\"54009\"]";
    let height = "VERT_CS[\"EGM96 height\",VERT_DATUM[\"EGM96 geoid\",2005],UNIT[\"metre\",1],AXIS[\"Up\",UP]]";
    let wgs84 = SpatialRef::from_epsg(4326).unwrap();
    let transform = |crs: &SpatialRef| Transformer::new(&wgs84, crs)?.transform(10.0, 45.0);

    let valid = mollweide(&format!("{}{esri}", proj4("+proj=moll +datum=WGS84")));
    assert_eq!(SpatialRef::from_wkt(&valid).esri, Some(54009));
    let inverse = proj4("+proj=moll +datum=WGS84 +inv");
    for text in [
        mollweide(&inverse),
        mollweide(&format!("{inverse}{esri}")),
        format!("COMPD_CS[\"World_Mollweide + EGM96 height\",{},{height}{esri}]", mollweide(&inverse)),
    ] {
        let crs = SpatialRef::from_wkt(&text);
        assert_eq!((crs.epsg, crs.esri, crs.wkt.as_deref()), (None, None, Some(text.as_str())));
        let stored = [(None, None), (Some(3857), None), (None, Some(54009))];
        for (epsg, esri) in stored {
            let crs = SpatialRef { epsg, esri, ..crs.clone() };
            let error = transform(&crs).unwrap_err().to_string();
            assert!(error.contains("is a coordinate operation, not a CRS"), "{error}");
        }
    }
}

/// Nor does wbprojection read one, from a PROJ string or a WKT, with a code or without.
#[cfg(feature = "wbprojection-fallback")]
#[test]
fn an_operation_has_no_wbprojection_equivalent() {
    let crs = |proj4: &str, epsg| SpatialRef { proj4: Some(proj4.into()), epsg, ..Default::default() };
    assert!(crs(UTM, None).to_wbp().is_ok());
    for operation in [format!("{UTM} +inv"), format!("+proj=pipeline +step {UTM} +step +proj=noop")] {
        for epsg in [None, Some(25832)] {
            assert!(crs(&operation, epsg).to_wbp().is_err());
            assert!(Transformer::new(&crs(&operation, epsg), &SpatialRef::from_epsg(4326).unwrap()).is_err());
        }
    }
}

/// These are still CRSs: `+step` outside a pipeline and `+inv` with a value change nothing.
#[test]
fn definitions_with_stray_step_or_inv_values_are_crs() {
    let wgs84 = SpatialRef::from_epsg(4326).unwrap();
    for definition in
        [format!("{UTM} +step"), format!("+step {UTM}"), format!("{UTM} +inv=F"), format!("{UTM} +inv=T"), format!("{UTM} +omit_fwd")]
    {
        let (x, y) = Transformer::new(&wgs84, &SpatialRef::parse(&definition).unwrap()).unwrap().transform(10.0, 45.0).unwrap();
        assert!((x - 578_815.303).abs() < 1e-3 && (y - 4_983_436.768).abs() < 1e-3, "{definition}: ({x}, {y})");
    }
}

/// A pipeline of one step is that step's CRS, for PROJ too.
#[cfg(feature = "wbprojection-fallback")]
#[test]
fn a_pipeline_of_one_step_is_its_crs() {
    let wgs84 = SpatialRef::from_epsg(4326).unwrap();
    for (definition, expected) in [
        (format!("+proj=pipeline +step {UTM}"), (578_815.303, 4_983_436.768)),
        ("+proj=pipeline +zone=32 +ellps=GRS80 +step +proj=utm".into(), (578_815.303, 4_983_436.768)),
        ("+proj=pipeline +step +init=epsg:32632".into(), (578_815.303, 4_983_436.768)),
        ("+proj=pipeline +step +proj=longlat +ellps=GRS80".into(), (10.0, 45.0)),
    ] {
        let (x, y) = Transformer::new(&wgs84, &SpatialRef::parse(&definition).unwrap()).unwrap().transform(10.0, 45.0).unwrap();
        assert!((x - expected.0).abs() < 2e-3 && (y - expected.1).abs() < 2e-3, "{definition}: ({x}, {y})");
    }
}
