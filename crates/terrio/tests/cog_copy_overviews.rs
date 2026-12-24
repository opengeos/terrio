// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//! A COG written from a GeoTIFF with overviews copies them, as GDAL 3.13.3's COG driver does with
//! its default `OVERVIEWS=AUTO`: the source's levels at its sizes and its values, not new ones
//! computed with the COG's cubic resampling (reference: `gdal_translate -of COG`, compared with
//! `scripts/conformance.py cog-copy-overviews`).

use terrio::formats::RasterDriver;
use terrio::ops::Resampling;
use terrio::ops::overview::{OverviewOptions, OverviewSelection, add_overviews};
use terrio::ops::translate::{
    Size, TranslateOptions, translate_lazy, translate_lazy_and_write, translate_lazy_to_file, translate_path_and_write,
};
use terrio::{DataType, RasterDataset, RasterWriteOptions, Window, WindowOptions};

/// A UInt16 raster of `cols` x `rows`, georeferenced, whose values vary on every scale.
fn sample(cols: usize, rows: usize) -> RasterDataset {
    let cfg = terrio::RasterConfig { cols, rows, bands: 1, data_type: DataType::U16, nodata: 0.0, ..Default::default() };
    let values: Vec<f64> = (0..cols * rows).map(|i| ((i * 7919) % 4001 + (i / cols) * 13 % 97 + 1) as f64).collect();
    let mut ds = RasterDataset::new(terrio::Raster::from_data(cfg, values).unwrap(), true);
    ds.raster.crs.epsg = Some(32631);
    ds.set_geo_transform([500000.0, 10.0, 0.0, 4500000.0, 0.0, -10.0]);
    ds
}

/// A tiled GeoTIFF with overviews at `factors` (`gdaladdo`'s sizes: width and height divided by
/// the factor, rounded up).
fn source(dir: &std::path::Path, ds: &RasterDataset, factors: &[usize]) -> String {
    let path = dir.join("src.tif").to_string_lossy().into_owned();
    let options = RasterWriteOptions {
        compression: Some("DEFLATE".into()),
        tile_size: Some(64),
        creation_options: vec![("TILED".into(), "YES".into())],
        ..Default::default()
    };
    terrio::write_raster_dataset(ds, &path, &options).unwrap();
    if !factors.is_empty() {
        let o = OverviewOptions { levels: factors.to_vec(), resampling: Resampling::Average, ..Default::default() };
        add_overviews(&path, &o).unwrap();
    }
    path
}

fn cog(creation_options: &[(&str, &str)]) -> RasterWriteOptions {
    RasterWriteOptions {
        driver: Some(RasterDriver::Cog),
        compression: Some("DEFLATE".into()),
        creation_options: creation_options.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
        ..Default::default()
    }
}

/// The sizes of the levels below the full resolution, and every level's values.
fn levels(path: &str) -> (Vec<(usize, usize)>, Vec<Vec<f64>>) {
    let mut r = terrio::open_raster_lazy(path).unwrap();
    let sizes = r.overviews();
    let mut all = vec![r.read_window(Window::full(r.width(), r.height()), &WindowOptions::default()).unwrap().raster.data.to_f64_vec()];
    for (i, (w, h)) in sizes.iter().enumerate() {
        let options = WindowOptions { bands: vec![], overview: Some(i) };
        all.push(r.read_window(Window::full(*w, *h), &options).unwrap().raster.data.to_f64_vec());
    }
    (sizes, all)
}

#[test]
fn a_cog_copies_the_overviews_of_a_geotiff_in_their_sizes_and_values() {
    let dir = tempfile::tempdir().unwrap();
    // Factors 3 and 9 are not the COG's halvings (1/2, 1/4... until a level fits one tile).
    let src = source(dir.path(), &sample(601, 431), &[3, 9]);
    let (src_sizes, src_levels) = levels(&src);
    assert_eq!(src_sizes, vec![(201, 144), (67, 48)]);
    let out = dir.path().join("out.tif").to_string_lossy().into_owned();
    let mut lazy = terrio::open_raster_lazy(&src).unwrap();
    lazy.write(&out, &cog(&[("BLOCKSIZE", "128")])).unwrap();
    let (sizes, got) = levels(&out);
    assert_eq!(sizes, src_sizes);
    assert_eq!(got, src_levels);
    // The image and its georeferencing are the source's; the resampling the overviews were
    // made with is recorded, as GDAL records it for overviews it copies.
    let written = terrio::open_raster_lazy(&out).unwrap();
    assert_eq!(written.nodata(), Some(0.0));
    assert_eq!(written.crs().epsg, Some(32631));
    assert_eq!(written.geo_transform(), [500000.0, 10.0, 0.0, 4500000.0, 0.0, -10.0]);
    let mut decoder = tiff::decoder::Decoder::new(std::fs::File::open(&out).unwrap()).unwrap();
    let xml = decoder.get_tag_ascii_string(tiff::tags::Tag::Unknown(42112)).unwrap();
    assert!(xml.contains("OVERVIEW_RESAMPLING") && xml.contains("AVERAGE"), "{xml}");
    // As the COG's default cubic overviews of the same image differ, this is not a coincidence.
    let ignored = dir.path().join("ignored.tif").to_string_lossy().into_owned();
    terrio::open_raster_lazy(&src).unwrap().write(&ignored, &cog(&[("BLOCKSIZE", "128"), ("OVERVIEWS", "IGNORE_EXISTING")])).unwrap();
    let (computed_sizes, computed) = levels(&ignored);
    assert_ne!(computed_sizes, src_sizes);
    assert_ne!(computed[1], src_levels[1]);
    assert_eq!(computed[0], src_levels[0]);
}

#[test]
fn overviews_modes_follow_gdals_cog_driver() {
    let dir = tempfile::tempdir().unwrap();
    let src = source(dir.path(), &sample(601, 431), &[2, 4, 8]);
    let (src_sizes, src_levels) = levels(&src);
    let write = |name: &str, co: &[(&str, &str)]| {
        let out = dir.path().join(name).to_string_lossy().into_owned();
        terrio::open_raster_lazy(&src).unwrap().write(&out, &cog(co)).unwrap();
        levels(&out)
    };
    // AUTO and FORCE_USE_EXISTING copy.
    for mode in ["AUTO", "auto", "FORCE_USE_EXISTING"] {
        let (sizes, got) = write("mode.tif", &[("OVERVIEWS", mode)]);
        assert_eq!((sizes, got), (src_sizes.clone(), src_levels.clone()), "{mode}");
    }
    // The resampling options do not apply to copied overviews, as in GDAL.
    let (sizes, got) = write("resampling.tif", &[("OVERVIEW_RESAMPLING", "NEAREST")]);
    assert_eq!((sizes, got), (src_sizes.clone(), src_levels.clone()));
    // OVERVIEW_COUNT keeps the first levels (and not more than there are).
    let (sizes, got) = write("count1.tif", &[("OVERVIEW_COUNT", "1")]);
    assert_eq!((sizes, got), (src_sizes[..1].to_vec(), src_levels[..2].to_vec()));
    let (sizes, _) = write("count9.tif", &[("OVERVIEW_COUNT", "9")]);
    assert_eq!(sizes, src_sizes);
    // NONE writes none; IGNORE_EXISTING computes its own.
    assert!(write("none.tif", &[("OVERVIEWS", "NONE")]).0.is_empty());
    let (sizes, got) = write("ignore.tif", &[("OVERVIEWS", "IGNORE_EXISTING")]);
    assert_ne!(got[1], src_levels[1]);
    assert!(!sizes.is_empty());
    // Another value is an error, before anything is written.
    let out = dir.path().join("bad.tif").to_string_lossy().into_owned();
    let error = terrio::open_raster_lazy(&src).unwrap().write(&out, &cog(&[("OVERVIEWS", "ALWAYS")])).unwrap_err();
    assert!(error.to_string().contains("OVERVIEWS"), "{error}");
    assert!(!std::path::Path::new(&out).exists());
    // Area-matched overviews are computed: AUTO computes them, FORCE_USE_EXISTING refuses.
    let (_, got) = write("area.tif", &[("OVERVIEW_RESAMPLING", "AREA_MATCHED")]);
    assert_ne!(got[1], src_levels[1]);
    let out = dir.path().join("force_area.tif").to_string_lossy().into_owned();
    let options = cog(&[("OVERVIEW_RESAMPLING", "AREA_MATCHED"), ("OVERVIEWS", "FORCE_USE_EXISTING")]);
    assert!(terrio::open_raster_lazy(&src).unwrap().write(&out, &options).is_err());
}

#[test]
fn a_source_without_overviews_gets_computed_ones() {
    let dir = tempfile::tempdir().unwrap();
    let src = source(dir.path(), &sample(601, 431), &[]);
    let out = dir.path().join("out.tif").to_string_lossy().into_owned();
    terrio::open_raster_lazy(&src).unwrap().write(&out, &cog(&[("BLOCKSIZE", "128")])).unwrap();
    assert_eq!(levels(&out).0, vec![(300, 215), (150, 107), (75, 53)]);
    // FORCE_USE_EXISTING never computes any.
    terrio::open_raster_lazy(&src).unwrap().write(&out, &cog(&[("OVERVIEWS", "FORCE_USE_EXISTING")])).unwrap();
    assert!(levels(&out).0.is_empty());
}

#[test]
fn a_masked_source_copies_the_masks_of_its_overviews() {
    let dir = tempfile::tempdir().unwrap();
    let ds = sample(300, 200);
    // A COG with a per-dataset mask: its overviews have masks of their own.
    let masked = dir.path().join("masked.tif").to_string_lossy().into_owned();
    let mask: Vec<u8> = (0..300 * 200).map(|i| u8::from(i % 300 >= 40) * 255).collect();
    let supplied: Vec<_> = [(150, 100), (75, 50)].iter().map(|&(w, h)| std::sync::Arc::new(sample(w, h).raster)).collect();
    let options = RasterWriteOptions { overview_data: supplied, mask: Some(mask), ..cog(&[("BLOCKSIZE", "64")]) };
    terrio::write_raster_dataset(&ds, &masked, &options).unwrap();
    let mut src = terrio::open_raster_lazy(&masked).unwrap();
    assert!(src.has_mask());
    assert!(src.level_has_own_mask(0) && src.level_has_own_mask(1));
    let out = dir.path().join("out.tif").to_string_lossy().into_owned();
    src.write(&out, &cog(&[("BLOCKSIZE", "64")])).unwrap();
    let mut copy = terrio::open_raster_lazy(&out).unwrap();
    assert_eq!(copy.overviews(), vec![(150, 100), (75, 50)]);
    assert!(copy.has_mask());
    let mut original = terrio::open_raster_lazy(&masked).unwrap();
    for (level, (w, h)) in [(None, (300, 200)), (Some(0), (150, 100)), (Some(1), (75, 50))] {
        let window = Window::full(w, h);
        assert_eq!(copy.read_level_mask(window, level).unwrap(), original.read_level_mask(window, level).unwrap(), "{level:?}");
        let options = WindowOptions { bands: vec![], overview: level };
        let (a, b) = (copy.read_window(window, &options).unwrap(), original.read_window(window, &options).unwrap());
        assert_eq!(a.raster.data.to_f64_vec(), b.raster.data.to_f64_vec(), "{level:?}");
    }
}

#[test]
fn translate_copies_overviews_of_a_copy_and_of_a_window() {
    let dir = tempfile::tempdir().unwrap();
    let src = source(dir.path(), &sample(601, 431), &[2, 4, 8]);
    let (src_sizes, src_levels) = levels(&src);
    let out = dir.path().join("out.tif").to_string_lossy().into_owned();
    let mut lazy = terrio::open_raster_lazy(&src).unwrap();
    translate_lazy_to_file(&mut lazy, &TranslateOptions::default(), OverviewSelection::Auto, &out, &cog(&[])).unwrap();
    assert_eq!(levels(&out), (src_sizes.clone(), src_levels));
    // With a window, GDAL 3.13.3's translate gives the COG the virtual overviews of its VRT: the
    // source's levels, at the sizes of the source's own (a size within a pixel of them keeps them).
    let options = TranslateOptions { src_win: Some((0.0, 0.0, 600.0, 430.0)), ..Default::default() };
    let mut lazy = terrio::open_raster_lazy(&src).unwrap();
    translate_lazy_to_file(&mut lazy, &options, OverviewSelection::Auto, &out, &cog(&[])).unwrap();
    assert_eq!(levels(&out).0, src_sizes);
}

#[test]
fn a_raster_written_whole_copies_overviews_as_supplied_levels() {
    let dir = tempfile::tempdir().unwrap();
    let src = source(dir.path(), &sample(601, 431), &[3, 9]);
    let (src_sizes, src_levels) = levels(&src);
    let mut lazy = terrio::open_raster_lazy(&src).unwrap();
    // As the WebAssembly bindings write: the options carry the overviews, the raster is read whole.
    let options = lazy.with_copied_overviews("out.tif", &cog(&[("OVERVIEW_RESAMPLING", "NEAREST")])).unwrap();
    assert_eq!(options.overview_data.len(), 2);
    let bytes = terrio::memory::write_raster_bytes(&lazy.read().unwrap(), "out.tif", &options).unwrap();
    let out = dir.path().join("out.tif");
    std::fs::write(&out, bytes).unwrap();
    assert_eq!(levels(out.to_str().unwrap()), (src_sizes, src_levels));
    // Nothing is copied under OVERVIEWS=IGNORE_EXISTING.
    let ignored = lazy.with_copied_overviews("out.tif", &cog(&[("OVERVIEWS", "IGNORE_EXISTING")])).unwrap();
    assert!(ignored.overview_data.is_empty());
}

/// The options of a raster written whole carry its block, which a COG's overviews are chunked by
/// (the WebAssembly, Python `to_bytes` and R writers): with or without overviews to copy, unless
/// the caller gave one, and none for a raster in memory.
#[test]
fn options_for_a_raster_written_whole_carry_the_source_block() {
    let dir = tempfile::tempdir().unwrap();
    for factors in [&[][..], &[3, 9][..]] {
        let src = source(dir.path(), &sample(601, 431), factors);
        let mut lazy = terrio::open_raster_lazy(&src).unwrap();
        let options = lazy.with_copied_overviews("out.tif", &cog(&[])).unwrap();
        assert_eq!(options.source_block_size, Some((64, 64)), "{factors:?}");
        let given = RasterWriteOptions { source_block_size: Some((256, 256)), ..cog(&[]) };
        assert_eq!(lazy.with_copied_overviews("out.tif", &given).unwrap().source_block_size, Some((256, 256)));
    }
    let mut memory = terrio::LazyRaster::from(sample(64, 64));
    assert_eq!(memory.with_copied_overviews("out.tif", &cog(&[])).unwrap().source_block_size, None);
}

/// A copy in a temporary directory of a fixture of `tests/data/cog_copy`.
fn fixture(dir: &std::path::Path, name: &str) -> String {
    let from = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/cog_copy").join(name);
    let to = dir.join(name);
    std::fs::copy(from, &to).unwrap();
    to.to_string_lossy().into_owned()
}

fn computed_warning() -> bool {
    terrio::warnings::take().iter().any(|w| w.contains("computed"))
}

#[test]
fn a_write_in_place_that_cannot_copy_says_so() {
    let dir = tempfile::tempdir().unwrap();
    // The source's mask has no overview masks, which GDAL's mask pyramid is generated from: copying
    // them reads the file again while it is replaced.
    let path = fixture(dir.path(), "mask_after_overviews.tif");
    let forced = cog(&[("BLOCKSIZE", "64"), ("OVERVIEWS", "FORCE_USE_EXISTING")]);
    let error = terrio::open_raster_lazy(&path).unwrap().write(&path, &forced).unwrap_err();
    assert!(error.to_string().contains("FORCE_USE_EXISTING"), "{error}");
    let _ = terrio::warnings::take();
    terrio::open_raster_lazy(&path).unwrap().write(&path, &cog(&[("BLOCKSIZE", "64")])).unwrap();
    assert!(computed_warning());
    assert_eq!(terrio::open_raster_lazy(&path).unwrap().overviews(), vec![(128, 96), (64, 48)]);
}

#[test]
fn a_masked_write_in_place_with_overview_masks_says_it_computes_them() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rgb_mask.tif");
    let from = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/resampled_reads/rgb_mask.tif");
    std::fs::copy(from, &path).unwrap();
    let path = path.to_string_lossy().into_owned();
    let forced = cog(&[("OVERVIEWS", "FORCE_USE_EXISTING")]);
    assert!(terrio::open_raster_lazy(&path).unwrap().write(&path, &forced).is_err());
    let _ = terrio::warnings::take();
    terrio::open_raster_lazy(&path).unwrap().write(&path, &cog(&[])).unwrap();
    assert!(computed_warning());
}

#[test]
fn translate_does_not_drop_the_masks_of_overviews_it_copies() {
    let dir = tempfile::tempdir().unwrap();
    // No mask on the image, one on the first overview: not copied in rows, which write no overview mask.
    let src = fixture(dir.path(), "overview_mask_only.tif");
    let out = dir.path().join("out.tif").to_string_lossy().into_owned();
    let translate = |co: &[(&str, &str)]| {
        let mut lazy = terrio::open_raster_lazy(&src).unwrap();
        translate_lazy_to_file(&mut lazy, &TranslateOptions::default(), OverviewSelection::Auto, &out, &cog(co))
    };
    let error = translate(&[("BLOCKSIZE", "64"), ("OVERVIEWS", "FORCE_USE_EXISTING")]).unwrap_err();
    assert!(error.to_string().contains("FORCE_USE_EXISTING"), "{error}");
    let _ = terrio::warnings::take();
    translate(&[("BLOCKSIZE", "64")]).unwrap();
    assert!(computed_warning());
    // `LazyRaster::write` reads such a source whole and keeps the overview's mask.
    terrio::open_raster_lazy(&src).unwrap().write(&out, &cog(&[("BLOCKSIZE", "64")])).unwrap();
    let mut copy = terrio::open_raster_lazy(&out).unwrap();
    assert_eq!(copy.overviews(), vec![(128, 96), (64, 48)]);
    assert!(copy.read_level_mask(Window::full(128, 96), Some(0)).unwrap().is_some());
}

#[test]
fn another_format_ignores_the_overviews_option() {
    let dir = tempfile::tempdir().unwrap();
    let src = source(dir.path(), &sample(601, 431), &[2]);
    let out = dir.path().join("out.tif").to_string_lossy().into_owned();
    let options = RasterWriteOptions {
        driver: Some(RasterDriver::GTiff),
        creation_options: vec![("OVERVIEWS".into(), "SOMETIMES".into())],
        ..Default::default()
    };
    terrio::open_raster_lazy(&src).unwrap().write(&out, &options).unwrap();
}

fn rgb_mask() -> String {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/resampled_reads/rgb_mask.tif").to_string_lossy().into_owned()
}

#[test]
fn a_masked_raster_written_whole_computes_overviews_it_cannot_supply() {
    // Its overviews have masks of their own, which are copied in rows only: a writer of the raster read
    // whole (the WebAssembly bindings) gets computed overviews, with a warning, as before.
    let mut lazy = terrio::open_raster_lazy(&rgb_mask()).unwrap();
    let _ = terrio::warnings::take();
    let options = lazy.with_copied_overviews("out.tif", &cog(&[])).unwrap();
    assert!(options.overview_data.is_empty());
    assert!(computed_warning());
    let forced = lazy.with_copied_overviews("out.tif", &cog(&[("OVERVIEWS", "FORCE_USE_EXISTING")]));
    assert!(forced.unwrap_err().to_string().contains("FORCE_USE_EXISTING"));
}

#[test]
fn a_cog_in_a_compression_the_writer_does_not_encode_cannot_force_the_overviews_of_its_source() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out.tif").to_string_lossy().into_owned();
    let lossy = |mode: &str| RasterWriteOptions {
        compression: Some("LZMA".into()),
        creation_options: vec![("OVERVIEWS".into(), mode.into())],
        ..cog(&[])
    };
    let error = terrio::open_raster_lazy(&rgb_mask()).unwrap().write(&out, &lossy("FORCE_USE_EXISTING")).unwrap_err();
    assert!(error.to_string().contains("FORCE_USE_EXISTING"), "{error}");
}

#[test]
fn overview_count_applies_to_overviews_copied_with_the_raster_read_whole() {
    let dir = tempfile::tempdir().unwrap();
    // The mask has no overview masks: the overviews are copied from the file, whole.
    let path = fixture(dir.path(), "mask_after_overviews.tif");
    let out = dir.path().join("out.tif").to_string_lossy().into_owned();
    terrio::open_raster_lazy(&path).unwrap().write(&out, &cog(&[("OVERVIEW_COUNT", "1")])).unwrap();
    assert_eq!(terrio::open_raster_lazy(&out).unwrap().overviews(), vec![(128, 96)]);
    terrio::open_raster_lazy(&path).unwrap().write(&out, &cog(&[("OVERVIEW_COUNT", "0")])).unwrap();
    assert!(terrio::open_raster_lazy(&out).unwrap().overviews().is_empty());
}

#[test]
fn no_overviews_asked_of_a_masked_source_written_in_place_writes_none() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rgb_mask.tif");
    std::fs::copy(rgb_mask(), &path).unwrap();
    let path = path.to_string_lossy().into_owned();
    terrio::open_raster_lazy(&path).unwrap().write(&path, &cog(&[("OVERVIEW_COUNT", "0")])).unwrap();
    assert!(terrio::open_raster_lazy(&path).unwrap().overviews().is_empty());
    let mut lazy = terrio::open_raster_lazy(&rgb_mask()).unwrap();
    let options = lazy.with_copied_overviews("out.tif", &cog(&[("OVERVIEW_COUNT", "0")])).unwrap();
    assert!(options.overview_data.is_empty());
}

#[test]
fn a_mask_given_with_the_options_says_the_overviews_are_computed() {
    let mut lazy = terrio::open_raster_lazy(&rgb_mask()).unwrap();
    let with_mask = RasterWriteOptions { mask: Some(vec![255; 64 * 48]), ..cog(&[]) };
    let _ = terrio::warnings::take();
    assert!(lazy.with_copied_overviews("out.tif", &with_mask).unwrap().overview_data.is_empty());
    assert!(computed_warning());
    let forced = RasterWriteOptions { mask: Some(vec![255; 64 * 48]), ..cog(&[("OVERVIEWS", "FORCE_USE_EXISTING")]) };
    assert!(lazy.with_copied_overviews("out.tif", &forced).unwrap_err().to_string().contains("FORCE_USE_EXISTING"));
}

/// The `GDAL_METADATA` tag of a GeoTIFF.
fn gdal_metadata(path: &str) -> String {
    let mut decoder = tiff::decoder::Decoder::new(std::fs::File::open(path).unwrap()).unwrap();
    decoder.get_tag_ascii_string(tiff::tags::Tag::Unknown(42112)).unwrap_or_default()
}

#[test]
fn a_cog_written_in_place_records_the_resampling_of_the_overviews_it_copies() {
    let dir = tempfile::tempdir().unwrap();
    let src = source(dir.path(), &sample(601, 431), &[3, 9]);
    let streamed = dir.path().join("streamed.tif").to_string_lossy().into_owned();
    terrio::open_raster_lazy(&src).unwrap().write(&streamed, &cog(&[("BLOCKSIZE", "128")])).unwrap();
    let streamed_xml = gdal_metadata(&streamed);
    assert!(streamed_xml.contains("OVERVIEW_RESAMPLING") && streamed_xml.contains("AVERAGE"), "{streamed_xml}");
    // The source is replaced, so its overviews are read whole and written as supplied ones.
    let (src_sizes, src_levels) = levels(&src);
    terrio::open_raster_lazy(&src).unwrap().write(&src, &cog(&[("BLOCKSIZE", "128")])).unwrap();
    assert_eq!(levels(&src), (src_sizes, src_levels));
    assert_eq!(gdal_metadata(&src), streamed_xml);
}

#[test]
fn a_cog_written_in_place_with_no_overview_records_the_resampling_as_a_copy_in_rows_does() {
    let dir = tempfile::tempdir().unwrap();
    let src = source(dir.path(), &sample(601, 431), &[3, 9]);
    let streamed = dir.path().join("streamed.tif").to_string_lossy().into_owned();
    terrio::open_raster_lazy(&src).unwrap().write(&streamed, &cog(&[("OVERVIEW_COUNT", "0")])).unwrap();
    terrio::open_raster_lazy(&src).unwrap().write(&src, &cog(&[("OVERVIEW_COUNT", "0")])).unwrap();
    assert!(terrio::open_raster_lazy(&src).unwrap().overviews().is_empty());
    assert_eq!(gdal_metadata(&src), gdal_metadata(&streamed));
}

#[test]
fn a_raster_written_whole_records_the_resampling_of_the_overviews_it_copies() {
    let dir = tempfile::tempdir().unwrap();
    let src = source(dir.path(), &sample(601, 431), &[3, 9]);
    let streamed = dir.path().join("streamed.tif").to_string_lossy().into_owned();
    terrio::open_raster_lazy(&src).unwrap().write(&streamed, &cog(&[("BLOCKSIZE", "128")])).unwrap();
    let mut lazy = terrio::open_raster_lazy(&src).unwrap();
    // The overview resampling asked for is ignored, as the overviews are copied.
    let options = lazy.with_copied_overviews("out.tif", &cog(&[("BLOCKSIZE", "128"), ("OVERVIEW_RESAMPLING", "NEAREST")])).unwrap();
    let bytes = terrio::memory::write_raster_bytes(&lazy.read().unwrap(), "out.tif", &options).unwrap();
    let out = dir.path().join("out.tif");
    std::fs::write(&out, bytes).unwrap();
    assert_eq!(gdal_metadata(out.to_str().unwrap()), gdal_metadata(&streamed));
}

/// A 9-bit GeoTIFF with an external overview of 12-bit values, which an overview wider than its
/// image is (GDAL builds them as wide as the image; other writers need not).
fn nine_bit_source_with_a_wider_overview(dir: &std::path::Path) -> String {
    let nbits = |bits: &str| RasterWriteOptions {
        compression: Some("DEFLATE".into()),
        creation_options: vec![("NBITS".into(), bits.into())],
        ..Default::default()
    };
    let path = dir.join("wide.tif").to_string_lossy().into_owned();
    let values = |cols: usize, rows: usize, top: usize| -> Vec<f64> { (0..cols * rows).map(|i| ((i * 37) % top) as f64).collect() };
    let cfg = |cols, rows| terrio::RasterConfig { cols, rows, bands: 1, data_type: DataType::U16, ..Default::default() };
    let base = RasterDataset::new(terrio::Raster::from_data(cfg(128, 96), values(128, 96, 500)).unwrap(), false);
    terrio::write_raster_dataset(&base, &path, &nbits("9")).unwrap();
    let overview = RasterDataset::new(terrio::Raster::from_data(cfg(64, 48), values(64, 48, 2000)).unwrap(), false);
    let sidecar = dir.join("overview.tif").to_string_lossy().into_owned();
    terrio::write_raster_dataset(&overview, &sidecar, &nbits("12")).unwrap();
    std::fs::rename(&sidecar, format!("{path}.ovr")).unwrap();
    path
}

#[test]
fn a_cog_written_in_place_keeps_overviews_wider_than_its_image() {
    let dir = tempfile::tempdir().unwrap();
    let path = nine_bit_source_with_a_wider_overview(dir.path());
    let (sizes, source_levels) = levels(&path);
    assert_eq!(sizes, vec![(64, 48)]);
    terrio::open_raster_lazy(&path).unwrap().write(&path, &cog(&[])).unwrap();
    assert_eq!(levels(&path), (sizes, source_levels));
}

/// A resized translate copies the source's overviews as GDAL's VRT gives them, with a sample width
/// that keeps the values of the widest level, written in strips or whole (average resampling).
#[test]
fn a_resized_translate_keeps_virtual_overviews_wider_than_its_image() {
    let dir = tempfile::tempdir().unwrap();
    let path = nine_bit_source_with_a_wider_overview(dir.path());
    let expected = levels(&path);
    for (name, resampling) in [("strips.tif", Resampling::Nearest), ("whole.tif", Resampling::Average)] {
        let out = dir.path().join(name).to_string_lossy().into_owned();
        let options =
            TranslateOptions { out_size: Some((Size::Pixels(128), Size::Pixels(96))), resampling: Some(resampling), ..Default::default() };
        let mut lazy = terrio::open_raster_lazy(&path).unwrap();
        translate_lazy_to_file(&mut lazy, &options, OverviewSelection::Auto, &out, &cog(&[])).unwrap();
        let got = levels(&out);
        assert_eq!(got.0, expected.0, "{name}");
        assert_eq!(got.1[1], expected.1[1], "{name}: the overview keeps its 12-bit values");
    }
}

/// A retyped output does not take the width of the source's wider overview: 8-bit samples are not
/// stored on 12 bits.
#[test]
fn a_retyped_translate_does_not_inherit_a_wider_overview_width() {
    let dir = tempfile::tempdir().unwrap();
    let path = nine_bit_source_with_a_wider_overview(dir.path());
    for (name, resampling) in [("strips.tif", Resampling::Nearest), ("whole.tif", Resampling::Average)] {
        let out = dir.path().join(name).to_string_lossy().into_owned();
        let options = TranslateOptions {
            out_size: Some((Size::Pixels(128), Size::Pixels(96))),
            output_type: Some(DataType::U8),
            resampling: Some(resampling),
            ..Default::default()
        };
        let mut lazy = terrio::open_raster_lazy(&path).unwrap();
        translate_lazy_to_file(&mut lazy, &options, OverviewSelection::Auto, &out, &cog(&[])).unwrap();
        let written = terrio::open_raster_lazy(&out).unwrap();
        assert_eq!(written.data_type(), DataType::U8, "{name}");
        assert!(written.level_sample_bits(None).is_none_or(|bits| bits <= 8), "{name}: {:?}", written.level_sample_bits(None));
        assert!(written.level_sample_bits(Some(0)).is_none_or(|bits| bits <= 8), "{name}: {:?}", written.level_sample_bits(Some(0)));
    }
}

#[test]
fn a_raster_written_whole_keeps_overviews_wider_than_its_image() {
    let dir = tempfile::tempdir().unwrap();
    let path = nine_bit_source_with_a_wider_overview(dir.path());
    let (sizes, source_levels) = levels(&path);
    let mut lazy = terrio::open_raster_lazy(&path).unwrap();
    let options = lazy.with_copied_overviews("out.tif", &cog(&[])).unwrap();
    let bytes = terrio::memory::write_raster_bytes(&lazy.read().unwrap(), "out.tif", &options).unwrap();
    let out = dir.path().join("out.tif");
    std::fs::write(&out, bytes).unwrap();
    assert_eq!(levels(out.to_str().unwrap()), (sizes, source_levels));
}

#[test]
fn translate_over_its_source_copies_the_overviews_when_it_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    // A raster that fits one COG tile has no overviews of its own to compute: those it has are copied.
    let src = source(dir.path(), &sample(300, 200), &[3, 5]);
    let (src_sizes, src_levels) = levels(&src);
    assert_eq!(src_sizes.len(), 2);
    for co in [&[][..], &[("OVERVIEWS", "FORCE_USE_EXISTING")][..]] {
        let copy = dir.path().join("copy.tif").to_string_lossy().into_owned();
        std::fs::copy(&src, &copy).unwrap();
        let mut lazy = terrio::open_raster_lazy(&copy).unwrap();
        translate_lazy_to_file(&mut lazy, &TranslateOptions::default(), OverviewSelection::Auto, &copy, &cog(co)).unwrap();
        let (sizes, values) = levels(&copy);
        assert_eq!(sizes, src_sizes, "{co:?}");
        assert!(values == src_levels, "{co:?}: the levels' values differ");
    }
}

#[test]
fn translate_of_a_masked_source_cannot_force_the_overviews_it_does_not_copy() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out.tif").to_string_lossy().into_owned();
    let translate = |co: &[(&str, &str)]| {
        let mut lazy = terrio::open_raster_lazy(&rgb_mask()).unwrap();
        translate_lazy_to_file(&mut lazy, &TranslateOptions::default(), OverviewSelection::Auto, &out, &cog(co))
    };
    let error = translate(&[("OVERVIEWS", "FORCE_USE_EXISTING")]).unwrap_err();
    assert!(error.to_string().contains("FORCE_USE_EXISTING"), "{error}");
    // AUTO computes them.
    translate(&[]).unwrap();
}

#[test]
fn a_raster_written_whole_does_not_drop_the_masks_of_the_overviews_it_cannot_supply() {
    let dir = tempfile::tempdir().unwrap();
    // No mask on the image, one on the first overview: `LazyRaster::write` copies them from the file
    // read whole; a writer of the raster read whole supplies no overview mask, so it computes them.
    let src = fixture(dir.path(), "overview_mask_only.tif");
    let mut lazy = terrio::open_raster_lazy(&src).unwrap();
    let _ = terrio::warnings::take();
    let options = lazy.with_copied_overviews("out.tif", &cog(&[("BLOCKSIZE", "64")])).unwrap();
    assert!(options.overview_data.is_empty());
    assert!(computed_warning());
    let forced = lazy.with_copied_overviews("out.tif", &cog(&[("BLOCKSIZE", "64"), ("OVERVIEWS", "FORCE_USE_EXISTING")]));
    assert!(forced.unwrap_err().to_string().contains("FORCE_USE_EXISTING"));
}

#[test]
fn overviews_wider_than_the_image_keep_a_predictor_the_packed_width_refuses() {
    // A predictor does not apply to packed samples: the COG is written in native UInt16, as the same
    // write without overviews is, with the overviews' values whole.
    let dir = tempfile::tempdir().unwrap();
    let path = nine_bit_source_with_a_wider_overview(dir.path());
    let (sizes, source_levels) = levels(&path);
    let options = RasterWriteOptions { creation_options: vec![("PREDICTOR".into(), "2".into())], ..cog(&[]) };
    let mut lazy = terrio::open_raster_lazy(&path).unwrap();
    let whole = lazy.with_copied_overviews("out.tif", &options).unwrap();
    let bytes = terrio::memory::write_raster_bytes(&lazy.read().unwrap(), "out.tif", &whole).unwrap();
    let out = dir.path().join("out.tif");
    std::fs::write(&out, bytes).unwrap();
    assert_eq!(levels(out.to_str().unwrap()), (sizes.clone(), source_levels.clone()));
    terrio::open_raster_lazy(&path).unwrap().write(&path, &options).unwrap();
    assert_eq!(levels(&path), (sizes, source_levels));
}

#[test]
fn translate_of_a_masked_source_forcing_no_overview_writes_none() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out.tif").to_string_lossy().into_owned();
    let mut lazy = terrio::open_raster_lazy(&rgb_mask()).unwrap();
    let co = cog(&[("OVERVIEWS", "FORCE_USE_EXISTING"), ("OVERVIEW_COUNT", "0")]);
    let _ = terrio::warnings::take();
    translate_lazy_to_file(&mut lazy, &TranslateOptions::default(), OverviewSelection::Auto, &out, &co).unwrap();
    assert!(terrio::open_raster_lazy(&out).unwrap().overviews().is_empty());
    assert_eq!(terrio::warnings::take(), Vec::<String>::new());
}

#[test]
fn a_non_local_tiff_copies_unmasked_overviews_and_declines_masked_ones() {
    let dir = tempfile::tempdir().unwrap();
    // Unmasked TIFF opened from bytes (`t.file` and `t.zip` both `None`) fits in memory: copies.
    let src = source(dir.path(), &sample(300, 200), &[3, 5]);
    let (src_sizes, src_levels) = levels(&src);
    let out = dir.path().join("out.tif").to_string_lossy().into_owned();
    let mut mem = terrio::LazyRaster::from_tiff_bytes(std::fs::read(&src).unwrap()).unwrap().unwrap();
    mem.write(&out, &cog(&[("BLOCKSIZE", "64")])).unwrap();
    assert_eq!(levels(&out), (src_sizes, src_levels));

    // Masked non-local TIFF: declines copying overview masks with a message covering remote sources.
    let mut masked = terrio::LazyRaster::from_tiff_bytes(std::fs::read(rgb_mask()).unwrap()).unwrap().unwrap();
    let masked_out = dir.path().join("masked_out.tif").to_string_lossy().into_owned();
    let err = masked.write(&masked_out, &cog(&[("OVERVIEWS", "FORCE_USE_EXISTING")])).unwrap_err();
    assert!(err.to_string().contains("remote source"), "{err}");
    let _ = terrio::warnings::take();
    masked.write(&masked_out, &cog(&[])).unwrap();
    let warns = terrio::warnings::take();
    assert!(warns.iter().any(|w| w.contains("computed") && w.contains("remote source")), "{warns:?}");
}

#[test]
fn with_copied_overviews_declined_does_not_warn_about_overview_resampling() {
    let mut lazy = terrio::open_raster_lazy(&rgb_mask()).unwrap();
    let _ = terrio::warnings::take();
    let options = lazy.with_copied_overviews("out.tif", &cog(&[("OVERVIEW_RESAMPLING", "NEAREST")])).unwrap();
    assert!(options.overview_data.is_empty());
    let warns = terrio::warnings::take();
    assert_eq!(warns.len(), 1, "expected only the declined warning, got: {warns:?}");
    assert!(warns[0].contains("computed"), "{warns:?}");
}

/// An output written and returned is the file [`translate_lazy_to_file`] writes and the dataset
/// [`translate_lazy`] returns, from a path, a raster read by window and a shared handle of one; the
/// sample width of a wider overview is the file's alone.
#[test]
fn an_output_written_and_returned_is_the_file_and_the_dataset_of_each() {
    let dir = tempfile::tempdir().unwrap();
    let at = |name: &str| dir.path().join(name).to_string_lossy().into_owned();
    let path = nine_bit_source_with_a_wider_overview(dir.path());
    let half = TranslateOptions { out_size: Some((Size::Pixels(128), Size::Pixels(96))), ..Default::default() };
    for options in [TranslateOptions::default(), half] {
        let mut lazy = terrio::open_raster_lazy(&path).unwrap();
        let alone = translate_lazy(&mut lazy, &options, OverviewSelection::Auto).unwrap();
        translate_lazy_to_file(&mut lazy, &options, OverviewSelection::Auto, &at("file.tif"), &cog(&[])).unwrap();
        let kept = [
            translate_path_and_write(&path, &options, OverviewSelection::Auto, &at("path.tif"), &cog(&[])).unwrap(),
            translate_lazy_and_write(&mut lazy, &options, OverviewSelection::Auto, &at("lazy.tif"), &cog(&[])).unwrap(),
            translate_lazy_and_write(&mut lazy.shared(), &options, OverviewSelection::Auto, &at("shared.tif"), &cog(&[])).unwrap(),
        ];
        let expected = std::fs::read(at("file.tif")).unwrap();
        for (name, kept) in ["path.tif", "lazy.tif", "shared.tif"].into_iter().zip(kept) {
            assert!(std::fs::read(at(name)).unwrap() == expected, "{name}: the file differs");
            assert_eq!(kept.raster.data.to_f64_vec(), alone.raster.data.to_f64_vec(), "{name}");
            assert_eq!(kept.metadata_domains, alone.metadata_domains, "{name}");
            assert_eq!(kept.geo_transform(), alone.geo_transform(), "{name}");
        }
    }
}

/// The overviews an output written and returned copies whole are written as those copied in rows:
/// clipped to an explicit `NBITS` narrower than a level, and at the size of a level as large as
/// the image, which the source accepts.
#[test]
fn an_output_written_and_returned_copies_overviews_as_the_file_written_in_rows() {
    let dir = tempfile::tempdir().unwrap();
    let at = |name: &str| dir.path().join(name).to_string_lossy().into_owned();
    let wide = nine_bit_source_with_a_wider_overview(dir.path());
    // An image with an external overview as large as it.
    let same = at("same.tif");
    let cfg = terrio::RasterConfig { cols: 128, rows: 96, bands: 1, data_type: DataType::U16, ..Default::default() };
    let values: Vec<f64> = (0..128 * 96).map(|i| ((i * 37) % 500) as f64).collect();
    let image = RasterDataset::new(terrio::Raster::from_data(cfg, values).unwrap(), false);
    terrio::write_raster_dataset(&image, &same, &RasterWriteOptions::default()).unwrap();
    terrio::write_raster_dataset(&image, &at("ovr.tif"), &RasterWriteOptions::default()).unwrap();
    std::fs::rename(at("ovr.tif"), format!("{same}.ovr")).unwrap();
    for (source, options) in [(&wide, cog(&[("NBITS", "9")])), (&same, cog(&[]))] {
        let options_t = TranslateOptions::default();
        let mut lazy = terrio::open_raster_lazy(source).unwrap();
        translate_lazy_to_file(&mut lazy, &options_t, OverviewSelection::Auto, &at("file.tif"), &options).unwrap();
        translate_lazy_and_write(&mut lazy, &options_t, OverviewSelection::Auto, &at("kept.tif"), &options).unwrap();
        assert_eq!(levels(&at("kept.tif")), levels(&at("file.tif")), "{source}");
    }
}
