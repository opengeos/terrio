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
fn cli_info_json_and_translate_extract_per_band_hfa_color_tables() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("two_ct.img");
    let dst = dir.path().join("band2.tif");

    // Build a minimal 2-layer ERDAS Imagine (.img) file with red on layer 1 and blue on layer 2.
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
    alloc(&mut b, 64);
    b[..15].copy_from_slice(b"EHFA_HEADER_TAG");
    put_u32(&mut b, 16, 20);
    let root = make_node(&mut b, "root", "root", 0, 0);
    put_u32(&mut b, 28, root);

    let mut layer_nodes = Vec::new();
    for (name, rgb) in [("Layer_1", [1.0, 0.0, 0.0]), ("Layer_2", [0.0, 0.0, 1.0])] {
        let layer_data = alloc(&mut b, 20) as usize;
        put_u32(&mut b, layer_data, 4);
        put_u32(&mut b, layer_data + 4, 4);
        put_u16(&mut b, layer_data + 8, 0); // thematic
        put_u16(&mut b, layer_data + 10, 3); // Byte
        put_u32(&mut b, layer_data + 12, 4);
        put_u32(&mut b, layer_data + 16, 4);
        let layer_node = make_node(&mut b, name, "Eimg_Layer", layer_data as u32, 20);

        let block_off = alloc(&mut b, 16);
        for i in 0..16 {
            b[block_off as usize + i] = (i % 3) as u8;
        }
        let dms_data = alloc(&mut b, 36) as usize;
        put_u32(&mut b, dms_data, 1);
        put_u32(&mut b, dms_data + 14, 1);
        let e = dms_data + 22;
        put_u32(&mut b, e + 2, block_off);
        put_u32(&mut b, e + 6, 16);
        put_u16(&mut b, e + 10, 1);
        let dms_node = make_node(&mut b, "RasterDMS", "Edms_State", dms_data as u32, 36);

        let table_data = alloc(&mut b, 4) as usize;
        put_u32(&mut b, table_data, 3);
        let table_node = make_node(&mut b, "Descriptor_Table", "Edsc_Table", table_data as u32, 4);
        let mut cols = Vec::new();
        for (cname, val) in [("Red", rgb[0]), ("Green", rgb[1]), ("Blue", rgb[2])] {
            let ptr = alloc(&mut b, 24);
            for i in 0..3 {
                put_f64(&mut b, ptr as usize + i * 8, val);
            }
            let cd = alloc(&mut b, 14) as usize;
            put_u32(&mut b, cd, 3);
            put_u32(&mut b, cd + 4, ptr);
            put_u16(&mut b, cd + 8, 1);
            cols.push(make_node(&mut b, cname, "Edsc_Column", cd as u32, 14));
        }
        link_children(&mut b, table_node, &cols);
        link_children(&mut b, layer_node, &[dms_node, table_node]);
        layer_nodes.push(layer_node);
    }
    link_children(&mut b, root, &layer_nodes);
    std::fs::write(&src, b).unwrap();

    let red = vec![[255, 0, 0, 255]; 3];
    let blue = vec![[0, 0, 255, 255]; 3];
    let out = terrio_bin().args(["info", "--json", src.to_str().unwrap()]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let info: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(info["bands"][0]["colorTable"]["palette"], "RGB");
    assert_eq!(info["bands"][0]["colorTable"]["count"], 3);
    assert_eq!(info["bands"][0]["colorTable"]["entries"], serde_json::json!(red));
    assert_eq!(info["bands"][1]["colorTable"]["palette"], "RGB");
    assert_eq!(info["bands"][1]["colorTable"]["count"], 3);
    assert_eq!(info["bands"][1]["colorTable"]["entries"], serde_json::json!(blue));

    let tr = terrio_bin().args(["translate", "-b", "2", src.to_str().unwrap(), dst.to_str().unwrap()]).output().unwrap();
    assert!(tr.status.success(), "{}", String::from_utf8_lossy(&tr.stderr));
    let out2 = terrio_bin().args(["info", "--json", dst.to_str().unwrap()]).output().unwrap();
    assert!(out2.status.success(), "{}", String::from_utf8_lossy(&out2.stderr));
    let info2: Value = serde_json::from_slice(&out2.stdout).unwrap();
    assert_eq!(info2["bands"][0]["colorTable"]["entries"][0], serde_json::json!([0, 0, 255, 255]));
    assert_eq!(info2["bands"][0]["colorTable"]["entries"][2], serde_json::json!([0, 0, 255, 255]));
}
