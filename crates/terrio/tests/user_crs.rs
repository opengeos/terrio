//! GeoTIFFs whose CRS has no EPSG code, written by GDAL 3.12
//! (`scripts/make_user_crs_fixtures.py`): every projection method GDAL writes as GeoKeys, an ESRI
//! PE string, and `.aux.xml` sidecars. Each is read eagerly and lazily, and a point transformed into
//! its CRS is checked against PROJ's coordinates for the CRS GDAL reads.

use std::path::{Path, PathBuf};

use terrio::crs::{SpatialRef, Transformer};

fn dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/user_crs")
}

/// A file, GDAL's CRS for it (as a PROJ string), a point (lon, lat) and its coordinates in that CRS.
type Expected = (String, String, (f64, f64), (f64, f64));

/// What GDAL reads, by file.
fn expected() -> Vec<Expected> {
    let text = std::fs::read_to_string(dir().join("expected.json")).unwrap();
    let v: serde_json::Value = serde_json::from_str(&text).unwrap();
    let f = |c: &serde_json::Value, k: &str| c[k].as_f64().unwrap();
    let gdal = |c: &serde_json::Value| c["gdal"].as_str().unwrap().to_string();
    v.as_object().unwrap().iter().map(|(name, c)| (name.clone(), gdal(c), (f(c, "lon"), f(c, "lat")), (f(c, "x"), f(c, "y")))).collect()
}

/// Files whose CRS terrio reads but whose projection it computes differently from PROJ, or (from
/// WKT) reads with other parameters: their CRS read is checked against GDAL's parameters instead.
/// None now: every projection of the fixtures matches PROJ.
const PROJECTION_DIFFERS: &[&str] = &[];

/// The parameters of a PROJ string, by name.
fn params(proj: &str) -> std::collections::HashMap<String, String> {
    proj.split_whitespace()
        .filter_map(|t| t.strip_prefix('+'))
        .map(|t| t.split_once('=').map_or((t, ""), |(k, v)| (k, v)))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

/// Whether `ours` has GDAL's projection method and parameters (absent numbers being 0).
fn same_params(ours: &str, gdal: &str) -> bool {
    let (a, b) = (params(ours), params(gdal));
    let num = |m: &std::collections::HashMap<String, String>, k: &str| m.get(k).map_or(Some(0.0), |v| v.parse::<f64>().ok());
    a.get("proj") == b.get("proj")
        && ["lon_0", "lat_0", "lat_1", "lat_2", "lat_ts", "x_0", "y_0", "h"]
            .iter()
            .all(|k| matches!((num(&a, k), num(&b, k)), (Some(x), Some(y)) if (x - y).abs() < 1e-9))
}

#[test]
fn reads_user_defined_crs_as_gdal() {
    let wgs84 = SpatialRef::from_epsg(4326).unwrap();
    let mut failures = Vec::new();
    for (name, gdal, (lon, lat), (x, y)) in expected() {
        let path = dir().join(format!("{name}.tif"));
        let path = path.to_str().unwrap();
        let eager = terrio::open_raster(path).unwrap().crs();
        let lazy = terrio::open_raster_lazy(path).unwrap().crs();
        for (how, crs) in [("eager", &eager), ("lazy", &lazy)] {
            if crs.is_unknown() || crs.epsg == Some(9001) {
                failures.push(format!("{name} ({how}): CRS read as {crs:?}"));
                continue;
            }
            if PROJECTION_DIFFERS.contains(&name.as_str()) {
                if let Some(p) = &crs.proj4
                    && !same_params(p, &gdal)
                {
                    failures.push(format!("{name} ({how}): {p} is not GDAL's {gdal}"));
                }
                continue;
            }
            match Transformer::new(&wgs84, crs).and_then(|t| t.transform(lon, lat)) {
                Ok((tx, ty)) if (tx - x).abs() < 1e-3 && (ty - y).abs() < 1e-3 => {}
                r => failures.push(format!("{name} ({how}): {r:?}, PROJ ({x}, {y}), CRS {crs:?}")),
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Reads the GeoKey directory (tag 34735) and GeoAsciiParamsTag (tag 34737) from a little-endian
/// classic GeoTIFF written by terrio.
fn read_geotiff_keys(bytes: &[u8]) -> (Vec<(u16, u16, u16, u16)>, String) {
    let u16_at = |off: usize| u16::from_le_bytes([bytes[off], bytes[off + 1]]);
    let u32_at = |off: usize| u32::from_le_bytes([bytes[off], bytes[off + 1], bytes[off + 2], bytes[off + 3]]);
    let ifd = u32_at(4) as usize;
    let count = u16_at(ifd) as usize;
    let mut dir = Vec::new();
    let mut ascii = String::new();
    for i in 0..count {
        let entry = ifd + 2 + i * 12;
        let tag = u16_at(entry);
        let n = u32_at(entry + 4) as usize;
        let val_off = u32_at(entry + 8) as usize;
        if tag == 34735 {
            let start = if n <= 2 { entry + 8 } else { val_off };
            let shorts: Vec<u16> = (0..n).map(|k| u16_at(start + k * 2)).collect();
            for &[id, loc, cnt, val] in shorts[4..].as_chunks::<4>().0 {
                dir.push((id, loc, cnt, val));
            }
        } else if tag == 34737 {
            let start = if n <= 4 { entry + 8 } else { val_off };
            ascii = String::from_utf8_lossy(&bytes[start..start + n]).trim_end_matches('\0').to_string();
        }
    }
    (dir, ascii)
}

fn geokey_short(dir: &[(u16, u16, u16, u16)], id: u16) -> Option<u16> {
    dir.iter().find(|k| k.0 == id && k.1 == 0).map(|k| k.3)
}

fn geokey_ascii<'a>(dir: &[(u16, u16, u16, u16)], ascii: &'a str, id: u16) -> Option<&'a str> {
    let (_, _, count, off) = *dir.iter().find(|k| k.0 == id && k.1 == 34737)?;
    let start = usize::from(off);
    let end = (start + usize::from(count)).min(ascii.len());
    // Strip the single GeoTIFF ASCII key terminator `|` (leaving any internal trailing `|`).
    let slice = &ascii[start..end];
    Some(slice.strip_suffix('|').unwrap_or(slice))
}

/// Writes a 2x2 GeoTIFF with the given CRS (as PROJ string or WKT) and reads back both its raw
/// GeoKeys and its parsed CRS eagerly and lazily, verifying `GeogCitationGeoKey` (2049),
/// `GeogEllipsoidGeoKey` (2056), and round-trip CRS parity against GDAL 3.12.1's conventions.
#[test]
fn writes_and_reads_back_user_defined_crs_geokeys() {
    use terrio::raster::CrsInfo;
    use terrio::{DataType, Raster, RasterConfig, RasterDataset, RasterWriteOptions, write_raster_dataset};

    let tmp = tempfile::tempdir().unwrap();
    let crs_info_of = |sr: &SpatialRef| CrsInfo { epsg: sr.epsg, wkt: sr.wkt.clone(), proj4: sr.proj4.clone() };
    let write_and_check = |label: &str, orig: &SpatialRef, expected_ell_key: u16, expected_citation: &str, test_lonlat: (f64, f64)| {
        let path = tmp.path().join(format!("{label}.tif"));
        let config = RasterConfig {
            cols: 2,
            rows: 2,
            bands: 1,
            data_type: DataType::U8,
            x_min: 0.0,
            y_min: -20.0,
            cell_size: 10.0,
            crs: crs_info_of(orig),
            ..Default::default()
        };
        let ds = RasterDataset::new(Raster::new(config), false);
        write_raster_dataset(&ds, path.to_str().unwrap(), &RasterWriteOptions::default()).unwrap();

        let bytes = std::fs::read(&path).unwrap();
        let (dir, ascii) = read_geotiff_keys(&bytes);
        assert_eq!(geokey_short(&dir, 2056), Some(expected_ell_key), "{label}: GeogEllipsoidGeoKey");
        assert_eq!(geokey_ascii(&dir, &ascii, 2049), Some(expected_citation), "{label}: GeogCitationGeoKey");

        let wgs84 = SpatialRef::from_epsg(4326).unwrap();
        let expected_xy = Transformer::new(&wgs84, orig).unwrap().transform(test_lonlat.0, test_lonlat.1).unwrap();
        for (how, read_crs) in [
            ("eager", terrio::open_raster(path.to_str().unwrap()).unwrap().crs()),
            ("lazy", terrio::open_raster_lazy(path.to_str().unwrap()).unwrap().crs()),
        ] {
            let read_wkt = read_crs.to_wkt().unwrap();
            let datum = expected_citation.split('|').find_map(|p| p.strip_prefix("Datum = ")).unwrap();
            assert!(read_wkt.contains(&format!("DATUM[\"{datum}\"")), "{label} ({how}): {read_wkt}");
            let (rx, ry) = Transformer::new(&wgs84, &read_crs).unwrap().transform(test_lonlat.0, test_lonlat.1).unwrap();
            let tol = if orig.is_geographic() { 1e-8 } else { 1e-3 };
            assert!(
                (rx - expected_xy.0).abs() < tol && (ry - expected_xy.1).abs() < tol,
                "{label} ({how}): ({rx}, {ry}) vs {expected_xy:?}"
            );
        }
    };

    let ellipsoids = [
        ("WGS84", "WGS 84", 7030u16),
        ("GRS80", "GRS 1980", 7019),
        ("WGS72", "WGS 72", 32767),
        ("bessel", "Bessel 1841", 32767),
        ("intl", "International 1924 (Hayford 1909, 1910)", 32767),
        ("clrk66", "Clarke 1866", 32767),
        ("clrk80", "Clarke 1880 mod.", 32767),
        ("clrk80ign", "Clarke 1880 (IGN).", 32767),
        ("airy", "Airy 1830", 32767),
        ("mod_airy", "Modified Airy", 32767),
        ("krass", "Krassovsky, 1942", 32767),
        ("aust_SA", "Australian Natl & S. Amer. 1969", 32767),
        ("helmert", "Helmert 1906", 32767),
        ("GRS67", "GRS 67(IUGG 1967)", 32767),
        ("evrst30", "Everest 1830", 32767),
        ("sphere", "Normal Sphere (r=6370997)", 32767),
    ];
    for (ellps, wkt_name, ell_key) in ellipsoids {
        let spec = format!("+proj=laea +lat_0=52 +lon_0=10 +x_0=4321000 +y_0=3210000 +ellps={ellps} +units=m +no_defs");
        let from_proj = SpatialRef::from_proj4(&spec).unwrap();
        let from_wkt = SpatialRef::from_wkt(&from_proj.to_wkt().unwrap());
        let citation = if ell_key == 32767 {
            format!("GCS Name = unknown|Datum = Unknown based on {wkt_name} ellipsoid|Ellipsoid = {wkt_name}|Primem = Greenwich|")
        } else {
            format!("GCS Name = unknown|Datum = Unknown based on {wkt_name} ellipsoid|Primem = Greenwich|")
        };
        write_and_check(&format!("{ellps}_proj"), &from_proj, ell_key, &citation, (11.0, 53.0));
        write_and_check(&format!("{ellps}_wkt"), &from_wkt, ell_key, &citation, (11.0, 53.0));
    }

    // Custom/unnamed ellipsoid.
    write_and_check(
        "custom_ellps",
        &SpatialRef::from_proj4("+proj=laea +lat_0=52 +lon_0=10 +a=6378000 +rf=300 +units=m +no_defs").unwrap(),
        32767,
        "GCS Name = unknown|Datum = unknown|Ellipsoid = unknown|Primem = Greenwich|",
        (11.0, 53.0),
    );
    // Geographic CRS without an EPSG code.
    write_and_check(
        "geog_grs80",
        &SpatialRef::from_proj4("+proj=longlat +ellps=GRS80 +no_defs").unwrap(),
        7019,
        "GCS Name = unknown|Datum = Unknown based on GRS 1980 ellipsoid|Primem = Greenwich|",
        (11.0, 53.0),
    );
    // Non-Greenwich prime meridian.
    write_and_check(
        "pm_paris",
        &SpatialRef::from_proj4("+proj=laea +lat_0=46 +lon_0=0 +ellps=GRS80 +pm=paris +units=m +no_defs").unwrap(),
        7019,
        "GCS Name = unknown|Datum = Unknown based on GRS 1980 ellipsoid|Primem = Paris|",
        (4.0, 47.0),
    );
    // Named datum without EPSG geographic CRS (+towgs84 and custom WKT).
    write_and_check(
        "towgs84_intl",
        &SpatialRef::from_proj4("+proj=laea +lat_0=52 +lon_0=10 +ellps=intl +towgs84=10,20,30 +units=m +no_defs").unwrap(),
        32767,
        "GCS Name = unknown|Datum = Unknown based on International 1924 (Hayford 1909, 1910) ellipsoid using towgs84=10,20,30|Ellipsoid = International 1924 (Hayford 1909, 1910)|Primem = Greenwich|",
        (11.0, 53.0),
    );
    let named_wkt = r#"PROJCS["MyLAEA",GEOGCS["MyGCS",DATUM["My_Custom_Datum",SPHEROID["GRS 1980",6378137,298.257222101,AUTHORITY["EPSG","7019"]],TOWGS84[10,20,30,0,0,0,0]],PRIMEM["Greenwich",0],UNIT["degree",0.0174532925199433]],PROJECTION["Lambert_Azimuthal_Equal_Area"],PARAMETER["latitude_of_center",52],PARAMETER["longitude_of_center",10],PARAMETER["false_easting",0],PARAMETER["false_northing",0],UNIT["metre",1]]"#;
    write_and_check(
        "named_datum_wkt",
        &SpatialRef::from_wkt(named_wkt),
        7019,
        "GCS Name = MyGCS|Datum = My_Custom_Datum|Primem = Greenwich|",
        (11.0, 53.0),
    );
}
