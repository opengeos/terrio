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

/// Inspects `(PhotometricInterpretation, has_ColorMap, NewSubfileType, GDAL_METADATA)` for every
/// IFD in a classic little-endian TIFF.
fn classic_tiff_ifd_palette_tags(path: &std::path::Path) -> Vec<(Option<u16>, bool, u32, Option<String>)> {
    let bytes = std::fs::read(path).unwrap();
    assert_eq!(&bytes[..4], b"II\x2a\x00");
    let u16_at = |off: usize| u16::from_le_bytes([bytes[off], bytes[off + 1]]);
    let u32_at = |off: usize| u32::from_le_bytes([bytes[off], bytes[off + 1], bytes[off + 2], bytes[off + 3]]);
    let mut ifd = u32_at(4) as usize;
    let mut out = Vec::new();
    while ifd != 0 {
        let count = u16_at(ifd) as usize;
        let mut photometric = None;
        let mut has_colormap = false;
        let mut subfile = 0u32;
        let mut gdal_metadata = None;
        for i in 0..count {
            let e = ifd + 2 + i * 12;
            match u16_at(e) {
                254 => subfile = u32_at(e + 8),
                262 => photometric = Some(u16_at(e + 8)),
                320 => has_colormap = true,
                42112 => {
                    let len = u32_at(e + 4) as usize;
                    let raw = if len <= 4 {
                        &bytes[e + 8..e + 8 + len]
                    } else {
                        let off = u32_at(e + 8) as usize;
                        &bytes[off..off + len]
                    };
                    gdal_metadata = Some(String::from_utf8_lossy(raw).trim_end_matches('\0').to_string());
                }
                _ => {}
            }
        }
        out.push((photometric, has_colormap, subfile, gdal_metadata));
        ifd = u32_at(ifd + 2 + count * 12) as usize;
    }
    out
}

/// Patches IFD 0's `PhotometricInterpretation` tag (262) from `3` (Palette) to `1` (MinIsBlack),
/// matching the on-disk tags GDAL/rasterio produce when `SetColorTable`/`write_colormap` is called
/// after pixel writes.
fn patch_base_photometric_to_minisblack(path: &std::path::Path) {
    let mut bytes = std::fs::read(path).unwrap();
    assert_eq!(&bytes[..4], b"II\x2a\x00");
    let ifd = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]) as usize;
    let count = u16::from_le_bytes([bytes[ifd], bytes[ifd + 1]]) as usize;
    let mut patched = false;
    for i in 0..count {
        let e = ifd + 2 + i * 12;
        let tag = u16::from_le_bytes([bytes[e], bytes[e + 1]]);
        if tag == 262 {
            assert_eq!(u16::from_le_bytes([bytes[e + 8], bytes[e + 9]]), 3);
            bytes[e + 8..e + 10].copy_from_slice(&1u16.to_le_bytes());
            patched = true;
            break;
        }
    }
    assert!(patched, "expected PhotometricInterpretation tag in IFD 0");
    std::fs::write(path, bytes).unwrap();
}

/// GDAL 3.12+ `gdal_translate` and COG outputs keep a palette band's TIFF `ColorMap` and
/// `PhotometricInterpretation = 3` (including inputs whose `ColorMap` sits beside
/// `PhotometricInterpretation = 1`), preserve palette + alpha and palette + internal mask, and
/// build palette COG overviews with nearest-neighbour resampling carrying the `ColorMap`.
#[test]
fn cli_convert_and_translate_preserve_palette_color_table_alpha_overviews_and_mask() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let colors: Vec<[u8; 4]> = (0..8u8).map(|i| [30 * i, 255 - 30 * i, 7, 255]).collect();

    // 1. Single-band 256x256 palette GeoTIFF patched to Photometric=1 (as rasterio writes when
    //    `write_colormap` runs after `write`).
    let pal_src = d.join("palette.tif");
    let mut pixels = vec![0u8; 256 * 256];
    for y in 0..256 {
        for x in 0..256 {
            pixels[y * 256 + x] = match (x < 128, y < 128) {
                (true, true) => 1,
                (false, true) => 3,
                (true, false) => 5,
                (false, false) => 7,
            };
        }
    }
    let cfg = RasterConfig { cols: 256, rows: 256, bands: 1, data_type: DataType::U8, ..Default::default() };
    let mut ds = RasterDataset::new(terrio::Raster::from_data_native(cfg, RasterData::U8(pixels)).unwrap(), false);
    ds.set_geo_transform([0.0, 1.0, 0.0, 256.0, 0.0, -1.0]);
    ds.color_table = colors.clone();
    ds.band_metadata = vec![BandMetadata { color_interp: Some("Palette".into()), ..Default::default() }];
    write_raster_dataset(&ds, pal_src.to_str().unwrap(), &Default::default()).unwrap();
    patch_base_photometric_to_minisblack(&pal_src);

    for (label, args) in [
        ("convert_gtiff", vec!["convert", "palette.tif", "out.tif", "-f", "GTiff"]),
        ("convert_cog", vec!["convert", "palette.tif", "out.tif", "-f", "COG", "--tile-size", "64"]),
        ("translate_gtiff", vec!["translate", "palette.tif", "out.tif"]),
        ("translate_cog", vec!["translate", "palette.tif", "out.tif", "--of", "COG", "--tile-size", "64"]),
    ] {
        let out = d.join("out.tif");
        let _ = std::fs::remove_file(&out);
        let res = terrio_bin().current_dir(d).args(&args).output().unwrap();
        assert!(res.status.success(), "{label}: {}", String::from_utf8_lossy(&res.stderr));

        let ifds = classic_tiff_ifd_palette_tags(&out);
        assert_eq!(ifds[0].0, Some(3), "{label}: base PhotometricInterpretation must be Palette (3)");
        assert!(ifds[0].1, "{label}: base IFD must carry ColorMap tag 320");

        let mut lazy = terrio::open_raster_lazy(out.to_str().unwrap()).unwrap();
        assert_eq!(lazy.color_table()[3], colors[3], "{label}: color 3");
        assert_eq!(lazy.header().band_color_interp(1), "Palette", "{label}: color interp");

        if label.ends_with("cog") {
            let md = ifds[0].3.as_deref().unwrap_or("");
            assert!(md.contains("OVERVIEW_RESAMPLING") && md.contains(">NEAREST<"), "{label}: COG overview resampling in {md:?}");
            let ovrs = lazy.overviews();
            assert!(!ovrs.is_empty(), "{label}: expected COG overviews");
            for (i, (photo, has_cm, subfile, _)) in ifds.iter().enumerate().skip(1) {
                assert_eq!(*subfile & 4, 0, "{label}: unexpected mask IFD");
                assert_eq!(*photo, Some(3), "{label}: overview IFD {i} must be Palette (3)");
                assert!(*has_cm, "{label}: overview IFD {i} must carry ColorMap tag 320");
            }
            let (ow, oh) = ovrs[0];
            let ov_ds =
                lazy.read_window(terrio::Window::full(ow, oh), &terrio::WindowOptions { overview: Some(0), ..Default::default() }).unwrap();
            assert_eq!(ov_ds.color_table[3], colors[3], "{label}: overview color table");
            let RasterData::U8(vals) = &ov_ds.raster.data else { panic!("expected U8") };
            assert!(vals.iter().all(|v| matches!(v, 1 | 3 | 5 | 7)), "{label}: overview values must be nearest palette indices");
        }
    }

    // Retyping a palette band to Float32 drops the color table without leaving a dangling Palette role.
    let f32_out = d.join("palette_f32.tif");
    let res = terrio_bin().current_dir(d).args(["translate", "palette.tif", "palette_f32.tif", "--ot", "Float32"]).output().unwrap();
    assert!(res.status.success(), "{}", String::from_utf8_lossy(&res.stderr));
    let f32_ds = terrio::open_raster(f32_out.to_str().unwrap()).unwrap();
    assert!(f32_ds.color_table.is_empty());
    assert_ne!(f32_ds.band_color_interp(1), "Palette");

    // 2. Palette + Alpha (2 bands, patched to Photometric=1) through convert and translate (GTiff, COG, and -b 1).
    let pa_src = d.join("palette_alpha.tif");
    let mut pa_pixels = vec![3u8; 256 * 256];
    pa_pixels.extend((0..256 * 256).map(|i| if i < 128 * 256 { 255u8 } else { 0u8 }));
    let pa_cfg = RasterConfig { cols: 256, rows: 256, bands: 2, data_type: DataType::U8, ..Default::default() };
    let mut pa_ds = RasterDataset::new(terrio::Raster::from_data_native(pa_cfg, RasterData::U8(pa_pixels)).unwrap(), false);
    pa_ds.set_geo_transform([0.0, 1.0, 0.0, 256.0, 0.0, -1.0]);
    pa_ds.color_table = colors.clone();
    pa_ds.band_metadata = vec![
        BandMetadata { color_interp: Some("Palette".into()), ..Default::default() },
        BandMetadata { color_interp: Some("Alpha".into()), ..Default::default() },
    ];
    write_raster_dataset(&pa_ds, pa_src.to_str().unwrap(), &Default::default()).unwrap();
    patch_base_photometric_to_minisblack(&pa_src);

    for (label, args, expect_alpha) in [
        ("pa_convert_gtiff", vec!["convert", "palette_alpha.tif", "pa_out.tif", "-f", "GTiff"], true),
        ("pa_convert_cog", vec!["convert", "palette_alpha.tif", "pa_out.tif", "-f", "COG", "--tile-size", "64"], true),
        ("pa_translate_gtiff", vec!["translate", "palette_alpha.tif", "pa_out.tif"], true),
        ("pa_translate_cog", vec!["translate", "palette_alpha.tif", "pa_out.tif", "--of", "COG", "--tile-size", "64"], true),
        ("pa_translate_b1", vec!["translate", "palette_alpha.tif", "pa_out.tif", "-b", "1"], false),
    ] {
        let out = d.join("pa_out.tif");
        let _ = std::fs::remove_file(&out);
        let res = terrio_bin().current_dir(d).args(&args).output().unwrap();
        assert!(res.status.success(), "{label}: {}", String::from_utf8_lossy(&res.stderr));
        let ifds = classic_tiff_ifd_palette_tags(&out);
        assert_eq!(ifds[0].0, Some(3), "{label}: Photometric must be Palette (3)");
        assert!(ifds[0].1, "{label}: ColorMap must be present");
        let lazy = terrio::open_raster_lazy(out.to_str().unwrap()).unwrap();
        assert_eq!(lazy.color_table()[3], colors[3], "{label}: color 3");
        assert_eq!(lazy.header().band_color_interp(1), "Palette", "{label}: band 1");
        if expect_alpha {
            assert_eq!(lazy.band_count(), 2, "{label}: band count");
            assert_eq!(lazy.header().band_color_interp(2), "Alpha", "{label}: band 2");
        } else {
            assert_eq!(lazy.band_count(), 1, "{label}: band count");
        }
        if label.ends_with("cog") {
            let md = ifds[0].3.as_deref().unwrap_or("");
            assert!(md.contains("OVERVIEW_RESAMPLING") && md.contains(">NEAREST<"), "{label}: COG overview resampling in {md:?}");
        }
    }

    // 3. Palette + internal mask together (patched to Photometric=1) through convert and translate to GTiff and COG.
    let pm_src = d.join("palette_mask.tif");
    let mask: Vec<u8> = (0..256 * 256).map(|i| if (i % 256) < 128 && (i / 256) < 128 { 0 } else { 255 }).collect();
    write_raster_dataset(
        &ds,
        pm_src.to_str().unwrap(),
        &terrio::RasterWriteOptions { mask: Some(mask.clone()), tile_size: Some(64), ..Default::default() },
    )
    .unwrap();
    patch_base_photometric_to_minisblack(&pm_src);

    for (label, args) in [
        ("pm_convert_gtiff", vec!["convert", "palette_mask.tif", "pm_out.tif", "-f", "GTiff"]),
        ("pm_convert_cog", vec!["convert", "palette_mask.tif", "pm_out.tif", "-f", "COG", "--tile-size", "64"]),
        ("pm_translate_gtiff", vec!["translate", "palette_mask.tif", "pm_out.tif"]),
        ("pm_translate_cog", vec!["translate", "palette_mask.tif", "pm_out.tif", "--of", "COG", "--tile-size", "64"]),
    ] {
        let out = d.join("pm_out.tif");
        let _ = std::fs::remove_file(&out);
        let res = terrio_bin().current_dir(d).args(&args).output().unwrap();
        assert!(res.status.success(), "{label}: {}", String::from_utf8_lossy(&res.stderr));
        let ifds = classic_tiff_ifd_palette_tags(&out);
        assert_eq!(ifds[0].0, Some(3), "{label}: Photometric must be Palette (3)");
        assert!(ifds[0].1, "{label}: ColorMap must be present");
        let mut lazy = terrio::open_raster_lazy(out.to_str().unwrap()).unwrap();
        assert_eq!(lazy.color_table()[3], colors[3], "{label}: color 3");
        assert!(lazy.has_mask(), "{label}: missing internal mask");
        assert_eq!(lazy.read_mask(terrio::Window::full(256, 256), None).unwrap(), Some(mask.clone()), "{label}: mask");
        if label.ends_with("cog") {
            let md = ifds[0].3.as_deref().unwrap_or("");
            assert!(md.contains("OVERVIEW_RESAMPLING") && md.contains(">NEAREST<"), "{label}: COG overview resampling in {md:?}");
            for i in 0..lazy.overviews().len() {
                assert!(lazy.has_overview_mask(i), "{label}: overview {i} missing mask");
            }
        }
    }
}
