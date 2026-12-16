//! Colour tables, category names and raster attribute tables (RATs) across GeoTIFFs, PAM
//! `.aux.xml` sidecars and ERDAS Imagine (`.img`) files.
//!
//! Reference GDAL version: 3.13.3 (`gdalinfo -json`, `GTiff`, `HFA`, `PAM`).

use serde_json::json;
use std::path::Path;
use terrio::formats::RasterDriver;
use terrio::info::{Info, InfoOptions, info_path};
use terrio::ops::overview::OverviewSelection;
use terrio::ops::translate::{TranslateOptions, translate_path_to_file};
use terrio::raster::RasterData;
use terrio::{
    BandMetadata, DataType, LazyRaster, RasterAttributeTable, RasterConfig, RasterDataset, RasterWriteOptions, RatColumn, RatFieldType,
    RatFieldUsage, RatLinearBinning, RatTableType, RatValue, open_raster, open_raster_lazy, write_raster_dataset,
};

fn sample_palette() -> Vec<[u8; 4]> {
    vec![[10, 20, 30, 255], [200, 0, 0, 255], [0, 200, 0, 255], [0, 0, 200, 255], [9, 9, 9, 255]]
}

fn sample_categories() -> Vec<String> {
    ["water", "urban", "forest", "crop", "bare"].into_iter().map(String::from).collect()
}

fn sample_rat() -> RasterAttributeTable {
    RasterAttributeTable {
        table_type: RatTableType::Thematic,
        linear_binning: None,
        columns: vec![
            RatColumn { name: "Value".into(), field_type: RatFieldType::Integer, usage: RatFieldUsage::MinMax },
            RatColumn { name: "Class".into(), field_type: RatFieldType::String, usage: RatFieldUsage::Name },
        ],
        rows: sample_categories()
            .into_iter()
            .enumerate()
            .map(|(i, name)| vec![RatValue::Integer(i as i32), RatValue::String(name)])
            .collect(),
    }
}

fn byte_raster(cols: usize, rows: usize, bands: usize) -> RasterDataset {
    let cfg = RasterConfig {
        cols,
        rows,
        bands,
        x_min: 140.0,
        y_min: -30.0 - rows as f64 * 0.01,
        cell_size: 0.01,
        cell_size_y: Some(0.01),
        data_type: DataType::U8,
        ..Default::default()
    };
    let pixels: Vec<u8> = (0..cols * rows * bands).map(|i| ((i / 10) % 5) as u8).collect();
    let raster = terrio::Raster::from_data_native(cfg, RasterData::U8(pixels)).unwrap();
    RasterDataset::new(raster, false)
}

/// Builds a minimal valid ERDAS Imagine (`.img`) file with `Eimg_Layer` bands, optional
/// `Edsc_Table` (`Descriptor_Table`) columns and optional `Edsc_BinFunction`.
struct HfaColumnSpec<'a> {
    name: &'a str,
    data_type: u16, // 0=int32, 1=f64, 3=string
    ints: &'a [i32],
    reals: &'a [f64],
    strings: &'a [&'a str],
}

struct HfaLayerSpec<'a> {
    name: &'a str,
    layer_type: u16, // 0=thematic, 1=athematic
    bin_function: Option<(i32, f64, f64)>,
    empty_bin_function: bool,
    columns: Vec<HfaColumnSpec<'a>>,
}

fn build_hfa(cols: u32, rows: u32, layers: &[HfaLayerSpec<'_>]) -> Vec<u8> {
    let mut b = Vec::new();
    let put_u16 = |buf: &mut Vec<u8>, off: usize, v: u16| buf[off..off + 2].copy_from_slice(&v.to_le_bytes());
    let put_u32 = |buf: &mut Vec<u8>, off: usize, v: u32| buf[off..off + 4].copy_from_slice(&v.to_le_bytes());
    let put_f64 = |buf: &mut Vec<u8>, off: usize, v: f64| buf[off..off + 8].copy_from_slice(&v.to_le_bytes());
    let alloc = |buf: &mut Vec<u8>, len: usize| -> u32 {
        let off = buf.len() as u32;
        buf.resize(buf.len() + len, 0);
        off
    };
    let make_node = |buf: &mut Vec<u8>, name: &str, kind: &str, data: u32, data_size: u32| -> u32 {
        let off = alloc(buf, 128) as usize;
        put_u32(buf, off + 16, data);
        put_u32(buf, off + 20, data_size);
        let nb = name.as_bytes();
        buf[off + 24..off + 24 + nb.len().min(63)].copy_from_slice(&nb[..nb.len().min(63)]);
        let kb = kind.as_bytes();
        buf[off + 88..off + 88 + kb.len().min(31)].copy_from_slice(&kb[..kb.len().min(31)]);
        off as u32
    };
    let link_children = |buf: &mut Vec<u8>, parent: u32, children: &[u32]| {
        if let Some(&first) = children.first() {
            put_u32(buf, parent as usize + 12, first);
            for pair in children.windows(2) {
                put_u32(buf, pair[0] as usize, pair[1]);
            }
        }
    };

    // File header: EHFA_HEADER_TAG + header offset at 16.
    alloc(&mut b, 64);
    b[..15].copy_from_slice(b"EHFA_HEADER_TAG");
    put_u32(&mut b, 16, 20);
    let root = make_node(&mut b, "root", "root", 0, 0);
    put_u32(&mut b, 28, root);

    let mut layer_nodes = Vec::new();
    for layer in layers {
        let layer_data = alloc(&mut b, 20) as usize;
        put_u32(&mut b, layer_data, cols);
        put_u32(&mut b, layer_data + 4, rows);
        put_u16(&mut b, layer_data + 8, layer.layer_type);
        put_u16(&mut b, layer_data + 10, 3); // Byte
        put_u32(&mut b, layer_data + 12, cols);
        put_u32(&mut b, layer_data + 16, rows);
        let layer_node = make_node(&mut b, layer.name, "Eimg_Layer", layer_data as u32, 20);

        let block_len = (cols * rows) as usize;
        let block_off = alloc(&mut b, block_len);
        for i in 0..block_len {
            b[block_off as usize + i] = (i % 5) as u8;
        }
        let dms_data = alloc(&mut b, 36) as usize;
        put_u32(&mut b, dms_data, 1);
        put_u32(&mut b, dms_data + 14, 1);
        let e = dms_data + 22;
        put_u32(&mut b, e + 2, block_off);
        put_u32(&mut b, e + 6, block_len as u32);
        put_u16(&mut b, e + 10, 1); // valid
        put_u16(&mut b, e + 12, 0); // uncompressed
        let dms_node = make_node(&mut b, "RasterDMS", "Edms_State", dms_data as u32, 36);

        let mut layer_children = vec![dms_node];
        if !layer.columns.is_empty() || layer.bin_function.is_some() || layer.empty_bin_function {
            let num_rows = layer
                .columns
                .iter()
                .map(|c| match c.data_type {
                    0 => c.ints.len(),
                    1 => c.reals.len(),
                    3 => c.strings.len(),
                    _ => 0,
                })
                .max()
                .unwrap_or(0) as u32;
            let table_data = alloc(&mut b, 4) as usize;
            put_u32(&mut b, table_data, num_rows);
            let table_node = make_node(&mut b, "Descriptor_Table", "Edsc_Table", table_data as u32, 4);
            let mut table_children = Vec::new();
            if let Some((num_bins, min_lim, max_lim)) = layer.bin_function {
                let bf_data = alloc(&mut b, 30) as usize;
                put_u32(&mut b, bf_data, num_bins as u32);
                put_u16(&mut b, bf_data + 4, 0); // direct
                put_f64(&mut b, bf_data + 6, min_lim);
                put_f64(&mut b, bf_data + 14, max_lim);
                table_children.push(make_node(&mut b, "#Bin_Function#", "Edsc_BinFunction", bf_data as u32, 30));
            } else if layer.empty_bin_function {
                table_children.push(make_node(&mut b, "#Bin_Function#", "Edsc_BinFunction", 0, 0));
            }
            for col in &layer.columns {
                let (nrows, ptr, max_chars) = match col.data_type {
                    0 => {
                        let ptr = alloc(&mut b, col.ints.len() * 4);
                        for (i, &v) in col.ints.iter().enumerate() {
                            put_u32(&mut b, ptr as usize + i * 4, v as u32);
                        }
                        (col.ints.len() as u32, ptr, 0u32)
                    }
                    1 => {
                        let ptr = alloc(&mut b, col.reals.len() * 8);
                        for (i, &v) in col.reals.iter().enumerate() {
                            put_f64(&mut b, ptr as usize + i * 8, v);
                        }
                        (col.reals.len() as u32, ptr, 0u32)
                    }
                    3 => {
                        let max_chars = col.strings.iter().map(|s| s.len() + 1).max().unwrap_or(1);
                        let ptr = alloc(&mut b, col.strings.len() * max_chars);
                        for (i, s) in col.strings.iter().enumerate() {
                            let bytes = s.as_bytes();
                            b[ptr as usize + i * max_chars..ptr as usize + i * max_chars + bytes.len()].copy_from_slice(bytes);
                        }
                        (col.strings.len() as u32, ptr, max_chars as u32)
                    }
                    _ => unreachable!(),
                };
                let cd = alloc(&mut b, 14) as usize;
                put_u32(&mut b, cd, nrows);
                put_u32(&mut b, cd + 4, ptr);
                put_u16(&mut b, cd + 8, col.data_type);
                put_u32(&mut b, cd + 10, max_chars);
                table_children.push(make_node(&mut b, col.name, "Edsc_Column", cd as u32, 14));
            }
            link_children(&mut b, table_node, &table_children);
            layer_children.push(table_node);
        }
        link_children(&mut b, layer_node, &layer_children);
        layer_nodes.push(layer_node);
    }
    link_children(&mut b, root, &layer_nodes);
    b
}

#[test]
fn lazy_color_table_matches_header_for_geotiff_and_real_nlcd() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("classes.tif");
    let path_str = path.to_str().unwrap();

    let mut ds = byte_raster(8, 8, 1);
    ds.color_table = sample_palette();
    ds.band_metadata = vec![BandMetadata { color_interp: Some("Palette".into()), ..Default::default() }];
    write_raster_dataset(&ds, path_str, &Default::default()).unwrap();

    let lazy = open_raster_lazy(path_str).unwrap();
    assert_eq!(lazy.color_table().len(), 256);
    assert_eq!(lazy.color_table(), lazy.header().color_table.as_slice());
    assert_eq!(&lazy.color_table()[..5], sample_palette().as_slice());

    let bytes = std::fs::read(&path).unwrap();
    let mem_lazy = LazyRaster::from_tiff_bytes(bytes).unwrap().unwrap();
    assert_eq!(mem_lazy.color_table(), mem_lazy.header().color_table.as_slice());
    assert_eq!(&mem_lazy.color_table()[..5], sample_palette().as_slice());

    if let Ok(data_dir) = std::env::var("TERRIO_TEST_DATA") {
        let nlcd = Path::new(&data_dir).join("nlcd_knoxville.tif");
        if nlcd.is_file() {
            let r = open_raster_lazy(nlcd.to_str().unwrap()).unwrap();
            assert_eq!(r.color_table().len(), 256);
            assert_eq!(r.color_table(), r.header().color_table.as_slice());
        }
    }
}

#[test]
fn geotiff_pam_categories_rat_and_info_json_match_gdal() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rich.tif");
    let path_str = path.to_str().unwrap();

    let rat1 = RasterAttributeTable {
        table_type: RatTableType::Thematic,
        linear_binning: Some(RatLinearBinning { row0_min: 10.0, bin_size: 2.5 }),
        columns: vec![
            RatColumn { name: "Value".into(), field_type: RatFieldType::Integer, usage: RatFieldUsage::MinMax },
            RatColumn { name: "Area".into(), field_type: RatFieldType::Real, usage: RatFieldUsage::Generic },
            RatColumn { name: "Label".into(), field_type: RatFieldType::String, usage: RatFieldUsage::Name },
            RatColumn { name: "Active".into(), field_type: RatFieldType::Boolean, usage: RatFieldUsage::Generic },
            RatColumn { name: "Updated".into(), field_type: RatFieldType::DateTime, usage: RatFieldUsage::Generic },
            RatColumn { name: "Geom".into(), field_type: RatFieldType::WkbGeometry, usage: RatFieldUsage::Generic },
        ],
        rows: vec![
            vec![
                RatValue::Integer(0),
                RatValue::Real(1.25),
                RatValue::String("a & b".into()),
                RatValue::Boolean(true),
                RatValue::DateTime(Some("2026-01-02T03:04:05.000+00:00".into())),
                RatValue::WkbGeometry(Some("POINT (0 0)".into())),
            ],
            vec![
                RatValue::Integer(1),
                RatValue::Real(-2.5),
                RatValue::String("<c>".into()),
                RatValue::Boolean(false),
                RatValue::DateTime(None),
                RatValue::WkbGeometry(None),
            ],
            vec![
                RatValue::Integer(2),
                RatValue::Real(3.75),
                RatValue::String(String::new()),
                RatValue::Boolean(false),
                RatValue::DateTime(None),
                RatValue::WkbGeometry(None),
            ],
        ],
    };
    let rat2 = RasterAttributeTable {
        table_type: RatTableType::Athematic,
        linear_binning: None,
        columns: vec![
            RatColumn { name: "Min".into(), field_type: RatFieldType::Real, usage: RatFieldUsage::Min },
            RatColumn { name: "Max".into(), field_type: RatFieldType::Real, usage: RatFieldUsage::Max },
            RatColumn { name: "Count".into(), field_type: RatFieldType::Integer, usage: RatFieldUsage::PixelCount },
        ],
        rows: vec![vec![RatValue::Real(-1.5), RatValue::Real(2.5), RatValue::Integer(42)]],
    };
    let cats1 = vec!["none & <empty>".to_string(), "class \"A\"".to_string(), "class 'B' > C".to_string()];

    // 1-band GeoTIFF with palette, PAM categories and rich GDAL_METADATA RAT (linear binning,
    // all 6 GDALRATFieldType variants, XML special chars, empty strings and null DateTime/WKB).
    let mut ds = byte_raster(8, 8, 1);
    ds.color_table = sample_palette();
    ds.band_metadata = vec![BandMetadata {
        color_interp: Some("Palette".into()),
        categories: cats1.clone(),
        rat: Some(rat1.clone()),
        ..Default::default()
    }];
    write_raster_dataset(&ds, path_str, &Default::default()).unwrap();
    assert!(Path::new(&format!("{path_str}.aux.xml")).is_file());

    // Eager read
    let eager = open_raster(path_str).unwrap();
    assert_eq!(&eager.color_table[..5], sample_palette().as_slice());
    assert_eq!(eager.band_categories(1), cats1.as_slice());
    assert_eq!(eager.band_rat(1), Some(&rat1));

    // Lazy read
    let lazy = open_raster_lazy(path_str).unwrap();
    assert_eq!(lazy.color_table(), lazy.header().color_table.as_slice());
    assert_eq!(lazy.band_categories(1), cats1.as_slice());
    assert_eq!(lazy.band_rat(1), Some(&rat1));

    // `info_path` JSON matches `gdalinfo -json` structure (`colorTable`, `categories`, `rat`).
    let info = info_path(path_str, &InfoOptions::default()).unwrap();
    let val = serde_json::to_value(&info).unwrap();
    let b1 = &val["bands"][0];
    assert_eq!(b1["colorTable"]["palette"], "RGB");
    assert_eq!(b1["colorTable"]["count"], 256);
    assert_eq!(b1["colorTable"]["entries"][0], json!([10, 20, 30, 255]));
    assert_eq!(b1["categories"], json!(cats1));
    assert_eq!(
        b1["rat"],
        json!({
            "row0Min": 10.0,
            "binSize": 2.5,
            "tableType": "thematic",
            "fieldDefn": [
                {"index": 0, "name": "Value", "type": 0, "usage": 5},
                {"index": 1, "name": "Area", "type": 1, "usage": 0},
                {"index": 2, "name": "Label", "type": 2, "usage": 2},
                {"index": 3, "name": "Active", "type": 3, "usage": 0},
                {"index": 4, "name": "Updated", "type": 4, "usage": 0},
                {"index": 5, "name": "Geom", "type": 5, "usage": 0}
            ],
            "row": [
                {"index": 0, "f": [0, 1.25, "a & b", true, "2026-01-02T03:04:05.000+00:00", "POINT (0 0)"]},
                {"index": 1, "f": [1, -2.5, "<c>", false, null, null]},
                {"index": 2, "f": [2, 3.75, "", false, null, null]}
            ]
        })
    );

    // 2-band GeoTIFF with distinct categories and thematic/athematic RATs per band.
    let multi = dir.path().join("multi.tif");
    let multi_str = multi.to_str().unwrap();
    let mut ds2 = byte_raster(8, 8, 2);
    ds2.band_metadata = vec![
        BandMetadata { categories: cats1.clone(), rat: Some(rat1.clone()), ..Default::default() },
        BandMetadata { rat: Some(rat2.clone()), ..Default::default() },
    ];
    write_raster_dataset(&ds2, multi_str, &Default::default()).unwrap();
    let lazy2 = open_raster_lazy(multi_str).unwrap();
    assert_eq!(lazy2.band_categories(1), cats1.as_slice());
    assert!(lazy2.band_categories(2).is_empty());
    assert_eq!(lazy2.band_rat(1), Some(&rat1));
    assert_eq!(lazy2.band_rat(2), Some(&rat2));
    let info2 = serde_json::to_value(info_path(multi_str, &InfoOptions::default()).unwrap()).unwrap();
    let b2 = &info2["bands"][1];
    assert!(b2.get("colorTable").is_none());
    assert!(b2.get("categories").is_none());
    assert_eq!(
        b2["rat"],
        json!({
            "tableType": "athematic",
            "fieldDefn": [
                {"index": 0, "name": "Min", "type": 1, "usage": 3},
                {"index": 1, "name": "Max", "type": 1, "usage": 4},
                {"index": 2, "name": "Count", "type": 0, "usage": 1}
            ],
            "row": [
                {"index": 0, "f": [-1.5, 2.5, 42]}
            ]
        })
    );
    // PAM override precedence: PAM ColorTable and RAT override GeoTIFF's embedded tags.
    std::fs::write(
        format!("{path_str}.aux.xml"),
        r#"<PAMDataset>
  <PAMRasterBand band="1">
    <ColorTable>
      <Entry c1="99" c2="88" c3="77" c4="128"/>
    </ColorTable>
    <GDALRasterAttributeTable tableType="thematic">
      <FieldDefn index="0">
        <Name>FromPam</Name>
        <Type typeAsString="String">2</Type>
        <Usage usageAsString="Name">2</Usage>
      </FieldDefn>
      <Row index="0"><F>pam_val</F></Row>
    </GDALRasterAttributeTable>
  </PAMRasterBand>
</PAMDataset>"#,
    )
    .unwrap();
    let overridden = open_raster_lazy(path_str).unwrap();
    assert_eq!(overridden.color_table(), &[[99, 88, 77, 128]]);
    assert_eq!(overridden.band_rat(1).unwrap().columns[0].name, "FromPam");
    assert_eq!(overridden.band_rat(1).unwrap().value(0, 0), Some(&RatValue::String("pam_val".into())));
}

#[test]
fn hfa_color_table_rat_and_pam_categories_match_gdal() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("classes.img");
    let path_str = path.to_str().unwrap();

    let red = [10.0 / 255.0, 200.0 / 255.0, 0.0, 0.0, 9.0 / 255.0];
    let green = [20.0 / 255.0, 0.0, 200.0 / 255.0, 0.0, 9.0 / 255.0];
    let blue = [30.0 / 255.0, 0.0, 0.0, 200.0 / 255.0, 9.0 / 255.0];
    let opacity = [1.0, 1.0, 1.0, 200.0 / 255.0, 0.0];
    let vals = [0, 1, 2, 3, 4];
    let hist = [100.0, 200.0, 300.0, 400.0, 500.0];
    let names = ["water", "urban", "forest", "crop", "bare"];

    let bytes = build_hfa(
        8,
        8,
        &[
            HfaLayerSpec {
                name: "Layer_1",
                layer_type: 0, // thematic
                bin_function: Some((5, 10.0, 20.0)),
                empty_bin_function: false,
                columns: vec![
                    HfaColumnSpec { name: "Red", data_type: 1, ints: &[], reals: &red, strings: &[] },
                    HfaColumnSpec { name: "Green", data_type: 1, ints: &[], reals: &green, strings: &[] },
                    HfaColumnSpec { name: "Blue", data_type: 1, ints: &[], reals: &blue, strings: &[] },
                    HfaColumnSpec { name: "Opacity", data_type: 1, ints: &[], reals: &opacity, strings: &[] },
                    HfaColumnSpec { name: "Value", data_type: 0, ints: &vals, reals: &[], strings: &[] },
                    HfaColumnSpec { name: "Histogram", data_type: 1, ints: &[], reals: &hist, strings: &[] },
                    HfaColumnSpec { name: "Class_Names", data_type: 3, ints: &[], reals: &[], strings: &names },
                ],
            },
            HfaLayerSpec {
                name: "Layer_2",
                layer_type: 1, // athematic
                bin_function: None,
                empty_bin_function: true,
                columns: vec![HfaColumnSpec { name: "Class_Names", data_type: 3, ints: &[], reals: &[], strings: &["only"] }],
            },
        ],
    );
    std::fs::write(&path, bytes).unwrap();

    // Without .aux.xml: categories are empty, color_table and RAT come from Edsc_Table.
    let lazy = open_raster_lazy(path_str).unwrap();
    let expected_ct = [[10, 20, 30, 255], [200, 0, 0, 255], [0, 200, 0, 255], [0, 0, 200, 200], [9, 9, 9, 0]];
    assert_eq!(lazy.color_table(), expected_ct);
    assert_eq!(lazy.header().color_table, expected_ct);
    assert!(lazy.band_categories(1).is_empty());

    let rat1 = lazy.band_rat(1).unwrap();
    assert_eq!(rat1.table_type, RatTableType::Thematic);
    assert_eq!(rat1.linear_binning, Some(RatLinearBinning { row0_min: 10.0, bin_size: 2.5 }));
    assert_eq!(rat1.column_count(), 7);
    assert_eq!(rat1.row_count(), 5);
    assert_eq!(rat1.columns[0], RatColumn { name: "Red".into(), field_type: RatFieldType::Integer, usage: RatFieldUsage::Red });
    assert_eq!(rat1.columns[3], RatColumn { name: "Opacity".into(), field_type: RatFieldType::Integer, usage: RatFieldUsage::Alpha });
    assert_eq!(rat1.columns[5], RatColumn { name: "Histogram".into(), field_type: RatFieldType::Real, usage: RatFieldUsage::PixelCount });
    assert_eq!(rat1.columns[6], RatColumn { name: "Class_Names".into(), field_type: RatFieldType::String, usage: RatFieldUsage::Name });
    assert_eq!(rat1.value(3, 3), Some(&RatValue::Integer(200)));
    assert_eq!(rat1.value(4, 6), Some(&RatValue::String("bare".into())));

    let rat2 = lazy.band_rat(2).unwrap();
    assert_eq!(rat2.table_type, RatTableType::Athematic);
    assert_eq!(rat2.linear_binning, None);
    assert_eq!(rat2.value(0, 0), Some(&RatValue::String("only".into())));

    // With .img.aux.xml: categories are loaded too.
    std::fs::write(
        format!("{path_str}.aux.xml"),
        "<PAMDataset><PAMRasterBand band=\"1\"><CategoryNames><Category>water</Category><Category>urban</Category><Category>forest</Category><Category>crop</Category><Category>bare</Category></CategoryNames></PAMRasterBand></PAMDataset>",
    )
    .unwrap();
    let info = info_path(path_str, &InfoOptions::default()).unwrap();
    let val = serde_json::to_value(&info).unwrap();
    assert_eq!(val["bands"][0]["colorTable"]["count"], 5);
    assert_eq!(val["bands"][0]["colorTable"]["entries"][3], json!([0, 0, 200, 200]));
    assert_eq!(val["bands"][0]["categories"], json!(names));
    assert_eq!(val["bands"][0]["rat"]["row0Min"], 10.0);
    assert_eq!(val["bands"][0]["rat"]["binSize"], 2.5);
    assert_eq!(val["bands"][0]["rat"]["tableType"], "thematic");
    assert_eq!(val["bands"][1]["rat"]["tableType"], "athematic");
    assert!(val["bands"][1]["rat"].get("row0Min").is_none());

    // Without Opacity column: alpha defaults to 255.
    let no_op = dir.path().join("no_opacity.img");
    let bytes = build_hfa(
        4,
        4,
        &[HfaLayerSpec {
            name: "Layer_1",
            layer_type: 0,
            bin_function: None,
            empty_bin_function: false,
            columns: vec![
                HfaColumnSpec { name: "Red", data_type: 1, ints: &[], reals: &[1.0, 0.0], strings: &[] },
                HfaColumnSpec { name: "Green", data_type: 1, ints: &[], reals: &[0.0, 1.0], strings: &[] },
                HfaColumnSpec { name: "Blue", data_type: 1, ints: &[], reals: &[0.0, 0.0], strings: &[] },
            ],
        }],
    );
    std::fs::write(&no_op, bytes).unwrap();
    let r = open_raster_lazy(no_op.to_str().unwrap()).unwrap();
    assert_eq!(r.color_table(), &[[255, 0, 0, 255], [0, 255, 0, 255]]);
}

#[test]
fn copies_preserve_color_table_categories_and_rat_in_aux_xml() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.tif");
    let src_str = src.to_str().unwrap();

    let mut ds = byte_raster(8, 8, 1);
    ds.color_table = sample_palette();
    ds.band_metadata = vec![BandMetadata {
        color_interp: Some("Palette".into()),
        categories: sample_categories(),
        rat: Some(sample_rat()),
        ..Default::default()
    }];
    write_raster_dataset(&ds, src_str, &Default::default()).unwrap();

    // 1. GeoTIFF copy via translate_path_to_file
    let tif_copy = dir.path().join("copy.tif");
    translate_path_to_file(src_str, &TranslateOptions::default(), OverviewSelection::Auto, tif_copy.to_str().unwrap(), &Default::default())
        .unwrap();
    let r = open_raster_lazy(tif_copy.to_str().unwrap()).unwrap();
    assert_eq!(&r.color_table()[..5], sample_palette().as_slice());
    assert_eq!(r.band_categories(1), sample_categories().as_slice());
    assert_eq!(r.band_rat(1), Some(&sample_rat()));

    // 2. COG copy via write_raster_dataset
    let cog_copy = dir.path().join("copy_cog.tif");
    let cog_opts = RasterWriteOptions { driver: Some(RasterDriver::Cog), ..Default::default() };
    write_raster_dataset(&open_raster(src_str).unwrap(), cog_copy.to_str().unwrap(), &cog_opts).unwrap();
    let r = open_raster_lazy(cog_copy.to_str().unwrap()).unwrap();
    assert_eq!(&r.color_table()[..5], sample_palette().as_slice());
    assert_eq!(r.band_categories(1), sample_categories().as_slice());
    assert_eq!(r.band_rat(1), Some(&sample_rat()));

    // 3. Streamed LazyRaster::write copy (StripWriter path)
    let streamed = dir.path().join("streamed.tif");
    open_raster_lazy(src_str).unwrap().write(streamed.to_str().unwrap(), &Default::default()).unwrap();
    let r = open_raster_lazy(streamed.to_str().unwrap()).unwrap();
    assert_eq!(&r.color_table()[..5], sample_palette().as_slice());
    assert_eq!(r.band_categories(1), sample_categories().as_slice());
    assert_eq!(r.band_rat(1), Some(&sample_rat()));

    // 4. PNG copy (indexed PLTE + PAM .aux.xml with categories and RAT)
    let png_copy = dir.path().join("copy.png");
    translate_path_to_file(src_str, &TranslateOptions::default(), OverviewSelection::Auto, png_copy.to_str().unwrap(), &Default::default())
        .unwrap();
    assert!(Path::new(&format!("{}.aux.xml", png_copy.display())).is_file());
    let r = open_raster_lazy(png_copy.to_str().unwrap()).unwrap();
    assert_eq!(&r.color_table()[..5], sample_palette().as_slice());
    assert_eq!(r.band_categories(1), sample_categories().as_slice());
    assert_eq!(r.band_rat(1), Some(&sample_rat()));

    // 5. XYZ copy (PAM .aux.xml with ColorTable, CategoryNames and RAT)
    let xyz_copy = dir.path().join("copy.xyz");
    translate_path_to_file(src_str, &TranslateOptions::default(), OverviewSelection::Auto, xyz_copy.to_str().unwrap(), &Default::default())
        .unwrap();
    assert!(Path::new(&format!("{}.aux.xml", xyz_copy.display())).is_file());
    let r = open_raster_lazy(xyz_copy.to_str().unwrap()).unwrap();
    assert_eq!(&r.color_table()[..5], sample_palette().as_slice());
    assert_eq!(r.band_categories(1), sample_categories().as_slice());
    assert_eq!(r.band_rat(1), Some(&sample_rat()));

    // 6. Info text output includes Color Table, Categories and RAT summary lines.
    let text = Info::Raster(Box::new(terrio::info::raster_info(&open_raster(src_str).unwrap(), &InfoOptions::default()))).to_text();
    assert!(text.contains("Color Table (RGB with 256 entries)"), "{text}");
    assert!(text.contains("Categories: water, urban, forest, crop, bare"), "{text}");
    assert!(text.contains("RAT: thematic (2 columns, 5 rows)"), "{text}");
}

#[test]
fn overwriting_geotiff_clears_stale_pam_color_table_and_rat() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("target.tif");
    let out_str = out.to_str().unwrap();
    let aux = dir.path().join("target.tif.aux.xml");
    let stale_aux = r#"<PAMDataset>
  <Metadata domain="xml:keep"><Item name="KEEP">yes</Item></Metadata>
  <PAMRasterBand band="1">
    <ColorTable>
      <Entry c1="99" c2="88" c3="77" c4="255"/>
    </ColorTable>
    <GDALRasterAttributeTable tableType="thematic">
      <FieldDefn index="0">
        <Name>StaleCol</Name>
        <Type typeAsString="String">2</Type>
        <Usage usageAsString="Name">2</Usage>
      </FieldDefn>
      <Row index="0"><F>stale_row</F></Row>
    </GDALRasterAttributeTable>
  </PAMRasterBand>
</PAMDataset>"#;

    // 1. Overwrite with a grayscale dataset via write_raster_dataset: must stay grayscale with no RAT.
    std::fs::write(&aux, stale_aux).unwrap();
    let gray = byte_raster(4, 4, 1);
    write_raster_dataset(&gray, out_str, &Default::default()).unwrap();
    let reopened = open_raster_lazy(out_str).unwrap();
    assert!(reopened.color_table().is_empty());
    assert_ne!(reopened.header().band_metadata[0].color_interp.as_deref(), Some("Palette"));
    assert!(reopened.band_rat(1).is_none());

    // 2. Overwrite with a new palette + RAT via write_raster_dataset: must use the new palette and RAT.
    std::fs::write(&aux, stale_aux).unwrap();
    let mut pal = byte_raster(4, 4, 1);
    pal.color_table = sample_palette();
    pal.band_metadata = vec![BandMetadata { color_interp: Some("Palette".into()), rat: Some(sample_rat()), ..Default::default() }];
    write_raster_dataset(&pal, out_str, &Default::default()).unwrap();
    let reopened = open_raster_lazy(out_str).unwrap();
    assert_eq!(&reopened.color_table()[..5], sample_palette().as_slice());
    assert_eq!(reopened.band_rat(1), Some(&sample_rat()));

    // 3. Streamed overwrite (StripWriter via LazyRaster::write) with no RAT clears stale PAM RAT & ColorTable.
    let src_gray = dir.path().join("src_gray.tif");
    write_raster_dataset(&gray, src_gray.to_str().unwrap(), &Default::default()).unwrap();
    std::fs::write(&aux, stale_aux).unwrap();
    open_raster_lazy(src_gray.to_str().unwrap()).unwrap().write(out_str, &Default::default()).unwrap();
    let reopened = open_raster_lazy(out_str).unwrap();
    assert!(reopened.color_table().is_empty());
    assert!(reopened.band_rat(1).is_none());

    // 4. Streamed overwrite (StripWriter via translate_path_to_file) with a new RAT uses the new RAT.
    let src_pal = dir.path().join("src_pal.tif");
    write_raster_dataset(&pal, src_pal.to_str().unwrap(), &Default::default()).unwrap();
    std::fs::write(&aux, stale_aux).unwrap();
    translate_path_to_file(src_pal.to_str().unwrap(), &TranslateOptions::default(), OverviewSelection::Auto, out_str, &Default::default())
        .unwrap();
    let reopened = open_raster_lazy(out_str).unwrap();
    assert_eq!(&reopened.color_table()[..5], sample_palette().as_slice());
    assert_eq!(reopened.band_rat(1), Some(&sample_rat()));
}

fn write_two_band_paletted_hfa(dir: &Path) -> (std::path::PathBuf, Vec<[u8; 4]>, Vec<[u8; 4]>) {
    let red_ct = vec![[255, 0, 0, 255]; 3];
    let blue_ct = vec![[0, 0, 255, 255]; 3];
    let img_path = dir.join("two_ct.img");
    let ones = [1.0; 3];
    let zeros = [0.0; 3];
    let bytes = build_hfa(
        8,
        8,
        &[
            HfaLayerSpec {
                name: "Layer_1",
                layer_type: 0,
                bin_function: None,
                empty_bin_function: false,
                columns: vec![
                    HfaColumnSpec { name: "Red", data_type: 1, ints: &[], reals: &ones, strings: &[] },
                    HfaColumnSpec { name: "Green", data_type: 1, ints: &[], reals: &zeros, strings: &[] },
                    HfaColumnSpec { name: "Blue", data_type: 1, ints: &[], reals: &zeros, strings: &[] },
                ],
            },
            HfaLayerSpec {
                name: "Layer_2",
                layer_type: 0,
                bin_function: None,
                empty_bin_function: false,
                columns: vec![
                    HfaColumnSpec { name: "Red", data_type: 1, ints: &[], reals: &zeros, strings: &[] },
                    HfaColumnSpec { name: "Green", data_type: 1, ints: &[], reals: &zeros, strings: &[] },
                    HfaColumnSpec { name: "Blue", data_type: 1, ints: &[], reals: &ones, strings: &[] },
                ],
            },
        ],
    );
    std::fs::write(&img_path, bytes).unwrap();
    (img_path, red_ct, blue_ct)
}

#[test]
fn hfa_layers_keep_per_band_color_tables() {
    let dir = tempfile::tempdir().unwrap();
    let (img_path, red_ct, blue_ct) = write_two_band_paletted_hfa(dir.path());
    let img_str = img_path.to_str().unwrap();

    let eager = open_raster(img_str).unwrap();
    assert_eq!(eager.color_table, red_ct);
    assert!(eager.band_metadata[0].color_table.is_empty(), "band 1 table must live only in ds.color_table");
    assert_eq!(eager.band_color_table(1), red_ct.as_slice());
    assert_eq!(eager.band_color_table(2), blue_ct.as_slice());
    assert!(eager.band_color_table(0).is_empty());
    assert!(eager.band_color_table(3).is_empty());

    let lazy = open_raster_lazy(img_str).unwrap();
    assert_eq!(lazy.color_table(), red_ct.as_slice());
    assert_eq!(lazy.header().color_table, red_ct);
    assert_eq!(lazy.band_color_table(1), red_ct.as_slice());
    assert_eq!(lazy.band_color_table(2), blue_ct.as_slice());
    assert!(lazy.band_color_table(0).is_empty());
    assert!(lazy.band_color_table(3).is_empty());

    let info = serde_json::to_value(info_path(img_str, &InfoOptions::default()).unwrap()).unwrap();
    assert_eq!(info["bands"][0]["colorTable"]["palette"], "RGB");
    assert_eq!(info["bands"][0]["colorTable"]["count"], 3);
    assert_eq!(info["bands"][0]["colorTable"]["entries"], json!(red_ct));
    assert_eq!(info["bands"][1]["colorTable"]["palette"], "RGB");
    assert_eq!(info["bands"][1]["colorTable"]["count"], 3);
    assert_eq!(info["bands"][1]["colorTable"]["entries"], json!(blue_ct));

    // Three-layer HFA with only band 3 paletted (matching GDAL 3.13.2).
    let three_img = dir.path().join("band3_only.img");
    let ones = [1.0; 3];
    let zeros = [0.0; 3];
    let three_bytes = build_hfa(
        8,
        8,
        &[
            HfaLayerSpec { name: "Layer_1", layer_type: 1, bin_function: None, empty_bin_function: false, columns: vec![] },
            HfaLayerSpec { name: "Layer_2", layer_type: 1, bin_function: None, empty_bin_function: false, columns: vec![] },
            HfaLayerSpec {
                name: "Layer_3",
                layer_type: 0,
                bin_function: None,
                empty_bin_function: false,
                columns: vec![
                    HfaColumnSpec { name: "Red", data_type: 1, ints: &[], reals: &zeros, strings: &[] },
                    HfaColumnSpec { name: "Green", data_type: 1, ints: &[], reals: &zeros, strings: &[] },
                    HfaColumnSpec { name: "Blue", data_type: 1, ints: &[], reals: &ones, strings: &[] },
                ],
            },
        ],
    );
    std::fs::write(&three_img, three_bytes).unwrap();
    let three_str = three_img.to_str().unwrap();
    let three_lazy = open_raster_lazy(three_str).unwrap();
    assert!(three_lazy.color_table().is_empty());
    assert!(three_lazy.band_color_table(1).is_empty());
    assert!(three_lazy.band_color_table(2).is_empty());
    assert_eq!(three_lazy.band_color_table(3), blue_ct.as_slice());

    let b3_tif = dir.path().join("band3.tif");
    translate_path_to_file(
        three_str,
        &TranslateOptions { bands: vec![3], ..Default::default() },
        OverviewSelection::Auto,
        b3_tif.to_str().unwrap(),
        &Default::default(),
    )
    .unwrap();
    let b3_tif_lazy = open_raster_lazy(b3_tif.to_str().unwrap()).unwrap();
    assert_eq!(&b3_tif_lazy.color_table()[..3], blue_ct.as_slice());
    assert!(!Path::new(&format!("{}.aux.xml", b3_tif.to_str().unwrap())).exists());
}

#[test]
fn clearing_dataset_color_table_clears_band1_everywhere() {
    let dir = tempfile::tempdir().unwrap();
    let (img_path, red_ct, blue_ct) = write_two_band_paletted_hfa(dir.path());
    let mut ds = open_raster(img_path.to_str().unwrap()).unwrap();
    assert_eq!(ds.band_color_table(1), red_ct.as_slice());
    assert_eq!(ds.band_color_table(2), blue_ct.as_slice());

    ds.color_table.clear();
    assert!(ds.band_color_table(1).is_empty());
    assert_eq!(ds.band_color_table(2), blue_ct.as_slice());

    let info = serde_json::to_value(terrio::info::raster_info(&ds, &InfoOptions::default())).unwrap();
    assert!(info["bands"][0].get("colorTable").is_none());
    assert_eq!(info["bands"][1]["colorTable"]["entries"], json!(blue_ct));

    let out_tif = dir.path().join("cleared_b1.tif");
    write_raster_dataset(&ds, out_tif.to_str().unwrap(), &Default::default()).unwrap();
    let reopened = open_raster_lazy(out_tif.to_str().unwrap()).unwrap();
    assert!(reopened.color_table().is_empty());
    assert!(reopened.band_color_table(1).is_empty());
}

#[test]
fn pam_color_tables_follow_gdal_per_driver_rules() {
    let dir = tempfile::tempdir().unwrap();
    let red_ct = vec![[255, 0, 0, 255]; 3];
    let pam_two = r#"<PAMDataset>
  <PAMRasterBand band="1">
    <ColorTable>
      <Entry c1="255" c2="0" c3="0" c4="255"/>
      <Entry c1="255" c2="0" c3="0" c4="255"/>
      <Entry c1="255" c2="0" c3="0" c4="255"/>
    </ColorTable>
  </PAMRasterBand>
  <PAMRasterBand band="2">
    <ColorTable>
      <Entry c1="0" c2="0" c3="255" c4="255"/>
      <Entry c1="0" c2="0" c3="255" c4="255"/>
      <Entry c1="0" c2="0" c3="255" c4="255"/>
    </ColorTable>
  </PAMRasterBand>
</PAMDataset>"#;
    let pam_one = r#"<PAMDataset>
  <PAMRasterBand band="1">
    <ColorTable>
      <Entry c1="255" c2="0" c3="0" c4="255"/>
      <Entry c1="255" c2="0" c3="0" c4="255"/>
      <Entry c1="255" c2="0" c3="0" c4="255"/>
    </ColorTable>
  </PAMRasterBand>
</PAMDataset>"#;

    // GeoTIFF: applies PAM <ColorTable> on band 1 only; ignores band 2+ (matching GDAL 3.13.2).
    let pam_tif = dir.path().join("pam_two.tif");
    let pam_str = pam_tif.to_str().unwrap();
    write_raster_dataset(&byte_raster(8, 8, 2), pam_str, &Default::default()).unwrap();
    std::fs::write(format!("{pam_str}.aux.xml"), pam_two).unwrap();
    let pam_eager = open_raster(pam_str).unwrap();
    assert_eq!(pam_eager.color_table, red_ct);
    assert_eq!(pam_eager.band_color_table(1), red_ct.as_slice());
    assert!(pam_eager.band_color_table(2).is_empty());
    let pam_lazy = open_raster_lazy(pam_str).unwrap();
    assert_eq!(pam_lazy.color_table(), red_ct.as_slice());
    assert_eq!(pam_lazy.band_color_table(1), red_ct.as_slice());
    assert!(pam_lazy.band_color_table(2).is_empty());
    let pam_info = serde_json::to_value(info_path(pam_str, &InfoOptions::default()).unwrap()).unwrap();
    assert_eq!(pam_info["bands"][0]["colorTable"]["entries"], json!(red_ct));
    assert!(pam_info["bands"][1].get("colorTable").is_none());

    // Drivers that defer band 1 to PAM: AAIGrid, GSBG, XYZ.
    for ext in ["asc", "grd", "xyz"] {
        let p = dir.path().join(format!("defer.{ext}"));
        let p_str = p.to_str().unwrap();
        write_raster_dataset(&byte_raster(4, 4, 1), p_str, &Default::default()).unwrap();
        std::fs::write(format!("{p_str}.aux.xml"), pam_one).unwrap();
        let reopened = open_raster_lazy(p_str).unwrap();
        assert_eq!(reopened.band_color_table(1), red_ct.as_slice(), "{ext} should read PAM band 1 color table");
    }

    // Drivers that do NOT defer to PAM for color tables (matching GDAL 3.13.2):
    // PNG, EHdr, ENVI, ERS, JPEG, RST.
    for (name, bands, xml) in [
        ("nodefer.png", 2, pam_two),
        ("nodefer.bil", 2, pam_two),
        ("nodefer.bsq", 2, pam_two),
        ("nodefer.ers", 2, pam_two),
        ("nodefer.jpg", 1, pam_one),
        ("nodefer.rst", 1, pam_one),
    ] {
        let p = dir.path().join(name);
        let p_str = p.to_str().unwrap();
        write_raster_dataset(&byte_raster(4, 4, bands), p_str, &Default::default()).unwrap();
        std::fs::write(format!("{p_str}.aux.xml"), xml).unwrap();
        let reopened = open_raster_lazy(p_str).unwrap();
        assert!(reopened.color_table().is_empty(), "{name} should ignore PAM color table on band 1");
        assert!(reopened.band_color_table(1).is_empty(), "{name} should ignore PAM color table on band 1");
        if bands > 1 {
            assert!(reopened.band_color_table(2).is_empty(), "{name} should ignore PAM color table on band 2");
        }
        let info = serde_json::to_value(info_path(p_str, &InfoOptions::default()).unwrap()).unwrap();
        assert!(info["bands"][0].get("colorTable").is_none(), "{name} info band 1");
        if bands > 1 {
            assert!(info["bands"][1].get("colorTable").is_none(), "{name} info band 2");
        }
    }
}

#[test]
fn copies_preserve_or_strip_per_band_color_tables_by_format() {
    let dir = tempfile::tempdir().unwrap();
    let (img_path, red_ct, blue_ct) = write_two_band_paletted_hfa(dir.path());
    let img_str = img_path.to_str().unwrap();
    let eager = open_raster(img_str).unwrap();

    // Extracting band 2 to a single-band GeoTIFF preserves band 2's blue color table in the
    // embedded TIFF ColorMap without creating a duplicate .aux.xml sidecar.
    let b2_tif = dir.path().join("band2.tif");
    translate_path_to_file(
        img_str,
        &TranslateOptions { bands: vec![2], ..Default::default() },
        OverviewSelection::Auto,
        b2_tif.to_str().unwrap(),
        &Default::default(),
    )
    .unwrap();
    let b2_tif_lazy = open_raster_lazy(b2_tif.to_str().unwrap()).unwrap();
    assert_eq!(&b2_tif_lazy.color_table()[..3], blue_ct.as_slice());
    assert_eq!(&b2_tif_lazy.band_color_table(1)[..3], blue_ct.as_slice());
    assert!(!Path::new(&format!("{}.aux.xml", b2_tif.to_str().unwrap())).exists());

    // Extracting band 2 to an AAIGrid (.asc) preserves band 2's color table in PAM.
    let b2_asc = dir.path().join("band2.asc");
    translate_path_to_file(
        img_str,
        &TranslateOptions { bands: vec![2], ..Default::default() },
        OverviewSelection::Auto,
        b2_asc.to_str().unwrap(),
        &Default::default(),
    )
    .unwrap();
    let b2_asc_lazy = open_raster_lazy(b2_asc.to_str().unwrap()).unwrap();
    assert_eq!(b2_asc_lazy.band_color_table(1), blue_ct.as_slice());

    // Multi-band GeoTIFF copy of a 2-layer .img writes band 1's color table to PAM (which GDAL
    // reads) and does not write band 2's table (which GDAL ignores).
    let two_tif_direct = dir.path().join("two_ct_direct.tif");
    write_raster_dataset(&eager, two_tif_direct.to_str().unwrap(), &Default::default()).unwrap();
    let two_tif_direct_lazy = open_raster_lazy(two_tif_direct.to_str().unwrap()).unwrap();
    assert_eq!(two_tif_direct_lazy.band_color_table(1), red_ct.as_slice());
    assert!(two_tif_direct_lazy.band_color_table(2).is_empty());

    let two_tif_copy = dir.path().join("two_ct_copy.tif");
    translate_path_to_file(
        img_str,
        &TranslateOptions::default(),
        OverviewSelection::Auto,
        two_tif_copy.to_str().unwrap(),
        &Default::default(),
    )
    .unwrap();
    let two_tif_copy_lazy = open_raster_lazy(two_tif_copy.to_str().unwrap()).unwrap();
    assert_eq!(two_tif_copy_lazy.band_color_table(1), red_ct.as_slice());
    assert!(two_tif_copy_lazy.band_color_table(2).is_empty());

    // Lossy formats and compressions (JPEG, WebP, JPEG-compressed GeoTIFF) and formats that do
    // not read PAM color tables (ERS, multi-band PNG) do not emit PAM <ColorTable>.
    let mut three_ct_ds = byte_raster(8, 8, 3);
    three_ct_ds.color_table = red_ct.clone();
    three_ct_ds.band_metadata =
        vec![BandMetadata::default(), BandMetadata { color_table: blue_ct.clone(), ..Default::default() }, BandMetadata::default()];
    let three_tif_jpeg = dir.path().join("three_ct_jpeg.tif");
    write_raster_dataset(
        &three_ct_ds,
        three_tif_jpeg.to_str().unwrap(),
        &RasterWriteOptions { compression: Some("JPEG".into()), ..Default::default() },
    )
    .unwrap();
    let three_tif_jpeg_lazy = open_raster_lazy(three_tif_jpeg.to_str().unwrap()).unwrap();
    assert!(three_tif_jpeg_lazy.band_color_table(1).is_empty());
    assert!(three_tif_jpeg_lazy.band_color_table(2).is_empty());

    for ext in ["ers", "png"] {
        let out = dir.path().join(format!("two_ct.{ext}"));
        translate_path_to_file(img_str, &TranslateOptions::default(), OverviewSelection::Auto, out.to_str().unwrap(), &Default::default())
            .unwrap();
        let reopened = open_raster_lazy(out.to_str().unwrap()).unwrap();
        assert!(reopened.band_color_table(1).is_empty(), "{ext} band 1");
        assert!(reopened.band_color_table(2).is_empty(), "{ext} band 2");
        if let Ok(xml) = std::fs::read_to_string(format!("{}.aux.xml", out.display())) {
            assert!(!xml.contains("<ColorTable>"), "{ext} should not write PAM ColorTable: {xml}");
        }
    }

    let jpg_copy = dir.path().join("band1.jpg");
    translate_path_to_file(
        img_str,
        &TranslateOptions { bands: vec![1], ..Default::default() },
        OverviewSelection::Auto,
        jpg_copy.to_str().unwrap(),
        &Default::default(),
    )
    .unwrap();
    let jpg_reopened = open_raster_lazy(jpg_copy.to_str().unwrap()).unwrap();
    assert!(jpg_reopened.color_table().is_empty());
    assert!(jpg_reopened.band_color_table(1).is_empty());

    #[cfg(feature = "webp")]
    {
        let webp_copy = dir.path().join("rgb.webp");
        write_raster_dataset(&three_ct_ds, webp_copy.to_str().unwrap(), &Default::default()).unwrap();
        let webp_reopened = open_raster_lazy(webp_copy.to_str().unwrap()).unwrap();
        assert!(webp_reopened.color_table().is_empty());
        assert!(webp_reopened.band_color_table(1).is_empty());
        assert!(webp_reopened.band_color_table(2).is_empty());
    }
}

#[test]
fn average_resampling_uses_extracted_band2_color_table() {
    let pal_cfg = RasterConfig {
        cols: 4,
        rows: 4,
        bands: 2,
        x_min: 140.0,
        y_min: -30.04,
        cell_size: 0.01,
        cell_size_y: Some(0.01),
        data_type: DataType::U8,
        ..Default::default()
    };
    // Band 2 alternates 0 (red) and 2 (blue) across each 2x2 block: palette-aware average is
    // purple (3), whereas raw numeric average would be 1 (green).
    let mut pixels = vec![0u8; 16];
    pixels.extend((0..16).map(|i| if i % 2 == 0 { 0 } else { 2 }));
    let pal_raster = terrio::Raster::from_data_native(pal_cfg, RasterData::U8(pixels)).unwrap();
    let mut two_band = RasterDataset::new(pal_raster, false);
    two_band.band_metadata = vec![
        BandMetadata::default(),
        BandMetadata { color_table: vec![[255, 0, 0, 255], [0, 255, 0, 255], [0, 0, 255, 255], [128, 0, 128, 255]], ..Default::default() },
    ];
    let mut src_lazy = LazyRaster::from(two_band);
    let band2_ds = src_lazy
        .read_window(terrio::Window { x: 0, y: 0, width: 4, height: 4 }, &terrio::WindowOptions { bands: vec![2], ..Default::default() })
        .unwrap();
    assert_eq!(band2_ds.color_table.len(), 4);
    assert!(band2_ds.band_metadata[0].color_table.is_empty());

    let mut pal_lazy = LazyRaster::from(band2_ds);
    let resampled = pal_lazy
        .read_resampled(&terrio::ResampledReadOptions { size: (2, 2), resampling: terrio::ops::Resampling::Average, ..Default::default() })
        .unwrap();
    let RasterData::U8(out_pixels) = &resampled.raster.data else { panic!("expected U8") };
    assert_eq!(out_pixels.as_slice(), &[3, 3, 3, 3]);
}

/// A paletted band after the first (an Imagine layer's) is resampled as GDAL resamples it band by
/// band: Average and RMS average its colors and an interpolating kernel falls back to nearest
/// neighbour, while the unpaletted band beside it is resampled numerically. Values from GDAL
/// 3.12.1 `ReadAsArray(buf_xsize, buf_ysize, resample_alg)` on the same pixels in an `.img`.
#[test]
fn paletted_later_band_resamples_by_its_own_palette() {
    let cfg = RasterConfig {
        cols: 4,
        rows: 4,
        bands: 2,
        x_min: 140.0,
        y_min: -30.04,
        cell_size: 0.01,
        cell_size_y: Some(0.01),
        data_type: DataType::U8,
        ..Default::default()
    };
    // Band 1 is a gradient without a palette; band 2 alternates red (0) and blue (2), whose
    // palette-aware average is purple (3) rather than the numeric mean 1 (green).
    let mut pixels: Vec<u8> = (0..16).map(|i| i * 10).collect();
    pixels.extend((0..16).map(|i| if i % 2 == 0 { 0 } else { 2 }));
    let raster = terrio::Raster::from_data_native(cfg, RasterData::U8(pixels)).unwrap();
    let mut ds = RasterDataset::new(raster, false);
    ds.band_metadata = vec![
        BandMetadata::default(),
        BandMetadata {
            color_interp: Some("Palette".into()),
            color_table: vec![[255, 0, 0, 255], [0, 255, 0, 255], [0, 0, 255, 255], [128, 0, 128, 255]],
            ..Default::default()
        },
    ];
    let mut lazy = LazyRaster::from(ds);
    let read = |lazy: &mut LazyRaster, bands: Vec<usize>, size: usize, resampling: terrio::ops::Resampling| {
        let out =
            lazy.read_resampled(&terrio::ResampledReadOptions { bands, size: (size, size), resampling, ..Default::default() }).unwrap();
        let RasterData::U8(values) = out.raster.data else { panic!("expected U8") };
        values
    };
    use terrio::ops::Resampling::{Average, Bilinear, Cubic, Rms};
    assert_eq!(read(&mut lazy, vec![2], 2, Average), [3, 3, 3, 3]);
    assert_eq!(read(&mut lazy, vec![1, 2], 2, Average), [25, 45, 105, 125, 3, 3, 3, 3]);
    assert_eq!(read(&mut lazy, vec![1, 2], 2, Rms), [32, 49, 107, 127, 3, 3, 3, 3]);
    assert_eq!(read(&mut lazy, vec![2], 3, Bilinear), [0, 0, 2, 0, 0, 2, 0, 0, 2]);
    assert_eq!(read(&mut lazy, vec![1, 2], 3, Bilinear), [15, 27, 39, 63, 75, 87, 111, 123, 135, 0, 0, 2, 0, 0, 2, 0, 0, 2]);
    assert_eq!(read(&mut lazy, vec![1, 2], 3, Cubic), [9, 23, 36, 62, 75, 88, 114, 127, 141, 0, 0, 2, 0, 0, 2, 0, 0, 2]);

    // Fractional equal-size window on mixed numerical + paletted bands must still interpolate band 1
    // while keeping band 2 nearest-neighbour (not collapse both bands to nearest).
    let frac = |lazy: &mut LazyRaster, bands: Vec<usize>| {
        let out = lazy
            .read_resampled(&terrio::ResampledReadOptions {
                bands,
                window: Some((0.25, 0.25, 3.0, 3.0)),
                size: (3, 3),
                resampling: Bilinear,
                ..Default::default()
            })
            .unwrap();
        let RasterData::U8(values) = out.raster.data else { panic!("expected U8") };
        values
    };
    let mut expected_mixed = frac(&mut lazy, vec![1]);
    expected_mixed.extend(frac(&mut lazy, vec![2]));
    assert_eq!(frac(&mut lazy, vec![1, 2]), expected_mixed);
}
