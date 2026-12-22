//! Product-specific HDF5 and netCDF georeferencing, complex datasets and netCDF groups, against
//! the values GDAL 3.12 reports for the same files: HDF-EOS5 grids and swaths, COSMO-SkyMed,
//! complex (compound) datasets, netCDF geolocation arrays (CF `coordinates`, NASA ocean color,
//! EMIT, irregular axes), variables of a trailing `bands` dimension (EMIT's radiance and
//! reflectance), and NASA HDF-EOS5 products.
//!
//! The files come from `scripts/fetch_test_data.sh` (GDAL's test files in `gdal_hdf5` and
//! `gdal_netcdf`; NASA products in `hdfeos5`, fetched only with Earthdata Login credentials). The
//! tests skip themselves without `TERRIO_TEST_DATA` or the files. The trailing `bands` files are in
//! `tests/data/netcdf_bands` (`scripts/make_netcdf_bands_fixtures.py`), the `_Unsigned` ones in
//! `tests/data/netcdf_unsigned` and `tests/data/netcdf_int64_unsigned`
//! (`scripts/make_netcdf_unsigned_fixtures.py`, `scripts/make_netcdf_int64_unsigned_fixtures.py`),
//! the variable order ones in `tests/data/netcdf_order` (`scripts/make_netcdf_order_fixtures.py`).

// Geotransforms as `gdalinfo` prints them, digit for digit.
#![allow(clippy::excessive_precision)]

use std::path::PathBuf;
use terrio::RasterDataset;

fn data(name: &str) -> Option<String> {
    let p = PathBuf::from(std::env::var_os("TERRIO_TEST_DATA")?).join(name);
    p.exists().then(|| p.to_string_lossy().into_owned())
}

fn open(name: &str) -> RasterDataset {
    terrio::open_raster(name).unwrap_or_else(|e| panic!("{name}: {e}"))
}

fn assert_gt(ds: &RasterDataset, expected: [f64; 6], what: &str) {
    let gt = ds.geo_transform();
    for (a, b) in gt.iter().zip(expected) {
        assert!((a - b).abs() <= 1e-9 * b.abs().max(1.0), "{what}: {gt:?} != {expected:?}");
    }
}

fn subdataset_desc(ds: &RasterDataset, i: usize) -> String {
    let key = format!("SUBDATASET_{i}_DESC");
    ds.raster.metadata.iter().find(|(k, _)| *k == key).map(|(_, v)| v.clone()).unwrap_or_default()
}

/// HDF-EOS5 grids: the geotransform and CRS of their GCTP projection, as GDAL reads them.
#[test]
fn hdfeos5_grids() {
    let Some(utm) = data("gdal_hdf5/dummy_HDFEOS_with_utm_projection.h5") else { return };
    let ds = open(&utm);
    assert_eq!(ds.crs().epsg, Some(32611));
    assert_gt(&ds, [440720.0, 60.0, 0.0, 3751320.0, 0.0, -60.0], "UTM grid");

    let sinu = open(&data("gdal_hdf5/dummy_HDFEOS_with_sinu_projection.h5").unwrap());
    // MODIS's sphere: no EPSG code, as GDAL.
    assert_eq!(sinu.crs().epsg, None);
    let proj = sinu.crs().proj4.unwrap_or_default();
    assert!(proj.contains("+proj=sinu") && proj.contains("+R=6371007.181"), "{proj}");
    assert_gt(&sinu, [-1111950.519667, 277987.62991675, 0.0, 5559752.598333, 0.0, -222390.1039332], "sinusoidal grid");
    assert_eq!(sinu.band_count(), 3);

    let geo = open(&data("gdal_hdf5/dummy_HDFEOS_with_geo_projection.h5").unwrap());
    assert_eq!(geo.crs().epsg, Some(4326));
    let gt = geo.geo_transform();
    assert!((gt[0] - -117.641169444442625).abs() < 1e-9 && (gt[3] - 33.900602777778275).abs() < 1e-9, "{gt:?}");
}

/// HDF-EOS5 swaths: rows, columns and bands from the dimension maps, the longitude and latitude
/// fields as geolocation arrays (GDAL's `GEOLOCATION` metadata), and GDAL's subdataset
/// descriptions with dimension names.
#[test]
fn hdfeos5_swaths() {
    let Some(p) = data("gdal_hdf5/dummy_HDFEOS_swath.h5") else { return };
    let container = open(&p);
    assert_eq!(
        subdataset_desc(&container, 1),
        "[(Band=2)x(AlongTrack=3)x(CrossTrack=4)] //HDFEOS/SWATHS/MySwath/Data_Fields/MyDataField (8-bit unsigned character)"
    );
    let ds = open(&format!("HDF5:\"{p}\"://HDFEOS/SWATHS/MySwath/Data_Fields/MyDataField"));
    assert_eq!((ds.raster.cols, ds.raster.rows, ds.band_count()), (4, 3, 2));
    let g = ds.geolocation.expect("geolocation arrays");
    assert_eq!(g.x_dataset, format!("HDF5:\"{p}\"://HDFEOS/SWATHS/MySwath/Geolocation_Fields/Longitude"));
    assert_eq!(g.y_dataset, format!("HDF5:\"{p}\"://HDFEOS/SWATHS/MySwath/Geolocation_Fields/Latitude"));
    assert_eq!((g.x_band, g.y_band, g.pixel_offset, g.pixel_step, g.line_offset, g.line_step), (1, 1, 0.0, 1.0, 0.0, 1.0));
    assert!(g.pixel_center && g.srs.contains("AXIS[\"Latitude\",NORTH]"));
    let items = g.items();
    assert_eq!(items.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>()[1..5], ["X_DATASET", "X_BAND", "Y_DATASET", "Y_BAND"]);
    // The longitudes are a raster of their own, which reads back.
    let lon = open(&g.x_dataset);
    assert_eq!((lon.raster.cols, lon.raster.rows), (4, 3));
}

/// A swath field's dimension that maps to a geolocation dimension other than the longitudes'
/// holds its bands: here the `Time` geolocation field is made to run along `Band` (the structural
/// metadata of a copy of the file edited in place, same length).
#[test]
fn hdfeos5_swath_bands_on_another_geolocation_dimension() {
    let Some(p) = data("gdal_hdf5/dummy_HDFEOS_swath.h5") else { return };
    let mut bytes = std::fs::read(&p).unwrap();
    let from = "GeoFieldName=\"Time\"";
    let at = bytes.windows(from.len()).position(|w| w == from.as_bytes()).expect("the Time geolocation field");
    for (old, new) in
        [("DimList=(\"AlongTrack\")", "DimList=(\"Band\")      "), ("MaxdimList=(\"AlongTrack\")", "MaxdimList=(\"Band\")      ")]
    {
        let i = at + bytes[at..].windows(old.len()).position(|w| w == old.as_bytes()).expect(old);
        bytes[i..i + new.len()].copy_from_slice(new.as_bytes());
    }
    let dir = tempfile::tempdir().unwrap();
    let copy = dir.path().join("swath.h5");
    std::fs::write(&copy, bytes).unwrap();
    let ds = open(&format!("HDF5:\"{}\"://HDFEOS/SWATHS/MySwath/Data_Fields/MyDataField", copy.display()));
    assert_eq!((ds.raster.cols, ds.raster.rows, ds.band_count()), (4, 3, 2));
    assert!(ds.geolocation.is_some());
    let whole = open(&format!("HDF5:\"{p}\"://HDFEOS/SWATHS/MySwath/Data_Fields/MyDataField"));
    assert_eq!(ds.raster.data_u8().unwrap(), whole.raster.data_u8().unwrap());
}

/// Complex (compound) HDF5 datasets: one complex band of CFloat32 as GDAL reads it, real and
/// imaginary parts as bands; statistics of the real parts.
#[test]
fn hdf5_complex_datasets() {
    let Some(p) = data("gdal_hdf5/complex.h5") else { return };
    let container = open(&p);
    assert_eq!(subdataset_desc(&container, 2), "[5x5] //f32 (complex, 32-bit floating-point)");
    // GDAL reads k+kj in f16, 2k+2kj in f32, 3k+3kj in f64 (as the file holds them).
    for (name, t, step) in [("f16", "CFloat32", 1.0), ("f32", "CFloat32", 2.0), ("f64", "CFloat64", 3.0)] {
        let ds = open(&format!("HDF5:\"{p}\"://{name}"));
        assert!(ds.complex, "{name}");
        assert_eq!((ds.band_count(), ds.raster.bands), (1, 2), "{name}");
        assert_eq!(ds.data_type_name(), t, "{name}");
        let v = ds.raster.data.to_f64_vec();
        let expected: Vec<f64> = (0..25).map(|k| f64::from(k) * step).collect();
        assert_eq!(&v[..25], &expected[..], "{name} real parts");
        assert_eq!(&v[25..], &expected[..], "{name} imaginary parts");
        let info = terrio::info::raster_info(&ds, &terrio::info::InfoOptions { statistics: true, ..Default::default() });
        assert_eq!(info.band_count, 1);
        let s = info.bands[0].statistics.unwrap();
        assert_eq!((s.min, s.max, s.mean), (0.0, 24.0 * step, 12.0 * step), "{name}");
        // The same through a lazy raster held in memory (as the npm package summarizes it).
        let mut lazy = terrio::open_raster_lazy(&format!("HDF5:\"{p}\"://{name}")).unwrap();
        for statistics in [false, true] {
            let info = terrio::info::lazy_raster_info(&mut lazy, &terrio::info::InfoOptions { statistics, ..Default::default() }).unwrap();
            assert_eq!((info.band_count, info.bands.len()), (1, 1), "{name}");
            assert_eq!(info.bands[0].data_type, t, "{name}");
        }
    }
}

/// Complex rasters written as complex GeoTIFF samples (`SampleFormat` 6, GDAL's CFloat32).
#[test]
fn complex_geotiff_written() {
    let Some(p) = data("gdal_hdf5/complex.h5") else { return };
    let ds = open(&format!("HDF5:\"{p}\"://f32"));
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("c.tif");
    terrio::write_raster_dataset(&ds, out.to_str().unwrap(), &Default::default()).unwrap();
    let bytes = std::fs::read(&out).unwrap();
    let dec = tiff::decoder::Decoder::new(std::io::Cursor::new(bytes));
    let mut dec = dec.unwrap();
    let format = dec.find_tag_unsigned_vec::<u16>(tiff::tags::Tag::SampleFormat).unwrap().unwrap();
    let bits = dec.find_tag_unsigned_vec::<u16>(tiff::tags::Tag::BitsPerSample).unwrap().unwrap();
    assert_eq!((format, bits), (vec![6], vec![64]));
}

/// COSMO-SkyMed: the geocoded product's UTM projection and geotransform, WGS 84 for the others,
/// as GDAL reads them.
#[test]
fn cosmo_skymed_georeferencing() {
    let Some(gec) = data("gdal_hdf5/CSK_GEC.h5") else { return };
    let ds = open(&format!("HDF5:\"{gec}\"://S01/SBI"));
    assert_eq!(ds.crs().epsg, Some(32633));
    assert_gt(&ds, [275592.5, 2.5, 0.0, 4998152.5, 0.0, -2.5], "CSK GEC");
    let dgm = open(&format!("HDF5:\"{}\"://S01/SBI", data("gdal_hdf5/CSK_DGM.h5").unwrap()));
    assert_eq!(dgm.crs().epsg, Some(4326));
}

/// Groups that contain themselves (hard links to an ancestor) are walked once.
#[test]
fn recursive_groups_terminate() {
    let Some(p) = data("gdal_hdf5/recursive_groups.h5") else { return };
    let start = std::time::Instant::now();
    // No raster in it (GDAL opens an empty container): an error, quickly.
    assert!(terrio::open_raster(&p).is_err());
    assert!(start.elapsed().as_secs() < 10);
}

/// netCDF geolocation arrays, as GDAL's netCDF driver finds them.
#[test]
fn netcdf_geolocation_arrays() {
    let Some(dir) = data("gdal_netcdf") else { return };
    let geoloc = |name: &str| {
        let p = format!("{dir}/{name}");
        let ds = terrio::open_raster(&p).unwrap_or_else(|e| panic!("{name}: {e}"));
        let g = ds.geolocation.clone().unwrap_or_else(|| panic!("{name}: no geolocation"));
        (p, ds, g)
    };
    // CF `coordinates`.
    let (p, _, g) = geoloc("sentinel5p_fake.nc");
    assert_eq!((g.x_dataset, g.y_dataset), (format!("NETCDF:\"{p}\":longitude"), format!("NETCDF:\"{p}\":latitude")));
    // Irregular longitude and latitude axes: no geotransform, no CRS.
    let (p, ds, g) = geoloc("GLMELT_4X5.OCN.nc");
    assert_eq!(g.x_dataset, format!("NETCDF:\"{p}\":lon"));
    assert_eq!(ds.crs().epsg, None);
    assert_eq!(ds.geo_transform()[1], 1.0);
    // NASA ocean color level 2 and EMIT.
    let snpp = format!("{dir}/fake_SNPP_VIIRS.20230406T024200.L2.OC.NRT.nc");
    let ds = open(&format!("NETCDF:\"{snpp}\":/geophysical_data/aot_862"));
    assert_eq!(ds.geolocation.unwrap().x_dataset, format!("NETCDF:\"{snpp}\":/navigation_data/longitude"));
    let emit = format!("{dir}/fake_EMIT_L2B_MIN.nc");
    let ds = open(&format!("NETCDF:\"{emit}\":some_var"));
    assert_eq!(ds.geolocation.unwrap().y_dataset, format!("NETCDF:\"{emit}\":/location/lat"));
    // No CRS from longitude and latitude axes alone.
    assert_eq!(open(&format!("{dir}/cf_lon_lat_with_coordinates_no_crs.nc")).crs().epsg, None);
    // A netCDF-4 variable written without fill value has no nodata value.
    assert_eq!(open(&format!("{dir}/uint16_netcdf4_without_fill.nc")).nodata(), None);
}

/// netCDF variables of a trailing `bands` dimension, as EMIT's radiance and reflectance
/// (`downtrack, crosstrack, bands`), and their variants (`scripts/make_netcdf_bands_fixtures.py`):
/// the bands, rows, columns, pixels, geotransform and `GEOLOCATION` items GDAL reads of them.
#[test]
fn netcdf_trailing_bands() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data/netcdf_bands");
    let text = std::fs::read_to_string(dir.join("expected.json")).unwrap();
    let expected: serde_json::Value = serde_json::from_str(&text).unwrap();
    for (case, e) in expected.as_object().unwrap() {
        let (file, var) = case.split_once(':').unwrap();
        let path = dir.join(file).to_string_lossy().into_owned();
        let ds = open(&format!("NETCDF:\"{path}\":{var}"));
        let size = |k: &str| e[k].as_u64().unwrap() as usize;
        assert_eq!((ds.band_count(), ds.raster.rows, ds.raster.cols), (size("count"), size("height"), size("width")), "{case}");
        let values: Vec<f64> = e["values"].as_array().unwrap().iter().map(|v| v.as_f64().unwrap()).collect();
        assert_eq!(ds.raster.data.to_f64_vec(), values, "{case}");
        if let Some(gt) = e["geotransform"].as_array() {
            let gt: Vec<f64> = gt.iter().map(|v| v.as_f64().unwrap()).collect();
            assert_gt(&ds, gt.try_into().unwrap(), case);
        } else {
            // None: terrio's top-left pixel corner at (0, rows), one unit per pixel.
            assert_gt(&ds, [0.0, 1.0, 0.0, ds.raster.rows as f64, 0.0, -1.0], case);
        }
        let mut items: Vec<(String, String)> =
            ds.geolocation.map(|g| g.items()).unwrap_or_default().into_iter().map(|(k, v)| (k, v.replace(&path, "<file>"))).collect();
        items.sort();
        let gdal: Vec<(String, String)> =
            e["geolocation"].as_object().unwrap().iter().map(|(k, v)| (k.clone(), v.as_str().unwrap().to_string())).collect();
        assert_eq!(items, gdal, "{case}");
    }
}

/// netCDF-4 variables and groups (`scripts/make_netcdf_order_fixtures.py`): defined in reverse
/// name order with object headers out of that order, listed in definition order; written without
/// link creation order, listed in name order. The subdatasets as GDAL 3.12.2 lists them, in
/// `expected.json`.
#[test]
fn netcdf4_variable_order() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data/netcdf_order");
    let text = std::fs::read_to_string(dir.join("expected.json")).unwrap();
    let expected: serde_json::Value = serde_json::from_str(&text).unwrap();
    for (file, gdal) in expected.as_object().unwrap() {
        let path = dir.join(file).to_string_lossy().into_owned();
        let terrio::info::Info::Raster(info) = terrio::info::info_path(&path, &Default::default()).unwrap() else {
            panic!("{file}: not a raster")
        };
        let names: Vec<&str> = info.subdatasets.iter().map(|s| s.name.rsplit(':').next().unwrap()).collect();
        let gdal: Vec<&str> = gdal.as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
        assert_eq!(names, gdal, "{file}");
    }
}

/// Classic formats retain netCDF variable-ID order. Classic and 64-bit offset were checked
/// against GDAL 3.13.3; it does not recognize this CDF5 fixture, checked against netCDF4's IDs.
#[test]
fn classic_netcdf_variables_keep_definition_order() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data/netcdf_order");
    for name in ["classic_order.nc", "offset64_order.nc", "cdf5_order.nc"] {
        let path = dir.join(name).to_string_lossy().into_owned();
        let terrio::info::Info::Raster(info) = terrio::info::info_path(&path, &Default::default()).unwrap() else {
            panic!("{name}: not a raster")
        };
        let names: Vec<_> = info.subdatasets.iter().map(|s| s.name.rsplit(':').next().unwrap()).collect();
        assert_eq!(names, ["zulu", "alpha", "middle"], "{name}");
    }
}

/// An unqualified multi-variable open selects the first data variable in listing order.
/// GDAL 3.13.3 exposes only a zero-band container for this file; Terrio intentionally also
/// provides the first raster. Its samples and nodata match GDAL's explicit `zulu` subdataset.
#[test]
fn netcdf_default_raster_follows_definition_order() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data/netcdf_order/definition_order.nc");
    let implicit = open(&path.to_string_lossy());
    let explicit = open(&format!("NETCDF:\"{}\":zulu", path.display()));
    assert_eq!(implicit.nodata(), Some(-1.0));
    assert_eq!(implicit.raster.data.to_f64_vec(), vec![2.0, 3.0, 0.0, 1.0]);
    assert_eq!(implicit.raster.data.to_f64_vec(), explicit.raster.data.to_f64_vec());
    assert_eq!(implicit.geo_transform(), explicit.geo_transform());
    assert_eq!(implicit.crs().epsg, explicit.crs().epsg);
}

/// `Short` variables flagged `_Unsigned` whose `valid_range`, or `valid_min` and `valid_max`, hold
/// `[9200, -9536]` in the variable's signed type, as GOES ABI L2 products do
/// (`scripts/make_netcdf_unsigned_fixtures.py`): the bounds are read as unsigned too (9200 to
/// 56000), so only the pixels outside them are nodata, as GDAL 3.12.2 reads them. The expected
/// pixels, the bottom row first as for any file without a geotransform, are in `expected.json`,
/// which the script writes.
#[test]
fn netcdf_unsigned_valid_range() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data/netcdf_unsigned");
    let text = std::fs::read_to_string(dir.join("expected.json")).unwrap();
    let expected: serde_json::Value = serde_json::from_str(&text).unwrap();
    let path = dir.join("valid_range.nc");
    for var in ["valid_range", "valid_min_max"] {
        let ds = open(&format!("NETCDF:\"{}\":{var}", path.display()));
        assert_eq!(ds.data_type_name(), "UInt16", "{var}");
        assert_eq!(ds.nodata(), Some(65535.0), "{var}");
        let gdal: Vec<f64> = expected[var].as_array().unwrap().iter().map(|v| v.as_f64().unwrap()).collect();
        assert_eq!(ds.raster.data.to_f64_vec(), gdal, "{var}");
    }
}

/// `Int64` variables flagged `_Unsigned`, which GDAL reads as `Int64` (with netCDF's default
/// nodata without `_FillValue`), and `Short` variables whose
/// `valid_range`, or `valid_min` and `valid_max`, are inverted (`[10, -10]`, or `[-100, 100]` read
/// as unsigned), which GDAL ignores (`scripts/make_netcdf_int64_unsigned_fixtures.py`): the pixels
/// and nodata GDAL 3.12.2 reads.
#[test]
fn netcdf_int64_unsigned_and_inverted_ranges() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data/netcdf_int64_unsigned/ranges.nc");
    // GDAL's pixels, the bottom row first as for any file without a geotransform: none masked.
    let signed = [-9.0, -2.0, -1.0, 30000.0, 5.0, 10.0, 1000.0, -10.0];
    let unsigned = [65527.0, 65534.0, 65535.0, 30000.0, 5.0, 10.0, 1000.0, 65526.0];
    for (var, data_type, nodata, gdal) in [
        ("int64_unsigned", "Int64", -1.0, signed),
        ("int64_unsigned_inverted_range", "Int64", -1.0, signed),
        ("short_inverted_range", "Int16", -1.0, signed),
        ("short_inverted_min_max", "Int16", -1.0, signed),
        ("short_unsigned_straddling_range", "UInt16", 65535.0, unsigned),
        ("int64_unsigned_default_fill", "Int64", -9223372036854775806.0, signed),
    ] {
        let ds = open(&format!("NETCDF:\"{}\":{var}", path.display()));
        assert_eq!(ds.data_type_name(), data_type, "{var}");
        assert_eq!(ds.nodata(), Some(nodata), "{var}");
        assert_eq!(ds.raster.data.to_f64_vec(), gdal, "{var}");
    }
}

/// NASA HDF-EOS5 products (fetched with Earthdata Login credentials only): the georeferencing GDAL
/// reports.
#[test]
fn nasa_hdfeos5_products() {
    if let Some(p) = data("hdfeos5/VNP46A2.A2022365.h11v09.002.2025135012224.h5") {
        // VIIRS Black Marble: a geographic grid.
        let ds = open(&format!("HDF5:\"{p}\"://HDFEOS/GRIDS/VIIRS_Grid_DNB_2d/Data_Fields/DNB_BRDF-Corrected_NTL"));
        assert_eq!(ds.crs().epsg, Some(4326));
        assert_gt(&ds, [-70.0, 10.0 / 2400.0, 0.0, 0.0, 0.0, -10.0 / 2400.0], "VNP46A2");
    }
    if let Some(p) = data("hdfeos5/VNP09GA.A2026284.h01v11.002.2026286234935.h5") {
        // VIIRS surface reflectance: a sinusoidal grid on MODIS's sphere.
        let ds = open(&format!("HDF5:\"{p}\"://HDFEOS/GRIDS/VIIRS_Grid_1km_2D/Data_Fields/SensorAzimuth_1"));
        assert_eq!(ds.crs().epsg, None);
        assert_gt(
            &ds,
            [-18903158.834332998842001, 926.625433054997870, 0.0, -2223901.039332999847829, 0.0, -926.625433055833355],
            "VNP09GA",
        );
    }
    if let Some(p) = data("hdfeos5/AMSR_U2_L3_SeaIce12km_B04_20250831.he5") {
        // AMSR2 sea ice: polar stereographic grids (XDim and YDim given as the grid's sizes).
        let ds = open(&format!("HDF5:\"{p}\"://HDFEOS/GRIDS/NpPolarGrid12km/Data_Fields/SI_12km_NH_18H_ASC"));
        assert_gt(&ds, [-3850000.0, 12500.0, 0.0, 5850000.0, 0.0, -12500.0], "AU_SI12");
        let proj = ds.crs().proj4.unwrap_or_default();
        assert!(proj.contains("+lat_ts=70") && proj.contains("+lon_0=-45") && proj.contains("+R=6378273"), "{proj}");
    }
    if let Some(p) = data("hdfeos5/AMSR_U2_L2_Rain_V02_202508312319_A.he5") {
        // AMSR2 precipitation: a swath.
        let container = open(&p);
        assert_eq!(
            subdataset_desc(&container, 1),
            "[(nscans=1980)x(npixs=392)] //HDFEOS/SWATHS/AMSR2_L1R/Data_Fields/CloudWaterPath (32-bit floating-point)"
        );
        let ds = open(&format!("HDF5:\"{p}\"://HDFEOS/SWATHS/AMSR2_L1R/Data_Fields/CloudWaterPath"));
        assert_eq!(ds.geolocation.unwrap().x_dataset, format!("HDF5:\"{p}\"://HDFEOS/SWATHS/AMSR2_L1R/Geolocation_Fields/Longitude"));
    }
}

/// Rasters written into netCDF-4 groups, read back by their group paths.
#[test]
fn netcdf_groups_written() {
    let make = |v: f32| {
        let cfg = terrio::RasterConfig {
            cols: 6,
            rows: 4,
            bands: 1,
            x_min: 500_000.0,
            y_min: 4_100_000.0,
            cell_size: 30.0,
            nodata: -9999.0,
            data_type: terrio::DataType::F32,
            crs: terrio::crs::SpatialRef::from_epsg(32613).unwrap().to_crs_info(),
            ..Default::default()
        };
        let data = terrio::raster::RasterData::F32((0..24).map(|i| i as f32 * v).collect());
        RasterDataset::new(terrio::Raster::from_data_native(cfg, data).unwrap(), true)
    };
    let (a, b) = (make(1.0), make(2.0));
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("groups.nc").to_string_lossy().into_owned();
    terrio::write_netcdf_groups(&[("/terrain/a", &a), ("/terrain/b", &b)], &path, &Default::default()).unwrap();
    for (group, src) in [("/terrain/a", &a), ("/terrain/b", &b)] {
        let back = open(&format!("NETCDF:\"{path}\":{group}/Band1"));
        assert_eq!(back.raster.data.to_f64_vec(), src.raster.data.to_f64_vec(), "{group}");
        assert_eq!(back.crs().epsg, Some(32613), "{group}");
        assert_eq!(back.geo_transform(), src.geo_transform(), "{group}");
        assert_eq!(back.nodata(), Some(-9999.0), "{group}");
    }
    // One raster in a group, with the GROUP creation option.
    let one = dir.path().join("one.nc").to_string_lossy().into_owned();
    let options = terrio::RasterWriteOptions { creation_options: vec![("GROUP".into(), "/science/grid".into())], ..Default::default() };
    terrio::write_raster_dataset(&a, &one, &options).unwrap();
    assert_eq!(open(&format!("NETCDF:\"{one}\":/science/grid/Band1")).raster.data.to_f64_vec(), a.raster.data.to_f64_vec());
    // Classic formats have no groups.
    let options = terrio::RasterWriteOptions {
        creation_options: vec![("GROUP".into(), "/g".into()), ("FORMAT".into(), "NC".into())],
        ..Default::default()
    };
    assert!(terrio::write_raster_dataset(&a, &one, &options).is_err());
    // Appended to an existing file, group by group: the rasters already there are kept.
    let appended = dir.path().join("appended.nc").to_string_lossy().into_owned();
    let co = |group: &str, append: bool| terrio::RasterWriteOptions {
        creation_options: [("GROUP".to_string(), group.to_string())]
            .into_iter()
            .chain(append.then(|| ("APPEND_SUBDATASET".to_string(), "YES".to_string())))
            .collect(),
        ..Default::default()
    };
    terrio::write_raster_dataset(&a, &appended, &co("/first", false)).unwrap();
    terrio::write_raster_dataset(&b, &appended, &co("/second/b", true)).unwrap();
    terrio::write_raster_dataset(&a, &appended, &co("/", true)).unwrap();
    for (group, src) in [("/first", &a), ("/second/b", &b), ("", &a)] {
        let back = open(&format!("NETCDF:\"{appended}\":{group}/Band1"));
        assert_eq!(back.raster.data.to_f64_vec(), src.raster.data.to_f64_vec(), "{group}");
        assert_eq!(back.geo_transform(), src.geo_transform(), "{group}");
    }
    // A group already holding a raster.
    assert!(terrio::write_raster_dataset(&b, &appended, &co("/first", true)).is_err());
    // In memory too.
    let bytes = terrio::memory::write_netcdf_groups_bytes(&[("/x", &a), ("/y", &b)], &Default::default()).unwrap();
    std::fs::write(dir.path().join("mem.nc"), bytes).unwrap();
    let mem = dir.path().join("mem.nc").to_string_lossy().into_owned();
    assert_eq!(open(&format!("NETCDF:\"{mem}\":/y/Band1")).raster.data.to_f64_vec(), b.raster.data.to_f64_vec());
}

/// Appending to a netCDF file through a link keeps the link and the file's permissions, and
/// touches no file that is already called like the temporary one.
#[test]
#[cfg(unix)]
fn netcdf_append_keeps_links_and_permissions() {
    use std::os::unix::fs::PermissionsExt;
    let cfg = terrio::RasterConfig {
        cols: 6,
        rows: 4,
        bands: 1,
        x_min: 500_000.0,
        y_min: 4_100_000.0,
        cell_size: 30.0,
        nodata: -9999.0,
        data_type: terrio::DataType::F32,
        crs: terrio::crs::SpatialRef::from_epsg(32613).unwrap().to_crs_info(),
        ..Default::default()
    };
    let data = terrio::raster::RasterData::F32((0..24).map(|i| i as f32).collect());
    let a = RasterDataset::new(terrio::Raster::from_data_native(cfg, data).unwrap(), true);
    let co = |group: &str, append: bool| terrio::RasterWriteOptions {
        creation_options: [("GROUP".to_string(), group.to_string())]
            .into_iter()
            .chain(append.then(|| ("APPEND_SUBDATASET".to_string(), "YES".to_string())))
            .collect(),
        ..Default::default()
    };
    let mut failures = Vec::new();
    for staged_is_link in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.nc").to_string_lossy().into_owned();
        let link = dir.path().join("link.nc").to_string_lossy().into_owned();
        terrio::write_raster_dataset(&a, &real, &co("/first", false)).unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let victim = dir.path().join("victim.bin");
        std::fs::write(&victim, b"keep me").unwrap();
        // The name the append used to write to first.
        let staged = format!("{link}.tmp-{}", std::process::id());
        if staged_is_link {
            std::os::unix::fs::symlink(&victim, &staged).unwrap();
        } else {
            std::fs::write(&staged, b"keep me").unwrap();
        }
        terrio::write_raster_dataset(&a, &link, &co("/second", true)).unwrap();
        let what = format!("staged name is a link: {staged_is_link}");
        let mut check = |ok: bool, claim: &str| {
            if !ok {
                failures.push(format!("{what}: {claim}"));
            }
        };
        check(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink(), "the link stays");
        check(std::fs::metadata(&link).unwrap().permissions().mode() & 0o777 == 0o600, "permissions are kept");
        check(std::fs::read(&victim).is_ok_and(|b| b == b"keep me"), "the file the temporary name linked to is untouched");
        check(std::fs::read(&staged).is_ok_and(|b| b == b"keep me"), "the file at the temporary name is untouched");
        check(terrio::open_raster(&format!("NETCDF:\"{real}\":/second/Band1")).is_ok(), "the target holds the appended raster");
    }
    assert!(failures.is_empty(), "{failures:#?}");
}
