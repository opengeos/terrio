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

/// The VRT at `path` opened lazily, read eagerly and read whole from the lazy one, with the same
/// metadata every way; the lazy one.
fn open_both(path: &str) -> terrio::LazyRaster {
    let mut lazy = terrio::open_raster_lazy(path).unwrap();
    let eager = terrio::open_raster(path).unwrap();
    let read = lazy.read().unwrap();
    for ds in [&eager, &read] {
        assert_eq!(ds.band_metadata, lazy.band_metadata());
        assert_eq!(ds.metadata_domains, lazy.metadata_domains());
        assert_eq!(ds.raster.metadata, lazy.metadata());
    }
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

#[test]
fn unscale_applies_declared_scale_and_offset() {
    let dir = tempfile::tempdir().unwrap();
    let path = vrt(dir.path(), "meta.vrt", META_VRT);
    // `gdal_translate -unscale -ot Float32 meta.vrt` (GDAL 3.13.2): source values 1 and 2 at
    // scale 0.5 and offset 10, not the source bands' own scale 9 and offset -9.
    let unscaled = terrio::ops::pixel::unscale(&terrio::open_raster(&path).unwrap(), &Default::default()).unwrap();
    let values = unscaled.raster.data.to_f64_vec();
    assert_eq!((values[0], values[32 * 32]), (10.5, 11.0));
    assert!(values[..32 * 32].iter().all(|v| *v == 10.5) && values[32 * 32..].iter().all(|v| *v == 11.0));
}

#[test]
fn scale_and_offset_read_as_c_atof() {
    let dir = tempfile::tempdir().unwrap();
    let band = |n: usize, extra: &str| {
        format!(
            r#"<VRTRasterBand dataType="Float32" band="{n}">{extra}<SimpleSource><SourceFilename relativeToVRT="1">meta.tif</SourceFilename><SourceBand>1</SourceBand></SimpleSource></VRTRasterBand>"#
        )
    };
    let xml = format!(
        r#"<VRTDataset rasterXSize="32" rasterYSize="32">{}{}{}</VRTDataset>"#,
        band(1, "<Scale>abc</Scale><Offset>0.5abc</Offset>"),
        band(2, "<Scale></Scale><Offset> 1e1x</Offset>"),
        band(3, "<Scale>-0</Scale>"),
    );
    let r = open_both(&vrt(dir.path(), "malformed.vrt", &xml));
    // GDAL 3.13.2 (CPLAtof): band 1 scale 0, offset 0.5; band 2 scale 1 (the empty element
    // declares none), offset 10; band 3 scale -0.
    let declared = |b: &BandMetadata| (b.scale, b.offset);
    let bands = r.band_metadata();
    assert_eq!(
        [declared(&bands[0]), declared(&bands[1]), declared(&bands[2])],
        [(Some(0.0), Some(0.5)), (None, Some(10.0)), (Some(-0.0), None)]
    );
}

/// A 3-band 16 x 16 Byte multispectral raster and its 32 x 32 panchromatic band in `dir`.
fn pansharpen_sources(dir: &Path) {
    for (name, size, bands, cell) in [("ms.tif", 16, 3, 2.0), ("pan.tif", 32, 1, 1.0)] {
        let cfg = RasterConfig { cols: size, rows: size, bands, data_type: DataType::U8, ..Default::default() };
        let values = (0..bands * size * size).map(|i| (50 + 10 * (i / (size * size))) as f64).collect();
        let mut ds = RasterDataset::new(Raster::from_data(cfg, values).unwrap(), false);
        ds.set_geo_transform([0.0, cell, 0.0, 32.0, 0.0, -cell]);
        terrio::write_raster_dataset(&ds, dir.join(name).to_str().unwrap(), &Default::default()).unwrap();
    }
}

const PANSHARPENED_VRT: &str = r#"<VRTDataset subClass="VRTPansharpenedDataset">
<Metadata domain="DSDOM"><MDI key="K">v</MDI></Metadata>
<Metadata><MDI key="DS_KEY">ds</MDI></Metadata>
<VRTRasterBand band="1" dataType="Byte" subClass="VRTPansharpenedRasterBand"><ColorInterp>Red</ColorInterp><Description>red</Description><Scale>0.5</Scale><Offset>1</Offset><UnitType>dn</UnitType><Metadata><MDI key="A">1</MDI></Metadata><Metadata domain="BD"><MDI key="X">y</MDI></Metadata></VRTRasterBand>
<VRTRasterBand band="2" dataType="Byte" subClass="VRTPansharpenedRasterBand"></VRTRasterBand>
<VRTRasterBand band="3" dataType="Byte" subClass="VRTPansharpenedRasterBand"><Description>blue</Description><ColorInterp>Blue</ColorInterp></VRTRasterBand>
<PansharpeningOptions><PanchroBand><SourceFilename relativeToVRT="1">pan.tif</SourceFilename><SourceBand>1</SourceBand></PanchroBand>
<SpectralBand dstBand="1"><SourceFilename relativeToVRT="1">ms.tif</SourceFilename><SourceBand>1</SourceBand></SpectralBand>
<SpectralBand dstBand="2"><SourceFilename relativeToVRT="1">ms.tif</SourceFilename><SourceBand>2</SourceBand></SpectralBand>
<SpectralBand dstBand="3"><SourceFilename relativeToVRT="1">ms.tif</SourceFilename><SourceBand>3</SourceBand></SpectralBand>
</PansharpeningOptions></VRTDataset>
"#;

#[test]
fn pansharpened_band_declarations_match_gdal() {
    let dir = tempfile::tempdir().unwrap();
    pansharpen_sources(dir.path());
    let path = dir.path().join("pan.vrt");
    std::fs::write(&path, PANSHARPENED_VRT).unwrap();
    let r = open_both(path.to_str().unwrap());
    // GDAL 3.13.2: band 1 `red`, Red, scale 0.5, offset 1, unit `dn`, A=1, BD X=y; band 2
    // nothing (Undefined, not its spectral source's interpretation); band 3 `blue`, Blue;
    // dataset DS_KEY=ds and DSDOM K=v.
    assert_eq!(
        r.band_metadata(),
        [
            BandMetadata {
                description: Some("red".into()),
                scale: Some(0.5),
                offset: Some(1.0),
                unit: Some("dn".into()),
                color_interp: Some("Red".into()),
                items: pairs(&[("A", "1")]),
                ..Default::default()
            },
            BandMetadata { color_interp: Some("Undefined".into()), ..Default::default() },
            BandMetadata { description: Some("blue".into()), color_interp: Some("Blue".into()), ..Default::default() },
        ]
    );
    assert_eq!(r.metadata(), pairs(&[("DS_KEY", "ds")]));
    assert_eq!(
        r.metadata_domains(),
        [(Some(0), "BD".to_string(), pairs(&[("X", "y")])), (None, "DSDOM".to_string(), pairs(&[("K", "v")]))]
    );
}

#[test]
fn color_interp_names_read_as_gdal() {
    let dir = tempfile::tempdir().unwrap();
    let band = |n: usize, color: &str| {
        format!(
            r#"<VRTRasterBand dataType="Float32" band="{n}">{color}<SimpleSource><SourceFilename relativeToVRT="1">meta.tif</SourceFilename><SourceBand>1</SourceBand></SimpleSource></VRTRasterBand>"#
        )
    };
    let xml = format!(
        r#"<VRTDataset rasterXSize="32" rasterYSize="32">{}{}{}{}</VRTDataset>"#,
        band(1, "<ColorInterp></ColorInterp>"),
        band(2, "<ColorInterp> gray </ColorInterp>"),
        band(3, "<ColorInterp>bogus</ColorInterp>"),
        band(4, "<ColorInterp>RED</ColorInterp>"),
    );
    let r = open_both(&vrt(dir.path(), "colors.vrt", &xml));
    // GDAL 3.12.1: an empty or unknown name is Undefined; names are matched without case.
    let colors = r.band_metadata().iter().map(|b| b.color_interp.clone().unwrap()).collect::<Vec<_>>();
    assert_eq!(colors, ["Undefined", "Gray", "Undefined", "Red"]);

    pansharpen_sources(dir.path());
    let xml = PANSHARPENED_VRT
        .replace("<ColorInterp>Red</ColorInterp>", "<ColorInterp></ColorInterp>")
        .replace("<ColorInterp>Blue</ColorInterp>", "<ColorInterp> blue </ColorInterp>");
    let path = dir.path().join("pan.vrt");
    std::fs::write(&path, xml).unwrap();
    let r = open_both(path.to_str().unwrap());
    let colors = r.band_metadata().iter().map(|b| b.color_interp.clone().unwrap()).collect::<Vec<_>>();
    assert_eq!(colors, ["Undefined", "Undefined", "Blue"]);
}

#[test]
fn streamed_geotiff_write_keeps_dataset_items() {
    let dir = tempfile::tempdir().unwrap();
    let path = vrt(dir.path(), "rich.vrt", RICH_VRT);
    let out = dir.path().join("streamed.tif");
    let out = out.to_str().unwrap();
    // Written a strip at a time from the VRT's sources, as `terrio convert` writes it.
    terrio::open_raster_lazy(&path).unwrap().write(out, &Default::default()).unwrap();
    let copy = terrio::open_raster_lazy(out).unwrap();
    // `gdal_translate rich.vrt out.tif` (GDAL 3.12.1, `GDAL_PAM_ENABLED=NO`) keeps the default
    // domain's DS_KEY=ds_value but not the CUSTOM_DS domain.
    let items = copy.metadata().into_iter().filter(|(k, _)| k != "AREA_OR_POINT").collect::<Vec<_>>();
    assert_eq!(items, pairs(&[("DS_KEY", "ds_value")]));
    assert!(copy.metadata_item("DOMAIN_KEY", "CUSTOM_DS").is_none());
    assert_eq!(copy.band_metadata()[0].description.as_deref(), Some("first <band>"));
}

#[test]
fn many_metadata_items_merge_quickly() {
    let dir = tempfile::tempdir().unwrap();
    // 200 000 distinct keys, then each replaced through a key in another case: merged in place.
    let n = 200_000;
    let mut items = String::with_capacity(n * 60);
    for i in 0..n {
        items += &format!(r#"<MDI key="K{i}">a</MDI>"#);
    }
    for i in 0..n {
        items += &format!(r#"<MDI key="k{i}">b</MDI>"#);
    }
    let xml = format!(
        r#"<VRTDataset rasterXSize="32" rasterYSize="32"><Metadata>{items}</Metadata><VRTRasterBand dataType="Float32" band="1"><SimpleSource><SourceFilename relativeToVRT="1">meta.tif</SourceFilename><SourceBand>1</SourceBand></SimpleSource></VRTRasterBand></VRTDataset>"#
    );
    let path = vrt(dir.path(), "many.vrt", &xml);
    let start = std::time::Instant::now();
    let metadata = terrio::open_raster_lazy(&path).unwrap().metadata();
    assert_eq!(metadata.len(), n);
    assert_eq!((metadata[0].0.as_str(), metadata[0].1.as_str()), ("k0", "b"));
    assert!(start.elapsed() < std::time::Duration::from_secs(30), "took {:?}", start.elapsed());
}

#[test]
fn vrt_color_table_is_parsed_lazily_and_eagerly() {
    let dir = tempfile::tempdir().unwrap();
    let xml = r#"<VRTDataset rasterXSize="32" rasterYSize="32">
  <VRTRasterBand dataType="Byte" band="1">
    <ColorInterp>Palette</ColorInterp>
    <ColorTable>
      <Entry c1="255" c2="0" c3="0" c4="255" />
      <Entry c1="0" c2="128" c3="64" c4="200" />
      <Entry c1="10" c2="20" c3="30" />
    </ColorTable>
    <SimpleSource>
      <SourceFilename relativeToVRT="1">meta.tif</SourceFilename>
      <SourceBand>1</SourceBand>
    </SimpleSource>
  </VRTRasterBand>
</VRTDataset>
"#;
    let path = vrt(dir.path(), "palette.vrt", xml);
    let expected = [[255, 0, 0, 255], [0, 128, 64, 200], [10, 20, 30, 255]];
    let mut lazy = terrio::open_raster_lazy(&path).unwrap();
    let eager = terrio::open_raster(&path).unwrap();
    let read = lazy.read().unwrap();
    assert_eq!(lazy.color_table(), expected);
    assert_eq!(lazy.band_color_table(1), expected);
    assert_eq!(eager.color_table, expected);
    assert_eq!(read.color_table, expected);
    assert_eq!(lazy.band_metadata()[0].color_interp.as_deref(), Some("Palette"));
}

#[test]
fn mosaic_build_vrt_preserves_band_descriptions() {
    let dir = tempfile::tempdir().unwrap();
    let src_path = dir.path().join("meta.tif");
    source(&src_path);
    let ds = terrio::open_raster(src_path.to_str().unwrap()).unwrap();
    let src = terrio::ops::mosaic::MosaicSource { path: src_path.to_string_lossy().into_owned(), ds: &ds };
    let built = terrio::ops::mosaic::build_vrt(&[src], &Default::default(), Some(dir.path())).unwrap();
    assert_eq!(built.bands[0].description.as_deref(), Some("source1"));
    assert_eq!(built.bands[1].description.as_deref(), Some("source2"));
    let vrt_path = dir.path().join("mosaic.vrt");
    built.write(vrt_path.to_str().unwrap()).unwrap();
    let opened = terrio::open_raster_lazy(vrt_path.to_str().unwrap()).unwrap();
    let descs: Vec<_> = opened.band_metadata().iter().map(|b| b.description.clone()).collect();
    assert_eq!(descs, [Some("source1".to_string()), Some("source2".to_string())]);
}

#[test]
fn vrt_copy_spec_handles_subdataset_paths_leading_ws_and_control_chars() {
    use terrio::ops::vrt::{VrtCopyBand, VrtCopyGcp, VrtCopySpec};

    let dir = tempfile::tempdir().unwrap();
    let sub = dir.path().join("sub");
    std::fs::create_dir(&sub).unwrap();
    let other = dir.path().join("other");
    std::fs::create_dir(&other).unwrap();
    let nc = sub.join("data.nc");
    std::fs::write(&nc, b"").unwrap();

    let base_band = || VrtCopyBand {
        data_type: "Float32".into(),
        block_size: (4, 4),
        description: Some("  temperature <K>".into()),
        nodata: None,
        unit: Some("K".into()),
        offset: Some(2.0),
        scale: Some(0.5),
        color_interp: Some("Gray".into()),
        color_table: Vec::new(),
        metadata: Vec::new(),
        metadata_domains: Vec::new(),
    };
    let spec = VrtCopySpec {
        source: format!("NETCDF:\"{}\":temp", nc.display()),
        source_base_dir: None,
        width: 4,
        height: 4,
        srs: None,
        geo_transform: None,
        metadata: Vec::new(),
        metadata_domains: Vec::new(),
        gcps: vec![VrtCopyGcp {
            id: "1".into(),
            pixel: 0.0,
            line: 0.0,
            x: 10.0,
            y: 20.0,
            z: None,
            info: Some("line1\nline2\tindented".into()),
        }],
        gcp_srs: Some("EPSG:4326".into()),
        bands: vec![base_band()],
        has_mask: false,
        mask_block_size: (4, 4),
    };

    // Inside VRT directory -> relativeToVRT="1" with sub/data.nc.
    let xml_rel = spec.to_xml(Some(dir.path())).unwrap();
    assert!(xml_rel.contains(r#"<SourceFilename relativeToVRT="1">NETCDF:&quot;sub/data.nc&quot;:temp</SourceFilename>"#), "{xml_rel}");
    assert!(xml_rel.contains("<Description>&#32;&#32;temperature &lt;K&gt;</Description>"), "{xml_rel}");
    assert!(xml_rel.contains(r#"Info="line1&#10;line2&#9;indented""#), "{xml_rel}");

    // Leading-whitespace description and GCPs survive round-trip through VirtualRaster.
    let vrt_path = dir.path().join("roundtrip.vrt");
    std::fs::write(&vrt_path, &xml_rel).unwrap();
    let opened = terrio::open_raster_lazy(vrt_path.to_str().unwrap()).unwrap();
    assert_eq!(opened.band_metadata()[0].description.as_deref(), Some("  temperature <K>"));
    assert_eq!(opened.gcps().len(), 1);
    assert_eq!((opened.gcps()[0].pixel, opened.gcps()[0].line, opened.gcps()[0].x, opened.gcps()[0].y), (0.0, 0.0, 10.0, 20.0));
    assert_eq!(opened.crs().epsg, Some(4326));
    assert!(!opened.has_geo_transform());

    // Local /vsizip/ archive path resolves against source_base_dir to an absolute archive path.
    let mut zip_spec = spec.clone();
    zip_spec.source = "/vsizip/sub/archive.zip/tile.tif".into();
    zip_spec.source_base_dir = Some(dir.path().to_path_buf());
    let xml_zip = zip_spec.to_xml(Some(&other)).unwrap();
    let expected_archive = sub.join("archive.zip");
    assert!(
        xml_zip
            .contains(&format!("<SourceFilename relativeToVRT=\"0\">/vsizip/{{{}}}/tile.tif</SourceFilename>", expected_archive.display())),
        "{xml_zip}"
    );

    // Outside VRT directory -> relativeToVRT="0" with absolute path.
    let xml_abs = spec.to_xml(Some(&other)).unwrap();
    assert!(xml_abs.contains(r#"relativeToVRT="0""#), "{xml_abs}");
    assert!(xml_abs.contains(&nc.display().to_string()), "{xml_abs}");

    // Illegal XML 1.0 characters (control chars and U+FFFE / U+FFFF) are rejected.
    for illegal in ["ctrl\x01char", "nonchar\u{FFFE}", "nonchar\u{FFFF}"] {
        let mut bad = spec.clone();
        bad.metadata.push(("bad".into(), illegal.into()));
        assert!(bad.to_xml(Some(dir.path())).is_err(), "expected error for {illegal:?}");
    }
}
