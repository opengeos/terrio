// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//! COG `STATISTICS` creation option (`AUTO`, `YES`, `NO`) and unknown creation-option warnings
//! (reference: GDAL 3.12.1 COG and GTiff drivers).

use std::collections::BTreeMap;
use terrio::formats::RasterDriver;
use terrio::raster::RasterData;
use terrio::{BandMetadata, DataType, GeoTiffWriter, RasterConfig, RasterDataset, RasterWriteOptions};

fn band_stats_map(path: &str, band: usize) -> BTreeMap<String, String> {
    let r = terrio::open_raster_lazy(path).unwrap();
    r.band_metadata()
        .get(band - 1)
        .map(|m| m.items.iter().filter(|(k, _)| k.starts_with("STATISTICS_")).cloned().collect())
        .unwrap_or_default()
}

fn band_all_items(path: &str, band: usize) -> BTreeMap<String, String> {
    let r = terrio::open_raster_lazy(path).unwrap();
    r.band_metadata().get(band - 1).map(|m| m.items.iter().cloned().collect()).unwrap_or_default()
}

fn cog_options(co: &[(&str, &str)]) -> RasterWriteOptions {
    RasterWriteOptions {
        driver: Some(RasterDriver::Cog),
        creation_options: co.iter().map(|(k, v)| ((*k).to_string(), (*v).to_string())).collect(),
        ..Default::default()
    }
}

fn ramp_u16() -> RasterDataset {
    let cfg = RasterConfig { cols: 64, rows: 64, bands: 1, data_type: DataType::U16, ..Default::default() };
    let data = RasterData::U16((0u16..4096).collect());
    let mut ds = RasterDataset::new(terrio::raster_from_data(cfg, data).unwrap(), false);
    ds.raster.crs.epsg = Some(32629);
    ds.set_geo_transform([0.0, 10.0, 0.0, 0.0, 0.0, -10.0]);
    ds
}

#[test]
fn cog_statistics_yes_writes_band_statistics_items_and_matches_streaming() {
    let dir = tempfile::tempdir().unwrap();
    let ds = ramp_u16();
    let whole_path = dir.path().join("whole.tif").to_string_lossy().into_owned();
    let stream_path = dir.path().join("stream.tif").to_string_lossy().into_owned();
    let opts = cog_options(&[("STATISTICS", "YES")]);

    let _ = terrio::warnings::take();
    terrio::write_raster_dataset(&ds, &whole_path, &opts).unwrap();
    assert!(terrio::warnings::take().is_empty());

    let mut writer = GeoTiffWriter::create(&stream_path, &ds, &opts).unwrap();
    // Write in two slabs to verify row-by-row accumulation matches whole-raster byte for byte.
    let RasterData::U16(all) = &ds.raster.data else { unreachable!() };
    writer.write_rows(&RasterData::U16(all[..20 * 64].to_vec()), 20, None).unwrap();
    writer.write_rows(&RasterData::U16(all[20 * 64..].to_vec()), 44, None).unwrap();
    writer.finish().unwrap();
    assert!(terrio::warnings::take().is_empty());

    assert_eq!(
        std::fs::read(&whole_path).unwrap(),
        std::fs::read(&stream_path).unwrap(),
        "streaming CogWriter with STATISTICS=YES must be byte-identical to whole write"
    );

    let expected: BTreeMap<String, String> = [
        ("STATISTICS_MAXIMUM", "4095"),
        ("STATISTICS_MEAN", "2047.5"),
        ("STATISTICS_MINIMUM", "0"),
        ("STATISTICS_STDDEV", "1182.4133160617"),
        ("STATISTICS_VALID_PERCENT", "100"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    assert_eq!(band_stats_map(&whole_path, 1), expected);

    // In-memory byte encoding also honors STATISTICS=YES.
    let bytes = terrio::memory::write_raster_bytes(&ds, "mem.tif", &opts).unwrap();
    let mem_path = dir.path().join("mem.tif").to_string_lossy().into_owned();
    std::fs::write(&mem_path, &bytes).unwrap();
    assert_eq!(band_stats_map(&mem_path, 1), expected);
}

#[test]
fn cog_statistics_yes_handles_nodata_nan_all_nodata_and_multiband() {
    let dir = tempfile::tempdir().unwrap();
    let mut values = vec![0.0f32; 3 * 100];
    // Band 1: 30% nodata (-9999), 70% valid (30..100).
    for (i, slot) in values[..100].iter_mut().enumerate() {
        *slot = if i < 30 { -9999.0 } else { i as f32 };
    }
    // Band 2: 5 NaNs + 1 nodata = 94% valid.
    for (i, slot) in values[100..200].iter_mut().enumerate() {
        *slot = i as f32 * 0.125;
    }
    for v in &mut values[100..105] {
        *v = f32::NAN;
    }
    values[110] = -9999.0;
    // Band 3: all nodata.
    for v in &mut values[200..300] {
        *v = -9999.0;
    }
    let cfg = RasterConfig { cols: 10, rows: 10, bands: 3, data_type: DataType::F32, nodata: -9999.0, ..Default::default() };
    let mut ds = RasterDataset::new(terrio::raster_from_data(cfg, RasterData::F32(values)).unwrap(), true);
    ds.raster.crs.epsg = Some(32629);
    ds.set_geo_transform([0.0, 10.0, 0.0, 0.0, 0.0, -10.0]);

    let out = dir.path().join("multi.tif").to_string_lossy().into_owned();
    let multi_opts = cog_options(&[("STATISTICS", "YES")]);
    terrio::write_raster_dataset(&ds, &out, &multi_opts).unwrap();

    // Multi-band streaming write in two slabs must match whole-raster output byte for byte.
    let stream_out = dir.path().join("multi_stream.tif").to_string_lossy().into_owned();
    let mut writer = GeoTiffWriter::create(&stream_out, &ds, &multi_opts).unwrap();
    let RasterData::F32(all) = &ds.raster.data else { unreachable!() };
    let slab = |r0: usize, rows: usize| {
        let mut buf = Vec::with_capacity(3 * rows * 10);
        for b in 0..3 {
            buf.extend_from_slice(&all[b * 100 + r0 * 10..b * 100 + (r0 + rows) * 10]);
        }
        RasterData::F32(buf)
    };
    writer.write_rows(&slab(0, 4), 4, None).unwrap();
    writer.write_rows(&slab(4, 6), 6, None).unwrap();
    writer.finish().unwrap();
    assert_eq!(std::fs::read(&out).unwrap(), std::fs::read(&stream_out).unwrap());

    let b1 = band_stats_map(&out, 1);
    assert_eq!(b1["STATISTICS_MINIMUM"], "30");
    assert_eq!(b1["STATISTICS_MAXIMUM"], "99");
    assert_eq!(b1["STATISTICS_MEAN"], "64.5");
    assert_eq!(b1["STATISTICS_STDDEV"], "20.205197351177");
    assert_eq!(b1["STATISTICS_VALID_PERCENT"], "70");

    let b2 = band_stats_map(&out, 2);
    assert_eq!(b2["STATISTICS_VALID_PERCENT"], "94");
    assert_eq!(b2["STATISTICS_MINIMUM"], "0.625");
    assert_eq!(b2["STATISTICS_MAXIMUM"], "12.375");

    let b3 = band_stats_map(&out, 3);
    assert_eq!(b3.len(), 1);
    assert_eq!(b3["STATISTICS_VALID_PERCENT"], "0");

    // Float32 without declared nodata, containing NaNs: NaNs are excluded.
    let nan_cfg = RasterConfig { cols: 4, rows: 2, bands: 1, data_type: DataType::F32, ..Default::default() };
    let nan_vals = vec![1.0f32, 2.0, f32::NAN, 4.0, 5.0, f32::NAN, 7.0, 8.0];
    let mut nan_ds = RasterDataset::new(terrio::raster_from_data(nan_cfg, RasterData::F32(nan_vals)).unwrap(), false);
    nan_ds.raster.crs.epsg = Some(32629);
    nan_ds.set_geo_transform([0.0, 10.0, 0.0, 0.0, 0.0, -10.0]);

    let nan_out = dir.path().join("nan.tif").to_string_lossy().into_owned();
    terrio::write_raster_dataset(&nan_ds, &nan_out, &cog_options(&[("STATISTICS", "YES")])).unwrap();
    let bn = band_stats_map(&nan_out, 1);
    assert_eq!(bn["STATISTICS_MINIMUM"], "1");
    assert_eq!(bn["STATISTICS_MAXIMUM"], "8");
    assert_eq!(bn["STATISTICS_MEAN"], "4.5");
    assert_eq!(bn["STATISTICS_STDDEV"], "2.5");
    assert_eq!(bn["STATISTICS_VALID_PERCENT"], "75");

    // Per-band nodata: band 1 uses its own nodata (-1), band 2 explicitly has no nodata (None),
    // and band 3 has no per-band entry so it falls back to ds.nodata() (-1, matching
    // RasterDataset::band_nodata).
    let pb_cfg = RasterConfig { cols: 2, rows: 2, bands: 3, data_type: DataType::F32, nodata: -9999.0, ..Default::default() };
    let pb_vals = vec![
        -1.0, 10.0, 20.0, 30.0, // band 1: -1 excluded -> min 10, max 30, 75% valid
        -9999.0, 1.0, 2.0, 3.0, // band 2: explicit None -> -9999 kept -> min -9999, 100% valid
        -1.0, -1.0, 5.0, 15.0, // band 3: absent entry -> fallback ds.nodata() (-1) excluded -> min 5, max 15, 50% valid
    ];
    let mut pb_ds = RasterDataset::new(terrio::raster_from_data(pb_cfg, RasterData::F32(pb_vals)).unwrap(), true);
    pb_ds.band_nodata = vec![Some(-1.0), None];
    pb_ds.raster.crs.epsg = Some(32629);
    pb_ds.set_geo_transform([0.0, 10.0, 0.0, 0.0, 0.0, -10.0]);
    let pb_whole = dir.path().join("per_band_whole.tif").to_string_lossy().into_owned();
    let pb_stream = dir.path().join("per_band_stream.tif").to_string_lossy().into_owned();
    terrio::write_raster_dataset(&pb_ds, &pb_whole, &multi_opts).unwrap();
    let mut pb_writer = GeoTiffWriter::create(&pb_stream, &pb_ds, &multi_opts).unwrap();
    pb_writer.write_rows(&pb_ds.raster.data, 2, None).unwrap();
    pb_writer.finish().unwrap();
    assert_eq!(std::fs::read(&pb_whole).unwrap(), std::fs::read(&pb_stream).unwrap());

    let pb1 = band_stats_map(&pb_whole, 1);
    assert_eq!(pb1["STATISTICS_MINIMUM"], "10");
    assert_eq!(pb1["STATISTICS_MAXIMUM"], "30");
    assert_eq!(pb1["STATISTICS_VALID_PERCENT"], "75");
    let pb2 = band_stats_map(&pb_whole, 2);
    assert_eq!(pb2["STATISTICS_MINIMUM"], "-9999");
    assert_eq!(pb2["STATISTICS_MAXIMUM"], "3");
    assert_eq!(pb2["STATISTICS_VALID_PERCENT"], "100");
    let pb3 = band_stats_map(&pb_whole, 3);
    assert_eq!(pb3["STATISTICS_MINIMUM"], "5");
    assert_eq!(pb3["STATISTICS_MAXIMUM"], "15");
    assert_eq!(pb3["STATISTICS_VALID_PERCENT"], "50");
}

#[test]
fn cog_statistics_yes_honors_mask_and_alpha_band() {
    let dir = tempfile::tempdir().unwrap();
    // 1. Per-dataset mask excluding the first 4 of 16 pixels (values 1..=4 masked, 5..=16 valid).
    let cfg = RasterConfig { cols: 4, rows: 4, bands: 1, data_type: DataType::U8, ..Default::default() };
    let mut ds = RasterDataset::new(terrio::raster_from_data(cfg, RasterData::U8((1u8..=16).collect())).unwrap(), false);
    ds.raster.crs.epsg = Some(32629);
    ds.set_geo_transform([0.0, 10.0, 0.0, 0.0, 0.0, -10.0]);
    let mut mask = vec![255u8; 16];
    mask[..4].fill(0);

    let whole_masked = dir.path().join("masked_whole.tif").to_string_lossy().into_owned();
    let stream_masked = dir.path().join("masked_stream.tif").to_string_lossy().into_owned();
    let mut opts = cog_options(&[("STATISTICS", "YES")]);
    opts.mask = Some(mask.clone());
    terrio::write_raster_dataset(&ds, &whole_masked, &opts).unwrap();

    let mut writer = GeoTiffWriter::create(&stream_masked, &ds, &opts).unwrap();
    writer.write_rows(&ds.raster.data, 4, Some(&mask)).unwrap();
    writer.finish().unwrap();
    assert_eq!(std::fs::read(&whole_masked).unwrap(), std::fs::read(&stream_masked).unwrap());

    let bm = band_stats_map(&whole_masked, 1);
    assert_eq!(bm["STATISTICS_MINIMUM"], "5");
    assert_eq!(bm["STATISTICS_MAXIMUM"], "16");
    assert_eq!(bm["STATISTICS_MEAN"], "10.5");
    assert_eq!(bm["STATISTICS_STDDEV"], "3.4520525295347");
    assert_eq!(bm["STATISTICS_VALID_PERCENT"], "75");

    // 2. RGBA Byte raster where alpha=0 on top half (color=250) and alpha=255 on bottom half (color=10).
    let rgba_cfg = RasterConfig { cols: 8, rows: 8, bands: 4, data_type: DataType::U8, ..Default::default() };
    let mut rgba = vec![0u8; 4 * 64];
    for b in 0..3 {
        rgba[b * 64..b * 64 + 32].fill(250);
        rgba[b * 64 + 32..(b + 1) * 64].fill(10);
    }
    rgba[3 * 64..3 * 64 + 32].fill(0);
    rgba[3 * 64 + 32..4 * 64].fill(255);
    let mut rgba_ds = RasterDataset::new(terrio::raster_from_data(rgba_cfg, RasterData::U8(rgba)).unwrap(), false);
    rgba_ds.raster.crs.epsg = Some(32629);
    rgba_ds.set_geo_transform([0.0, 10.0, 0.0, 0.0, 0.0, -10.0]);
    rgba_ds.band_metadata = ["Red", "Green", "Blue", "Alpha"]
        .into_iter()
        .map(|ci| BandMetadata { color_interp: Some(ci.into()), ..Default::default() })
        .collect();

    let rgba_out = dir.path().join("rgba.tif").to_string_lossy().into_owned();
    terrio::write_raster_dataset(&rgba_ds, &rgba_out, &cog_options(&[("STATISTICS", "YES")])).unwrap();
    for b in 1..=3 {
        let m = band_stats_map(&rgba_out, b);
        assert_eq!(m["STATISTICS_MINIMUM"], "10");
        assert_eq!(m["STATISTICS_MAXIMUM"], "10");
        assert_eq!(m["STATISTICS_MEAN"], "10");
        assert_eq!(m["STATISTICS_STDDEV"], "0");
        assert_eq!(m["STATISTICS_VALID_PERCENT"], "50");
    }
    let alpha = band_stats_map(&rgba_out, 4);
    assert_eq!(alpha["STATISTICS_MINIMUM"], "0");
    assert_eq!(alpha["STATISTICS_MAXIMUM"], "255");
    assert_eq!(alpha["STATISTICS_MEAN"], "127.5");
    assert_eq!(alpha["STATISTICS_STDDEV"], "127.5");
    assert_eq!(alpha["STATISTICS_VALID_PERCENT"], "100");
}

#[test]
fn cog_statistics_no_strips_and_auto_preserves_existing_items() {
    let dir = tempfile::tempdir().unwrap();
    let mut ds = ramp_u16();
    ds.band_metadata = vec![BandMetadata {
        items: vec![
            ("OTHER_TAG".into(), "keep".into()),
            ("STATISTICS_MINIMUM".into(), "10".into()),
            ("STATISTICS_MAXIMUM".into(), "20".into()),
            ("STATISTICS_APPROXIMATE".into(), "YES".into()),
        ],
        ..Default::default()
    }];

    // Default (omitted) and explicit AUTO preserve existing STATISTICS_* items untouched.
    for (name, co) in [("default.tif", &[][..]), ("auto.tif", &[("STATISTICS", "AUTO")][..])] {
        let path = dir.path().join(name).to_string_lossy().into_owned();
        terrio::write_raster_dataset(&ds, &path, &cog_options(co)).unwrap();
        let items = band_all_items(&path, 1);
        assert_eq!(items.get("OTHER_TAG").map(String::as_str), Some("keep"));
        assert_eq!(items.get("STATISTICS_MINIMUM").map(String::as_str), Some("10"));
        assert_eq!(items.get("STATISTICS_MAXIMUM").map(String::as_str), Some("20"));
        assert_eq!(items.get("STATISTICS_APPROXIMATE").map(String::as_str), Some("YES"));
        assert!(!items.contains_key("STATISTICS_MEAN"));
    }

    // STATISTICS=NO strips existing STATISTICS_* items and computes none.
    let no_path = dir.path().join("no.tif").to_string_lossy().into_owned();
    terrio::write_raster_dataset(&ds, &no_path, &cog_options(&[("STATISTICS", "NO")])).unwrap();
    let no_items = band_all_items(&no_path, 1);
    assert_eq!(no_items.get("OTHER_TAG").map(String::as_str), Some("keep"));
    assert!(no_items.keys().all(|k| !k.starts_with("STATISTICS_")));

    // STATISTICS=YES replaces pre-existing STATISTICS_* items (including STATISTICS_APPROXIMATE).
    let yes_path = dir.path().join("yes.tif").to_string_lossy().into_owned();
    terrio::write_raster_dataset(&ds, &yes_path, &cog_options(&[("STATISTICS", "YES")])).unwrap();
    let yes_items = band_all_items(&yes_path, 1);
    assert_eq!(yes_items.get("OTHER_TAG").map(String::as_str), Some("keep"));
    assert!(!yes_items.contains_key("STATISTICS_APPROXIMATE"));
    assert_eq!(yes_items.get("STATISTICS_MINIMUM").map(String::as_str), Some("0"));
    assert_eq!(yes_items.get("STATISTICS_MAXIMUM").map(String::as_str), Some("4095"));

    // STATISTICS=YES still emits computed statistics when COPY_SRC_MDD=NO or SRC_MDD drops
    // inherited source band items (both whole-raster and streaming CogWriter).
    for (tag, co) in [
        ("copy_mdd_no", &[("STATISTICS", "YES"), ("COPY_SRC_MDD", "NO")][..]),
        ("src_mdd_other", &[("STATISTICS", "YES"), ("SRC_MDD", "OTHER")][..]),
    ] {
        let whole = dir.path().join(format!("{tag}_whole.tif")).to_string_lossy().into_owned();
        let stream = dir.path().join(format!("{tag}_stream.tif")).to_string_lossy().into_owned();
        let opts = cog_options(co);
        terrio::write_raster_dataset(&ds, &whole, &opts).unwrap();

        let mut writer = GeoTiffWriter::create(&stream, &ds, &opts).unwrap();
        writer.write_rows(&ds.raster.data, 64, None).unwrap();
        writer.finish().unwrap();
        assert_eq!(std::fs::read(&whole).unwrap(), std::fs::read(&stream).unwrap());

        let items = band_all_items(&whole, 1);
        assert!(!items.contains_key("OTHER_TAG"), "{tag} should drop inherited band items");
        assert!(!items.contains_key("STATISTICS_APPROXIMATE"));
        assert_eq!(items.get("STATISTICS_MINIMUM").map(String::as_str), Some("0"));
        assert_eq!(items.get("STATISTICS_MAXIMUM").map(String::as_str), Some("4095"));
        assert_eq!(items.get("STATISTICS_MEAN").map(String::as_str), Some("2047.5"));
        assert_eq!(items.get("STATISTICS_STDDEV").map(String::as_str), Some("1182.4133160617"));
        assert_eq!(items.get("STATISTICS_VALID_PERCENT").map(String::as_str), Some("100"));
    }
}

#[test]
fn cog_statistics_rejects_invalid_option_value() {
    let dir = tempfile::tempdir().unwrap();
    let ds = ramp_u16();
    let path = dir.path().join("bad.tif").to_string_lossy().into_owned();
    let err = terrio::write_raster_dataset(&ds, &path, &cog_options(&[("STATISTICS", "MAYBE")])).unwrap_err();
    assert!(err.to_string().contains("STATISTICS"), "unexpected error: {err}");
}

#[test]
fn unknown_creation_options_warn_for_cog_and_gtiff() {
    let dir = tempfile::tempdir().unwrap();
    let ds = ramp_u16();

    // Unknown creation option on COG warns like GDAL.
    let cog_path = dir.path().join("cog_unknown.tif").to_string_lossy().into_owned();
    let _ = terrio::warnings::take();
    terrio::write_raster_dataset(&ds, &cog_path, &cog_options(&[("FOO", "BAR")])).unwrap();
    let warnings = terrio::warnings::take();
    assert!(
        warnings.iter().any(|w| w.contains("driver COG does not support creation option FOO")),
        "expected unknown COG option warning, got: {warnings:?}"
    );

    // Unknown creation option and COG-only STATISTICS on plain GTiff warn like GDAL.
    let gtiff_path = dir.path().join("gtiff_unknown.tif").to_string_lossy().into_owned();
    let gtiff_opts = RasterWriteOptions {
        driver: Some(RasterDriver::GTiff),
        creation_options: vec![("FOO".into(), "BAR".into()), ("STATISTICS".into(), "YES".into())],
        ..Default::default()
    };
    let _ = terrio::warnings::take();
    terrio::write_raster_dataset(&ds, &gtiff_path, &gtiff_opts).unwrap();
    let warnings = terrio::warnings::take();
    assert!(
        warnings.iter().any(|w| w.contains("driver GTiff does not support creation option FOO")),
        "expected unknown GTiff option warning, got: {warnings:?}"
    );
    assert!(
        warnings.iter().any(|w| w.contains("driver GTiff does not support creation option STATISTICS")),
        "expected GTiff STATISTICS warning, got: {warnings:?}"
    );
    assert!(band_stats_map(&gtiff_path, 1).is_empty());
}
