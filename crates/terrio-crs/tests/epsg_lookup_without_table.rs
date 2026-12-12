//! A CRS known by its EPSG code is read from its own lines of the embedded table: its first
//! lookup in a process, and the check that a stored WKT is that code's, do not index the whole
//! table, 7.7 MB. This test is its own process, so that no other lookup has loaded the table.

use terrio_crs::{SpatialRef, epsg_wkt, identify_epsg, table_loaded};

#[test]
fn looking_up_a_crs_by_its_code_does_not_index_the_table() {
    assert!(!table_loaded());
    for code in [4326, 32631, 3857, 2154] {
        let crs = SpatialRef::from_epsg(code).unwrap();
        assert_eq!(crs.authority_code().as_deref(), Some(format!("EPSG:{code}").as_str()));
        assert!(crs.name().is_some() && crs.to_wkt().is_some() && crs.to_projjson().is_ok());
        assert_eq!(SpatialRef::parse_literal(&format!("EPSG:{code}")).unwrap().epsg, Some(code));
        let wkt = epsg_wkt(code).unwrap();
        // A stored WKT that declares the code and is that CRS (a FlatGeobuf's, a GeoPackage's).
        assert_eq!(identify_epsg(wkt), Some(code));
        assert!(!table_loaded(), "EPSG:{code}");
    }
    // A code the table's `C` lines do not hold falls back to the whole table.
    assert!(SpatialRef::from_epsg(5773).is_ok());
    assert!(table_loaded());
}
