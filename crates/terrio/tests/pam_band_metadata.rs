//! Band descriptions, scales, offsets, units and metadata (default and named domains) read from a
//! PAM `.aux.xml` sidecar, over a GeoTIFF's `GDAL_METADATA` tag and for formats that keep them
//! nowhere else (PNG, EHdr), lazily, eagerly and in `terrio info`; and written to the sidecars
//! of those formats.
//!
//! Reference GDAL version: 3.13.2 (`gdalinfo -json`, band getters, `GetMetadata_List`). The
//! expected values are what GDAL reports for the same files, written by these tests.

use std::path::Path;

use terrio::info::{Info, InfoOptions, info_path};
use terrio::{BandMetadata, DataType, LazyRaster, Raster, RasterConfig, RasterDataset, open_raster, write_raster_dataset};

/// The sidecar GDAL 3.13.2 writes for a read-only two-band Float32 GeoTIFF (`SetMetadataItem`,
/// `SetDescription`, `SetScale`, `SetOffset`, `SetUnitType` on bands 1 and 2; issue #1460).
const GDAL_WRITTEN_SIDECAR: &str = r#"<PAMDataset>
  <Metadata>
    <MDI key="DS_KEY">ds_value</MDI>
  </Metadata>
  <PAMRasterBand band="1">
    <Description>band1_desc</Description>
    <UnitType>m</UnitType>
    <Offset>10</Offset>
    <Scale>0.5</Scale>
    <Metadata>
      <MDI key="NETCDF_DIM_time">101</MDI>
    </Metadata>
  </PAMRasterBand>
  <PAMRasterBand band="2">
    <Description>band2_desc</Description>
    <UnitType>m</UnitType>
    <Offset>10</Offset>
    <Scale>0.5</Scale>
    <Metadata>
      <MDI key="NETCDF_DIM_time">102</MDI>
    </Metadata>
  </PAMRasterBand>
</PAMDataset>
"#;

/// A sidecar over a GeoTIFF whose tag holds items of its own: it replaces some (one with another
/// spelling of the key), adds others, gives named domains, and leaves band 1's description,
/// scale, offset and unit (an empty `<Description>`) to the file.
const OVERRIDE_AUX: &str = r#"<PAMDataset>
  <Metadata><MDI key="AUXONLY">a</MDI><MDI key="k">aux</MDI></Metadata>
  <Metadata domain="DOM"><MDI key="DK">auxdom</MDI><MDI key="AUXDOM">a</MDI></Metadata>
  <PAMRasterBand band="1">
    <Description></Description>
    <Metadata><MDI key="bk">aux</MDI><MDI key="ZZ">z</MDI></Metadata>
    <Metadata domain="BDOM"><MDI key="BDK">auxdom</MDI></Metadata>
  </PAMRasterBand>
  <PAMRasterBand band="2">
    <Description>aux_desc2</Description>
    <UnitType>m</UnitType>
    <Scale>0.25</Scale>
    <Metadata><MDI key="B2">x</MDI></Metadata>
  </PAMRasterBand>
</PAMDataset>
"#;

fn pairs(items: &[(&str, &str)]) -> Vec<(String, String)> {
    items.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
}

/// A 2-band dataset of `data_type`, georeferenced but without CRS.
fn dataset(cols: usize, rows: usize, data_type: DataType) -> RasterDataset {
    let cfg = RasterConfig { cols, rows, bands: 2, data_type, ..Default::default() };
    let values = (0..2 * cols * rows).map(|i| (i % 7) as f64).collect();
    let mut ds = RasterDataset::new(Raster::from_data(cfg, values).unwrap(), false);
    ds.set_geo_transform([100.0, 1.0, 0.0, 200.0, 0.0, -1.0]);
    ds
}

fn write(ds: &RasterDataset, path: &Path) {
    write_raster_dataset(ds, path.to_str().unwrap(), &Default::default()).unwrap();
}

fn sidecar(path: &Path, xml: &str) {
    let mut aux = path.as_os_str().to_owned();
    aux.push(".aux.xml");
    std::fs::write(aux, xml).unwrap();
}

/// A band's description, scale, offset, unit and items.
type Band = (Option<String>, Option<f64>, Option<f64>, Option<String>, Vec<(String, String)>);

fn band(m: &BandMetadata) -> Band {
    (m.description.clone(), m.scale, m.offset, m.unit.clone(), m.items.clone())
}

fn gdal_sidecar_bands() -> Vec<Band> {
    (1..=2)
        .map(|b| {
            let time = (100 + b).to_string();
            (Some(format!("band{b}_desc")), Some(0.5), Some(10.0), Some("m".to_string()), pairs(&[("NETCDF_DIM_time", &time)]))
        })
        .collect()
}

/// Checks [`GDAL_WRITTEN_SIDECAR`]'s items lazily, in the lazy header, eagerly and in `terrio info --json`.
fn check_sidecar_items(path: &Path) {
    let p = path.to_str().unwrap();
    let lazy = LazyRaster::open(p).unwrap();
    assert_eq!(lazy.metadata(), pairs(&[("DS_KEY", "ds_value")]));
    assert_eq!(lazy.metadata_item("ds_key", ""), Some("ds_value".into()));
    assert_eq!(lazy.band_metadata().iter().map(band).collect::<Vec<_>>(), gdal_sidecar_bands());
    assert_eq!(lazy.band_metadata_item(2, "netcdf_dim_time", ""), Some("102".into()));
    let header = lazy.header();
    assert_eq!(header.raster.metadata, pairs(&[("DS_KEY", "ds_value")]));
    assert_eq!(header.band_metadata.iter().map(band).collect::<Vec<_>>(), gdal_sidecar_bands());
    let eager = open_raster(p).unwrap();
    assert_eq!(eager.raster.metadata, pairs(&[("DS_KEY", "ds_value")]));
    assert_eq!(eager.band_metadata.iter().map(band).collect::<Vec<_>>(), gdal_sidecar_bands());

    // `gdalinfo -json`: "description", "offset", "scale", "unit" and "metadata" of each band.
    let Info::Raster(info) = info_path(p, &InfoOptions::default()).unwrap() else { panic!("not a raster") };
    let json = serde_json::to_value(&info).unwrap();
    for (i, b) in json["bands"].as_array().unwrap().iter().enumerate() {
        assert_eq!(b["description"], format!("band{}_desc", i + 1));
        assert_eq!(b["offset"], 10.0);
        assert_eq!(b["scale"], 0.5);
        assert_eq!(b["unit"], "m");
        assert_eq!(b["metadata"], serde_json::json!([["NETCDF_DIM_time", (101 + i).to_string()]]));
    }
    assert_eq!(info.metadata, pairs(&[("DS_KEY", "ds_value")]));
}

#[test]
fn geotiff_sidecar_band_metadata_matches_gdal() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pam.tif");
    write(&dataset(64, 64, DataType::F32), &path);
    sidecar(&path, GDAL_WRITTEN_SIDECAR);
    check_sidecar_items(&path);
}

#[test]
fn png_and_ehdr_sidecar_band_metadata_match_gdal() {
    let dir = tempfile::tempdir().unwrap();
    for name in ["pam.png", "pam.bil"] {
        let path = dir.path().join(name);
        write(&dataset(16, 16, DataType::U8), &path);
        sidecar(&path, GDAL_WRITTEN_SIDECAR);
        check_sidecar_items(&path);
    }
}

#[test]
fn geotiff_sidecar_overrides_tag_items_as_gdal() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("override.tif");
    let mut ds = dataset(8, 8, DataType::F32);
    ds.raster.metadata = pairs(&[("FILEONLY", "f"), ("K", "file")]);
    ds.band_metadata = vec![
        BandMetadata {
            description: Some("file_desc".into()),
            scale: Some(2.0),
            offset: Some(1.0),
            unit: Some("ft".into()),
            items: pairs(&[("BFILEONLY", "f"), ("BK", "file")]),
            ..Default::default()
        },
        BandMetadata { description: Some("file_desc2".into()), scale: Some(2.0), offset: Some(1.0), ..Default::default() },
    ];
    write(&ds, &path);
    sidecar(&path, OVERRIDE_AUX);
    let p = path.to_str().unwrap();

    // GDAL 3.13.2 on these two files: `GetMetadata_List()` and `GetMetadata_List("DOM")`, band
    // getters and `GetMetadata_List()`/`GetMetadata_List("BDOM")`.
    let dataset_items = pairs(&[("AUXONLY", "a"), ("FILEONLY", "f"), ("k", "aux")]);
    let bands: Vec<Band> = vec![
        (Some("file_desc".into()), Some(2.0), Some(1.0), Some("ft".into()), pairs(&[("BFILEONLY", "f"), ("bk", "aux"), ("ZZ", "z")])),
        (Some("aux_desc2".into()), Some(0.25), Some(0.0), Some("m".into()), pairs(&[("B2", "x")])),
    ];
    let lazy = LazyRaster::open(p).unwrap();
    assert_eq!(lazy.metadata(), dataset_items);
    assert_eq!(lazy.band_metadata().iter().map(band).collect::<Vec<_>>(), bands);
    assert_eq!(lazy.band_metadata_item(1, "BK", ""), Some("aux".into()));
    assert_eq!(lazy.metadata_item("dk", "dom"), Some("auxdom".into()));
    assert_eq!(lazy.metadata_item("AUXDOM", "DOM"), Some("a".into()));
    assert_eq!(lazy.band_metadata_item(1, "BDK", "BDOM"), Some("auxdom".into()));
    assert_eq!(lazy.band_metadata_item(2, "BDK", "BDOM"), None);
    let domains = vec![
        (None, "DOM".to_string(), pairs(&[("AUXDOM", "a"), ("DK", "auxdom")])),
        (Some(0), "BDOM".to_string(), pairs(&[("BDK", "auxdom")])),
    ];
    assert_eq!(lazy.metadata_domains(), domains.as_slice());
    assert_eq!(lazy.header().metadata_domains, domains);
    let eager = open_raster(p).unwrap();
    assert_eq!(eager.raster.metadata, dataset_items);
    assert_eq!(eager.band_metadata.iter().map(band).collect::<Vec<_>>(), bands);
    assert_eq!(eager.metadata_domains, domains);

    // `gdalinfo -json`: band 1 keeps the file's offset 1 and scale 2; band 2 has scale 0.25 and
    // the offset 0 a sidecar `<Scale>` without `<Offset>` gives.
    let Info::Raster(info) = info_path(p, &InfoOptions::default()).unwrap() else { panic!("not a raster") };
    let json = serde_json::to_value(&info).unwrap();
    assert_eq!((json["bands"][0]["offset"].as_f64(), json["bands"][0]["scale"].as_f64()), (Some(1.0), Some(2.0)));
    assert_eq!((json["bands"][1]["offset"].as_f64(), json["bands"][1]["scale"].as_f64()), (Some(0.0), Some(0.25)));
}

#[test]
fn sidecar_writes_keep_band_metadata_for_gdal() {
    let dir = tempfile::tempdir().unwrap();
    let mut ds = dataset(8, 8, DataType::U8);
    ds.raster.metadata = pairs(&[("DS_KEY", "ds & value")]);
    ds.band_metadata = vec![
        BandMetadata {
            description: Some("band1 <desc>".into()),
            scale: Some(0.5),
            offset: Some(10.0),
            unit: Some("m".into()),
            items: pairs(&[("NETCDF_DIM_time", "101")]),
            ..Default::default()
        },
        // A scale of 1 and an offset of 0 are not written, as GDAL writes none.
        BandMetadata { scale: Some(1.0), offset: Some(0.0), items: pairs(&[("K", "v")]), ..Default::default() },
    ];
    for name in ["out.png", "out.jp2"] {
        let path = dir.path().join(name);
        write(&ds, &path);
        let aux = std::fs::read_to_string(format!("{}.aux.xml", path.display())).unwrap();
        assert!(aux.contains("<MDI key=\"DS_KEY\">ds &amp; value</MDI>"), "{aux}");
        assert!(aux.contains("<Description>band1 &lt;desc&gt;</Description>"), "{aux}");
        assert!(
            aux.contains("<Offset>10</Offset>") && aux.contains("<Scale>0.5</Scale>") && aux.contains("<UnitType>m</UnitType>"),
            "{aux}"
        );
        assert!(!aux.contains("<Scale>1</Scale>") && !aux.contains("<Offset>0</Offset>"), "{aux}");
        // What GDAL 3.13.2 reads back from the copy, terrio reads too.
        let read = open_raster(path.to_str().unwrap()).unwrap();
        assert!(read.raster.metadata.contains(&("DS_KEY".into(), "ds & value".into())));
        let bands: Vec<Band> = read.band_metadata.iter().map(band).collect();
        assert_eq!(
            bands,
            vec![
                (Some("band1 <desc>".into()), Some(0.5), Some(10.0), Some("m".into()), pairs(&[("NETCDF_DIM_time", "101")])),
                (None, None, None, None, pairs(&[("K", "v")])),
            ]
        );
    }
}

/// A JP2 whose sidecar would hold only `AREA_OR_POINT` (a GeoTIFF source's) writes none, as
/// GDAL 3.12.1's JP2 driver keeps it out of the sidecar, so the in-memory bytes stay a single JP2
/// that GDAL opens; another dataset item still zips the JP2 with its sidecar.
#[test]
fn jp2_sidecar_leaves_out_area_or_point() {
    let dir = tempfile::tempdir().unwrap();
    let mut ds = dataset(8, 8, DataType::U8);
    ds.raster.metadata = pairs(&[("AREA_OR_POINT", "Area")]);
    let bytes = terrio::memory::write_raster_bytes(&ds, "x.jp2", &Default::default()).unwrap();
    assert_eq!(&bytes[..12], b"\0\0\0\x0cjP  \r\n\x87\n", "a JP2 signature box, not a zip");
    let path = dir.path().join("x.jp2");
    write(&ds, &path);
    assert!(!dir.path().join("x.jp2.aux.xml").exists());
    ds.raster.metadata.push(("FOO".into(), "bar".into()));
    let bytes = terrio::memory::write_raster_bytes(&ds, "x.jp2", &Default::default()).unwrap();
    assert_eq!(&bytes[..2], b"PK", "the JP2 zipped with its sidecar");
    write(&ds, &path);
    let aux = std::fs::read_to_string(dir.path().join("x.jp2.aux.xml")).unwrap();
    assert!(aux.contains("<MDI key=\"FOO\">bar</MDI>") && !aux.contains("AREA_OR_POINT"), "{aux}");
}
