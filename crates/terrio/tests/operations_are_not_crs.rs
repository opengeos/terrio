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
        }
    }
}

#[test]
fn an_operation_in_a_wkt_extension_gives_a_layer_no_code() {
    for wkt in wkts(&format!("{UTM} +inv")) {
        let mut layer = Layer::new("points");
        layer.set_crs_wkt(Some(wkt));
        let crs = SpatialRef::from_layer(&layer);
        assert_eq!(crs.epsg, None);
        assert!(to_wgs84(&crs).unwrap_err().to_string().contains("is a coordinate operation, not a CRS"));
    }
}
