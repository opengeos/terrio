//! The dataset metadata a JPEG 2000 file holds in the GDAL metadata box (an `xml ` box of
//! `<GDALMultiDomainMetadata>`, written by GDAL with `WRITE_METADATA=YES`), as GDAL reports it with
//! `GDAL_PAM_ENABLED=NO` (`gdalinfo -json -mdd all`, GDAL 3.12.1): the default domain's items and the
//! named domains, the same lazily, eagerly and from bytes, kept by a copy to GeoTIFF, and written
//! by terrio with `WRITE_METADATA=YES`. The fixture's provenance is in
//! `tests/data/jp2_gdal_metadata_box.provenance.md`.

use std::path::Path;

use terrio::{DataType, Raster, RasterConfig, RasterDataset, RasterWriteOptions};

fn fixture() -> String {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/jp2_gdal_metadata_box.jp2").to_str().unwrap().to_string()
}

fn pairs(items: &[(&str, &str)]) -> Vec<(String, String)> {
    items.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
}

/// A metadata domain: the band (`None` for the dataset), its name and its items.
type Domain = (Option<usize>, String, Vec<(String, String)>);

/// The fixture's dataset items, as gdalinfo lists them.
fn expected_items() -> Vec<(String, String)> {
    pairs(&[("DS_KEY", "ds_value"), ("ESCAPED", "a<b & \"c\""), ("NETCDF_DIM_time_VALUES", "{101,102}")])
}

/// The dataset domains other than `IMAGE_STRUCTURE`.
fn named(domains: &[Domain]) -> Vec<Domain> {
    domains.iter().filter(|(_, name, _)| name != "IMAGE_STRUCTURE").cloned().collect()
}

/// A copy of the fixture in a directory of its own, so no `.aux.xml` sidecar beside it adds items.
fn copy(dir: &Path) -> String {
    let path = dir.join("meta_box.jp2");
    std::fs::copy(fixture(), &path).unwrap();
    path.to_str().unwrap().to_string()
}

#[test]
fn gdal_metadata_box_matches_gdal() {
    let dir = tempfile::tempdir().unwrap();
    let path = copy(dir.path());
    let mut lazy = terrio::open_raster_lazy(&path).unwrap();
    let eager = terrio::open_raster(&path).unwrap();
    let read = lazy.read().unwrap();
    let bytes = terrio::memory::open_raster_lazy_bytes(std::fs::read(&path).unwrap(), "meta_box.jp2").unwrap();

    assert_eq!(lazy.metadata(), expected_items());
    let domain = vec![(None, "MY_DOMAIN".to_string(), pairs(&[("DOM_KEY", "dom_value")]))];
    assert_eq!(named(lazy.metadata_domains()), domain);
    assert_eq!(lazy.metadata_item("DOM_KEY", "MY_DOMAIN").as_deref(), Some("dom_value"));
    // The codestream, not the box, describes how the image is stored.
    assert_eq!(lazy.metadata_item("COMPRESSION_REVERSIBILITY", "IMAGE_STRUCTURE").as_deref(), Some("LOSSY"));
    // GDAL keeps band descriptions and items in a sidecar, not in the box.
    assert!(lazy.band_metadata().iter().all(|b| b.description.is_none() && b.items.is_empty()));
    for ds in [&eager, &read] {
        assert_eq!(ds.raster.metadata, expected_items());
        assert_eq!(named(&ds.metadata_domains), domain);
    }
    assert_eq!(bytes.metadata(), expected_items());
    assert_eq!(named(bytes.metadata_domains()), domain);

    let info = terrio::info::lazy_raster_info(&mut lazy, &Default::default()).unwrap();
    assert_eq!(info.metadata, expected_items());
}

#[test]
fn gdal_metadata_box_items_are_kept_by_a_geotiff_copy() {
    let dir = tempfile::tempdir().unwrap();
    let path = copy(dir.path());
    let out = dir.path().join("copy.tif");
    let out = out.to_str().unwrap();
    // As `terrio convert` copies it: streamed from the lazy reader, and from the eager one.
    terrio::open_raster_lazy(&path).unwrap().write(out, &Default::default()).unwrap();
    let eager = dir.path().join("eager.tif");
    terrio::write_raster_dataset(&terrio::open_raster(&path).unwrap(), eager.to_str().unwrap(), &Default::default()).unwrap();
    // gdal_translate meta_box.jp2 copy.tif keeps the default-domain items (and AREA_OR_POINT).
    for written in [out, eager.to_str().unwrap()] {
        let copied = terrio::open_raster_lazy(written).unwrap();
        let items: Vec<_> = copied.metadata().into_iter().filter(|(k, _)| k != "AREA_OR_POINT").collect();
        assert_eq!(items, expected_items(), "{written}");
    }
}

/// A two-band UInt16 dataset carrying `items`.
fn dataset(items: &[(&str, &str)]) -> RasterDataset {
    let cfg = RasterConfig { cols: 8, rows: 8, bands: 2, data_type: DataType::U16, ..Default::default() };
    let mut raster = Raster::from_data(cfg, (0..128).map(f64::from).collect()).unwrap();
    raster.metadata = pairs(items);
    let mut ds = RasterDataset::new(raster, false);
    ds.set_geo_transform([100.0, 1.0, 0.0, 200.0, 0.0, -1.0]);
    ds
}

#[test]
fn write_metadata_puts_the_items_in_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let ds = dataset(&[("Z_KEY", "z"), ("AREA_OR_POINT", "Area"), ("A_KEY", "a<&>\"")]);
    let boxed = dir.path().join("boxed.jp2");
    let options = RasterWriteOptions { creation_options: vec![("WRITE_METADATA".into(), "YES".into())], ..Default::default() };
    terrio::write_raster_dataset(&ds, boxed.to_str().unwrap(), &options).unwrap();
    // As GDAL's JP2OpenJPEG driver writes them: in the box, without AREA_OR_POINT, and not in a
    // sidecar.
    assert!(!dir.path().join("boxed.jp2.aux.xml").exists());
    let bytes = std::fs::read(&boxed).unwrap();
    assert!(bytes.windows(25).any(|w| w == b"<GDALMultiDomainMetadata>"));
    // Read as GDAL reads the box: its items sorted.
    let read = terrio::open_raster_lazy(boxed.to_str().unwrap()).unwrap();
    assert_eq!(read.metadata(), pairs(&[("A_KEY", "a<&>\""), ("Z_KEY", "z")]));

    // Without the option, the items are in the sidecar, and the file has no box.
    let plain = dir.path().join("plain.jp2");
    terrio::write_raster_dataset(&ds, plain.to_str().unwrap(), &Default::default()).unwrap();
    assert!(!std::fs::read(&plain).unwrap().windows(25).any(|w| w == b"<GDALMultiDomainMetadata>"));
    assert!(dir.path().join("plain.jp2.aux.xml").exists());
    assert_eq!(terrio::open_raster_lazy(plain.to_str().unwrap()).unwrap().metadata(), pairs(&[("A_KEY", "a<&>\""), ("Z_KEY", "z")]));

    // The resolution items GDAL keeps in a resolution box, which terrio does not write, stay in
    // the sidecar.
    let resolution = dir.path().join("resolution.jp2");
    let options = RasterWriteOptions { creation_options: vec![("WRITE_METADATA".into(), "YES".into())], ..Default::default() };
    terrio::write_raster_dataset(&dataset(&[("K", "v"), ("TIFFTAG_YRESOLUTION", "72")]), resolution.to_str().unwrap(), &options).unwrap();
    assert!(dir.path().join("resolution.jp2.aux.xml").exists());
    assert_eq!(
        terrio::open_raster_lazy(resolution.to_str().unwrap()).unwrap().metadata(),
        pairs(&[("K", "v"), ("TIFFTAG_YRESOLUTION", "72")])
    );

    // `WRITE_METADATA=NO`, and a dataset of no items but AREA_OR_POINT, write no box.
    let options = RasterWriteOptions { creation_options: vec![("WRITE_METADATA".into(), "NO".into())], ..Default::default() };
    let no = dir.path().join("no.jp2");
    terrio::write_raster_dataset(&ds, no.to_str().unwrap(), &options).unwrap();
    assert!(!std::fs::read(&no).unwrap().windows(25).any(|w| w == b"<GDALMultiDomainMetadata>"));
    let options = RasterWriteOptions { creation_options: vec![("WRITE_METADATA".into(), "YES".into())], ..Default::default() };
    let empty = dir.path().join("empty.jp2");
    terrio::write_raster_dataset(&dataset(&[("AREA_OR_POINT", "Area")]), empty.to_str().unwrap(), &options).unwrap();
    assert!(!std::fs::read(&empty).unwrap().windows(25).any(|w| w == b"<GDALMultiDomainMetadata>"));
}

#[test]
fn write_metadata_in_memory_puts_the_items_in_the_box_alone() {
    let ds = dataset(&[("Z_KEY", "z"), ("A_KEY", "a")]);
    let options = RasterWriteOptions { creation_options: vec![("WRITE_METADATA".into(), "YES".into())], ..Default::default() };
    let bytes = terrio::memory::write_raster_bytes(&ds, "boxed.jp2", &options).unwrap();
    // The items are in the box, so no `.aux.xml` repeats them: the output is the JP2 file itself,
    // not a zip of it and a sidecar.
    assert!(bytes.windows(25).any(|w| w == b"<GDALMultiDomainMetadata>"));
    assert!(!bytes.starts_with(b"PK"), "a sidecar was zipped with the file");
    let read = terrio::memory::open_raster_lazy_bytes(bytes, "boxed.jp2").unwrap();
    assert_eq!(read.metadata(), pairs(&[("A_KEY", "a"), ("Z_KEY", "z")]));
}

#[test]
fn gdal_metadata_box_after_the_codestream_is_read() {
    // GDAL 3.12.1 reads an `xml ` box that follows `jp2c`.
    let dir = tempfile::tempdir().unwrap();
    let plain = dir.path().join("plain.jp2");
    terrio::write_raster_dataset(&dataset(&[]), plain.to_str().unwrap(), &Default::default()).unwrap();
    let mut bytes = std::fs::read(&plain).unwrap();
    let xml = b"<GDALMultiDomainMetadata><Metadata><MDI key=\"AFTER\">yes</MDI></Metadata></GDALMultiDomainMetadata>\0";
    bytes.extend(((8 + xml.len()) as u32).to_be_bytes());
    bytes.extend(b"xml ");
    bytes.extend(xml);
    let after = dir.path().join("after.jp2");
    std::fs::write(&after, &bytes).unwrap();
    let lazy = terrio::open_raster_lazy(after.to_str().unwrap()).unwrap();
    assert_eq!(lazy.metadata(), pairs(&[("AFTER", "yes")]));
    let eager = terrio::open_raster(after.to_str().unwrap()).unwrap();
    assert_eq!(eager.raster.metadata, pairs(&[("AFTER", "yes")]));
    // The image still reads as written.
    let values = |r: &Raster| (0..128isize).map(|i| r.get(i / 64, i % 64 / 8, i % 8)).collect::<Vec<_>>();
    assert_eq!(values(&eager.raster), (0..128).map(f64::from).collect::<Vec<_>>());
}

#[test]
fn write_metadata_leaves_terrio_items_and_subdatasets_out() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("internal.jp2");
    let ds = dataset(&[("TERRIO#BAND_1_SCALE", "2"), ("SUBDATASET_1_NAME", "x"), ("SUBDATASET_1_DESC", "y"), ("K", "v")]);
    let options = RasterWriteOptions { creation_options: vec![("WRITE_METADATA".into(), "YES".into())], ..Default::default() };
    terrio::write_raster_dataset(&ds, path.to_str().unwrap(), &options).unwrap();
    // Neither the box nor a sidecar carries them, as a sidecar alone never did.
    let bytes = std::fs::read(&path).unwrap();
    assert!(!bytes.windows(7).any(|w| w == b"TERRIO#") && !bytes.windows(10).any(|w| w == b"SUBDATASET"));
    assert_eq!(terrio::open_raster_lazy(path.to_str().unwrap()).unwrap().metadata(), pairs(&[("K", "v")]));
    assert_eq!(terrio::open_raster(path.to_str().unwrap()).unwrap().raster.metadata, pairs(&[("K", "v")]));
}

#[test]
fn shared_handles_read_the_box_items_whole() {
    let dir = tempfile::tempdir().unwrap();
    let path = copy(dir.path());
    let mut lazy = terrio::open_raster_lazy(&path).unwrap();
    let before = lazy.read().unwrap();
    assert_eq!(before.raster.metadata, expected_items());
    // Both handles of a shared reader read whole as the reader did: the items and the named
    // domains of the box, not a window's `AREA_OR_POINT` alone.
    let mut alias = lazy.shared();
    for handle in [&mut lazy, &mut alias] {
        let after = handle.read().unwrap();
        assert_eq!(after.raster.metadata, before.raster.metadata);
        assert_eq!(named(&after.metadata_domains), named(&before.metadata_domains));
    }
}

#[test]
fn whole_lazy_read_keeps_sidecar_domains_as_an_eager_read() {
    // A sidecar's named domains, of the dataset and of a band, under the box's.
    let dir = tempfile::tempdir().unwrap();
    let path = copy(dir.path());
    std::fs::write(
        format!("{path}.aux.xml"),
        r#"<PAMDataset>
  <Metadata domain="SIDE_DS"><MDI key="S">ds</MDI></Metadata>
  <PAMRasterBand band="1"><Metadata domain="SIDE_BAND"><MDI key="B">band</MDI></Metadata></PAMRasterBand>
</PAMDataset>"#,
    )
    .unwrap();
    let eager = terrio::open_raster(&path).unwrap();
    let read = terrio::open_raster_lazy(&path).unwrap().read().unwrap();
    assert!(named(&eager.metadata_domains).iter().any(|(b, n, _)| b.is_none() && n == "SIDE_DS"), "{:?}", eager.metadata_domains);
    assert!(eager.metadata_domains.iter().any(|(b, n, _)| *b == Some(0) && n == "SIDE_BAND"), "{:?}", eager.metadata_domains);
    let sorted = |d: &[Domain]| {
        let mut d: Vec<Domain> = d.iter().filter(|(_, n, _)| n != "IMAGE_STRUCTURE").cloned().collect();
        d.sort();
        d
    };
    assert_eq!(sorted(&read.metadata_domains), sorted(&eager.metadata_domains));
}
