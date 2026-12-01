//! CLI `terrio info --json` and `terrio translate` preservation for color tables, category names
//! and raster attribute tables.

use serde_json::Value;
use std::process::Command;
use terrio::raster::RasterData;
use terrio::{
    BandMetadata, DataType, RasterAttributeTable, RasterConfig, RasterDataset, RatColumn, RatFieldType, RatFieldUsage, RatLinearBinning,
    RatTableType, RatValue, write_raster_dataset,
};

fn terrio_bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_terrio"))
}

#[test]
fn cli_info_json_emits_color_table_categories_and_rat() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("classes.tif");
    let dst = dir.path().join("copied.tif");

    let cfg = RasterConfig { cols: 4, rows: 4, bands: 1, data_type: DataType::U8, ..Default::default() };
    let raster = terrio::Raster::from_data_native(cfg, RasterData::U8([0u8, 1, 2, 0].repeat(4))).unwrap();
    let mut ds = RasterDataset::new(raster, false);
    ds.color_table = vec![[10, 20, 30, 255], [200, 0, 0, 255], [0, 200, 0, 255]];
    ds.band_metadata = vec![BandMetadata {
        color_interp: Some("Palette".into()),
        categories: vec!["water".into(), "urban".into(), "forest".into()],
        rat: Some(RasterAttributeTable {
            table_type: RatTableType::Thematic,
            linear_binning: Some(RatLinearBinning { row0_min: 0.0, bin_size: 1.0 }),
            columns: vec![
                RatColumn { name: "Value".into(), field_type: RatFieldType::Integer, usage: RatFieldUsage::MinMax },
                RatColumn { name: "Class".into(), field_type: RatFieldType::String, usage: RatFieldUsage::Name },
            ],
            rows: vec![
                vec![RatValue::Integer(0), RatValue::String("water".into())],
                vec![RatValue::Integer(1), RatValue::String("urban".into())],
                vec![RatValue::Integer(2), RatValue::String("forest".into())],
            ],
        }),
        ..Default::default()
    }];
    write_raster_dataset(&ds, src.to_str().unwrap(), &Default::default()).unwrap();

    let out = terrio_bin().args(["info", "--json", src.to_str().unwrap()]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let info: Value = serde_json::from_slice(&out.stdout).unwrap();
    let b1 = &info["bands"][0];
    assert_eq!(b1["colorTable"]["palette"], "RGB");
    assert_eq!(b1["colorTable"]["count"], 256);
    assert_eq!(b1["colorTable"]["entries"][0], serde_json::json!([10, 20, 30, 255]));
    assert_eq!(b1["categories"], serde_json::json!(["water", "urban", "forest"]));
    assert_eq!(b1["rat"]["row0Min"], 0.0);
    assert_eq!(b1["rat"]["binSize"], 1.0);
    assert_eq!(b1["rat"]["tableType"], "thematic");
    assert_eq!(b1["rat"]["fieldDefn"][0]["usage"], 5);
    assert_eq!(b1["rat"]["row"][2]["f"][1], "forest");

    let tr = terrio_bin().args(["translate", src.to_str().unwrap(), dst.to_str().unwrap()]).output().unwrap();
    assert!(tr.status.success(), "{}", String::from_utf8_lossy(&tr.stderr));
    let out2 = terrio_bin().args(["info", "--json", dst.to_str().unwrap()]).output().unwrap();
    assert!(out2.status.success(), "{}", String::from_utf8_lossy(&out2.stderr));
    let info2: Value = serde_json::from_slice(&out2.stdout).unwrap();
    assert_eq!(info2["bands"][0]["colorTable"], b1["colorTable"]);
    assert_eq!(info2["bands"][0]["categories"], b1["categories"]);
    assert_eq!(info2["bands"][0]["rat"], b1["rat"]);
}

#[test]
fn cli_info_json_and_translate_preserve_per_band_color_tables() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("two_ct.ers");
    let dst = dir.path().join("copied.ers");

    let cfg = RasterConfig { cols: 4, rows: 4, bands: 2, data_type: DataType::U8, ..Default::default() };
    let raster = terrio::Raster::from_data_native(cfg, RasterData::U8([0u8, 1, 2, 0].repeat(8))).unwrap();
    let mut ds = RasterDataset::new(raster, false);
    let red = vec![[255, 0, 0, 255]; 3];
    let blue = vec![[0, 0, 255, 255]; 3];
    ds.color_table = red.clone();
    ds.band_metadata = vec![
        BandMetadata { color_interp: Some("Palette".into()), color_table: red.clone(), ..Default::default() },
        BandMetadata { color_interp: Some("Palette".into()), color_table: blue.clone(), ..Default::default() },
    ];
    write_raster_dataset(&ds, src.to_str().unwrap(), &Default::default()).unwrap();

    let out = terrio_bin().args(["info", "--json", src.to_str().unwrap()]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let info: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(info["bands"][0]["colorTable"]["palette"], "RGB");
    assert_eq!(info["bands"][0]["colorTable"]["count"], 3);
    assert_eq!(info["bands"][0]["colorTable"]["entries"], serde_json::json!(red));
    assert_eq!(info["bands"][1]["colorTable"]["palette"], "RGB");
    assert_eq!(info["bands"][1]["colorTable"]["count"], 3);
    assert_eq!(info["bands"][1]["colorTable"]["entries"], serde_json::json!(blue));

    let tr = terrio_bin().args(["translate", src.to_str().unwrap(), dst.to_str().unwrap()]).output().unwrap();
    assert!(tr.status.success(), "{}", String::from_utf8_lossy(&tr.stderr));
    let out2 = terrio_bin().args(["info", "--json", dst.to_str().unwrap()]).output().unwrap();
    assert!(out2.status.success(), "{}", String::from_utf8_lossy(&out2.stderr));
    let info2: Value = serde_json::from_slice(&out2.stdout).unwrap();
    assert_eq!(info2["bands"][0]["colorTable"], info["bands"][0]["colorTable"]);
    assert_eq!(info2["bands"][1]["colorTable"], info["bands"][1]["colorTable"]);
}
