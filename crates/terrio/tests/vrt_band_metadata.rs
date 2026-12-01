//! The band description, metadata (default and named domains), scale, offset and unit a VRT
//! declares, as GDAL 3.13.2 reports them with `GDAL_PAM_ENABLED=NO` (`gdalinfo -json -mdd all`):
//! the VRT's own elements, never its sources', the same lazily and eagerly, and kept by a copy to
//! GeoTIFF as `gdal_translate` keeps them.

use std::path::Path;

use terrio::{BandMetadata, DataType, Raster, RasterConfig, RasterDataset};

/// A 32 x 32 Float32 GeoTIFF of two bands at `path` whose bands carry metadata of their own, which
/// a VRT over it does not report.
fn source(path: &Path) {
    let cfg = RasterConfig { cols: 32, rows: 32, bands: 2, data_type: DataType::F32, ..Default::default() };
    let values = (0..2 * 32 * 32).map(|i| (i / (32 * 32) + 1) as f64).collect();
    let mut ds = RasterDataset::new(Raster::from_data(cfg, values).unwrap(), false);
    ds.set_geo_transform([100.0, 1.0, 0.0, 200.0, 0.0, -1.0]);
    ds.band_metadata = (1..=2)
        .map(|b| BandMetadata {
            description: Some(format!("source{b}")),
            scale: Some(9.0),
            offset: Some(-9.0),
            unit: Some("source unit".into()),
            items: vec![("SOURCE_ITEM".into(), b.to_string())],
            ..Default::default()
        })
        .collect();
    terrio::write_raster_dataset(&ds, path.to_str().unwrap(), &Default::default()).unwrap();
}

/// Writes `xml` as `name` beside a [`source`] named `meta.tif` in `dir`; returns the VRT's path.
fn vrt(dir: &Path, name: &str, xml: &str) -> String {
    source(&dir.join("meta.tif"));
    let path = dir.join(name);
    std::fs::write(&path, xml).unwrap();
    path.to_str().unwrap().to_string()
}

fn pairs(items: &[(&str, &str)]) -> Vec<(String, String)> {
    items.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
}

/// The VRT at `path` opened lazily and read eagerly, with the same metadata both ways; the lazy one.
fn open_both(path: &str) -> terrio::LazyRaster {
    let lazy = terrio::open_raster_lazy(path).unwrap();
    let eager = terrio::open_raster(path).unwrap();
    assert_eq!(eager.band_metadata, lazy.band_metadata());
    assert_eq!(eager.metadata_domains, lazy.metadata_domains());
    assert_eq!(eager.raster.metadata, lazy.metadata());
    assert_eq!(lazy.header().band_metadata, lazy.band_metadata());
    lazy
}

/// `gdal.Translate("meta.vrt", "meta.tif", format="VRT")` of the dataset in opengeos/terrio#1461,
/// as GDAL 3.13.2 writes it.
const META_VRT: &str = r#"<VRTDataset rasterXSize="32" rasterYSize="32">
  <GeoTransform>  1.0000000000000000e+02,  1.0000000000000000e+00,  0.0000000000000000e+00,  2.0000000000000000e+02,  0.0000000000000000e+00, -1.0000000000000000e+00</GeoTransform>
  <Metadata>
    <MDI key="DS_KEY">ds_value</MDI>
  </Metadata>
  <Metadata domain="IMAGE_STRUCTURE">
    <MDI key="INTERLEAVE">BAND</MDI>
  </Metadata>
  <VRTRasterBand dataType="Float32" band="1">
    <Metadata>
      <MDI key="NETCDF_DIM_time">101</MDI>
    </Metadata>
    <Description>band1_desc</Description>
    <UnitType>m</UnitType>
    <Offset>10</Offset>
    <Scale>0.5</Scale>
    <ColorInterp>Gray</ColorInterp>
    <SimpleSource>
      <SourceFilename relativeToVRT="1">meta.tif</SourceFilename>
      <SourceBand>1</SourceBand>
      <SourceProperties RasterXSize="32" RasterYSize="32" DataType="Float32" BlockXSize="32" BlockYSize="32" />
      <SrcRect xOff="0" yOff="0" xSize="32" ySize="32" />
      <DstRect xOff="0" yOff="0" xSize="32" ySize="32" />
    </SimpleSource>
  </VRTRasterBand>
  <VRTRasterBand dataType="Float32" band="2">
    <Metadata>
      <MDI key="NETCDF_DIM_time">102</MDI>
    </Metadata>
    <Description>band2_desc</Description>
    <UnitType>m</UnitType>
    <Offset>10</Offset>
    <Scale>0.5</Scale>
    <SimpleSource>
      <SourceFilename relativeToVRT="1">meta.tif</SourceFilename>
      <SourceBand>2</SourceBand>
      <SourceProperties RasterXSize="32" RasterYSize="32" DataType="Float32" BlockXSize="32" BlockYSize="32" />
      <SrcRect xOff="0" yOff="0" xSize="32" ySize="32" />
      <DstRect xOff="0" yOff="0" xSize="32" ySize="32" />
    </SimpleSource>
  </VRTRasterBand>
</VRTDataset>
"#;

#[test]
fn band_elements_of_gdal_translated_vrt() {
    let dir = tempfile::tempdir().unwrap();
    let path = vrt(dir.path(), "meta.vrt", META_VRT);
    let r = open_both(&path);
    // GDAL: band N `bandN_desc`, scale 0.5, offset 10, unit `m`, `NETCDF_DIM_time=10N`.
    let band = |b: usize, color: &str| BandMetadata {
        description: Some(format!("band{b}_desc")),
        scale: Some(0.5),
        offset: Some(10.0),
        unit: Some("m".into()),
        color_interp: Some(color.into()),
        items: pairs(&[("NETCDF_DIM_time", &(100 + b).to_string())]),
        ..Default::default()
    };
    assert_eq!(r.band_metadata(), [band(1, "Gray"), band(2, "Undefined")]);
    assert_eq!(r.metadata(), pairs(&[("DS_KEY", "ds_value")]));
    assert_eq!(r.metadata_domains(), [(None, "IMAGE_STRUCTURE".to_string(), pairs(&[("INTERLEAVE", "BAND")]))]);
    assert_eq!(r.band_metadata_item(2, "netcdf_dim_time", ""), Some("102".into()));

    // `gdalinfo -json` lists the description and the default-domain items.
    let terrio::info::Info::Raster(info) = terrio::info::info_path(&path, &Default::default()).unwrap() else { panic!("not a raster") };
    assert_eq!(info.bands[1].description.as_deref(), Some("band2_desc"));
    assert_eq!(info.bands[1].metadata, pairs(&[("NETCDF_DIM_time", "102")]));
}

/// Named domains, items needing XML escapes, and bands declaring some or none of the elements,
/// over sources with metadata of their own.
const RICH_VRT: &str = r#"<VRTDataset rasterXSize="32" rasterYSize="32">
  <GeoTransform>100, 1, 0, 200, 0, -1</GeoTransform>
  <Metadata domain="CUSTOM_DS">
    <MDI key="DOMAIN_KEY">dv</MDI>
  </Metadata>
  <Metadata>
    <MDI key="DS_KEY">ds_value</MDI>
  </Metadata>
  <VRTRasterBand dataType="Float32" band="1">
    <Metadata domain="CUSTOM">
      <MDI key="C_KEY">c &amp; value</MDI>
    </Metadata>
    <Metadata>
      <MDI key="A">1</MDI>
      <MDI key="B">two words</MDI>
    </Metadata>
    <Description>first &lt;band&gt;</Description>
    <Offset>3</Offset>
    <SimpleSource>
      <SourceFilename relativeToVRT="1">meta.tif</SourceFilename>
      <SourceBand>1</SourceBand>
    </SimpleSource>
  </VRTRasterBand>
  <VRTRasterBand dataType="Float32" band="2">
    <Scale>2</Scale>
    <UnitType>ft</UnitType>
    <SimpleSource>
      <SourceFilename relativeToVRT="1">meta.tif</SourceFilename>
      <SourceBand>2</SourceBand>
    </SimpleSource>
  </VRTRasterBand>
  <VRTRasterBand dataType="Float32" band="3">
    <SimpleSource>
      <SourceFilename relativeToVRT="1">meta.tif</SourceFilename>
      <SourceBand>2</SourceBand>
    </SimpleSource>
  </VRTRasterBand>
</VRTDataset>
"#;

#[test]
fn named_domains_and_absent_elements_not_inherited_from_sources() {
    let dir = tempfile::tempdir().unwrap();
    let path = vrt(dir.path(), "rich.vrt", RICH_VRT);
    let r = open_both(&path);
    let undefined = Some("Undefined".to_string());
    // GDAL: band 1 `first <band>`, offset 3 (scale reported as 1), A=1, B=two words, CUSTOM
    // C_KEY=c & value; band 2 scale 2 (offset reported as 0), unit ft; band 3 nothing, though
    // the source bands have a description, scale, offset, unit and items.
    assert_eq!(
        r.band_metadata(),
        [
            BandMetadata {
                description: Some("first <band>".into()),
                offset: Some(3.0),
                color_interp: undefined.clone(),
                items: pairs(&[("A", "1"), ("B", "two words")]),
                ..Default::default()
            },
            BandMetadata { scale: Some(2.0), unit: Some("ft".into()), color_interp: undefined.clone(), ..Default::default() },
            BandMetadata { color_interp: undefined, ..Default::default() },
        ]
    );
    // A domain named first does not stand for the default one.
    assert_eq!(r.metadata(), pairs(&[("DS_KEY", "ds_value")]));
    assert_eq!(
        r.metadata_domains(),
        [
            (Some(0), "CUSTOM".to_string(), pairs(&[("C_KEY", "c & value")])),
            (None, "CUSTOM_DS".to_string(), pairs(&[("DOMAIN_KEY", "dv")])),
        ]
    );
    assert_eq!(r.band_metadata_item(1, "C_KEY", "CUSTOM"), Some("c & value".into()));
    assert_eq!(r.metadata_item("DOMAIN_KEY", "CUSTOM_DS"), Some("dv".into()));
}

#[test]
fn gdal_translate_to_geotiff_keeps_band_elements() {
    let dir = tempfile::tempdir().unwrap();
    let path = vrt(dir.path(), "rich.vrt", RICH_VRT);
    let out = dir.path().join("out.tif");
    let out = out.to_str().unwrap();
    terrio::ops::translate::translate_path_to_file(
        &path,
        &Default::default(),
        terrio::ops::overview::OverviewSelection::Auto,
        out,
        &Default::default(),
    )
    .unwrap();
    let copy = terrio::open_raster_lazy(out).unwrap();
    // `gdal_translate rich.vrt out.tif` (GDAL 3.13.2, `GDAL_PAM_ENABLED=NO`): band 1
    // `first <band>`, scale 1, offset 3, A=1, B=two words; band 2 scale 2, offset 0, unit ft.
    // The named domains are not copied.
    let bands = copy.band_metadata();
    assert_eq!(bands[0].description.as_deref(), Some("first <band>"));
    assert_eq!((bands[0].scale.unwrap_or(1.0), bands[0].offset), (1.0, Some(3.0)));
    assert_eq!(bands[0].items, pairs(&[("A", "1"), ("B", "two words")]));
    assert_eq!((bands[1].scale, bands[1].offset.unwrap_or(0.0), bands[1].unit.as_deref()), (Some(2.0), 0.0, Some("ft")));
    assert_eq!((bands[2].description.as_deref(), bands[2].scale, bands[2].offset, bands[2].unit.as_deref()), (None, None, None, None));
    assert!(bands[2].items.is_empty());
}

/// Repeated `<Metadata>` elements of a domain, key-less and padded items, an XML domain and empty
/// elements.
const MERGED_VRT: &str = r#"<VRTDataset rasterXSize="32" rasterYSize="32">
  <VRTRasterBand dataType="Float32" band="1">
    <Metadata>
      <MDI key="A">first</MDI>
      <MDI>nokey</MDI>
      <MDI key="B"> spaced </MDI>
    </Metadata>
    <Metadata>
      <MDI key="a">second</MDI>
      <MDI key="C">c</MDI>
    </Metadata>
    <Metadata domain="xml:test" format="xml"><Root><X>1</X></Root></Metadata>
    <Metadata domain="IMAGE_STRUCTURE"><MDI key="NBITS">4</MDI></Metadata>
    <Description></Description>
    <UnitType></UnitType>
    <Scale> 2.5 </Scale>
    <SimpleSource>
      <SourceFilename relativeToVRT="1">meta.tif</SourceFilename>
      <SourceBand>1</SourceBand>
    </SimpleSource>
  </VRTRasterBand>
</VRTDataset>
"#;

#[test]
fn repeated_metadata_elements_merge_as_gdal() {
    let dir = tempfile::tempdir().unwrap();
    let r = open_both(&vrt(dir.path(), "merged.vrt", MERGED_VRT));
    // GDAL: A=second (replacing A in place), B=`spaced ` (MiniXML drops leading whitespace),
    // C=c; IMAGE_STRUCTURE NBITS=4; no description or unit; scale 2.5.
    let band = &r.band_metadata()[0];
    assert_eq!(band.items, pairs(&[("a", "second"), ("B", "spaced "), ("C", "c")]));
    assert_eq!((band.description.as_deref(), band.unit.as_deref(), band.scale, band.offset), (None, None, Some(2.5), None));
    assert_eq!(r.metadata_domains(), [(Some(0), "IMAGE_STRUCTURE".to_string(), pairs(&[("NBITS", "4")]))]);
    assert!(r.metadata().is_empty());
}
