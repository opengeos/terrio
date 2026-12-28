// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! HDF4 files through the public API: `tests/data/hdf4/grids.hdf`, whose fields hold the numbers
//! from 0 on in the order of the file, opened in each way a dataset can be. What `gdalinfo` and
//! `gdal_translate` of GDAL 3.13.4 say of the same file is in `expected.txt` there, but for the
//! differences `drivers/hdf4/mod.rs` lists.

use terrio::formats::RasterDriver;
use terrio::raster::DataType;
use terrio::{LazyRaster, Window, WindowOptions};

#[cfg(feature = "remote")]
#[path = "common/serve.rs"]
mod serve;

fn fixture(name: &str) -> String {
    format!("{}/tests/data/{name}", env!("CARGO_MANIFEST_DIR"))
}

fn grid(file: &str, grid: &str, field: &str) -> String {
    format!(r#"HDF4_EOS:EOS_GRID:"{file}":"{grid}":{field}"#)
}

fn values(name: &str) -> Vec<f64> {
    terrio::open_raster(name).unwrap().raster.data.to_f64_vec()
}

#[test]
fn a_file_lists_its_fields_as_gdal_does() {
    let file = fixture("hdf4/grids.hdf");
    let raster = LazyRaster::open(&file).unwrap();
    assert_eq!(raster.driver(), RasterDriver::HDF4);
    let expected = std::fs::read_to_string(fixture("hdf4/expected.txt")).unwrap();
    let found = &raster.header().raster.metadata;
    for (n, line) in expected.lines().enumerate() {
        let (name, description) = line.split_once('\t').unwrap();
        let value = |kind: &str| found.iter().find(|(k, _)| *k == format!("SUBDATASET_{}_{kind}", n + 1)).map(|(_, v)| v.as_str());
        assert_eq!(value("NAME"), Some(name.replace("grids.hdf", &file).as_str()));
        assert_eq!(value("DESC"), Some(description));
    }
    assert!(!found.iter().any(|(k, _)| k == "SUBDATASET_13_NAME"));
}

#[test]
fn a_field_has_the_grid_and_the_band_of_its_attributes() {
    let raster = terrio::open_raster(&grid(&fixture("hdf4/grids.hdf"), "MOD Grid", "yx")).unwrap();
    let r = &raster.raster;
    assert_eq!((r.cols, r.rows, r.bands, r.data_type, r.nodata), (12, 10, 1, DataType::I16, -7.0));
    let [x, width, _, y, _, height] = raster.geo_transform();
    assert_eq!((x, y), (-8_895_604.157_333, 4_447_802.078_667));
    assert!((width - 92_662.543_305_5).abs() < 1e-6 && (height + 111_195.051_966_7).abs() < 1e-6);
    let band = &raster.band_metadata[0];
    // The 32-bit number as GDAL writes it.
    assert_eq!((band.scale, band.offset), (Some(0.100_000_001_5), Some(0.0)));
    assert_eq!((band.unit.as_deref(), band.description.as_deref()), (Some("K"), Some("Temperature")));
    let metadata = |key: &str| r.metadata.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str());
    assert_eq!((metadata("level"), metadata("HDFEOSVersion"), metadata("_FV_yx")), (Some("1.5"), Some("HDFEOS_V2.20"), None));
    let crs = |g: &str, field: &str| terrio::open_raster(&grid(&fixture("hdf4/grids.hdf"), g, field)).unwrap().raster.crs;
    assert_eq!((crs("Degrees", "ll").epsg, crs("Zone 18", "u").epsg), (Some(4326), Some(32618)));
    // Text that is no number is no nodata.
    let text = terrio::open_raster(&grid(&fixture("hdf4/grids.hdf"), "MOD Grid", "xy")).unwrap();
    assert!(!text.has_nodata);
}

#[test]
fn bands_are_found_wherever_their_dimension_is() {
    let file = fixture("hdf4/grids.hdf");
    let field = |name: &str| values(&grid(&file, "MOD Grid", name));
    /// The number at a column, row and band of 12 by 10 by `bands`.
    fn expected(bands: usize, at: impl Fn(usize, usize, usize) -> usize) -> Vec<f64> {
        (0..bands * 120).map(|n| at(n % 12, n / 12 % 10, n / 120) as f64).collect()
    }
    assert_eq!(field("yx"), expected(1, |x, y, _| y * 12 + x));
    assert_eq!(field("xy"), expected(1, |x, y, _| x * 10 + y));
    assert_eq!(field("byx"), expected(3, |x, y, b| (b * 10 + y) * 12 + x));
    assert_eq!(field("yxb"), expected(3, |x, y, b| (y * 12 + x) * 3 + b));
    assert_eq!(field("ybx"), expected(3, |x, y, b| (y * 3 + b) * 12 + x));
    assert_eq!(field("bayx"), expected(12, |x, y, b| (b * 10 + y) * 12 + x));
    // One dataset holds these three.
    assert_eq!(field("merged a"), expected(1, |x, y, _| y * 12 + x));
    assert_eq!(field("merged b"), expected(3, |x, y, b| 120 + (b * 10 + y) * 12 + x));
    assert_eq!(field("merged c"), expected(1, |x, y, _| 480 + y * 12 + x));
    // Some bands of a window, in another order.
    let mut raster = LazyRaster::open(&grid(&file, "MOD Grid", "yxb")).unwrap();
    let options = WindowOptions { bands: vec![3, 1], ..Default::default() };
    let window = raster.read_window(Window::new(2, 4, 3, 2), &options).unwrap().raster.data.to_f64_vec();
    let at = |x: usize, y: usize, b: usize| ((y * 12 + x) * 3 + b) as f64;
    let wanted: Vec<f64> = [2, 0].iter().flat_map(|&b| (4..6).flat_map(move |y| (2..5).map(move |x| at(x, y, b)))).collect();
    assert_eq!(window, wanted);
}

#[test]
fn bytes_in_memory_read_as_the_file_does() {
    let bytes = std::fs::read(fixture("hdf4/grids.hdf")).unwrap();
    for (grid_name, field) in [("MOD Grid", "ybx"), ("Zone 18", "u")] {
        let file = terrio::open_raster(&grid(&fixture("hdf4/grids.hdf"), grid_name, field)).unwrap();
        let memory = terrio::memory::open_raster_bytes(bytes.clone(), &grid("upload.hdf", grid_name, field)).unwrap();
        assert_eq!(memory.driver, RasterDriver::HDF4);
        assert_eq!(memory.raster.data.to_f64_vec(), file.raster.data.to_f64_vec());
        assert_eq!(memory.geo_transform(), file.geo_transform());
    }
    let format = terrio::inspection::identify_bytes(&bytes, "upload").unwrap();
    assert_eq!(format.driver, "HDF4");
}

/// `.hdf` names files of three formats: the content says which, and one named for another format
/// still opens.
#[cfg(feature = "netcdf-hdf5")]
#[test]
fn the_content_of_an_hdf_file_says_its_format() {
    let dir = tempfile::tempdir().unwrap();
    let copied = |from: &str, to: &str| {
        let path = dir.path().join(to);
        std::fs::copy(fixture(from), &path).unwrap();
        path.to_str().unwrap().to_string()
    };
    for (from, to, driver) in [
        ("hdf4/grids.hdf", "a.hdf", RasterDriver::HDF4),
        ("hdf4/grids.hdf", "a", RasterDriver::HDF4),
        ("hdf5_layouts.h5", "b.hdf", RasterDriver::HDF5),
        ("hdf5_user_block.h5", "c.hdf", RasterDriver::HDF5),
    ] {
        let path = copied(from, to);
        assert_eq!(LazyRaster::open(&path).unwrap().driver(), driver, "{to}");
        assert_eq!(terrio::open_raster(&path).unwrap().driver, driver, "{to}");
    }
}

/// Over HTTP, listing the fields and reading a window take the descriptions and the window's chunks.
#[cfg(feature = "remote")]
#[test]
fn a_remote_file_is_read_by_range() {
    let (url, requests, _) = serve::serve(fixture("hdf4").into());
    let name = grid(&format!("{url}/grids.hdf"), "MOD Grid", "byx");
    let mut remote = LazyRaster::open(&name).unwrap();
    let window = Window::new(3, 2, 5, 6);
    let read = |raster: &mut LazyRaster| raster.read_window(window, &Default::default()).unwrap().raster.data.to_f64_vec();
    let mut local = LazyRaster::open(&grid(&fixture("hdf4/grids.hdf"), "MOD Grid", "byx")).unwrap();
    assert_eq!(read(&mut remote), read(&mut local));
    let count = requests.load(std::sync::atomic::Ordering::Relaxed);
    assert!(count <= 4, "{count} requests for an 80 KB file");
}

/// GDAL keeps what HDF4 has no place for in attributes of its own.
#[test]
fn files_gdal_wrote_have_their_georeferencing_and_bands() {
    let whole = terrio::open_raster(&fixture("hdf4/by_gdal.hdf")).unwrap();
    assert_eq!(whole.geo_transform(), [400_000.0, 30.0, 0.0, 4_500_000.0, 0.0, -30.0]);
    assert_eq!((whole.raster.crs.epsg, whole.raster.bands), (Some(32618), 3));
    assert_eq!(whole.band_nodata, [Some(5.0), Some(6.0), Some(7.0)]);
    let descriptions: Vec<_> = whole.band_metadata.iter().map(|b| b.description.as_deref().unwrap()).collect();
    assert_eq!(descriptions, ["d0", "d1", "d2"]);
    assert_eq!(whole.raster.data.to_f64_vec(), (0..1800).map(|n| (n % 600 + n / 600 * 100) as f64).collect::<Vec<_>>());
    // A dataset for each band.
    let file = fixture("hdf4/by_gdal_bands.hdf");
    let listed = LazyRaster::open(&file).unwrap().header().raster.metadata;
    let name = format!(r#"HDF4_SDS:GDAL_HDF4:"{file}":2"#);
    assert!(listed.contains(&("SUBDATASET_3_NAME".into(), name.clone())));
    let band = terrio::open_raster(&name).unwrap();
    assert_eq!((band.raster.nodata, band.band_metadata[0].description.as_deref()), (7.0, Some("d2")));
    assert_eq!(band.raster.data.to_f64_vec()[..], whole.raster.data.to_f64_vec()[1200..]);
}

/// A mosaic names the file of a subdataset from where the VRT is, or in full when it is elsewhere.
#[test]
fn a_mosaic_of_fields_opens_from_its_vrt() {
    use terrio::ops::mosaic::{MosaicOptions, MosaicSource, build_vrt};
    let dir = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    let file = dir.path().join("grids.hdf");
    std::fs::copy(fixture("hdf4/grids.hdf"), &file).unwrap();
    let path = grid(file.to_str().unwrap(), "MOD Grid", "yx");
    let ds = terrio::open_raster(&path).unwrap();
    for (vrt_dir, relative) in [(dir.path(), true), (elsewhere.path(), false)] {
        let sources = [MosaicSource { path: path.clone(), ds: &ds }];
        let vrt = build_vrt(&sources, &MosaicOptions::default(), Some(vrt_dir)).unwrap();
        let out = vrt_dir.join("mosaic.vrt");
        vrt.write(out.to_str().unwrap()).unwrap();
        let text = std::fs::read_to_string(&out).unwrap();
        assert_eq!(text.contains("relativeToVRT=\"1\""), relative, "{text}");
        assert_eq!(values(out.to_str().unwrap()), ds.raster.data.to_f64_vec());
        assert_eq!(vrt.materialize(vrt_dir).unwrap().raster.data.to_f64_vec(), ds.raster.data.to_f64_vec());
    }
}

/// [`terrio::hdf4`] opens what [`LazyRaster::open`] does, from a path and from bytes, and only HDF4.
#[test]
fn the_hdf4_entry_opens_these_files_alone() {
    let file = fixture("hdf4/grids.hdf");
    let bytes = std::fs::read(&file).unwrap();
    let window = |mut raster: LazyRaster| {
        let all = Window::new(0, 0, raster.width(), raster.height());
        (raster.geo_transform(), raster.read_window(all, &WindowOptions::default()).unwrap().raster.data.to_f64_vec())
    };
    for name in [file.clone(), grid(&file, "MOD Grid", "ybx"), grid(&file, "Zone 18", "u")] {
        let whole = window(LazyRaster::open(&name).unwrap());
        assert_eq!(window(terrio::hdf4::open(&name).unwrap()), whole, "{name}");
        assert_eq!(window(terrio::hdf4::open_bytes(bytes.clone(), &name).unwrap()), whole, "{name}");
    }
    let names = |r: LazyRaster| r.subdatasets().into_iter().map(|s| s.name).collect::<Vec<_>>();
    assert_eq!(names(terrio::hdf4::open(&file).unwrap()).len(), 12);
    for error in [
        terrio::hdf4::open(&fixture("hdf4/expected.txt")).err().unwrap(),
        terrio::hdf4::open_bytes(b"II*\0\x08\0\0\0".to_vec(), "a.tif").err().unwrap(),
    ] {
        assert!(error.to_string().contains("is not an HDF4 file"), "{error}");
    }
    let missing = terrio::hdf4::open(&fixture("hdf4/none.hdf")).err().unwrap();
    assert!(matches!(missing, terrio::Error::Io(_)), "{missing}");
    assert!(terrio::hdf4::open_bytes(bytes[..100].to_vec(), "cut.hdf").is_err());

    // Archive members without a subdataset selector open directly, while non-HDF4 members fail cleanly.
    let dir = tempfile::tempdir().unwrap();
    let dir_err = terrio::hdf4::open(dir.path().to_str().unwrap()).err().unwrap();
    assert!(matches!(dir_err, terrio::Error::Io(_)), "{dir_err}");
    let zip_path = dir.path().join("bundle.zip");
    {
        let f = std::fs::File::create(&zip_path).unwrap();
        let mut archive = zip::ZipWriter::new(f);
        let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        archive.start_file("grids.hdf", opts).unwrap();
        std::io::Write::write_all(&mut archive, &bytes).unwrap();
        archive.start_file("note.txt", opts).unwrap();
        std::io::Write::write_all(&mut archive, b"not hdf4").unwrap();
        archive.finish().unwrap();
    }
    let member = format!("/vsizip/{}/grids.hdf", zip_path.display());
    assert_eq!(window(terrio::hdf4::open(&member).unwrap()), window(LazyRaster::open(&file).unwrap()));
    let bad_member = format!("/vsizip/{}/note.txt", zip_path.display());
    let err = terrio::hdf4::open(&bad_member).err().unwrap();
    assert!(err.to_string().contains("is not an HDF4 file"), "{err}");

    // Allow-list: `open_bytes` applies the same by-name policy as `open` and `open_raster_lazy_bytes`.
    struct PopScope;
    impl Drop for PopScope {
        fn drop(&mut self) {
            terrio::config::pop_scope();
        }
    }
    terrio::config::push_scope(std::collections::HashMap::from([("TERRIO_ALLOWED_DRIVERS".to_string(), Some("HDF4".to_string()))]));
    let _guard = PopScope;
    assert!(terrio::hdf4::open_bytes(bytes.clone(), "a.hdf").is_ok());
    assert!(terrio::hdf4::open_bytes(bytes.clone(), &grid("a.hdf", "MOD Grid", "ybx")).is_ok());
    let refused = terrio::hdf4::open_bytes(bytes, "a.tif").err().unwrap();
    assert!(matches!(refused, terrio::Error::Unsupported(_)), "{refused}");
}

/// Over HTTP, [`terrio::hdf4::open`] opens URLs without a `.hdf` extension and propagates server errors.
#[cfg(feature = "remote")]
#[test]
fn the_hdf4_entry_handles_remote_urls_without_extension_and_errors() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::copy(fixture("hdf4/grids.hdf"), dir.path().join("payload.dat")).unwrap();
    std::fs::write(dir.path().join("other.dat"), b"plain text").unwrap();
    let (url, _, _) = serve::serve(dir.path().to_path_buf());

    let mut remote = terrio::hdf4::open(&format!("{url}/payload.dat")).unwrap();
    let mut local = LazyRaster::open(&fixture("hdf4/grids.hdf")).unwrap();
    let all = Window::new(0, 0, local.width(), local.height());
    assert_eq!(
        remote.read_window(all, &WindowOptions::default()).unwrap().raster.data.to_f64_vec(),
        local.read_window(all, &WindowOptions::default()).unwrap().raster.data.to_f64_vec(),
    );

    let wrong = terrio::hdf4::open(&format!("{url}/other.dat")).err().unwrap();
    assert!(wrong.to_string().contains("is not an HDF4 file"), "{wrong}");

    let missing = terrio::hdf4::open(&format!("{url}/missing.hdf")).err().unwrap();
    assert!(matches!(missing, terrio::Error::Http(ref m) if m.contains("404")), "{missing}");
}
