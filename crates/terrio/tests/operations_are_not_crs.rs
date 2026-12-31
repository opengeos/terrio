//! A WKT whose `PROJ4` extension is a coordinate operation gives rasters and layers no code: its
//! code, declared or not, would transform as its nodes do. GDAL 3.13.3 makes no transformation of it.

use terrio::crs::{SpatialRef, Transformer};
use terrio::raster::CrsInfo;
use terrio::vector::Layer;
use terrio::{DataType, Raster, RasterConfig, RasterDataset};

const UTM: &str = "+proj=utm +zone=32 +ellps=GRS80";

/// ETRS89 / UTM zone 32N with a PROJ string as extension, with and without its code, and with a height.
fn wkts(proj4: &str) -> [String; 3] {
    let [plain, coded] = ["", "AUTHORITY[\"EPSG\",\"25832\"],"].map(|code| {
        format!(
            "PROJCS[\"ETRS89 / UTM zone 32N\",GEOGCS[\"ETRS89\",DATUM[\"European_Terrestrial_Reference_System_1989\",\
             SPHEROID[\"GRS 1980\",6378137,298.257222101]],PRIMEM[\"Greenwich\",0],UNIT[\"degree\",0.0174532925199433]],\
             PROJECTION[\"Transverse_Mercator\"],PARAMETER[\"latitude_of_origin\",0],PARAMETER[\"central_meridian\",9],\
             PARAMETER[\"scale_factor\",0.9996],PARAMETER[\"false_easting\",500000],PARAMETER[\"false_northing\",0],\
             UNIT[\"metre\",1],{code}EXTENSION[\"PROJ4\",\"{proj4}\"]]"
        )
    });
    let height = "VERT_CS[\"DHHN92 height\",VERT_DATUM[\"Deutsches Haupthoehennetz 1992\",2005,AUTHORITY[\"EPSG\",\"5181\"]],\
                  UNIT[\"metre\",1],AXIS[\"Gravity-related height\",UP],AUTHORITY[\"EPSG\",\"5783\"]]";
    let compound = format!("COMPD_CS[\"ETRS89 / UTM zone 32N + DHHN92 height\",{coded},{height},AUTHORITY[\"EPSG\",\"5555\"]]");
    [plain, coded, compound]
}

fn raster(crs: CrsInfo) -> RasterDataset {
    let config = RasterConfig {
        cols: 2,
        rows: 2,
        bands: 1,
        x_min: 578_000.0,
        y_min: 4_983_000.0,
        cell_size: 500.0,
        nodata: 0.0,
        data_type: DataType::U8,
        crs,
        ..Default::default()
    };
    RasterDataset::new(Raster::new(config), false)
}

fn to_wgs84(crs: &SpatialRef) -> terrio::Result<(f64, f64)> {
    Transformer::new(crs, &SpatialRef::from_epsg(4326)?)?.transform(578_815.303, 4_983_436.768)
}

#[test]
fn an_operation_in_a_wkt_extension_gives_a_raster_no_code() {
    for wkt in wkts(UTM) {
        let (x, y) = to_wgs84(&raster(CrsInfo::from_wkt(wkt)).crs()).unwrap();
        assert!((x - 10.0).abs() < 1e-6 && (y - 45.0).abs() < 1e-6, "({x}, {y})");
    }
    for operation in [format!("{UTM} +inv"), format!("+proj=pipeline +step {UTM} +step +proj=noop")] {
        for wkt in wkts(&operation) {
            for info in [CrsInfo::from_wkt(wkt.as_str()), CrsInfo::from_wkt_strict(wkt.as_str())] {
                assert_eq!((info.epsg, info.wkt.as_deref()), (None, Some(wkt.as_str())));
                let error = to_wgs84(&raster(info).crs()).unwrap_err().to_string();
                assert!(error.contains("is a coordinate operation, not a CRS"), "{error}");
            }
            // Nor with a code stored beside it.
            let crs = raster(CrsInfo { epsg: Some(25832), wkt: Some(wkt), proj4: None }).crs();
            assert_eq!(crs.epsg, None);
            assert!(to_wgs84(&crs).is_err());
        }
    }
}

/// A `.prj` file beside a raster keeps the WKT, without its root's code.
#[test]
fn an_operation_in_a_sidecar_file_gives_a_raster_no_code() {
    let dir = tempfile::tempdir().unwrap();
    let grid = dir.path().join("grid.asc");
    std::fs::write(&grid, "ncols 2\nnrows 2\nxllcorner 578000\nyllcorner 4983000\ncellsize 500\n1 2\n3 4\n").unwrap();
    // The identifier last, as a WKT 1 has it.
    let code = "AUTHORITY[\"EPSG\",\"25832\"]";
    let coded = |proj4: &str| {
        let [plain, ..] = wkts(proj4);
        format!("{},{code}]", plain.strip_suffix(']').unwrap())
    };
    let open = |wkt: &str| {
        std::fs::write(grid.with_extension("prj"), wkt).unwrap();
        terrio::open_raster(grid.to_str().unwrap()).unwrap()
    };
    assert_eq!(open(&coded(UTM)).crs().epsg, Some(25832));
    let [plain, _, compound] = wkts(&format!("{UTM} +inv"));
    for wkt in [plain, coded(&format!("{UTM} +inv")), compound] {
        let ds = open(&wkt);
        assert_eq!((ds.raster.crs.epsg, ds.raster.crs.wkt.as_deref()), (None, Some(wkt.as_str())));
        let error = to_wgs84(&ds.crs()).unwrap_err().to_string();
        assert!(error.contains("is a coordinate operation, not a CRS"), "{error}");
    }
}

#[test]
fn an_operation_in_a_wkt_extension_gives_a_layer_no_code() {
    let mollweide = "PROJCS[\"World_Mollweide\",GEOGCS[\"GCS_WGS_1984\",DATUM[\"D_WGS_1984\",\
                     SPHEROID[\"WGS_1984\",6378137.0,298.257223563]],PRIMEM[\"Greenwich\",0.0],UNIT[\"Degree\",0.0174532925199433]],\
                     PROJECTION[\"Mollweide\"],PARAMETER[\"False_Easting\",0.0],PARAMETER[\"False_Northing\",0.0],\
                     PARAMETER[\"Central_Meridian\",0.0],UNIT[\"Meter\",1.0],\
                     EXTENSION[\"PROJ4\",\"+proj=moll +datum=WGS84 +inv\"],AUTHORITY[\"ESRI\",\"54009\"]]";
    let [plain, coded, compound] = wkts(&format!("{UTM} +inv"));
    for (wkt, stored) in [(plain, 25832), (coded, 25832), (compound, 5555), (mollweide.to_string(), 54009)] {
        for epsg in [None, Some(stored)] {
            let mut layer = Layer::new("points");
            layer.set_crs_wkt(Some(wkt.clone()));
            layer.set_crs_epsg(epsg);
            let crs = SpatialRef::from_layer(&layer);
            assert_eq!((crs.epsg, crs.esri), (None, None));
            assert!(to_wgs84(&crs).unwrap_err().to_string().contains("is a coordinate operation, not a CRS"));
        }
    }
}

/// No raster driver writes a step of a pipeline, or the forward projection, as the CRS.
#[test]
fn an_operation_is_not_written_as_a_crs() {
    let dir = tempfile::tempdir().unwrap();
    let inverse = "+proj=utm +zone=32 +datum=WGS84 +units=m +no_defs +inv".to_string();
    let pipeline = format!("+proj=pipeline +step {UTM} +step +proj=noop");
    let stored = |epsg, wkt| CrsInfo { epsg, wkt, proj4: Some(inverse.clone()) };
    let utm = CrsInfo::from_epsg(32632).wkt;
    let stored = [stored(Some(32632), None), stored(None, utm.clone()), stored(Some(32632), utm)];
    let [plain, coded, compound] = wkts(&format!("{UTM} +inv"));
    let beside = CrsInfo { epsg: Some(25832), wkt: Some(plain.clone()), proj4: Some(UTM.into()) };
    let extended = [plain, coded, compound].map(CrsInfo::from_wkt).into_iter().chain([beside]);
    let infos = [CrsInfo::from_proj4(&inverse), CrsInfo::from_proj4(&pipeline)].into_iter().chain(stored).chain(extended);
    for (i, info) in infos.enumerate() {
        let crs = raster(info.clone()).crs();
        assert_eq!((crs.epsg, crs.esri), (None, None));
        assert!(to_wgs84(&crs).unwrap_err().to_string().contains("is a coordinate operation, not a CRS"));
        for extension in ["asc", "tif", "nc", "bil", "zarr", "gpkg", "png", "ers", "sdat"] {
            let path = dir.path().join(format!("{i}.{extension}"));
            let path = path.to_str().unwrap();
            let written = terrio::write_raster_dataset(&raster(info.clone()), path, &Default::default());
            // A GeoTIFF needs a WKT.
            if extension == "tif" && crs.wkt.is_none() {
                assert!(written.is_err());
                continue;
            }
            written.unwrap();
            let crs = terrio::open_raster(path).unwrap().crs();
            assert_eq!((crs.epsg, crs.esri), (None, None), "{path}");
            assert!(to_wgs84(&crs).is_err(), "{path}: {crs:?}");
        }
    }
}
