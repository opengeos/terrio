//! External overviews: the images of a GDAL `.ovr` file next to a GeoTIFF without overviews of
//! its own are its overviews, as GDAL reads them.

use std::collections::HashMap;
use terrio::raster::RasterData;
use terrio::{DataType, RasterConfig, RasterDataset, RasterWriteOptions, ResampledReadOptions, Window, WindowOptions};

fn write(path: &std::path::Path, cols: usize, rows: usize, value: impl Fn(usize) -> u8, overviews: Vec<usize>) {
    let cfg = RasterConfig { cols, rows, bands: 1, data_type: DataType::U8, ..Default::default() };
    let r = terrio::Raster::from_data_native(cfg, RasterData::U8((0..cols * rows).map(value).collect())).unwrap();
    let options = RasterWriteOptions { overviews, ..Default::default() };
    terrio::write_raster_dataset(&RasterDataset::new(r, false), path.to_str().unwrap(), &options).unwrap();
}

/// The interpreter with GDAL's Python bindings for the GDAL comparisons: `TERRIO_PYTHON`, else
/// the `python3` in `TERRIO_GDAL_BIN` when there is one (as a conda environment provides it), else
/// `python3` on PATH.
fn gdal_python() -> String {
    if let Ok(python) = std::env::var("TERRIO_PYTHON") {
        return python;
    }
    let bin = std::env::var("TERRIO_GDAL_BIN").unwrap_or_default();
    let beside = std::path::Path::new(&bin).join("python3");
    if !bin.is_empty() && beside.is_file() { beside.to_string_lossy().into_owned() } else { "python3".into() }
}

fn overview(path: &std::path::Path, w: Window) -> Vec<f64> {
    let mut r = terrio::open_raster_lazy(path.to_str().unwrap()).unwrap();
    r.read_window(w, &WindowOptions { bands: vec![1], overview: Some(0) }).unwrap().raster.data.to_f64_vec()
}

#[test]
fn ovr_images_are_overviews() {
    let dir = tempfile::tempdir().unwrap();
    let tif = dir.path().join("img.tif");
    write(&tif, 70, 50, |i| (i % 7) as u8, Vec::new());
    assert!(terrio::open_raster_lazy(tif.to_str().unwrap()).unwrap().overviews().is_empty());
    // An .ovr of one 35 x 25 image, with values of its own.
    write(&dir.path().join("ovr.tif"), 35, 25, |i| (100 + i % 11) as u8, Vec::new());
    std::fs::rename(dir.path().join("ovr.tif"), dir.path().join("img.tif.ovr")).unwrap();
    let r = terrio::open_raster_lazy(tif.to_str().unwrap()).unwrap();
    assert_eq!(r.overviews(), [(35, 25)]);
    assert_eq!(r.level_geo_transform(Some(0)).unwrap()[1], 2.0);
    let got = overview(&tif, Window::new(3, 4, 5, 2));
    let want: Vec<f64> = [4, 5].iter().flat_map(|y| (3..8).map(move |x| (100 + (y * 35 + x) % 11) as f64)).collect();
    assert_eq!(got, want);
    // Full resolution is the TIFF's.
    let mut r = r;
    let full = r.read_window(Window::new(0, 0, 3, 1), &WindowOptions { bands: vec![1], overview: None }).unwrap();
    assert_eq!(full.raster.data.to_f64_vec(), [0.0, 1.0, 2.0]);
}

#[test]
fn internal_overviews_win_over_an_ovr() {
    let dir = tempfile::tempdir().unwrap();
    let tif = dir.path().join("img.tif");
    write(&tif, 70, 50, |i| (i % 7) as u8, vec![2]);
    write(&dir.path().join("ovr.tif"), 35, 25, |_| 200, Vec::new());
    std::fs::rename(dir.path().join("ovr.tif"), dir.path().join("img.tif.ovr")).unwrap();
    assert!(overview(&tif, Window::new(0, 0, 4, 4)).iter().all(|v| *v < 7.0));
}

#[test]
fn an_ovr_of_another_type_is_ignored() {
    let dir = tempfile::tempdir().unwrap();
    let tif = dir.path().join("img.tif");
    write(&tif, 70, 50, |i| (i % 7) as u8, Vec::new());
    let cfg = RasterConfig { cols: 35, rows: 25, bands: 1, data_type: DataType::F32, ..Default::default() };
    let r = terrio::Raster::from_data_native(cfg, RasterData::F32(vec![1.0; 35 * 25])).unwrap();
    let ovr = dir.path().join("ovr.tif");
    terrio::write_raster_dataset(&RasterDataset::new(r, false), ovr.to_str().unwrap(), &RasterWriteOptions::default()).unwrap();
    std::fs::rename(&ovr, dir.path().join("img.tif.ovr")).unwrap();
    assert!(terrio::open_raster_lazy(tif.to_str().unwrap()).unwrap().overviews().is_empty());
}

#[test]
fn external_overview_dimensions_follow_gdal_acceptance() {
    // GDAL 3.12.2: no aspect-ratio, reduction-factor or smaller-than-base gate.
    for (width, height) in [(30, 10), (150, 40), (100, 80), (200, 160)] {
        let dir = tempfile::tempdir().unwrap();
        let tif = dir.path().join("img.tif");
        write(&tif, 100, 80, |_| 1, Vec::new());
        write(&dir.path().join("ovr.tif"), width, height, |_| 7, Vec::new());
        std::fs::rename(dir.path().join("ovr.tif"), dir.path().join("img.tif.ovr")).unwrap();
        let r = terrio::open_raster_lazy(tif.to_str().unwrap()).unwrap();
        assert_eq!(r.overviews(), [(width, height)]);
        assert_eq!(overview(&tif, Window::new(0, 0, 2, 1)), [7.0, 7.0]);
    }
}

#[test]
fn external_overviews_keep_their_nodata_and_internal_mask() {
    // GDAL 3.12.2: GetOverview(0) reports its own nodata and per-dataset mask.
    let dir = tempfile::tempdir().unwrap();
    let tif = dir.path().join("img.tif");
    write(&tif, 8, 6, |_| 9, Vec::new());
    let cfg = RasterConfig { cols: 4, rows: 3, bands: 1, data_type: DataType::U8, nodata: 7.0, ..Default::default() };
    let raster = terrio::Raster::from_data_native(cfg, RasterData::U8(vec![7; 12])).unwrap();
    let mask: Vec<u8> = (0..12).map(|i| if i % 3 == 0 { 0 } else { 255 }).collect();
    let ovr = dir.path().join("ovr.tif");
    terrio::write_raster_dataset(
        &RasterDataset::new(raster, true),
        ovr.to_str().unwrap(),
        &RasterWriteOptions { mask: Some(mask.clone()), ..Default::default() },
    )
    .unwrap();
    std::fs::rename(&ovr, dir.path().join("img.tif.ovr")).unwrap();
    let mut r = terrio::open_raster_lazy(tif.to_str().unwrap()).unwrap();
    assert_eq!(r.nodata(), None);
    let window = Window::full(4, 3);
    let data = r.read_window(window, &WindowOptions { overview: Some(0), ..Default::default() }).unwrap();
    assert_eq!(data.nodata(), Some(7.0));
    assert_eq!(r.read_mask(window, Some(0)).unwrap(), Some(mask));
    assert!(r.read_mask(Window::full(8, 6), None).unwrap().is_none());
}

#[test]
fn external_mask_policy_is_independent_of_the_base_tiff() {
    // GDAL 3.12.2: an unmasked external overview is all-valid even when
    // the base has an internal mask. An `.ovr.msk` applies to the overview.
    let dir = tempfile::tempdir().unwrap();
    let tif = dir.path().join("img.tif");
    let cfg = RasterConfig { cols: 8, rows: 6, bands: 1, data_type: DataType::U8, ..Default::default() };
    let raster = terrio::Raster::from_data_native(cfg, RasterData::U8(vec![1; 48])).unwrap();
    terrio::write_raster_dataset(
        &RasterDataset::new(raster, false),
        tif.to_str().unwrap(),
        &RasterWriteOptions { mask: Some(vec![0; 48]), ..Default::default() },
    )
    .unwrap();
    write(&dir.path().join("ovr.tif"), 4, 3, |_| 1, Vec::new());
    std::fs::rename(dir.path().join("ovr.tif"), dir.path().join("img.tif.ovr")).unwrap();
    let mut r = terrio::open_raster_lazy(tif.to_str().unwrap()).unwrap();
    assert_eq!(r.read_mask(Window::full(8, 6), None).unwrap(), Some(vec![0; 48]));
    assert!(r.read_mask(Window::full(4, 3), Some(0)).unwrap().is_none());
    let mask = dir.path().join("mask.tif");
    let cfg = RasterConfig {
        cols: 4,
        rows: 3,
        bands: 1,
        data_type: DataType::U8,
        metadata: vec![("INTERNAL_MASK_FLAGS_1".into(), "2".into())],
        ..Default::default()
    };
    let values: Vec<u8> = (0..12).map(|i| if i % 3 == 0 { 0 } else { 255 }).collect();
    let raster = terrio::Raster::from_data_native(cfg, RasterData::U8(values)).unwrap();
    terrio::write_raster_dataset(&RasterDataset::new(raster, false), mask.to_str().unwrap(), &RasterWriteOptions::default()).unwrap();
    std::fs::rename(mask, dir.path().join("img.tif.ovr.msk")).unwrap();
    let mut r = terrio::open_raster_lazy(tif.to_str().unwrap()).unwrap();
    let expected: Vec<u8> = (0..12).map(|i| if i % 3 == 0 { 0 } else { 255 }).collect();
    assert_eq!(r.read_mask(Window::full(4, 3), Some(0)).unwrap(), Some(expected));
    assert_eq!(r.read_mask(Window::full(8, 6), None).unwrap(), Some(vec![0; 48]));
    assert_eq!(
        r.file_list().unwrap(),
        ["img.tif", "img.tif.ovr", "img.tif.ovr.msk"].map(|name| dir.path().join(name).to_string_lossy().into_owned())
    );
}

/// Under `TERRIO_DISABLE_READDIR_ON_OPEN=EMPTY_DIR`, or `GDAL_DISABLE_READDIR_ON_OPEN=EMPTY_DIR`,
/// nothing beside the GeoTIFF is read: its `.ovr` gives it no overviews, a reduced read takes the
/// GeoTIFF's own pixels, and the GeoTIFF is the only file listed.
#[test]
fn an_ovr_is_not_read_under_empty_dir() {
    let dir = tempfile::tempdir().unwrap();
    let tif = dir.path().join("img.tif");
    write(&tif, 70, 50, |_| 1, Vec::new());
    write(&dir.path().join("ovr.tif"), 35, 25, |_| 2, Vec::new());
    std::fs::rename(dir.path().join("ovr.tif"), dir.path().join("img.tif.ovr")).unwrap();
    let name = tif.to_str().unwrap();
    let reduced = ResampledReadOptions { size: (7, 5), ..Default::default() };
    // Without the option, the `.ovr` is the GeoTIFF's overview and serves the reduced read.
    let mut r = terrio::open_raster_lazy(name).unwrap();
    assert_eq!(r.overviews(), [(35, 25)]);
    assert_eq!(r.read_resampled(&reduced).unwrap().raster.data.to_f64_vec(), [2.0; 35]);
    for key in ["TERRIO_DISABLE_READDIR_ON_OPEN", "GDAL_DISABLE_READDIR_ON_OPEN"] {
        terrio::config::push_scope(HashMap::from([(key.to_string(), Some("EMPTY_DIR".to_string()))]));
        let read = terrio::open_raster_lazy(name).and_then(|mut r| Ok((r.overviews(), r.file_list()?, r.read_resampled(&reduced)?)));
        terrio::config::pop_scope();
        let (overviews, files, small) = read.unwrap();
        assert!(overviews.is_empty(), "{key}: {overviews:?}");
        assert_eq!(files, [name], "{key}");
        assert_eq!(small.raster.data.to_f64_vec(), [1.0; 35], "{key}");
    }
}

/// Rewrites one classic TIFF directory with a NewSubfileType value, keeping its image data.
fn mark_image(path: &std::path::Path, index: usize, subfile: u32) {
    let mut bytes = std::fs::read(path).unwrap();
    assert_eq!(&bytes[..4], b"II*\0");
    let u16_at = |b: &[u8], i: usize| u16::from_le_bytes(b[i..i + 2].try_into().unwrap()) as usize;
    let u32_at = |b: &[u8], i: usize| u32::from_le_bytes(b[i..i + 4].try_into().unwrap()) as usize;
    let mut pointer = 4;
    for _ in 0..index {
        let offset = u32_at(&bytes, pointer);
        pointer = offset + 2 + 12 * u16_at(&bytes, offset);
    }
    let offset = u32_at(&bytes, pointer);
    let count = u16_at(&bytes, offset);
    let mut entries: Vec<Vec<u8>> = bytes[offset + 2..offset + 2 + 12 * count].as_chunks::<12>().0.iter().map(|e| e.to_vec()).collect();
    let next = bytes[offset + 2 + 12 * count..offset + 6 + 12 * count].to_vec();
    entries.retain(|entry| u16_at(entry, 0) != 254);
    let mut tag = vec![254, 0, 4, 0, 1, 0, 0, 0];
    tag.extend(subfile.to_le_bytes());
    entries.push(tag);
    entries.sort_by_key(|entry| u16_at(entry, 0));
    if !bytes.len().is_multiple_of(2) {
        bytes.push(0);
    }
    let rewritten = (bytes.len() as u32).to_le_bytes();
    bytes[pointer..pointer + 4].copy_from_slice(&rewritten);
    bytes.extend((entries.len() as u16).to_le_bytes());
    for entry in entries {
        bytes.extend(entry);
    }
    bytes.extend(next);
    std::fs::write(path, bytes).unwrap();
}

#[test]
fn reduced_first_images_keep_their_masks_and_fallbacks() {
    // TIFF 6.0: mask association follows the image's own reduced-resolution bit.
    // GDAL 3.13.3 controls use ordinary first-image flags (see the Python comparison).
    for (reduced, mask_reduced) in [(false, false), (true, true), (true, false)] {
        for own_overview_mask in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let base = dir.path().join("image.tif");
            write(&base, 64, 48, |_| 9, Vec::new());
            let level = dir.path().join("image.tif.ovr");
            let cfg = RasterConfig { cols: 32, rows: 24, bands: 1, data_type: DataType::U8, ..Default::default() };
            let data = terrio::Raster::from_data_native(cfg, RasterData::U8(vec![7; 32 * 24])).unwrap();
            let mask: Vec<u8> = (0..32 * 24).map(|i| if i % 32 < 12 { 0 } else { 255 }).collect();
            let options = RasterWriteOptions {
                driver: Some(terrio::formats::RasterDriver::GTiff),
                mask: Some(mask.clone()),
                overviews: vec![2],
                ..Default::default()
            };
            terrio::write_raster_dataset(&RasterDataset::new(data, false), level.to_str().unwrap(), &options).unwrap();
            mark_image(&level, 0, u32::from(reduced));
            mark_image(&level, 1, 4 | u32::from(mask_reduced));
            if !own_overview_mask {
                mark_image(&level, 3, 0);
            }
            let mut standalone = terrio::open_raster_lazy(level.to_str().unwrap()).unwrap();
            assert!(standalone.has_mask());
            assert_eq!(standalone.read_mask(Window::new(0, 0, 32, 24), None).unwrap().unwrap(), mask);
            assert_eq!(standalone.level_has_own_mask(0), own_overview_mask);
            assert_eq!(standalone.read_level_mask(Window::new(0, 0, 16, 12), Some(0)).unwrap().is_some(), own_overview_mask);
            let fallback = standalone.read_mask(Window::new(0, 0, 16, 12), Some(0)).unwrap().unwrap();
            assert_eq!(fallback.iter().filter(|&&v| v == 0).count(), 6 * 12);
            let mut attached = terrio::open_raster_lazy(base.to_str().unwrap()).unwrap();
            assert!(attached.level_has_own_mask(0));
            assert_eq!(attached.read_mask(Window::new(0, 0, 32, 24), Some(0)).unwrap().unwrap(), mask);
            assert_eq!(attached.level_has_own_mask(1), own_overview_mask);
        }
    }
}

#[test]
fn unreduced_first_images_ignore_reduced_masks_and_keep_nodata() {
    use terrio::ops::overview::OverviewSelection;
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("image.tif");
    write(&base, 64, 48, |_| 9, Vec::new());
    let level = dir.path().join("image.tif.ovr");
    let cfg = RasterConfig { cols: 32, rows: 24, bands: 1, data_type: DataType::U8, nodata: 255.0, ..Default::default() };
    let values: Vec<u8> = (0..32 * 24).map(|i| if i % 32 < 12 { 255 } else { 7 }).collect();
    let raster = terrio::Raster::from_data_native(cfg, RasterData::U8(values)).unwrap();
    let options =
        RasterWriteOptions { driver: Some(terrio::formats::RasterDriver::GTiff), mask: Some(vec![0; 32 * 24]), ..Default::default() };
    terrio::write_raster_dataset(&RasterDataset::new(raster, true), level.to_str().unwrap(), &options).unwrap();
    mark_image(&level, 0, 0);
    mark_image(&level, 1, 5);
    let expected: Vec<u8> = (0..32 * 24).map(|i| if i % 32 < 12 { 0 } else { 255 }).collect();
    for (path, overview) in [(&level, None), (&base, Some(0))] {
        let mut r = terrio::open_raster_lazy(path.to_str().unwrap()).unwrap();
        assert!(!r.has_mask());
        assert!(r.read_mask(Window::full(32, 24), overview).unwrap().is_none());
        if let Some(level) = overview {
            assert!(!r.level_has_own_mask(level));
        }
        let options = ResampledReadOptions {
            size: (32, 24),
            overview: overview.map_or(OverviewSelection::None, OverviewSelection::Level),
            ..Default::default()
        };
        assert_eq!(r.read_resampled_masks(&options).unwrap(), expected);
    }
}

#[test]
fn an_unreadable_first_image_subfile_type_keeps_ordinary_decoding() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("image.tif");
    write(&path, 8, 6, |_| 7, Vec::new());
    mark_image(&path, 0, 0);
    let mut bytes = std::fs::read(&path).unwrap();
    let ifd = u32::from_le_bytes(bytes[4..8].try_into().unwrap()) as usize;
    let count = u16::from_le_bytes(bytes[ifd..ifd + 2].try_into().unwrap()) as usize;
    let tag = (0..count).map(|i| ifd + 2 + 12 * i).find(|&i| bytes[i..i + 2] == 254u16.to_le_bytes()).unwrap();
    // An ASCII tag is a valid TIFF field but cannot be read as an unsigned flag.
    bytes[tag + 2..tag + 4].copy_from_slice(&2u16.to_le_bytes());
    bytes[tag + 4..tag + 8].copy_from_slice(&2u32.to_le_bytes());
    bytes[tag + 8..tag + 12].copy_from_slice(b"x\0\0\0");
    std::fs::write(&path, bytes).unwrap();
    let mut raster = terrio::open_raster_lazy(path.to_str().unwrap()).unwrap();
    let read = raster.read_window(Window::full(8, 6), &WindowOptions::default()).unwrap();
    assert_eq!(read.raster.data.to_f64_vec(), vec![7.0; 48]);
}

/// A level of the GDAL-built fixture of `scripts/make_msk_overviews_fixtures.py`: its size, the
/// mask GDAL reads of it (255 valid) and its data.
struct MskLevel {
    size: (usize, usize),
    mask: Vec<u8>,
    data: Vec<f64>,
}

fn msk_fixture_dir() -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data/msk_overviews")
}

/// The levels GDAL 3.13.2 builds for `masked.tif` (`gdaladdo -ro -r average masked.tif 2 3`),
/// largest first, and the files it lists for the dataset.
fn msk_expected() -> (Vec<MskLevel>, Vec<String>) {
    let text = std::fs::read_to_string(msk_fixture_dir().join("expected.json")).unwrap();
    let expected: serde_json::Value = serde_json::from_str(&text).unwrap();
    let levels = expected["levels"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| {
            let size = l["size"].as_array().unwrap();
            MskLevel {
                size: (size[0].as_u64().unwrap() as usize, size[1].as_u64().unwrap() as usize),
                mask: l["mask"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .flat_map(|row| row.as_str().unwrap().bytes().map(|b| (b - b'0') * 255))
                    .collect(),
                data: l["data"].as_array().unwrap().iter().map(|v| v.as_f64().unwrap()).collect(),
            }
        })
        .collect();
    let files = expected["files"].as_array().unwrap().iter().map(|f| f.as_str().unwrap().to_string()).collect();
    (levels, files)
}

/// Copies the fixture's GeoTIFF and `.msk` into `dir`, with GDAL's `.ovr` and `.msk.ovr` when
/// `sidecars`; returns the GeoTIFF's path.
fn copy_msk_fixture(dir: &std::path::Path, sidecars: bool) -> String {
    let names: &[&str] = if sidecars { &["", ".msk", ".ovr", ".msk.ovr"] } else { &["", ".msk"] };
    for suffix in names {
        std::fs::copy(msk_fixture_dir().join(format!("masked.tif{suffix}")), dir.join(format!("masked.tif{suffix}"))).unwrap();
    }
    dir.join("masked.tif").to_string_lossy().into_owned()
}

/// Asserts that every overview of `path` has GDAL's mask and data, the mask its own.
fn assert_msk_levels(path: &str, expected: &[MskLevel]) {
    let mut r = terrio::LazyRaster::open(path).unwrap();
    assert_eq!(r.overviews(), expected.iter().map(|l| l.size).collect::<Vec<_>>());
    for (i, level) in expected.iter().enumerate() {
        let window = Window::full(level.size.0, level.size.1);
        assert!(r.level_has_own_mask(i), "level {i}");
        assert_eq!(r.read_level_mask(window, Some(i)).unwrap().as_deref(), Some(&level.mask[..]), "level {i}");
        assert_eq!(r.read_mask(window, Some(i)).unwrap().as_deref(), Some(&level.mask[..]), "level {i}");
        let data = r.read_window(window, &WindowOptions { bands: vec![1], overview: Some(i) }).unwrap();
        assert_eq!(data.raster.data.to_f64_vec(), level.data, "level {i}");
    }
}

/// The file names `path`'s dataset lists.
fn file_names(path: &str) -> Vec<String> {
    let r = terrio::LazyRaster::open(path).unwrap();
    r.file_list().unwrap().iter().map(|f| std::path::Path::new(f).file_name().unwrap().to_string_lossy().into_owned()).collect()
}

/// GDAL 3.13.2: the levels of an `.ovr` beside a GeoTIFF with a `.msk` sidecar take the `.msk`'s
/// overviews (its `.msk.ovr`) of their sizes as their masks, at every level.
#[test]
fn ovr_levels_take_the_msk_ovr_images_as_masks() {
    let (expected, files) = msk_expected();
    let path = msk_fixture_dir().join("masked.tif").to_string_lossy().into_owned();
    assert_msk_levels(&path, &expected);
    // As GDAL lists them: the `.msk.ovr` follows the `.ovr`.
    assert_eq!(file_names(&path), files);
}

/// GDAL 3.13.2: with a `.msk` on the base, an `.ovr` level without an internal mask takes the
/// `.msk`'s overview of its size, else none (all valid): it never reads an `.ovr.msk`.
#[test]
fn msk_overviews_win_over_an_ovr_msk() {
    let (expected, _) = msk_expected();
    let dir = tempfile::tempdir().unwrap();
    let path = copy_msk_fixture(dir.path(), true);
    let (w, h) = expected[0].size;
    let cfg = RasterConfig {
        cols: w,
        rows: h,
        bands: 1,
        data_type: DataType::U8,
        metadata: vec![("INTERNAL_MASK_FLAGS_1".into(), "2".into())],
        ..Default::default()
    };
    let raster = terrio::Raster::from_data_native(cfg, RasterData::U8(vec![0; w * h])).unwrap();
    let mask = dir.path().join("mask.tif");
    terrio::write_raster_dataset(&RasterDataset::new(raster, false), mask.to_str().unwrap(), &RasterWriteOptions::default()).unwrap();
    std::fs::rename(mask, format!("{path}.ovr.msk")).unwrap();
    assert_msk_levels(&path, &expected);
    std::fs::remove_file(format!("{path}.msk.ovr")).unwrap();
    let mut r = terrio::LazyRaster::open(&path).unwrap();
    for (i, level) in expected.iter().enumerate() {
        let window = Window::full(level.size.0, level.size.1);
        assert!(!r.level_has_own_mask(i), "level {i}");
        assert_eq!(r.read_level_mask(window, Some(i)).unwrap(), None, "level {i}");
        assert_eq!(r.read_mask(window, Some(i)).unwrap(), None, "level {i}");
    }
}

/// External overviews of a read-only GeoTIFF with a `.msk` sidecar write the mask's overviews to
/// its `.msk.ovr`, as GDAL 3.13.2 does (`gdaladdo -ro`): the levels' masks and data are GDAL's,
/// and the GeoTIFF and its `.msk` are left as they were.
#[test]
fn external_overviews_of_a_msk_sidecar_write_its_msk_ovr() {
    use terrio::ops::Resampling;
    use terrio::ops::overview::{OverviewOptions, add_overviews};
    let (expected, files) = msk_expected();
    let dir = tempfile::tempdir().unwrap();
    let path = copy_msk_fixture(dir.path(), false);
    let originals: Vec<Vec<u8>> = ["", ".msk"].iter().map(|s| std::fs::read(format!("{path}{s}")).unwrap()).collect();
    let read_only = |yes: bool| {
        for s in ["", ".msk"] {
            let file = format!("{path}{s}");
            let mut permissions = std::fs::metadata(&file).unwrap().permissions();
            permissions.set_readonly(yes);
            std::fs::set_permissions(&file, permissions).unwrap();
        }
    };
    read_only(true);
    let o = OverviewOptions { external: true, levels: vec![2, 3], resampling: Resampling::Average, ..Default::default() };
    let built = add_overviews(&path, &o);
    read_only(false);
    assert_eq!(built.unwrap(), expected.iter().map(|l| l.size).collect::<Vec<_>>());
    assert!(std::path::Path::new(&format!("{path}.msk.ovr")).is_file());
    assert_eq!(["", ".msk"].iter().map(|s| std::fs::read(format!("{path}{s}")).unwrap()).collect::<Vec<_>>(), originals);
    assert_msk_levels(&path, &expected);
    assert_eq!(file_names(&path), files);
    // Built again, the sidecars are rebuilt in place, with the same levels.
    add_overviews(&path, &o).unwrap();
    assert_msk_levels(&path, &expected);
}

/// A cancelled rebuild, while the data's levels or the mask's are computed, or at the last
/// callback, leaves both the `.ovr` and the `.msk.ovr` as they were.
#[test]
fn a_cancelled_msk_rebuild_keeps_both_sidecars() {
    use terrio::ops::Resampling;
    use terrio::ops::overview::{OverviewOptions, add_overviews, add_overviews_with_progress};
    let dir = tempfile::tempdir().unwrap();
    let path = copy_msk_fixture(dir.path(), false);
    let o = OverviewOptions { external: true, levels: vec![2], resampling: Resampling::Average, ..Default::default() };
    add_overviews(&path, &o).unwrap();
    let sidecars = || ["ovr", "msk.ovr"].map(|s| std::fs::read(format!("{path}.{s}")).unwrap());
    let before = sidecars();
    let more = OverviewOptions { levels: vec![2, 3], ..o.clone() };
    // The data takes the first half of the work (one band), the mask the second.
    for stop in [0.25, 0.75, 1.0] {
        let mut calls = Vec::new();
        let err = add_overviews_with_progress(&path, &more, &mut |f| {
            calls.push(f);
            f < stop
        })
        .unwrap_err();
        assert!(matches!(err, terrio::Error::Cancelled), "{err}");
        assert!(calls.last().is_some_and(|f| *f >= stop), "{calls:?}");
        assert_eq!(sidecars(), before, "stopped at {stop}");
    }
    let mut calls = Vec::new();
    add_overviews_with_progress(&path, &more, &mut |f| {
        calls.push(f);
        true
    })
    .unwrap();
    assert!(calls.windows(2).all(|p| p[0] <= p[1]) && calls.last() == Some(&1.0), "{calls:?}");
    assert!(calls.iter().any(|f| *f > 0.5 && *f < 1.0), "{calls:?}");
    assert_eq!(terrio::LazyRaster::open(&path).unwrap().overviews().len(), 2);
}

/// A `.msk` with internal overviews of its own cannot take external ones, as in GDAL: refused
/// before anything is written.
#[test]
fn a_msk_with_internal_overviews_is_refused() {
    use terrio::ops::overview::{OverviewOptions, add_overviews};
    let dir = tempfile::tempdir().unwrap();
    let tif = dir.path().join("img.tif");
    write(&tif, 40, 30, |i| (i % 9) as u8, Vec::new());
    let cfg = RasterConfig {
        cols: 40,
        rows: 30,
        bands: 1,
        data_type: DataType::U8,
        metadata: vec![("INTERNAL_MASK_FLAGS_1".into(), "2".into())],
        ..Default::default()
    };
    let raster =
        terrio::Raster::from_data_native(cfg, RasterData::U8((0..1200).map(|i| if i % 3 == 0 { 0 } else { 255 }).collect())).unwrap();
    let options = RasterWriteOptions { overviews: vec![2], ..Default::default() };
    let mask = dir.path().join("mask.tif");
    terrio::write_raster_dataset(&RasterDataset::new(raster, false), mask.to_str().unwrap(), &options).unwrap();
    std::fs::rename(mask, dir.path().join("img.tif.msk")).unwrap();
    let path = tif.to_string_lossy().into_owned();
    assert!(terrio::LazyRaster::open(&path).unwrap().has_mask());
    let err = add_overviews(&path, &OverviewOptions { external: true, levels: vec![2], ..Default::default() }).unwrap_err();
    assert!(matches!(&err, terrio::Error::InvalidArgument(m) if m.contains("internal overviews")), "{err}");
    assert!(!std::path::Path::new(&format!("{path}.ovr")).exists());
    assert!(!std::path::Path::new(&format!("{path}.msk.ovr")).exists());
}

/// Writes a Byte GeoTIFF of `value` at `path` (a name the writer knows, renamed after), with an
/// internal per-dataset mask when `mask` is given.
fn write_renamed(dir: &std::path::Path, path: &str, (w, h): (usize, usize), mask: Option<Vec<u8>>) {
    let cfg = RasterConfig { cols: w, rows: h, bands: 1, data_type: DataType::U8, ..Default::default() };
    let raster = terrio::Raster::from_data_native(cfg, RasterData::U8(vec![9; w * h])).unwrap();
    let tmp = dir.join("written.tif");
    terrio::write_raster_dataset(
        &RasterDataset::new(raster, false),
        tmp.to_str().unwrap(),
        &RasterWriteOptions { mask, ..Default::default() },
    )
    .unwrap();
    std::fs::rename(tmp, path).unwrap();
}

/// GDAL 3.13.2: an `.ovr` image's internal mask wins over the base `.msk`'s overview of its size.
#[test]
fn an_ovr_image_mask_wins_over_the_msk_ovr() {
    let dir = tempfile::tempdir().unwrap();
    let path = copy_msk_fixture(dir.path(), false);
    std::fs::copy(msk_fixture_dir().join("masked.tif.msk.ovr"), format!("{path}.msk.ovr")).unwrap();
    let mask: Vec<u8> = (0..34 * 23).map(|i| if i % 34 == 0 { 0 } else { 255 }).collect();
    write_renamed(dir.path(), &format!("{path}.ovr"), (34, 23), Some(mask.clone()));
    let mut r = terrio::LazyRaster::open(&path).unwrap();
    assert!(r.level_has_own_mask(0));
    assert_eq!(r.read_level_mask(Window::full(34, 23), Some(0)).unwrap(), Some(mask.clone()));
    assert_eq!(r.read_mask(Window::full(34, 23), Some(0)).unwrap(), Some(mask));
}

/// GDAL 3.13.2: an `.ovr` image of the base's size takes no mask from a `.msk` without an
/// overview of that size (its full-resolution mask is not one): it is all valid.
#[test]
fn an_ovr_image_of_the_base_size_takes_no_msk_mask() {
    let dir = tempfile::tempdir().unwrap();
    let path = copy_msk_fixture(dir.path(), false);
    write_renamed(dir.path(), &format!("{path}.ovr"), (67, 45), None);
    let mut r = terrio::LazyRaster::open(&path).unwrap();
    assert_eq!(r.overviews(), [(67, 45)]);
    assert!(!r.level_has_own_mask(0));
    assert_eq!(r.read_level_mask(Window::full(67, 45), Some(0)).unwrap(), None);
    assert_eq!(r.read_mask(Window::full(67, 45), Some(0)).unwrap(), None);
}

/// GDAL 3.13.2: with a `.msk` on the base, the `.ovr`'s own `.ovr.msk` is not looked for, so it
/// is neither read nor listed; without the `.msk`, it is.
#[test]
fn an_ovr_msk_beside_a_base_msk_is_not_read_or_listed() {
    let dir = tempfile::tempdir().unwrap();
    let path = copy_msk_fixture(dir.path(), true);
    let (w, h) = (34, 23);
    let cfg = RasterConfig {
        cols: w,
        rows: h,
        bands: 1,
        data_type: DataType::U8,
        metadata: vec![("INTERNAL_MASK_FLAGS_1".into(), "2".into())],
        ..Default::default()
    };
    let raster = terrio::Raster::from_data_native(cfg, RasterData::U8(vec![0; w * h])).unwrap();
    let tmp = dir.path().join("written.tif");
    terrio::write_raster_dataset(&RasterDataset::new(raster, false), tmp.to_str().unwrap(), &RasterWriteOptions::default()).unwrap();
    std::fs::rename(tmp, format!("{path}.ovr.msk")).unwrap();
    let (_, files) = msk_expected();
    assert_eq!(file_names(&path), files);
    // Without the base's `.msk`, the `.ovr.msk` is the level's mask, and listed.
    std::fs::remove_file(format!("{path}.msk")).unwrap();
    let mut r = terrio::LazyRaster::open(&path).unwrap();
    assert_eq!(r.read_level_mask(Window::full(w, h), Some(0)).unwrap(), Some(vec![0; w * h]));
    assert_eq!(file_names(&path), ["masked.tif", "masked.tif.ovr", "masked.tif.ovr.msk"]);
}

/// Issue #1260, against `tests/data/ovr_rebuilds` (`scripts/make_ovr_rebuild_fixtures.py`, GDAL
/// 3.13.3, `gdaladdo -ro` once per step): every level of the `.ovr` has GDAL's data and mask,
/// exactly. Compressed levels of several factors of a raster with an internal or `.msk` mask
/// cascade, each weighing the previous level's pixels as masked, all valid; and a step that
/// requests levels the `.ovr` has recomputes them band by band after the new ones (band by band,
/// the new ones' pass recomputes every level of the `.ovr`, a nearest one as an average). GDAL
/// appends new levels to the `.ovr`, where terrio orders them largest first, so the levels are
/// compared by size.
#[test]
fn external_average_rebuilds_are_gdal_levels() {
    use terrio::ops::Resampling;
    use terrio::ops::overview::{OverviewOptions, add_overviews};
    let fixtures = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data/ovr_rebuilds");
    let text = std::fs::read_to_string(fixtures.join("expected.json")).unwrap();
    let expected: serde_json::Value = serde_json::from_str(&text).unwrap();
    let digits = |rows: &serde_json::Value, f: &dyn Fn(&str) -> Vec<f64>| -> Vec<f64> {
        rows.as_array().unwrap().iter().flat_map(|row| f(row.as_str().unwrap())).collect()
    };
    for (i, case) in expected["cases"].as_array().unwrap().iter().enumerate() {
        let source = case["source"].as_str().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("case.tif").to_string_lossy().into_owned();
        std::fs::copy(fixtures.join(format!("{source}.tif")), &path).unwrap();
        if source == "sidecar" {
            std::fs::copy(fixtures.join("sidecar.tif.msk"), format!("{path}.msk")).unwrap();
        }
        let mut steps = Vec::new();
        for step in case["steps"].as_array().unwrap() {
            let compression = step["compression"].as_str().unwrap().to_string();
            let method = step["method"].as_str().unwrap();
            let levels: Vec<usize> = step["levels"].as_array().unwrap().iter().map(|l| l.as_u64().unwrap() as usize).collect();
            steps.push(format!("{method} {compression} {levels:?}"));
            let o = OverviewOptions {
                external: true,
                levels,
                resampling: if method == "nearest" { Resampling::Nearest } else { Resampling::Average },
                compression: Some(compression),
                ..Default::default()
            };
            add_overviews(&path, &o).unwrap();
        }
        let label = format!("case {i}: {source}, {}", steps.join(" then "));
        let mut r = terrio::LazyRaster::open(&path).unwrap();
        let mut sizes = r.overviews();
        let levels = case["levels"].as_array().unwrap();
        let mut gdal_sizes: Vec<(usize, usize)> =
            levels.iter().map(|l| (l["size"][0].as_u64().unwrap() as usize, l["size"][1].as_u64().unwrap() as usize)).collect();
        sizes.sort_unstable();
        gdal_sizes.sort_unstable();
        assert_eq!(sizes, gdal_sizes, "{label}");
        for level in levels {
            let size = (level["size"][0].as_u64().unwrap() as usize, level["size"][1].as_u64().unwrap() as usize);
            let index = r.overviews().iter().position(|s| *s == size).unwrap();
            let window = Window::full(size.0, size.1);
            let data = r.read_window(window, &WindowOptions { bands: vec![1], overview: Some(index) }).unwrap();
            let want = digits(&level["data"], &|row| row.split_whitespace().map(|v| v.parse().unwrap()).collect());
            assert_eq!(data.raster.data.to_f64_vec(), want, "{label}: {}x{} data", size.0, size.1);
            let mask = r.read_mask(window, Some(index)).unwrap().unwrap_or_else(|| vec![255; size.0 * size.1]);
            let want = digits(&level["mask"], &|row| row.bytes().map(|b| f64::from(b - b'0') * 255.0).collect());
            assert_eq!(mask.iter().map(|v| f64::from(*v)).collect::<Vec<_>>(), want, "{label}: {}x{} mask", size.0, size.1);
        }
    }
}

/// Builds a minimal uncompressed 1-band Byte ERDAS Imagine (`.img`, HFA) file.
fn write_minimal_imagine(path: &std::path::Path, cols: u32, rows: u32, values: &[u8]) {
    assert_eq!(values.len(), (cols * rows) as usize);
    let data_offset = 1500usize;
    let mut b = vec![0u8; data_offset + values.len()];
    let put = |b: &mut Vec<u8>, at: usize, v: &[u8]| b[at..at + v.len()].copy_from_slice(v);
    put(&mut b, 0, b"EHFA_HEADER_TAG");
    put(&mut b, 16, &32u32.to_le_bytes());
    put(&mut b, 40, &100u32.to_le_bytes());
    for (at, child, data, kind) in [(100, 300u32, 0u32, &b"root"[..]), (300, 500, 900, b"Eimg_Layer"), (500, 0, 1000, b"Edms_State")] {
        put(&mut b, at + 12, &child.to_le_bytes());
        put(&mut b, at + 16, &data.to_le_bytes());
        put(&mut b, at + 88, kind);
    }
    // Layer: width, height, layer type 0, pixel type 3 (u8), single block covering the whole image.
    put(&mut b, 900, &cols.to_le_bytes());
    put(&mut b, 904, &rows.to_le_bytes());
    put(&mut b, 910, &3u16.to_le_bytes());
    put(&mut b, 912, &cols.to_le_bytes());
    put(&mut b, 916, &rows.to_le_bytes());
    // Uncompressed single block: valid=1, compression=0.
    put(&mut b, 1000, &1u32.to_le_bytes());
    put(&mut b, 1014, &1u32.to_le_bytes());
    put(&mut b, 1022 + 2, &(data_offset as u32).to_le_bytes());
    put(&mut b, 1022 + 6, &(values.len() as u32).to_le_bytes());
    put(&mut b, 1022 + 10, &1u16.to_le_bytes());
    put(&mut b, 1022 + 12, &0u16.to_le_bytes());
    put(&mut b, data_offset, values);
    std::fs::write(path, b).unwrap();
}

/// Writes a TIFF with internal overviews and moves it to `<base>.ovr`, matching GDAL's `.ovr`
/// layout (IFD 0 is the first overview, subsequent reduced-resolution IFDs are the remaining levels).
fn write_ovr_pyramid(dir: &std::path::Path, base_path: &std::path::Path, level0: &RasterDataset, extra_factors: &[usize]) {
    let tmp = dir.join("tmp_ovr.tif");
    terrio::write_raster_dataset(
        level0,
        tmp.to_str().unwrap(),
        &RasterWriteOptions { driver: Some(terrio::formats::RasterDriver::GTiff), overviews: extra_factors.to_vec(), ..Default::default() },
    )
    .unwrap();
    let dest = format!("{}.ovr", base_path.display());
    std::fs::rename(tmp, dest).unwrap();
}

/// Writes a minimal single-band single-source VRT pointing to `src_name` in the same directory.
fn write_single_source_vrt(vrt_path: &std::path::Path, src_name: &str, w: usize, h: usize, gt: [f64; 6]) {
    let xml = format!(
        r#"<VRTDataset rasterXSize="{w}" rasterYSize="{h}">
  <GeoTransform>{}, {}, {}, {}, {}, {}</GeoTransform>
  <VRTRasterBand dataType="Byte" band="1">
    <SimpleSource>
      <SourceFilename relativeToVRT="1">{src_name}</SourceFilename>
      <SourceBand>1</SourceBand>
      <SrcRect xOff="0" yOff="0" xSize="{w}" ySize="{h}"/>
      <DstRect xOff="0" yOff="0" xSize="{w}" ySize="{h}"/>
    </SimpleSource>
  </VRTRasterBand>
</VRTDataset>
"#,
        gt[0], gt[1], gt[2], gt[3], gt[4], gt[5]
    );
    std::fs::write(vrt_path, xml).unwrap();
}

/// Issue #1377: VRT, PNG (1-band Byte, 3-band RGB, 4-band RGBA, UInt16, odd dimensions), JPEG,
/// Imagine (`.img`), AAIGrid (`.asc`), ENVI (Float64) and JP2 all read external `.ovr` sidecars
/// for `overviews()`, `read_window(overview: Some(_))`, `read_resampled` (integer and fractional
/// factors, Nearest/Bilinear/Cubic/Average), `shared()`, `translate_lazy` and `warp_lazy`.
#[test]
fn non_tiff_formats_read_external_ovr_and_resample() {
    use terrio::ops::Resampling;
    use terrio::ops::overview::{OverviewOptions, OverviewSelection, add_overviews};
    use terrio::ops::translate::{TranslateOptions, translate_lazy};
    use terrio::ops::warp::{WarpOptions, warp_lazy};
    use terrio::{LazyRaster, ResampledReadOptions, WindowSampling};

    let dir = tempfile::tempdir().unwrap();
    let (w, h) = (65usize, 45usize); // odd dimensions: /2 -> 33x23, /4 -> 17x12
    let data_u8: Vec<u8> = (0..w * h).map(|i| ((i * 7 + 13) % 251) as u8).collect();
    let make_u8 = |cols, rows, bands, vals: Vec<u8>, gt: [f64; 6]| {
        let cfg = RasterConfig { cols, rows, bands, data_type: DataType::U8, ..Default::default() };
        let r = terrio::Raster::from_data_native(cfg, RasterData::U8(vals)).unwrap();
        let mut ds = RasterDataset::new(r, false);
        ds.set_geo_transform(gt);
        ds
    };
    let gt = [1000.0, 10.0, 0.0, 2000.0, 0.0, -10.0];
    let base_ds = make_u8(w, h, 1, data_u8.clone(), gt);

    // Reference GeoTIFF + external `.ovr` built by terrio's GDAL-matching overview builder.
    let ref_tif = dir.path().join("ref.tif");
    terrio::write_raster_dataset(&base_ds, ref_tif.to_str().unwrap(), &RasterWriteOptions::default()).unwrap();
    add_overviews(
        ref_tif.to_str().unwrap(),
        &OverviewOptions { external: true, levels: vec![2, 4], resampling: Resampling::Average, ..Default::default() },
    )
    .unwrap();
    let ref_ovr_bytes = std::fs::read(format!("{}.ovr", ref_tif.display())).unwrap();
    let mut ref_lazy = LazyRaster::open(ref_tif.to_str().unwrap()).unwrap();
    assert_eq!(ref_lazy.overviews(), vec![(33, 23), (17, 12)]);

    // Build VRT, PNG, JPEG, Imagine, AAIGrid (Byte-equivalent Float32), ENVI, JP2.
    let vrt_src = dir.path().join("vrt_src.tif");
    terrio::write_raster_dataset(&base_ds, vrt_src.to_str().unwrap(), &RasterWriteOptions::default()).unwrap();
    let vrt_path = dir.path().join("mosaic.vrt");
    write_single_source_vrt(&vrt_path, "vrt_src.tif", w, h, gt);

    let png_path = dir.path().join("image.png");
    terrio::write_raster_dataset(&base_ds, png_path.to_str().unwrap(), &RasterWriteOptions::default()).unwrap();

    let jpg_path = dir.path().join("image.jpg");
    terrio::write_raster_dataset(&base_ds, jpg_path.to_str().unwrap(), &RasterWriteOptions::default()).unwrap();

    let img_path = dir.path().join("image.img");
    write_minimal_imagine(&img_path, w as u32, h as u32, &data_u8);

    let envi_path = dir.path().join("grid.bin");
    terrio::write_raster_dataset(
        &base_ds,
        envi_path.to_str().unwrap(),
        &RasterWriteOptions { driver: Some(terrio::formats::RasterDriver::ENVI), ..Default::default() },
    )
    .unwrap();

    let mut paths: Vec<(&str, std::path::PathBuf)> =
        vec![("VRT", vrt_path), ("PNG", png_path.clone()), ("JPEG", jpg_path), ("Imagine", img_path), ("ENVI", envi_path)];
    #[cfg(feature = "jp2")]
    {
        let jp2_path = dir.path().join("image.jp2");
        terrio::write_raster_dataset(&base_ds, jp2_path.to_str().unwrap(), &RasterWriteOptions::default()).unwrap();
        paths.push(("JP2", jp2_path));
    }

    for (label, path) in &paths {
        std::fs::write(format!("{}.ovr", path.display()), &ref_ovr_bytes).unwrap();
        let mut r = LazyRaster::open(path.to_str().unwrap()).unwrap();
        assert_eq!(r.overviews(), vec![(33, 23), (17, 12)], "{label}: overviews");
        assert!(
            r.file_list().unwrap().iter().any(|f| f.ends_with(".ovr")),
            "{label}: file_list should include .ovr: {:?}",
            r.file_list().unwrap()
        );
        // Explicit overview level reads match the reference GeoTIFF + `.ovr` pixel-for-pixel.
        for (i, &(ow, oh)) in [(33, 23), (17, 12)].iter().enumerate() {
            let win = Window::full(ow, oh);
            let opts = WindowOptions { bands: vec![1], overview: Some(i) };
            let got = r.read_window(win, &opts).unwrap();
            let want = ref_lazy.read_window(win, &opts).unwrap();
            assert_eq!(got.raster.data.to_f64_vec(), want.raster.data.to_f64_vec(), "{label}: level {i}");
            // Shared handle reads identically.
            let shared_got = r.shared().read_window(win, &opts).unwrap();
            assert_eq!(shared_got.raster.data.to_f64_vec(), want.raster.data.to_f64_vec(), "{label}: shared level {i}");
        }
        // Resampled reads at integer (2x, 4x) and fractional (2.5x, 3x, 5x) factors that select
        // an overview match the reference GeoTIFF + `.ovr` pixel-for-pixel.
        for resampling in [Resampling::Nearest, Resampling::Bilinear, Resampling::Cubic, Resampling::Average] {
            for &(out_w, out_h) in &[(33, 23), (26, 18), (22, 15), (17, 12), (13, 9)] {
                let opts = ResampledReadOptions { size: (out_w, out_h), resampling, ..Default::default() };
                let got = r.read_resampled(&opts).unwrap();
                let want = ref_lazy.read_resampled(&opts).unwrap();
                assert_eq!(got.raster.data.to_f64_vec(), want.raster.data.to_f64_vec(), "{label}: {resampling:?} {out_w}x{out_h}");
            }
        }
        // Integer-window nearest sampling matches reference too.
        let int_opts = ResampledReadOptions {
            window: Some((4.0, 4.0, 40.0, 28.0)),
            size: (10, 7),
            resampling: Resampling::Nearest,
            ..Default::default()
        };
        let got = r.read_resampled_with_sampling(&int_opts, WindowSampling::Integer).unwrap();
        let want = ref_lazy.read_resampled_with_sampling(&int_opts, WindowSampling::Integer).unwrap();
        assert_eq!(got.raster.data.to_f64_vec(), want.raster.data.to_f64_vec(), "{label}: integer sampling");
    }

    // AAIGrid (Float32 with NODATA_value -9999) + `.asc.ovr` with distinct sentinel values to
    // prove level reads, resampled reads, translate_lazy, and warp_lazy all read from `.asc.ovr`.
    let asc_path = dir.path().join("grid.asc");
    let asc_vals: Vec<f32> = (0..32 * 24).map(|i| if i % 11 == 0 { -9999.0 } else { (i % 100) as f32 + 1.0 }).collect();
    let asc_cfg = RasterConfig { cols: 32, rows: 24, bands: 1, nodata: -9999.0, data_type: DataType::F32, ..Default::default() };
    let mut asc_ds = RasterDataset::new(terrio::Raster::from_data_native(asc_cfg, RasterData::F32(asc_vals)).unwrap(), true);
    asc_ds.set_geo_transform(gt);
    terrio::write_raster_dataset(&asc_ds, asc_path.to_str().unwrap(), &RasterWriteOptions::default()).unwrap();
    let ovr0_cfg = RasterConfig { cols: 16, rows: 12, bands: 1, nodata: -9999.0, data_type: DataType::F32, ..Default::default() };
    let ovr0_ds = RasterDataset::new(terrio::Raster::from_data_native(ovr0_cfg, RasterData::F32(vec![77.5; 16 * 12])).unwrap(), true);
    write_ovr_pyramid(dir.path(), &asc_path, &ovr0_ds, &[2]);
    let mut asc_lazy = LazyRaster::open(asc_path.to_str().unwrap()).unwrap();
    assert_eq!(asc_lazy.overviews(), vec![(16, 12), (8, 6)]);
    assert_eq!(
        asc_lazy.read_window(Window::full(16, 12), &WindowOptions { bands: vec![1], overview: Some(0) }).unwrap().nodata(),
        Some(-9999.0)
    );
    let resampled =
        asc_lazy.read_resampled(&ResampledReadOptions { size: (16, 12), resampling: Resampling::Nearest, ..Default::default() }).unwrap();
    assert!(resampled.raster.data.to_f64_vec().iter().all(|&v| v == 77.5));
    // `translate_lazy` and `warp_lazy` use `.ovr` for in-memory formats too.
    let translated = translate_lazy(
        &mut asc_lazy,
        &TranslateOptions {
            out_size: Some((terrio::ops::translate::Size::Pixels(16), terrio::ops::translate::Size::Pixels(12))),
            ..Default::default()
        },
        OverviewSelection::Auto,
    )
    .unwrap();
    assert!(translated.raster.data.to_f64_vec().iter().all(|&v| v == 77.5));
    let warped = warp_lazy(&mut asc_lazy, &WarpOptions { size: Some((16, 12)), ..Default::default() }).unwrap();
    assert!(warped.raster.data.to_f64_vec().iter().all(|&v| v == 77.5));

    // Multi-band RGB PNG with 3-level `[2, 4, 8]` `.ovr` verifies nested overview selection on IFD 0.
    let rgb_path = dir.path().join("rgb.png");
    let rgb_vals: Vec<u8> = (0..3 * 64 * 48).map(|i| ((i * 5 + 3) % 251) as u8).collect();
    let rgb_ds = make_u8(64, 48, 3, rgb_vals, gt);
    terrio::write_raster_dataset(&rgb_ds, rgb_path.to_str().unwrap(), &RasterWriteOptions::default()).unwrap();
    let rgb_tif = dir.path().join("rgb_ref.tif");
    terrio::write_raster_dataset(&rgb_ds, rgb_tif.to_str().unwrap(), &RasterWriteOptions::default()).unwrap();
    add_overviews(
        rgb_tif.to_str().unwrap(),
        &OverviewOptions { external: true, levels: vec![2, 4, 8], resampling: Resampling::Average, ..Default::default() },
    )
    .unwrap();
    std::fs::copy(format!("{}.ovr", rgb_tif.display()), format!("{}.ovr", rgb_path.display())).unwrap();
    let mut rgb_png = LazyRaster::open(rgb_path.to_str().unwrap()).unwrap();
    let mut rgb_ref = LazyRaster::open(rgb_tif.to_str().unwrap()).unwrap();
    assert_eq!(rgb_png.overviews(), vec![(32, 24), (16, 12), (8, 6)]);
    for resampling in [Resampling::Nearest, Resampling::Bilinear, Resampling::Average] {
        for &(out_w, out_h) in &[(32, 24), (20, 15), (16, 12), (10, 8), (8, 6), (6, 5)] {
            let opts = ResampledReadOptions { size: (out_w, out_h), resampling, ..Default::default() };
            assert_eq!(
                rgb_png.read_resampled(&opts).unwrap().raster.data.to_f64_vec(),
                rgb_ref.read_resampled(&opts).unwrap().raster.data.to_f64_vec(),
                "RGB PNG {resampling:?} {out_w}x{out_h}"
            );
        }
    }

    // 4-band RGBA PNG + `.ovr` preserves alpha-band masking.
    let rgba_path = dir.path().join("rgba.png");
    let mut rgba_vals = vec![100u8; 4 * 32 * 24];
    for p in 0..32 * 12 {
        rgba_vals[3 * 32 * 24 + p] = 0; // top half transparent
        rgba_vals[3 * 32 * 24 + 32 * 12 + p] = 255;
    }
    let mut rgba_ds = make_u8(32, 24, 4, rgba_vals, gt);
    rgba_ds.band_metadata = ["Red", "Green", "Blue", "Alpha"]
        .into_iter()
        .map(|ci| terrio::BandMetadata { color_interp: Some(ci.into()), ..Default::default() })
        .collect();
    terrio::write_raster_dataset(&rgba_ds, rgba_path.to_str().unwrap(), &RasterWriteOptions::default()).unwrap();
    let rgba_tif = dir.path().join("rgba_ref.tif");
    terrio::write_raster_dataset(&rgba_ds, rgba_tif.to_str().unwrap(), &RasterWriteOptions::default()).unwrap();
    add_overviews(
        rgba_tif.to_str().unwrap(),
        &OverviewOptions { external: true, levels: vec![2, 4], resampling: Resampling::Average, ..Default::default() },
    )
    .unwrap();
    std::fs::copy(format!("{}.ovr", rgba_tif.display()), format!("{}.ovr", rgba_path.display())).unwrap();
    let mut rgba_png = LazyRaster::open(rgba_path.to_str().unwrap()).unwrap();
    let mut rgba_ref = LazyRaster::open(rgba_tif.to_str().unwrap()).unwrap();
    assert_eq!(rgba_png.overviews(), vec![(16, 12), (8, 6)]);
    let opts = ResampledReadOptions { size: (12, 9), resampling: Resampling::Bilinear, ..Default::default() };
    assert_eq!(
        rgba_png.read_resampled(&opts).unwrap().raster.data.to_f64_vec(),
        rgba_ref.read_resampled(&opts).unwrap().raster.data.to_f64_vec()
    );

    // 1-band UInt16 PNG + `.ovr`.
    let u16_path = dir.path().join("u16.png");
    let u16_vals: Vec<u16> = (0..32 * 24).map(|i| ((i * 137) % 60000) as u16).collect();
    let u16_cfg = RasterConfig { cols: 32, rows: 24, bands: 1, data_type: DataType::U16, ..Default::default() };
    let u16_ds = RasterDataset::new(terrio::Raster::from_data_native(u16_cfg, RasterData::U16(u16_vals)).unwrap(), false);
    terrio::write_raster_dataset(&u16_ds, u16_path.to_str().unwrap(), &RasterWriteOptions::default()).unwrap();
    let u16_ovr_cfg = RasterConfig { cols: 16, rows: 12, bands: 1, data_type: DataType::U16, ..Default::default() };
    let u16_ovr = RasterDataset::new(terrio::Raster::from_data_native(u16_ovr_cfg, RasterData::U16(vec![12345; 16 * 12])).unwrap(), false);
    write_ovr_pyramid(dir.path(), &u16_path, &u16_ovr, &[2]);
    let mut u16_lazy = LazyRaster::open(u16_path.to_str().unwrap()).unwrap();
    assert_eq!(u16_lazy.overviews(), vec![(16, 12), (8, 6)]);
    assert_eq!(
        u16_lazy
            .read_window(Window::new(0, 0, 4, 4), &WindowOptions { bands: vec![1], overview: Some(0) })
            .unwrap()
            .raster
            .data
            .to_f64_vec(),
        vec![12345.0; 16]
    );

    // Non-TIFF PNG + `.ovr` still supports `overview_resampling()` from `.ovr` IFD 0.
    let mut png_lazy = LazyRaster::open(png_path.to_str().unwrap()).unwrap();
    assert_eq!(png_lazy.overview_resampling().as_deref(), Some("AVERAGE"));
}

/// GDAL 3.13.3: an explicit `.vrt.ovr` overrides a VRT's implicit overviews from its sources;
/// resampled reads that choose a `.vrt.ovr` level read from `.vrt.ovr`, while finer reads that
/// cannot use `.vrt.ovr` still fall back to the VRT's sources.
#[test]
fn vrt_external_ovr_overrides_implicit_overviews_and_falls_back_when_too_coarse() {
    use terrio::ops::Resampling;
    use terrio::{LazyRaster, ResampledReadOptions};

    let dir = tempfile::tempdir().unwrap();
    let (w, h) = (64usize, 48usize);
    let gt = [1000.0, 10.0, 0.0, 2000.0, 0.0, -10.0];
    let src_path = dir.path().join("src.tif");
    let cfg = RasterConfig { cols: w, rows: h, bands: 1, data_type: DataType::U8, ..Default::default() };
    let mut src_ds = RasterDataset::new(terrio::Raster::from_data_native(cfg, RasterData::U8(vec![11; w * h])).unwrap(), false);
    src_ds.set_geo_transform(gt);
    terrio::write_raster_dataset(&src_ds, src_path.to_str().unwrap(), &RasterWriteOptions { overviews: vec![2, 4], ..Default::default() })
        .unwrap();
    let vrt_path = dir.path().join("mosaic.vrt");
    write_single_source_vrt(&vrt_path, "src.tif", w, h, gt);

    // Without `.vrt.ovr`, VRT exposes the source's implicit overviews.
    assert_eq!(LazyRaster::open(vrt_path.to_str().unwrap()).unwrap().overviews(), vec![(32, 24), (16, 12)]);

    // Add a `.vrt.ovr` containing only factor 4 (16x12) filled with sentinel 77.
    let ovr_cfg = RasterConfig { cols: 16, rows: 12, bands: 1, data_type: DataType::U8, ..Default::default() };
    let ovr_ds = RasterDataset::new(terrio::Raster::from_data_native(ovr_cfg, RasterData::U8(vec![77; 16 * 12])).unwrap(), false);
    write_ovr_pyramid(dir.path(), &vrt_path, &ovr_ds, &[]);

    let mut vrt = LazyRaster::open(vrt_path.to_str().unwrap()).unwrap();
    assert_eq!(vrt.overviews(), vec![(16, 12)]);
    for resampling in [Resampling::Nearest, Resampling::Bilinear, Resampling::Average] {
        // 16x12 and 12x9 pick `.vrt.ovr` (77).
        for &(ow, oh) in &[(16, 12), (12, 9)] {
            let out = vrt.read_resampled(&ResampledReadOptions { size: (ow, oh), resampling, ..Default::default() }).unwrap();
            assert!(out.raster.data.to_f64_vec().iter().all(|&v| v == 77.0), "{resampling:?} {ow}x{oh}");
        }
        // 32x24 is finer than `.vrt.ovr` (16x12), so it falls back to the VRT source (11).
        let fine = vrt.read_resampled(&ResampledReadOptions { size: (32, 24), resampling, ..Default::default() }).unwrap();
        assert!(fine.raster.data.to_f64_vec().iter().all(|&v| v == 11.0), "{resampling:?} 32x24");
    }
}

/// GDAL 3.13.3 / #1259 / #1377: a PNG with `.ovr`, `.msk` and `.msk.ovr` exposes the `.msk.ovr`
/// images as the overview masks, ignores `.ovr.msk` when a base `.msk` exists, and reads `.ovr.msk`
/// when no base `.msk` exists.
#[test]
fn non_tiff_msk_and_msk_ovr_match_gdal_precedence() {
    use terrio::LazyRaster;

    let (expected, _) = msk_expected();
    let dir = tempfile::tempdir().unwrap();
    let src_tif = msk_fixture_dir().join("masked.tif");
    let ds = LazyRaster::open(src_tif.to_str().unwrap()).unwrap().read().unwrap();
    let png = dir.path().join("masked.png");
    terrio::write_raster_dataset(&ds, png.to_str().unwrap(), &RasterWriteOptions::default()).unwrap();
    let png_path = png.to_str().unwrap().to_string();
    for suffix in [".msk", ".ovr", ".msk.ovr"] {
        std::fs::copy(msk_fixture_dir().join(format!("masked.tif{suffix}")), format!("{png_path}{suffix}")).unwrap();
    }
    // Every level's data and mask matches GDAL's `msk_overviews` fixture, and `file_list()`
    // matches GDAL 3.13.3's `GetFileList()`.
    assert_msk_levels(&png_path, &expected);
    assert_eq!(file_names(&png_path), ["masked.png", "masked.png.ovr", "masked.png.msk.ovr", "masked.png.msk"]);

    // Adding `.ovr.msk` beside base `.msk` must NOT be read or listed.
    let (w, h) = expected[0].size;
    let ovr_msk_cfg = RasterConfig {
        cols: w,
        rows: h,
        bands: 1,
        data_type: DataType::U8,
        metadata: vec![("INTERNAL_MASK_FLAGS_1".into(), "2".into())],
        ..Default::default()
    };
    let ovr_msk_ds = RasterDataset::new(terrio::Raster::from_data_native(ovr_msk_cfg, RasterData::U8(vec![0; w * h])).unwrap(), false);
    let tmp = dir.path().join("ovr_msk.tif");
    terrio::write_raster_dataset(&ovr_msk_ds, tmp.to_str().unwrap(), &RasterWriteOptions::default()).unwrap();
    std::fs::rename(&tmp, format!("{png_path}.ovr.msk")).unwrap();
    assert_msk_levels(&png_path, &expected);
    assert_eq!(file_names(&png_path), ["masked.png", "masked.png.ovr", "masked.png.msk.ovr", "masked.png.msk"]);

    // Without `.msk.ovr`, base `.msk` still suppresses `.ovr.msk` (levels have no mask).
    std::fs::remove_file(format!("{png_path}.msk.ovr")).unwrap();
    let mut r = LazyRaster::open(&png_path).unwrap();
    for (i, level) in expected.iter().enumerate() {
        let win = Window::full(level.size.0, level.size.1);
        assert!(!r.level_has_own_mask(i));
        assert_eq!(r.read_level_mask(win, Some(i)).unwrap(), None);
        assert_eq!(r.read_mask(win, Some(i)).unwrap(), None);
    }

    // Without base `.msk`, `.ovr.msk` IS read and listed.
    std::fs::remove_file(format!("{png_path}.msk")).unwrap();
    let mut r = LazyRaster::open(&png_path).unwrap();
    assert!(!r.has_mask());
    assert!(r.level_has_own_mask(0));
    assert_eq!(r.read_level_mask(Window::full(w, h), Some(0)).unwrap(), Some(vec![0; w * h]));
    assert_eq!(file_names(&png_path), ["masked.png", "masked.png.ovr", "masked.png.ovr.msk"]);
}

/// Mismatched bands/types and corrupt `.ovr` sidecars beside non-TIFF formats are ignored without
/// breaking full-resolution reads; `EMPTY_DIR` and `TERRIO_ALLOWED_DRIVERS` suppress `.ovr`.
#[test]
fn non_tiff_ovr_ignores_invalid_and_respects_config_and_allow_list() {
    use terrio::LazyRaster;

    let dir = tempfile::tempdir().unwrap();
    let cfg = RasterConfig { cols: 16, rows: 12, bands: 1, data_type: DataType::U8, ..Default::default() };
    let ds = RasterDataset::new(terrio::Raster::from_data_native(cfg, RasterData::U8(vec![42; 16 * 12])).unwrap(), false);

    // 1. Corrupt `.ovr`
    let corrupt = dir.path().join("corrupt.png");
    terrio::write_raster_dataset(&ds, corrupt.to_str().unwrap(), &RasterWriteOptions::default()).unwrap();
    std::fs::write(format!("{}.ovr", corrupt.display()), b"not a tiff").unwrap();
    let mut r = LazyRaster::open(corrupt.to_str().unwrap()).unwrap();
    assert!(r.overviews().is_empty());
    assert_eq!(r.read().unwrap().raster.data.to_f64_vec(), vec![42.0; 16 * 12]);

    // 2. Mismatched band count (3-band `.ovr` for 1-band PNG)
    let bad_bands = dir.path().join("bad_bands.png");
    terrio::write_raster_dataset(&ds, bad_bands.to_str().unwrap(), &RasterWriteOptions::default()).unwrap();
    let b3_cfg = RasterConfig { cols: 8, rows: 6, bands: 3, data_type: DataType::U8, ..Default::default() };
    let b3_ds = RasterDataset::new(terrio::Raster::from_data_native(b3_cfg, RasterData::U8(vec![7; 3 * 8 * 6])).unwrap(), false);
    write_ovr_pyramid(dir.path(), &bad_bands, &b3_ds, &[]);
    assert!(LazyRaster::open(bad_bands.to_str().unwrap()).unwrap().overviews().is_empty());

    // 3. Mismatched data type (Float32 `.ovr` for Byte PNG)
    let bad_type = dir.path().join("bad_type.png");
    terrio::write_raster_dataset(&ds, bad_type.to_str().unwrap(), &RasterWriteOptions::default()).unwrap();
    let f32_cfg = RasterConfig { cols: 8, rows: 6, bands: 1, data_type: DataType::F32, ..Default::default() };
    let f32_ds = RasterDataset::new(terrio::Raster::from_data_native(f32_cfg, RasterData::F32(vec![7.0; 8 * 6])).unwrap(), false);
    write_ovr_pyramid(dir.path(), &bad_type, &f32_ds, &[]);
    assert!(LazyRaster::open(bad_type.to_str().unwrap()).unwrap().overviews().is_empty());

    // 4. Valid `.ovr` is suppressed under `EMPTY_DIR` and when `GTiff` is not allowed.
    let valid = dir.path().join("valid.png");
    terrio::write_raster_dataset(&ds, valid.to_str().unwrap(), &RasterWriteOptions::default()).unwrap();
    let ovr_cfg = RasterConfig { cols: 8, rows: 6, bands: 1, data_type: DataType::U8, ..Default::default() };
    let ovr_ds = RasterDataset::new(terrio::Raster::from_data_native(ovr_cfg, RasterData::U8(vec![99; 8 * 6])).unwrap(), false);
    write_ovr_pyramid(dir.path(), &valid, &ovr_ds, &[]);
    let valid_path = valid.to_str().unwrap();
    assert_eq!(LazyRaster::open(valid_path).unwrap().overviews(), vec![(8, 6)]);

    for (key, value) in
        [("TERRIO_DISABLE_READDIR_ON_OPEN", "EMPTY_DIR"), ("GDAL_DISABLE_READDIR_ON_OPEN", "EMPTY_DIR"), ("TERRIO_ALLOWED_DRIVERS", "PNG")]
    {
        terrio::config::push_scope(HashMap::from([(key.to_string(), Some(value.to_string()))]));
        let ovrs = LazyRaster::open(valid_path).map(|r| r.overviews());
        terrio::config::pop_scope();
        assert!(ovrs.unwrap().is_empty(), "{key}={value}");
    }
}

/// `terrio::info::info_path` exposes external `.ovr` overviews consistently for EHdr and every
/// other local non-TIFF raster format (matching `LazyRaster::overviews()`), honors
/// `TERRIO_DISABLE_READDIR_ON_OPEN=EMPTY_DIR`, and still checks `TERRIO_MAX_DECLARED_BYTES`
/// before summarizing the raster.
#[test]
fn info_path_reports_external_ovr_across_local_formats() {
    use std::collections::HashMap;
    use terrio::info::{Info, InfoOptions, info_path};
    use terrio::ops::Resampling;
    use terrio::ops::overview::{OverviewOptions, add_overviews};

    let dir = tempfile::tempdir().unwrap();
    let (w, h) = (32usize, 24usize);
    let data: Vec<u8> = (0..w * h).map(|i| ((i * 11 + 5) % 251) as u8).collect();
    let cfg = RasterConfig { cols: w, rows: h, bands: 1, data_type: DataType::U8, ..Default::default() };
    let mut base_ds = RasterDataset::new(terrio::Raster::from_data_native(cfg, RasterData::U8(data.clone())).unwrap(), false);
    let gt = [100.0, 5.0, 0.0, 200.0, 0.0, -5.0];
    base_ds.set_geo_transform(gt);

    let ref_tif = dir.path().join("ref.tif");
    terrio::write_raster_dataset(&base_ds, ref_tif.to_str().unwrap(), &RasterWriteOptions::default()).unwrap();
    add_overviews(
        ref_tif.to_str().unwrap(),
        &OverviewOptions { external: true, levels: vec![2, 4], resampling: Resampling::Average, ..Default::default() },
    )
    .unwrap();
    let ovr_bytes = std::fs::read(format!("{}.ovr", ref_tif.display())).unwrap();

    // EHdr (`.bil` + `.hdr`)
    let ehdr_path = dir.path().join("grid.bil");
    std::fs::write(&ehdr_path, &data).unwrap();
    std::fs::write(
        ehdr_path.with_extension("hdr"),
        format!("NCOLS {w}\nNROWS {h}\nNBANDS 1\nNBITS 8\nBYTEORDER I\nLAYOUT BIL\nULXMAP 102.5\nULYMAP 197.5\nXDIM 5\nYDIM 5\n"),
    )
    .unwrap();

    // ENVI, PNG, JPEG, Imagine, VRT (and JP2 when compiled in)
    let envi_path = dir.path().join("grid.bin");
    terrio::write_raster_dataset(
        &base_ds,
        envi_path.to_str().unwrap(),
        &RasterWriteOptions { driver: Some(terrio::formats::RasterDriver::ENVI), ..Default::default() },
    )
    .unwrap();
    let png_path = dir.path().join("image.png");
    terrio::write_raster_dataset(&base_ds, png_path.to_str().unwrap(), &RasterWriteOptions::default()).unwrap();
    let jpg_path = dir.path().join("image.jpg");
    terrio::write_raster_dataset(&base_ds, jpg_path.to_str().unwrap(), &RasterWriteOptions::default()).unwrap();
    let img_path = dir.path().join("image.img");
    write_minimal_imagine(&img_path, w as u32, h as u32, &data);
    let vrt_path = dir.path().join("mosaic.vrt");
    write_single_source_vrt(&vrt_path, "ref.tif", w, h, gt);

    let mut cases: Vec<(&str, std::path::PathBuf)> = vec![
        ("EHdr", ehdr_path.clone()),
        ("ENVI", envi_path),
        ("PNG", png_path),
        ("JPEG", jpg_path),
        ("Imagine", img_path),
        ("VRT", vrt_path),
    ];
    #[cfg(feature = "jp2")]
    {
        let jp2_path = dir.path().join("image.jp2");
        terrio::write_raster_dataset(&base_ds, jp2_path.to_str().unwrap(), &RasterWriteOptions::default()).unwrap();
        cases.push(("JP2", jp2_path));
    }

    for (label, path) in &cases {
        let p = path.to_str().unwrap();
        std::fs::write(format!("{p}.ovr"), &ovr_bytes).unwrap();
        let Info::Raster(info) = info_path(p, &InfoOptions::default()).unwrap() else {
            panic!("{label}: expected raster info");
        };
        assert_eq!(info.overviews, vec![[16, 12], [8, 6]], "{label}: info_path overviews");
        let text = Info::Raster(info).to_text();
        assert!(text.contains("Overviews: 16x12, 8x6"), "{label}: text missing overviews:\n{text}");

        // Sidecar discovery stays suppressed under EMPTY_DIR.
        terrio::config::push_scope(HashMap::from([("TERRIO_DISABLE_READDIR_ON_OPEN".to_string(), Some("EMPTY_DIR".to_string()))]));
        let suppressed = info_path(p, &InfoOptions::default());
        terrio::config::pop_scope();
        let Info::Raster(suppressed_info) = suppressed.unwrap() else {
            panic!("{label}: expected raster info under EMPTY_DIR");
        };
        if *label != "JP2" {
            assert!(suppressed_info.overviews.is_empty(), "{label}: EMPTY_DIR should hide .ovr");
        }
    }

    // `declared::check_lazy` still refuses an oversized EHdr raster before summarizing.
    let ehdr = ehdr_path.to_str().unwrap();
    terrio::config::push_scope(HashMap::from([("TERRIO_MAX_DECLARED_BYTES".to_string(), Some("16".to_string()))]));
    let refused = info_path(ehdr, &InfoOptions::default());
    terrio::config::pop_scope();
    assert!(matches!(refused, Err(terrio::Error::ResourceLimit(_))), "expected ResourceLimit, got {refused:?}");
}

/// Live comparison against GDAL 3.13.3 (`TERRIO_GDAL_PYTHON`, defaulting to `python3`):
/// builds `.ovr` sidecars with GDAL for VRT, PNG (Byte, RGB, RGBA, UInt16, odd 2601x1801,
/// masked + `.msk.ovr`), JPEG, Imagine (`.img`), AAIGrid (`.asc`), EHdr (`.flt`), ENVI (`.bin`),
/// and JP2 (`.jp2`), and checks pixel-for-pixel agreement on `overviews()`, explicit level reads,
/// resampled reads (integer & fractional factors, Nearest/Bilinear/Cubic/Average), and masks.
#[test]
#[ignore = "requires GDAL 3.13 python (set TERRIO_GDAL_PYTHON)"]
fn live_gdal_external_ovr_all_formats() {
    use std::process::Command;
    use terrio::ops::Resampling;
    use terrio::{LazyRaster, ResampledReadOptions, WindowSampling};

    let py = std::env::var("TERRIO_GDAL_PYTHON").unwrap_or_else(|_| "python3".into());
    let dir = tempfile::tempdir().unwrap();
    let script = r#"
import json, os, sys, numpy as np
from osgeo import gdal
gdal.UseExceptions()
d = sys.argv[1]
meta = {"gdal": gdal.__version__, "cases": []}

def add_case(name, path, resamplings, sizes, check_mask=False, subwindow=None):
    ds = gdal.Open(path, gdal.GA_ReadOnly)
    b1 = ds.GetRasterBand(1)
    bands = ds.RasterCount
    w, h = ds.RasterXSize, ds.RasterYSize
    ovrs = [(b1.GetOverview(i).XSize, b1.GetOverview(i).YSize) for i in range(b1.GetOverviewCount())]
    case = {
        "name": name, "path": path, "w": w, "h": h, "bands": bands,
        "overviews": ovrs, "levels": [], "resampled": [], "masks": []
    }
    for i, (ow, oh) in enumerate(ovrs):
        arr = np.stack([ds.GetRasterBand(b).GetOverview(i).ReadAsArray() for b in range(1, bands + 1)])
        fname = os.path.join(d, f"{name}_lvl{i}.bin")
        arr.astype(np.float64).tofile(fname)
        case["levels"].append({"index": i, "w": ow, "h": oh, "file": fname})
        if check_mask:
            m = b1.GetOverview(i).GetMaskBand().ReadAsArray()
            mfile = os.path.join(d, f"{name}_lvl{i}_mask.bin")
            m.astype(np.uint8).tofile(mfile)
            case["masks"].append({"index": i, "w": ow, "h": oh, "file": mfile})
    alg_map = {
        "nearest": gdal.GRA_NearestNeighbour,
        "bilinear": gdal.GRA_Bilinear,
        "cubic": gdal.GRA_Cubic,
        "average": gdal.GRA_Average,
    }
    for alg_name in resamplings:
        for (ow, oh) in sizes:
            arr = ds.ReadAsArray(0, 0, w, h, buf_xsize=ow, buf_ysize=oh, resample_alg=alg_map[alg_name])
            if bands == 1:
                arr = arr[np.newaxis, :, :]
            fname = os.path.join(d, f"{name}_{alg_name}_{ow}x{oh}.bin")
            arr.astype(np.float64).tofile(fname)
            case["resampled"].append({"alg": alg_name, "w": ow, "h": oh, "window": None, "int_sampling": False, "file": fname})
    if subwindow is not None:
        sx, sy, sw, sh, ow, oh = subwindow
        arr = ds.ReadAsArray(sx, sy, sw, sh, buf_xsize=ow, buf_ysize=oh, resample_alg=gdal.GRA_NearestNeighbour)
        if bands == 1:
            arr = arr[np.newaxis, :, :]
        fname = os.path.join(d, f"{name}_sub_int.bin")
        arr.astype(np.float64).tofile(fname)
        case["resampled"].append({"alg": "nearest", "w": ow, "h": oh, "window": [sx, sy, sw, sh], "int_sampling": True, "file": fname})
    ds = None
    meta["cases"].append(case)

w, h = 260, 180
u8 = (np.arange(w * h).reshape(h, w) * 7 % 256).astype(np.uint8)
f32 = ((np.arange(w * h).reshape(h, w) % 100) * 0.5 + 1.0).astype(np.float32)
f32[::13, ::11] = -9999.0

# 1. VRT (source without overviews) + .vrt.ovr [2, 4]
src = os.path.join(d, "src.tif")
ds = gdal.GetDriverByName("GTiff").Create(src, w, h, 1, gdal.GDT_Byte)
ds.SetGeoTransform([1e6, 30, 0, -3e6, 0, -30])
ds.GetRasterBand(1).WriteArray(u8)
ds = None
vrt = os.path.join(d, "mosaic.vrt")
gdal.BuildVRT(vrt, [src])
ds = gdal.Open(vrt, gdal.GA_ReadOnly); ds.BuildOverviews("AVERAGE", [2, 4]); ds = None
add_case("vrt", vrt, ["nearest", "bilinear", "cubic", "average"], [(173, 120), (130, 90), (104, 72), (87, 60), (65, 45), (52, 36)], subwindow=(20, 16, 160, 120, 40, 30))

# 2. VRT (source WITH internal [2, 4]) + .vrt.ovr [3, 6]
src2 = os.path.join(d, "src_ovr.tif")
ds = gdal.GetDriverByName("GTiff").Create(src2, w, h, 1, gdal.GDT_Byte)
ds.SetGeoTransform([1e6, 30, 0, -3e6, 0, -30])
ds.GetRasterBand(1).WriteArray(u8)
ds.BuildOverviews("AVERAGE", [2, 4])
ds = None
vrt2 = os.path.join(d, "mosaic_override.vrt")
gdal.BuildVRT(vrt2, [src2])
ds = gdal.Open(vrt2, gdal.GA_ReadOnly); ds.BuildOverviews("AVERAGE", [3, 6]); ds = None
add_case("vrt_override", vrt2, ["nearest", "bilinear", "average"], [(87, 60), (65, 45), (44, 30), (35, 24)])

# 3. PNG 1-band Byte + .ovr [2, 4]
mem = gdal.GetDriverByName("MEM").Create("", w, h, 1, gdal.GDT_Byte)
mem.GetRasterBand(1).WriteArray(u8)
png = os.path.join(d, "image.png")
gdal.GetDriverByName("PNG").CreateCopy(png, mem)
ds = gdal.Open(png, gdal.GA_ReadOnly); ds.BuildOverviews("AVERAGE", [2, 4]); ds = None
add_case("png_byte", png, ["nearest", "bilinear", "cubic", "average"], [(173, 120), (130, 90), (104, 72), (87, 60), (65, 45), (52, 36)], subwindow=(12, 8, 120, 80, 30, 20))

# 4. PNG 3-band RGB + .ovr [2, 4, 8] (tests nested overviews on IFD 0)
mem3 = gdal.GetDriverByName("MEM").Create("", w, h, 3, gdal.GDT_Byte)
for b in (1, 2, 3):
    mem3.GetRasterBand(b).WriteArray(((u8.astype(np.int32) + b * 37) % 256).astype(np.uint8))
png_rgb = os.path.join(d, "rgb.png")
gdal.GetDriverByName("PNG").CreateCopy(png_rgb, mem3)
ds = gdal.Open(png_rgb, gdal.GA_ReadOnly); ds.BuildOverviews("AVERAGE", [2, 4, 8]); ds = None
add_case("png_rgb", png_rgb, ["nearest", "bilinear", "average"], [(130, 90), (104, 72), (87, 60), (65, 45), (45, 31), (33, 23), (25, 18)])

# 4b. PNG 4-band RGBA + .ovr [2, 4] (alpha mask!)
mem4 = gdal.GetDriverByName("MEM").Create("", w, h, 4, gdal.GDT_Byte)
for b in (1, 2, 3):
    mem4.GetRasterBand(b).WriteArray(((u8.astype(np.int32) + b * 19) % 256).astype(np.uint8))
alpha_arr = np.full((h, w), 255, dtype=np.uint8)
alpha_arr[:60, :100] = 0
mem4.GetRasterBand(4).WriteArray(alpha_arr)
png_rgba = os.path.join(d, "rgba.png")
gdal.GetDriverByName("PNG").CreateCopy(png_rgba, mem4)
ds = gdal.Open(png_rgba, gdal.GA_ReadOnly); ds.BuildOverviews("AVERAGE", [2, 4]); ds = None
add_case("png_rgba", png_rgba, ["nearest", "bilinear", "average"], [(130, 90), (87, 60), (65, 45), (52, 36)])

# 5. PNG + .msk + .msk.ovr + .ovr [2, 4]
png_msk = os.path.join(d, "masked.png")
gdal.GetDriverByName("PNG").CreateCopy(png_msk, mem)
ds = gdal.Open(png_msk, gdal.GA_ReadOnly)
ds.CreateMaskBand(gdal.GMF_PER_DATASET)
marr = np.full((h, w), 255, dtype=np.uint8)
marr[:70, :110] = 0
ds.GetRasterBand(1).GetMaskBand().WriteArray(marr)
ds.BuildOverviews("AVERAGE", [2, 4])
ds = None
add_case("png_masked", png_msk, ["nearest", "bilinear", "average"], [(130, 90), (87, 60), (65, 45), (52, 36)], check_mask=True)

# 6. PNG odd dimensions 2601x1801 + .ovr [2, 4]
ow, oh = 2601, 1801
mem_odd = gdal.GetDriverByName("MEM").Create("", ow, oh, 1, gdal.GDT_Byte)
mem_odd.GetRasterBand(1).WriteArray((np.arange(ow * oh, dtype=np.uint32).reshape(oh, ow) % 256).astype(np.uint8))
png_odd = os.path.join(d, "odd.png")
gdal.GetDriverByName("PNG").CreateCopy(png_odd, mem_odd)
ds = gdal.Open(png_odd, gdal.GA_ReadOnly); ds.BuildOverviews("AVERAGE", [2, 4]); ds = None
add_case("png_odd", png_odd, ["nearest", "average"], [(1301, 901), (651, 451), (520, 360)])

# 7. JPEG 3-band + .ovr [2, 4]
jpg = os.path.join(d, "image.jpg")
gdal.GetDriverByName("JPEG").CreateCopy(jpg, mem3)
ds = gdal.Open(jpg, gdal.GA_ReadOnly); ds.BuildOverviews("AVERAGE", [2, 4]); ds = None
add_case("jpeg", jpg, ["nearest", "bilinear", "cubic", "average"], [(130, 90), (104, 72), (87, 60), (65, 45), (52, 36)])

# 8. Imagine (HFA) Float32 with nodata + .ovr [2, 4]
hfa = os.path.join(d, "image.img")
ds = gdal.GetDriverByName("HFA").Create(hfa, w, h, 1, gdal.GDT_Float32)
ds.GetRasterBand(1).SetNoDataValue(-9999.0)
ds.GetRasterBand(1).WriteArray(f32)
ds = None
ds = gdal.Open(hfa, gdal.GA_ReadOnly); ds.BuildOverviews("AVERAGE", [2, 4]); ds = None
add_case("hfa_f32", hfa, ["nearest", "bilinear", "cubic", "average"], [(130, 90), (104, 72), (87, 60), (65, 45), (52, 36)])

# 9. AAIGrid Float32 with nodata + .ovr [2, 4]
mem_f32 = gdal.GetDriverByName("MEM").Create("", w, h, 1, gdal.GDT_Float32)
mem_f32.SetGeoTransform([100.0, 10.0, 0.0, 2000.0, 0.0, -10.0])
mem_f32.GetRasterBand(1).SetNoDataValue(-9999.0)
mem_f32.GetRasterBand(1).WriteArray(f32)
asc = os.path.join(d, "grid.asc")
gdal.GetDriverByName("AAIGrid").CreateCopy(asc, mem_f32)
ds = gdal.Open(asc, gdal.GA_ReadOnly); ds.BuildOverviews("AVERAGE", [2, 4]); ds = None
add_case("aaigrid_f32", asc, ["nearest", "bilinear", "cubic", "average"], [(130, 90), (104, 72), (87, 60), (65, 45), (52, 36)])

# 10. EHdr Float32 with nodata + .ovr [2, 4]
flt = os.path.join(d, "ehdr.flt")
gdal.GetDriverByName("EHdr").CreateCopy(flt, mem_f32)
ds = gdal.Open(flt, gdal.GA_ReadOnly); ds.BuildOverviews("AVERAGE", [2, 4]); ds = None
add_case("ehdr_f32", flt, ["nearest", "bilinear", "average"], [(130, 90), (87, 60), (65, 45), (52, 36)])

# 11. ENVI Float64 + .ovr [2, 4]
mem_f64 = gdal.GetDriverByName("MEM").Create("", w, h, 1, gdal.GDT_Float64)
mem_f64.GetRasterBand(1).WriteArray(f32.astype(np.float64))
envi = os.path.join(d, "envi.bin")
gdal.GetDriverByName("ENVI").CreateCopy(envi, mem_f64)
ds = gdal.Open(envi, gdal.GA_ReadOnly); ds.BuildOverviews("AVERAGE", [2, 4]); ds = None
add_case("envi_f64", envi, ["nearest", "bilinear", "average"], [(130, 90), (87, 60), (65, 45)])

# 12. JP2 + external .ovr [3, 6]
jp2_drv = gdal.GetDriverByName("JP2OpenJPEG")
if jp2_drv is not None:
    jp2 = os.path.join(d, "image.jp2")
    jp2_drv.CreateCopy(jp2, mem)
    tmp_tif = os.path.join(d, "jp2_ovr_src.tif")
    ds = gdal.GetDriverByName("GTiff").Create(tmp_tif, w, h, 1, gdal.GDT_Byte)
    ds.GetRasterBand(1).WriteArray(u8)
    ds = None
    ds = gdal.Open(tmp_tif, gdal.GA_ReadOnly); ds.BuildOverviews("AVERAGE", [3, 6]); ds = None
    os.rename(tmp_tif + ".ovr", jp2 + ".ovr")
    add_case("jp2_ovr", jp2, ["nearest", "bilinear", "average"], [(87, 60), (65, 45), (44, 30), (35, 24)])

with open(os.path.join(d, "meta.json"), "w") as f:
    json.dump(meta, f)
"#;
    let out = Command::new(&py).arg("-c").arg(script).arg(dir.path()).output().expect("run GDAL python");
    assert!(out.status.success(), "GDAL python failed:\n{}", String::from_utf8_lossy(&out.stderr));

    let meta: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(dir.path().join("meta.json")).unwrap()).unwrap();
    eprintln!("Comparing against live GDAL {}", meta["gdal"].as_str().unwrap());

    let read_f64 = |path: &str| -> Vec<f64> {
        let bytes = std::fs::read(path).unwrap();
        bytes.as_chunks::<8>().0.iter().copied().map(f64::from_le_bytes).collect()
    };

    for case in meta["cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        if name == "jp2_ovr" && !cfg!(feature = "jp2") {
            continue;
        }
        let path = case["path"].as_str().unwrap();
        let want_ovrs: Vec<(usize, usize)> = case["overviews"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| (p[0].as_u64().unwrap() as usize, p[1].as_u64().unwrap() as usize))
            .collect();
        let mut r = LazyRaster::open(path).unwrap();
        assert_eq!(r.overviews(), want_ovrs, "{name}: overviews");
        let terrio::info::Info::Raster(info) = terrio::info::info_path(path, &Default::default()).unwrap() else {
            panic!("{name}: expected raster info");
        };
        assert_eq!(info.overviews, want_ovrs.iter().map(|&(w, h)| [w, h]).collect::<Vec<_>>(), "{name}: info_path overviews");

        for lvl in case["levels"].as_array().unwrap() {
            let idx = lvl["index"].as_u64().unwrap() as usize;
            let ow = lvl["w"].as_u64().unwrap() as usize;
            let oh = lvl["h"].as_u64().unwrap() as usize;
            let want = read_f64(lvl["file"].as_str().unwrap());
            let got = r.read_window(Window::full(ow, oh), &WindowOptions { bands: Vec::new(), overview: Some(idx) }).unwrap();
            assert_eq!(got.raster.data.to_f64_vec(), want, "{name}: level {idx} ({ow}x{oh})");
        }
        for m in case["masks"].as_array().unwrap() {
            let idx = m["index"].as_u64().unwrap() as usize;
            let ow = m["w"].as_u64().unwrap() as usize;
            let oh = m["h"].as_u64().unwrap() as usize;
            let want = std::fs::read(m["file"].as_str().unwrap()).unwrap();
            assert!(r.level_has_own_mask(idx), "{name}: level {idx} mask");
            assert_eq!(r.read_level_mask(Window::full(ow, oh), Some(idx)).unwrap(), Some(want), "{name}: level {idx} mask values");
        }
        for res in case["resampled"].as_array().unwrap() {
            let alg = match res["alg"].as_str().unwrap() {
                "nearest" => Resampling::Nearest,
                "bilinear" => Resampling::Bilinear,
                "cubic" => Resampling::Cubic,
                "average" => Resampling::Average,
                other => panic!("unknown alg {other}"),
            };
            let ow = res["w"].as_u64().unwrap() as usize;
            let oh = res["h"].as_u64().unwrap() as usize;
            let window = res["window"]
                .as_array()
                .map(|a| (a[0].as_f64().unwrap(), a[1].as_f64().unwrap(), a[2].as_f64().unwrap(), a[3].as_f64().unwrap()));
            let sampling = if res["int_sampling"].as_bool().unwrap() { WindowSampling::Integer } else { WindowSampling::Fractional };
            let want = read_f64(res["file"].as_str().unwrap());
            let opts = ResampledReadOptions { window, size: (ow, oh), resampling: alg, ..Default::default() };
            let got = r.read_resampled_with_sampling(&opts, sampling).unwrap().raster.data.to_f64_vec();
            assert_eq!(got.len(), want.len(), "{name}: {alg:?} {ow}x{oh} len");
            let max_diff = got.iter().zip(&want).map(|(a, b)| (a - b).abs()).fold(0.0f64, f64::max);
            assert_eq!(got, want, "{name}: {alg:?} {ow}x{oh} sampling={sampling:?} max_diff={max_diff}");
        }
        eprintln!("  PASS {name}: overviews={want_ovrs:?}");
    }
}

/// Builds a minimal valid ERDAS Imagine (`.img`) file of `cols` x `rows` Byte pixels in a single
/// run-length-compressed block for self-contained tests without GDAL.
fn minimal_imagine(cols: u32, rows: u32, values: &[u8]) -> Vec<u8> {
    assert_eq!(values.len(), (cols * rows) as usize);
    let mut block = Vec::with_capacity(13 + values.len());
    block.extend(0i32.to_le_bytes()); // min
    block.extend((-1i32).to_le_bytes()); // num_runs = -1 (uncompressed raw bytes)
    block.extend(13i32.to_le_bytes()); // data offset
    block.push(8); // 8 bits per pixel
    block.extend_from_slice(values);
    let mut b = vec![0u8; 1500 + block.len()];
    let put = |b: &mut Vec<u8>, at: usize, v: &[u8]| b[at..at + v.len()].copy_from_slice(v);
    put(&mut b, 0, b"EHFA_HEADER_TAG");
    put(&mut b, 16, &32u32.to_le_bytes());
    put(&mut b, 40, &100u32.to_le_bytes());
    for (at, child, data, kind) in [(100, 300u32, 0u32, &b"root"[..]), (300, 500, 900, b"Eimg_Layer"), (500, 0, 1000, b"Edms_State")] {
        put(&mut b, at + 12, &child.to_le_bytes());
        put(&mut b, at + 16, &data.to_le_bytes());
        put(&mut b, at + 88, kind);
    }
    put(&mut b, 900, &cols.to_le_bytes());
    put(&mut b, 904, &rows.to_le_bytes());
    put(&mut b, 910, &3u16.to_le_bytes()); // U8
    put(&mut b, 912, &cols.to_le_bytes());
    put(&mut b, 916, &rows.to_le_bytes());
    put(&mut b, 1000, &1u32.to_le_bytes());
    put(&mut b, 1014, &1u32.to_le_bytes());
    put(&mut b, 1024, &1500u32.to_le_bytes());
    put(&mut b, 1028, &(block.len() as u32).to_le_bytes());
    put(&mut b, 1032, &1u16.to_le_bytes());
    put(&mut b, 1034, &1u16.to_le_bytes());
    put(&mut b, 1500, &block);
    b
}

/// Writes a single-band Float32 AAIGrid, a format read only eagerly (whole into memory), and
/// returns the bytes it declares.
fn write_eager_asc(path: &std::path::Path, w: usize, h: usize, seed: usize) -> u64 {
    let cfg = RasterConfig { cols: w, rows: h, bands: 1, data_type: DataType::F32, ..Default::default() };
    let px: Vec<f32> = (0..w * h).map(|i| ((i * seed + 1) % 251) as f32).collect();
    let ds = RasterDataset::new(terrio::Raster::from_data_native(cfg, RasterData::F32(px)).unwrap(), false);
    terrio::write_raster_dataset(&ds, path.to_str().unwrap(), &RasterWriteOptions::default()).unwrap();
    let r = terrio::open_raster_lazy(path.to_str().unwrap()).unwrap();
    assert!(!r.is_lazy(), "AAIGrid is read eagerly");
    (r.width() * r.height() * r.band_count() * r.data_type().size_bytes()) as u64
}

fn write_simple_vrt(vrt_path: &std::path::Path, src_name: &str, w: usize, h: usize, bands: usize, dtype: &str) {
    let mut xml = format!("<VRTDataset rasterXSize=\"{w}\" rasterYSize=\"{h}\"><GeoTransform>0, 1, 0, {h}, 0, -1</GeoTransform>");
    for b in 1..=bands {
        xml.push_str(&format!(
            "<VRTRasterBand dataType=\"{dtype}\" band=\"{b}\"><SimpleSource><SourceFilename relativeToVRT=\"1\">{src_name}</SourceFilename><SourceBand>{b}</SourceBand><SrcRect xOff=\"0\" yOff=\"0\" xSize=\"{w}\" ySize=\"{h}\"/><DstRect xOff=\"0\" yOff=\"0\" xSize=\"{w}\" ySize=\"{h}\"/></SimpleSource></VRTRasterBand>"
        ));
    }
    xml.push_str("</VRTDataset>");
    std::fs::write(vrt_path, xml).unwrap();
}

/// Issue #1378: external overviews build cleanly beside read-only VRT, PNG (RGB, RGBA, paletted),
/// JPEG, JP2, Imagine, ENVI and AAIGrid rasters, leaving source bytes untouched; internal
/// overviews remain GeoTIFF-only.
#[test]
fn external_overviews_build_for_non_geotiff_formats_without_touching_readonly_sources() {
    use terrio::formats::RasterDriver;
    use terrio::ops::Resampling;
    use terrio::ops::overview::{DeleteOptions, OverviewOptions, RefreshOptions, add_overviews, delete_overviews, refresh_overviews};

    let dir = tempfile::tempdir().unwrap();
    let (w, h) = (33usize, 25usize);
    let expected_sizes = vec![(17, 13), (9, 7)];

    // 1. RGB U8 source fixtures: PNG, JPEG, JP2 (if feature enabled), plus VRT over a GeoTIFF.
    let rgb_pixels: Vec<u8> = (0..3 * w * h).map(|i| ((i * 37 + 11) % 251) as u8).collect();
    let rgb_cfg = RasterConfig { cols: w, rows: h, bands: 3, data_type: DataType::U8, ..Default::default() };
    let rgb_ds = RasterDataset::new(terrio::Raster::from_data_native(rgb_cfg, RasterData::U8(rgb_pixels)).unwrap(), false);

    let tif_for_vrt = dir.path().join("base.tif");
    terrio::write_raster_dataset(&rgb_ds, tif_for_vrt.to_str().unwrap(), &RasterWriteOptions::default()).unwrap();
    let vrt = dir.path().join("mosaic.vrt");
    write_simple_vrt(&vrt, "base.tif", w, h, 3, "Byte");

    let png_rgb = dir.path().join("rgb.png");
    terrio::write_raster_dataset(&rgb_ds, png_rgb.to_str().unwrap(), &RasterWriteOptions::default()).unwrap();

    let jpg_rgb = dir.path().join("rgb.jpg");
    terrio::write_raster_dataset(&rgb_ds, jpg_rgb.to_str().unwrap(), &RasterWriteOptions::default()).unwrap();

    // 2. RGBA U8 PNG (with transparent pixels)
    let mut rgba_pixels: Vec<u8> = (0..4 * w * h).map(|i| ((i * 29 + 5) % 251) as u8).collect();
    for i in 0..w * h {
        rgba_pixels[3 * w * h + i] = if i % 5 == 0 { 0 } else { 255 };
    }
    let rgba_cfg = RasterConfig { cols: w, rows: h, bands: 4, data_type: DataType::U8, ..Default::default() };
    let rgba_ds = RasterDataset::new(terrio::Raster::from_data_native(rgba_cfg, RasterData::U8(rgba_pixels)).unwrap(), false);
    let png_rgba = dir.path().join("rgba.png");
    terrio::write_raster_dataset(&rgba_ds, png_rgba.to_str().unwrap(), &RasterWriteOptions::default()).unwrap();

    // 3. ENVI (2-band Float32 with nodata -0.1)
    let f32_pixels: Vec<f32> = (0..2 * w * h).map(|i| if i % 7 == 0 { -0.1_f32 } else { (i % 101) as f32 * 0.5 }).collect();
    let f32_cfg = RasterConfig { cols: w, rows: h, bands: 2, data_type: DataType::F32, nodata: -0.1, ..Default::default() };
    let f32_ds = RasterDataset::new(terrio::Raster::from_data_native(f32_cfg, RasterData::F32(f32_pixels)).unwrap(), true);
    let envi = dir.path().join("grid.bin");
    terrio::write_raster_dataset(
        &f32_ds,
        envi.to_str().unwrap(),
        &RasterWriteOptions { driver: Some(RasterDriver::ENVI), ..Default::default() },
    )
    .unwrap();

    // 4. AAIGrid (single-band Float32 with nodata)
    let asc_pixels: Vec<f32> = (0..w * h).map(|i| if i % 9 == 0 { -9999.0 } else { (i % 53) as f32 + 1.5 }).collect();
    let asc_cfg = RasterConfig { cols: w, rows: h, bands: 1, data_type: DataType::F32, nodata: -9999.0, ..Default::default() };
    let asc_ds = RasterDataset::new(terrio::Raster::from_data_native(asc_cfg, RasterData::F32(asc_pixels)).unwrap(), true);
    let asc = dir.path().join("grid.asc");
    terrio::write_raster_dataset(&asc_ds, asc.to_str().unwrap(), &RasterWriteOptions::default()).unwrap();

    // 5. Imagine (.img)
    let img = dir.path().join("grid.img");
    let img_vals: Vec<u8> = (0..w * h).map(|i| ((i * 19 + 3) % 251) as u8).collect();
    std::fs::write(&img, minimal_imagine(w as u32, h as u32, &img_vals)).unwrap();

    #[cfg_attr(not(feature = "jp2"), allow(unused_mut))]
    let mut cases: Vec<(&str, std::path::PathBuf, usize, DataType)> = vec![
        ("vrt", vrt, 3, DataType::U8),
        ("png_rgb", png_rgb, 3, DataType::U8),
        ("jpg_rgb", jpg_rgb, 3, DataType::U8),
        ("png_rgba", png_rgba, 4, DataType::U8),
        ("envi", envi, 2, DataType::F32),
        ("aaigrid", asc, 1, DataType::F32),
        ("imagine", img, 1, DataType::U8),
    ];

    #[cfg(feature = "jp2")]
    {
        let jp2 = dir.path().join("rgb.jp2");
        terrio::write_raster_dataset(&rgb_ds, jp2.to_str().unwrap(), &RasterWriteOptions::default()).unwrap();
        cases.push(("jp2", jp2, 3, DataType::U8));
    }

    let ext_opts = OverviewOptions {
        external: true,
        levels: vec![2, 4],
        resampling: Resampling::Average,
        compression: Some("DEFLATE".into()),
        ..Default::default()
    };

    for (label, path, bands, dtype) in cases {
        let name = path.to_str().unwrap();
        let before = std::fs::read(&path).unwrap();

        // Internal overviews remain GeoTIFF-only.
        let int_err = add_overviews(name, &OverviewOptions { external: false, levels: vec![2], ..Default::default() }).unwrap_err();
        assert!(matches!(int_err, terrio::Error::Unsupported(_)), "{label}: expected Unsupported, got {int_err:?}");

        // Mark source file read-only (0o444 on Unix) before building external overviews.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
        }

        let built = add_overviews(name, &ext_opts).unwrap();
        assert_eq!(built, expected_sizes, "{label}");

        // Source file bytes and read-only mode are untouched.
        assert_eq!(std::fs::read(&path).unwrap(), before, "{label}: source modified");
        #[cfg(unix)]
        assert!(std::fs::metadata(&path).unwrap().permissions().readonly(), "{label}: permissions changed");

        // The .ovr sidecar is a valid multi-level TIFF with matching bands, type, and sizes.
        let ovr_path = format!("{name}.ovr");
        let ovr = terrio::LazyRaster::open(&ovr_path).unwrap();
        assert_eq!((ovr.width(), ovr.height()), (17, 13), "{label}");
        assert_eq!(ovr.overviews(), vec![(9, 7)], "{label}");
        assert_eq!(ovr.band_count(), bands, "{label}");
        assert_eq!(ovr.data_type(), dtype, "{label}");
        if label == "png_rgba" {
            assert_eq!(ovr.alpha_band(), Some(4), "{label}: alpha band missing in .ovr");
        }
        if label == "envi" {
            assert_eq!(ovr.nodata(), Some(f64::from(-0.1_f32)), "{label}: nodata mismatch");
        }
        if label == "aaigrid" {
            assert_eq!(ovr.nodata(), Some(-9999.0), "{label}: nodata mismatch");
        }
        drop(ovr);

        // Opening the source raster directly exposes the newly built `.ovr` sidecar (#1377 + #1378).
        let base = terrio::LazyRaster::open(name).unwrap();
        assert_eq!(base.overviews(), expected_sizes, "{label}: LazyRaster::open did not attach built .ovr");
        drop(base);

        // A partial external refresh (bbox) of the unchanged source leaves the `.ovr`'s pixels as they
        // were; a source without a geotransform (the minimal Imagine file) is refused, as by GDAL.
        let (levels_before, bytes_before) = (ovr_levels(&ovr_path), std::fs::read(&ovr_path).unwrap());
        let base = terrio::LazyRaster::open(name).unwrap();
        let (gt, georeferenced) = (base.geo_transform(), base.has_geo_transform());
        let (x0, y0) = (gt[0] + 4.0 * gt[1], gt[3] + 4.0 * gt[5]);
        let (x1, y1) = (gt[0] + 12.0 * gt[1], gt[3] + 12.0 * gt[5]);
        drop(base);
        let bbox = vec![[x0.min(x1), y0.min(y1), x0.max(x1), y0.max(y1)]];
        let partial = refresh_overviews(name, &RefreshOptions { external: true, bbox, ..Default::default() });
        if georeferenced {
            assert_eq!(partial.unwrap(), expected_sizes, "{label}: partial refresh");
            assert_eq!(ovr_levels(&ovr_path), levels_before, "{label}: .ovr changed by a partial refresh of an unchanged source");
        } else {
            let err = partial.unwrap_err();
            assert!(matches!(&err, terrio::Error::InvalidArgument(m) if m.contains("has no geotransform")), "{label}: {err}");
            assert_eq!(std::fs::read(&ovr_path).unwrap(), bytes_before, "{label}: .ovr rewritten by a refused refresh");
        }

        // Whole external refresh succeeds while source remains read-only.
        let refreshed = refresh_overviews(name, &RefreshOptions { external: true, ..Default::default() }).unwrap();
        assert_eq!(refreshed, expected_sizes, "{label}: refresh");

        // External delete removes .ovr without touching source.
        delete_overviews(name, &DeleteOptions { external: true, ..Default::default() }).unwrap();
        assert!(!std::path::Path::new(&ovr_path).exists(), "{label}: .ovr not deleted");
        assert_eq!(std::fs::read(&path).unwrap(), before, "{label}: source modified after delete");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
    }
}

/// The levels of an `.ovr`, each band after band.
fn ovr_levels(path: &str) -> Vec<Vec<f64>> {
    let mut ovr = terrio::LazyRaster::open(path).unwrap();
    let sizes: Vec<(usize, usize)> = std::iter::once((ovr.width(), ovr.height())).chain(ovr.overviews()).collect();
    sizes
        .iter()
        .enumerate()
        .map(|(i, &(w, h))| {
            let options = WindowOptions { bands: Vec::new(), overview: i.checked_sub(1) };
            ovr.read_window(Window::full(w, h), &options).unwrap().raster.data.to_f64_vec()
        })
        .collect()
}

/// A refresh over an extent of the external overviews of a VRT, a PNG or a JPEG 2000 file (#1502)
/// recomputes the pixels of each `.ovr` level over the extent from the changed source, as a whole
/// refresh does, and keeps the `.ovr`'s other pixels: those of the `.ovr` attached to the source,
/// in place of a VRT's implicit or a JPEG 2000 file's native levels, even under
/// `TERRIO_DISABLE_READDIR_ON_OPEN=EMPTY_DIR` (for the VRT and the JPEG 2000 file, whose
/// georeferencing is their own; the PNG's is in a world file, which the option keeps from being read).
#[test]
fn partial_external_refreshes_of_vrt_png_and_jpeg_2000_keep_the_ovr_outside_the_extent() {
    use terrio::ops::Resampling;
    use terrio::ops::overview::{OverviewOptions, RefreshOptions, add_overviews, refresh_overviews};

    let dir = tempfile::tempdir().unwrap();
    let (w, h) = (256usize, 192usize);
    let dataset = |seed: usize| {
        let pixels: Vec<u8> = (0..3 * w * h).map(|i| ((i * (37 + seed) + 11 * seed) % 251) as u8).collect();
        let cfg = RasterConfig { cols: w, rows: h, bands: 3, data_type: DataType::U8, ..Default::default() };
        RasterDataset::new(terrio::Raster::from_data_native(cfg, RasterData::U8(pixels)).unwrap(), false)
    };
    // The source, `seed`'s pixels, written over the source of `name` (keeping its `.ovr`).
    let write_source = |name: &str, seed: usize| -> String {
        let path = dir.path().join(name);
        let ovr = dir.path().join(format!("{name}.ovr"));
        let kept = std::fs::read(&ovr).ok();
        if name.ends_with(".vrt") {
            let tif = dir.path().join("vrt_source.tif");
            terrio::write_raster_dataset(&dataset(seed), tif.to_str().unwrap(), &RasterWriteOptions::default()).unwrap();
            write_simple_vrt(&path, "vrt_source.tif", w, h, 3, "Byte");
        } else {
            terrio::write_raster_dataset(&dataset(seed), path.to_str().unwrap(), &RasterWriteOptions::default()).unwrap();
        }
        if let Some(kept) = kept {
            std::fs::write(&ovr, kept).unwrap();
        }
        path.to_str().unwrap().to_string()
    };
    #[cfg_attr(not(feature = "jp2"), allow(unused_mut))]
    let mut cases = vec![("mosaic.vrt", false), ("mosaic.vrt", true), ("image.png", false)];
    #[cfg(feature = "jp2")]
    cases.extend([("image.jp2", false), ("image.jp2", true)]);
    for (name, empty_dir) in cases {
        let _ = std::fs::remove_file(dir.path().join(format!("{name}.ovr")));
        let path = write_source(name, 1);
        let build = OverviewOptions { external: true, levels: vec![2, 4], resampling: Resampling::Average, ..Default::default() };
        assert_eq!(add_overviews(&path, &build).unwrap(), vec![(128, 96), (64, 48)]);
        let ovr = format!("{path}.ovr");
        let (old, old_bytes) = (ovr_levels(&ovr), std::fs::read(&ovr).unwrap());
        // The source changes: a whole refresh recomputes every pixel.
        write_source(name, 2);
        refresh_overviews(&path, &RefreshOptions { external: true, ..Default::default() }).unwrap();
        let new = ovr_levels(&ovr);
        std::fs::write(&ovr, &old_bytes).unwrap();
        // Columns 64 to 128 and rows 32 to 96 of the full resolution.
        let gt = terrio::LazyRaster::open(&path).unwrap().geo_transform();
        let corner = |c: f64, r: f64| (gt[0] + c * gt[1], gt[3] + r * gt[5]);
        let ((x0, y0), (x1, y1)) = (corner(64.0, 32.0), corner(128.0, 96.0));
        let bbox = vec![[x0.min(x1), y0.min(y1), x0.max(x1), y0.max(y1)]];
        if empty_dir {
            terrio::config::push_scope(HashMap::from([("TERRIO_DISABLE_READDIR_ON_OPEN".to_string(), Some("EMPTY_DIR".to_string()))]));
        }
        let refreshed = refresh_overviews(&path, &RefreshOptions { external: true, bbox, ..Default::default() });
        if empty_dir {
            terrio::config::pop_scope();
        }
        assert_eq!(refreshed.unwrap(), vec![(128, 96), (64, 48)], "{name}");
        let partial = ovr_levels(&ovr);
        for (level, &(lw, lh, f)) in [(128usize, 96usize, 2usize), (64, 48, 4)].iter().enumerate() {
            let (cols, rows) = (64 / f..128 / f, 32 / f..96 / f);
            for b in 0..3 {
                for y in 0..lh {
                    for x in 0..lw {
                        let i = (b * lh + y) * lw + x;
                        let inside = cols.contains(&x) && rows.contains(&y);
                        let expected = if inside { new[level][i] } else { old[level][i] };
                        assert_eq!(partial[level][i], expected, "{name} {empty_dir} level {level} band {b} ({x}, {y}) inside={inside}");
                    }
                }
            }
            assert_ne!(new[level], old[level], "{name}: the source did not change");
        }
    }
}

/// A `.ovr` may hold two images of one size, which GDAL and Terrio read as two levels: a refresh
/// over an extent keeps each one's own pixels outside it, not the first one's for both, beside a
/// GeoTIFF and beside a VRT.
#[test]
fn partial_external_refreshes_keep_each_of_two_equal_sized_levels_outside_the_extent() {
    use terrio::ops::overview::{RefreshOptions, refresh_overviews};

    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("base.tif");
    write(&base, 64, 64, |_| 200, vec![]);
    let vrt = dir.path().join("mosaic.vrt");
    write_simple_vrt(&vrt, "base.tif", 64, 64, 1, "Byte");
    // Two 32 x 32 images, of 10 and of 20.
    let write_ovr = |path: &std::path::Path| {
        let mut encoder = tiff::encoder::TiffEncoder::new(std::fs::File::create(path).unwrap()).unwrap();
        for value in [10u8, 20] {
            // Reduced-resolution images (NewSubfileType 1), as GDAL writes them.
            let mut image = encoder.new_image::<tiff::encoder::colortype::Gray8>(32, 32).unwrap();
            image.encoder().write_tag(tiff::tags::Tag::NewSubfileType, 1u32).unwrap();
            image.write_data(&[value; 32 * 32]).unwrap();
        }
    };
    // Columns 0 to 16 and rows 0 to 16 of the full resolution: 0 to 8 of each level.
    let options = RefreshOptions { external: true, bbox: vec![[0.0, 48.0, 16.0, 64.0]], ..Default::default() };

    let base_ovr = dir.path().join("base.tif.ovr");
    let vrt_ovr = dir.path().join("mosaic.vrt.ovr");
    for (path, ovr) in [(base.to_str().unwrap(), &base_ovr), (vrt.to_str().unwrap(), &vrt_ovr)] {
        write_ovr(ovr);
        assert_eq!(terrio::LazyRaster::open(path).unwrap().overviews(), vec![(32, 32), (32, 32)], "{path}");
        refresh_overviews(path, &options).unwrap();
        let levels = ovr_levels(ovr.to_str().unwrap());
        for (level, kept) in [(0usize, 10.0), (1, 20.0)] {
            for y in 0..32 {
                for x in 0..32 {
                    let (inside, v) = (x < 8 && y < 8, levels[level][y * 32 + x]);
                    assert_eq!(v == kept, !inside, "{path} level {level} ({x}, {y}) inside={inside}: {v}");
                }
            }
        }
    }
}

/// An Imagine file reads the images of its `.ovr` itself; two of one size stay two levels, each
/// naming its own `.ovr` image, so that a refresh over an extent keeps each one's pixels.
#[test]
fn imagine_ovr_levels_of_one_size_name_their_own_images() {
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("grid.img");
    write_minimal_imagine(&img, 64, 64, &[7; 64 * 64]);
    let mut encoder = tiff::encoder::TiffEncoder::new(std::fs::File::create(dir.path().join("grid.img.ovr")).unwrap()).unwrap();
    for value in [10u8, 20] {
        let mut image = encoder.new_image::<tiff::encoder::colortype::Gray8>(32, 32).unwrap();
        image.encoder().write_tag(tiff::tags::Tag::NewSubfileType, 1u32).unwrap();
        image.write_data(&[value; 32 * 32]).unwrap();
    }
    drop(encoder);
    let raster = terrio::LazyRaster::open(img.to_str().unwrap()).unwrap();
    assert_eq!(raster.overviews(), vec![(32, 32), (32, 32)]);
    assert_eq!((raster.tiff_overview_ifd(0), raster.tiff_overview_ifd(1)), (Some((true, 0)), Some((true, 1))));
}

/// A refresh over an extent keeps the `.ovr`'s other pixels from the raster's overviews, so it is
/// refused, leaving the `.ovr` as it is, when those are not the `.ovr`'s: a GeoTIFF's internal
/// overviews, or a `.ovr` the raster does not read (here one of another data type beside a VRT).
#[test]
fn partial_external_refreshes_are_refused_when_the_ovr_is_not_the_rasters_overviews() {
    use terrio::ops::overview::{RefreshOptions, refresh_overviews};

    let dir = tempfile::tempdir().unwrap();
    let options = RefreshOptions { external: true, bbox: vec![[0.0, 0.0, 16.0, 16.0]], ..Default::default() };
    let write_u16 = |path: &std::path::Path, cols: usize, rows: usize| {
        let cfg = RasterConfig { cols, rows, bands: 1, data_type: DataType::U16, ..Default::default() };
        let r = terrio::Raster::from_data_native(cfg, RasterData::U16(vec![7; cols * rows])).unwrap();
        terrio::write_raster_dataset(&RasterDataset::new(r, false), path.to_str().unwrap(), &RasterWriteOptions::default()).unwrap();
    };

    // A GeoTIFF with internal overviews and a `.ovr`.
    let tif = dir.path().join("internal.tif");
    write(&tif, 64, 64, |i| (i % 251) as u8, vec![2]);
    write(&dir.path().join("ovr.tif"), 32, 32, |_| 9, vec![]);
    std::fs::rename(dir.path().join("ovr.tif"), dir.path().join("internal.tif.ovr")).unwrap();
    // A VRT of Byte with a UInt16 `.ovr`, which it does not read.
    write(&dir.path().join("source.tif"), 64, 64, |i| (i % 251) as u8, vec![]);
    let vrt = dir.path().join("mosaic.vrt");
    write_simple_vrt(&vrt, "source.tif", 64, 64, 1, "Byte");
    write_u16(&dir.path().join("ovr.tif"), 32, 32);
    std::fs::rename(dir.path().join("ovr.tif"), dir.path().join("mosaic.vrt.ovr")).unwrap();

    for (path, message) in [(&tif, "has internal overviews"), (&vrt, "is not read as the overviews of")] {
        let path = path.to_str().unwrap();
        let ovr = format!("{path}.ovr");
        let before = std::fs::read(&ovr).unwrap();
        let err = refresh_overviews(path, &options).unwrap_err();
        assert!(
            matches!(&err, terrio::Error::InvalidArgument(m) if m.contains(message) && m.contains("cannot be refreshed over an extent")),
            "{path}: {err}"
        );
        assert_eq!(std::fs::read(&ovr).unwrap(), before, "{path}: the .ovr changed");
    }
}

/// An extent is in georeferenced coordinates, so a refresh over one of a raster without a
/// geotransform is refused, internal or external, leaving the overviews as they are, as by GDAL
/// 3.13.3 `gdaladdo --partial-refresh-from-projwin` ("Dataset has no geotransform"): an
/// unreferenced GeoTIFF, and a PNG whose world file `TERRIO_DISABLE_READDIR_ON_OPEN=EMPTY_DIR` hides.
#[test]
fn partial_refreshes_of_a_raster_without_a_geotransform_are_refused() {
    use terrio::ops::Resampling;
    use terrio::ops::overview::{OverviewOptions, RefreshOptions, add_overviews, refresh_overviews};

    let dir = tempfile::tempdir().unwrap();
    let cfg = RasterConfig { cols: 64, rows: 64, bands: 1, data_type: DataType::U8, ..Default::default() };
    let raster = terrio::Raster::from_data_native(cfg, RasterData::U8((0..64 * 64).map(|i| (i % 251) as u8).collect())).unwrap();
    let dataset = RasterDataset::new(raster, false);
    let bbox = vec![[0.0, 0.0, 16.0, 16.0]];
    let refused = |path: &str, external: bool, label: &str| {
        let err = refresh_overviews(path, &RefreshOptions { external, bbox: bbox.clone(), ..Default::default() }).unwrap_err();
        assert!(matches!(&err, terrio::Error::InvalidArgument(m) if m.contains("has no geotransform")), "{label}: {err}");
    };

    // An unreferenced GeoTIFF: its internal overviews, then its `.ovr`.
    let tif = dir.path().join("unreferenced.tif");
    let unreferenced =
        RasterWriteOptions { creation_options: vec![("GEOREFERENCED".into(), "NO".into())], overviews: vec![2], ..Default::default() };
    terrio::write_raster_dataset(&dataset, tif.to_str().unwrap(), &unreferenced).unwrap();
    let tif = tif.to_str().unwrap();
    assert!(!terrio::LazyRaster::open(tif).unwrap().has_geo_transform());
    let before = std::fs::read(tif).unwrap();
    refused(tif, false, "internal");
    assert_eq!(std::fs::read(tif).unwrap(), before, "internal: the GeoTIFF changed");
    let build = OverviewOptions { external: true, levels: vec![2], resampling: Resampling::Average, ..Default::default() };
    let (bare, png) = (dir.path().join("bare.tif"), dir.path().join("image.png"));
    let bare_options = RasterWriteOptions { overviews: vec![], ..unreferenced };
    terrio::write_raster_dataset(&dataset, bare.to_str().unwrap(), &bare_options).unwrap();
    terrio::write_raster_dataset(&dataset, png.to_str().unwrap(), &RasterWriteOptions::default()).unwrap();
    // The PNG has a geotransform from its world file, which `EMPTY_DIR` hides.
    for (path, georeferenced, empty_dir) in [(bare, false, false), (png, true, true)] {
        let path = path.to_str().unwrap().to_string();
        assert_eq!(terrio::LazyRaster::open(&path).unwrap().has_geo_transform(), georeferenced, "{path}");
        add_overviews(&path, &build).unwrap();
        let ovr = format!("{path}.ovr");
        let before = std::fs::read(&ovr).unwrap();
        if empty_dir {
            terrio::config::push_scope(HashMap::from([("TERRIO_DISABLE_READDIR_ON_OPEN".to_string(), Some("EMPTY_DIR".to_string()))]));
        }
        refused(&path, true, &path);
        if empty_dir {
            // The message names the option that hides the world file.
            let options = RefreshOptions { external: true, bbox: bbox.clone(), ..Default::default() };
            let err = refresh_overviews(&path, &options).unwrap_err().to_string();
            terrio::config::pop_scope();
            assert!(err.contains("EMPTY_DIR"), "{err}");
        }
        assert_eq!(std::fs::read(&ovr).unwrap(), before, "{path}: the .ovr changed");
    }
}

/// A refresh over an extent of the `.ovr` of a VRT and of a PNG against GDAL 3.13.3's (#1502):
/// each source's `.ovr` is built by `gdaladdo -ro`, the source changes, and the `.ovr` is
/// refreshed over the same extent, by `gdaladdo --partial-refresh-from-projwin` and by Terrio.
/// GDAL 3.13.3 refuses that refresh under `-ro` (it writes to the `.ovr` opened read-only) and
/// opens a PNG read-only only, so GDAL refreshes the VRT opened for update, and the PNG's
/// reference is GDAL's refresh of the `.ovr` of a VRT over that PNG (the same pixels). Average
/// levels are identical, every band. Of nearest levels, the first is identical; GDAL's later ones
/// differ over the extent from GDAL's own whole refresh, as for a GeoTIFF source, while Terrio's
/// equal its whole refresh there.
#[test]
#[ignore = "requires gdaladdo, gdalbuildvrt and GDAL Python bindings"]
fn gdal_parity_for_partial_external_refreshes_of_vrt_and_png() {
    use std::process::Command;
    use terrio::ops::Resampling;
    use terrio::ops::overview::{RefreshOptions, refresh_overviews};

    let gdal_bin = std::env::var("TERRIO_GDAL_BIN").unwrap_or_default();
    let tool = |name: &str| {
        if gdal_bin.is_empty() { name.to_string() } else { std::path::Path::new(&gdal_bin).join(name).to_string_lossy().into_owned() }
    };
    let python = gdal_python();
    let run = |exe: &str, args: &[&str]| {
        let program = if exe == python { exe.to_string() } else { tool(exe) };
        let out = Command::new(program).args(args).output().unwrap_or_else(|e| panic!("{exe}: {e}"));
        assert!(out.status.success(), "{exe} {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    };
    let dir = tempfile::tempdir().unwrap();
    // `seed`'s 3-band pixels (257 x 193, 2 m pixels from (1000, 5000)) as `name` (PNG with a
    // world file, or GeoTIFF).
    let make = |seed: u32, name: &str| {
        let script = format!(
            r#"
import sys, numpy as np
from osgeo import gdal
gdal.UseExceptions()
w, h = 257, 193
mem = gdal.GetDriverByName("MEM").Create("", w, h, 3, gdal.GDT_Byte)
mem.SetGeoTransform([1000.0, 2.0, 0.0, 5000.0, 0.0, -2.0])
rng = np.random.default_rng({seed})
y, x = np.mgrid[0:h, 0:w]
for b in range(3):
    mem.GetRasterBand(b + 1).WriteArray(((x * (b + 1) + y * {seed} + rng.integers(0, 64, (h, w))) % 256).astype(np.uint8))
path = sys.argv[1]
if path.endswith(".png"):
    gdal.GetDriverByName("PNG").CreateCopy(path, mem, options=["WORLDFILE=YES"])
else:
    gdal.GetDriverByName("GTiff").CreateCopy(path, mem)
"#
        );
        // The path is an argument, not a Python literal.
        let out = dir.path().join(name);
        run(&python, &["-c", &script, out.to_str().unwrap()]);
    };
    let path = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
    // Columns 50 to 100 and rows 50 to 100 of the full resolution, and a whole level's corner.
    let (ulx, uly, lrx, lry) = (1100.0, 4900.0, 1200.0, 4800.0);
    let projwin = [ulx, uly, lrx, lry].map(|v: f64| v.to_string());
    let projwin: Vec<&str> = projwin.iter().map(String::as_str).collect();
    for method in ["average", "nearest"] {
        // VRT over a GeoTIFF: both refreshed by their tools.
        for tag in ["gd", "tr"] {
            make(1, &format!("src_{tag}.tif"));
            run("gdalbuildvrt", &["-q", "-overwrite", &path(&format!("m_{tag}.vrt")), &path(&format!("src_{tag}.tif"))]);
            run("gdaladdo", &["-q", "-ro", "-r", method, &path(&format!("m_{tag}.vrt")), "2", "4"]);
            make(2, &format!("src_{tag}.tif"));
        }
        // PNG: Terrio refreshes the PNG's `.ovr`, GDAL a VRT's over the same changed PNG.
        make(1, "p.png");
        run("gdalbuildvrt", &["-q", "-overwrite", &path("p.vrt"), &path("p.png")]);
        run("gdaladdo", &["-q", "-ro", "-r", method, &path("p.png"), "2", "4"]);
        std::fs::copy(path("p.png.ovr"), path("p.vrt.ovr")).unwrap();
        let kept = std::fs::read(path("p.png.ovr")).unwrap();
        make(2, "p.png");
        std::fs::write(path("p.png.ovr"), kept).unwrap();

        let mut args = vec!["-q", "-r", method, "--partial-refresh-from-projwin"];
        args.extend(&projwin);
        for vrt in [path("m_gd.vrt"), path("p.vrt")] {
            run("gdaladdo", &[&args[..], &[vrt.as_str()]].concat());
        }
        let resampling = if method == "average" { Resampling::Average } else { Resampling::Nearest };
        let options =
            RefreshOptions { external: true, bbox: vec![[ulx, lry, lrx, uly]], resampling: Some(resampling), ..Default::default() };
        for source in [path("m_tr.vrt"), path("p.png")] {
            assert_eq!(refresh_overviews(&source, &options).unwrap(), vec![(129, 97), (65, 49)], "{source} {method}");
        }
        for (gdal, terrio_ovr) in [("m_gd.vrt.ovr", "m_tr.vrt.ovr"), ("p.vrt.ovr", "p.png.ovr")] {
            let (g, t) = (ovr_levels(&path(gdal)), ovr_levels(&path(terrio_ovr)));
            assert_eq!(g.len(), 2, "{gdal}");
            let compared = if method == "average" { 2 } else { 1 };
            assert!(g[..compared] == t[..compared], "{terrio_ovr} {method}: refreshed levels differ from GDAL's");
            eprintln!("PARITY OK: {terrio_ovr:14} {method:7} partial refresh identical ({compared} of 2 levels compared)");
        }
    }
}

/// Paletted PNG external overviews carry ColorMap (tag 320), work with nearest/mode, and refuse
/// average with the same message as paletted GeoTIFFs.
#[test]
fn external_overviews_of_paletted_png_preserve_colormap_and_refuse_average() {
    use terrio::ops::Resampling;
    use terrio::ops::overview::{OverviewOptions, add_overviews};

    let dir = tempfile::tempdir().unwrap();
    let (w, h) = (33usize, 25usize);
    let palette = [[255, 0, 0, 255], [0, 255, 0, 255], [0, 0, 255, 255], [255, 255, 0, 255]];
    let values: Vec<u8> = (0..w * h).map(|i| (i * 3 % 4) as u8).collect();
    let png = dir.path().join("pal.png");
    {
        let file = std::io::BufWriter::new(std::fs::File::create(&png).unwrap());
        let mut enc = png::Encoder::new(file, w as u32, h as u32);
        enc.set_color(png::ColorType::Indexed);
        enc.set_depth(png::BitDepth::Eight);
        enc.set_palette(palette.iter().flat_map(|c| [c[0], c[1], c[2]]).collect::<Vec<u8>>());
        let mut writer = enc.write_header().unwrap();
        writer.write_image_data(&values).unwrap();
        writer.finish().unwrap();
    }
    let name = png.to_str().unwrap();

    // Average is refused for palette images (GDAL averages RGB colors, not indices).
    let avg_err =
        add_overviews(name, &OverviewOptions { external: true, levels: vec![2], resampling: Resampling::Average, ..Default::default() })
            .unwrap_err();
    assert!(matches!(&avg_err, terrio::Error::Unsupported(m) if m.contains("palette")), "{avg_err}");
    assert!(!std::path::Path::new(&format!("{name}.ovr")).exists());

    // Nearest and Mode succeed and preserve the ColorMap tag in .ovr.
    for method in [Resampling::Nearest, Resampling::Mode] {
        let sizes =
            add_overviews(name, &OverviewOptions { external: true, levels: vec![2, 4], resampling: method, ..Default::default() }).unwrap();
        assert_eq!(sizes, vec![(17, 13), (9, 7)]);
        let mut ovr = terrio::LazyRaster::open(&format!("{name}.ovr")).unwrap();
        assert_eq!(ovr.header().band_color_interp(1), "Palette");
        let ovr_ct = ovr.read().unwrap().color_table;
        assert_eq!(&ovr_ct[..4], &palette[..]);
    }
}

/// Non-GeoTIFF external overviews with a `.msk` sidecar write `.msk.ovr`, report monotonic
/// progress, preserve both sidecars byte-for-byte on cancellation, and remove both on external
/// `delete_overviews`.
#[test]
fn non_geotiff_external_overviews_progress_cancellation_and_msk_sidecar() {
    use terrio::ops::Resampling;
    use terrio::ops::overview::{DeleteOptions, OverviewOptions, add_overviews, add_overviews_with_progress, delete_overviews};

    let dir = tempfile::tempdir().unwrap();
    let (w, h) = (67usize, 45usize);
    let rgb_pixels: Vec<u8> = (0..3 * w * h).map(|i| ((i * 23 + 7) % 251) as u8).collect();
    let cfg = RasterConfig { cols: w, rows: h, bands: 3, data_type: DataType::U8, ..Default::default() };
    let ds = RasterDataset::new(terrio::Raster::from_data_native(cfg, RasterData::U8(rgb_pixels)).unwrap(), false);
    let png = dir.path().join("masked.png");
    terrio::write_raster_dataset(&ds, png.to_str().unwrap(), &RasterWriteOptions::default()).unwrap();

    // Create a per-dataset `.msk` sidecar beside the PNG.
    let mask_cfg = RasterConfig {
        cols: w,
        rows: h,
        bands: 1,
        data_type: DataType::U8,
        metadata: vec![("INTERNAL_MASK_FLAGS_1".into(), "2".into())],
        ..Default::default()
    };
    let mask_vals: Vec<u8> = (0..w * h).map(|i| if (i / w) < 10 && (i % w) < 10 { 0 } else { 255 }).collect();
    let mask_ds = RasterDataset::new(terrio::Raster::from_data_native(mask_cfg, RasterData::U8(mask_vals)).unwrap(), false);
    let mask_tmp = dir.path().join("tmp.tif");
    terrio::write_raster_dataset(&mask_ds, mask_tmp.to_str().unwrap(), &RasterWriteOptions::default()).unwrap();
    let msk = dir.path().join("masked.png.msk");
    std::fs::rename(&mask_tmp, &msk).unwrap();

    let name = png.to_str().unwrap();
    let opts = OverviewOptions { external: true, levels: vec![2], resampling: Resampling::Average, ..Default::default() };

    // Initial build: strictly monotonic progress in [0.0, 1.0].
    let mut progress = Vec::new();
    let sizes = add_overviews_with_progress(name, &opts, &mut |f| {
        progress.push(f);
        true
    })
    .unwrap();
    assert_eq!(sizes, vec![(34, 23)]);
    assert_eq!((progress.first(), progress.last()), (Some(&0.0), Some(&1.0)));
    assert!(progress.windows(2).all(|p| p[0] <= p[1]), "{progress:?}");
    assert!(std::path::Path::new(&format!("{name}.ovr")).is_file());
    assert!(std::path::Path::new(&format!("{name}.msk.ovr")).is_file());

    // Cancelling a rebuild at several progress thresholds preserves both sidecars byte-for-byte.
    let saved = [std::fs::read(format!("{name}.ovr")).unwrap(), std::fs::read(format!("{name}.msk.ovr")).unwrap()];
    let more = OverviewOptions { levels: vec![2, 4], ..opts.clone() };
    for stop in [0.0, 0.3, 0.85, 1.0] {
        let mut calls = Vec::new();
        let err = add_overviews_with_progress(name, &more, &mut |f| {
            calls.push(f);
            f < stop
        })
        .unwrap_err();
        assert!(matches!(err, terrio::Error::Cancelled), "stop={stop}: {err:?}");
        assert!(calls.windows(2).all(|p| p[0] <= p[1]), "stop={stop}: {calls:?}");
        let after = [std::fs::read(format!("{name}.ovr")).unwrap(), std::fs::read(format!("{name}.msk.ovr")).unwrap()];
        assert_eq!(after, saved, "stop={stop}: sidecars mutated on cancel");
    }

    // Complete rebuild adds level 4 cleanly; external delete cleans both `.ovr` and `.msk.ovr`.
    assert_eq!(add_overviews(name, &more).unwrap(), vec![(34, 23), (17, 12)]);
    delete_overviews(name, &DeleteOptions { external: true, ..Default::default() }).unwrap();
    assert!(!std::path::Path::new(&format!("{name}.ovr")).exists());
    assert!(!std::path::Path::new(&format!("{name}.msk.ovr")).exists());
    assert!(png.is_file() && msk.is_file());
}

/// Eager-only formats obey `TERRIO_OVERVIEW_MAX_EAGER_BYTES` before pixel decoding, while lazily
/// read formats bypass the eager budget and stream windows.
#[test]
fn eager_overview_memory_budget_bounds_eager_formats_and_allows_lazy_formats() {
    use terrio::ops::overview::{MAX_EAGER_BYTES_OPTION, OverviewOptions, add_overviews};

    let dir = tempfile::tempdir().unwrap();
    let (w, h) = (32usize, 24usize); // 768 bytes for single-band U8
    let cfg = RasterConfig { cols: w, rows: h, bands: 1, data_type: DataType::U8, ..Default::default() };
    let ds = RasterDataset::new(terrio::Raster::from_data_native(cfg, RasterData::U8(vec![42; w * h])).unwrap(), false);

    // Eager-only format: AAIGrid (always read eagerly into memory).
    let asc = dir.path().join("eager.asc");
    let fcfg = RasterConfig { cols: w, rows: h, bands: 1, data_type: DataType::F32, ..Default::default() };
    let fds = RasterDataset::new(terrio::Raster::from_data_native(fcfg, RasterData::F32(vec![1.5; w * h])).unwrap(), false);
    terrio::write_raster_dataset(&fds, asc.to_str().unwrap(), &RasterWriteOptions::default()).unwrap();
    let asc_bytes = (w * h * 4) as u64; // 3072 bytes

    // Lazy format: VRT over a GeoTIFF.
    let tif = dir.path().join("lazy.tif");
    terrio::write_raster_dataset(&ds, tif.to_str().unwrap(), &RasterWriteOptions::default()).unwrap();
    let vrt = dir.path().join("lazy.vrt");
    write_simple_vrt(&vrt, "lazy.tif", w, h, 1, "Byte");

    let opts = OverviewOptions { external: true, levels: vec![2], ..Default::default() };

    let with_budget = |val: &str, f: &dyn Fn() -> terrio::Result<Vec<(usize, usize)>>| {
        terrio::config::push_scope(HashMap::from([(MAX_EAGER_BYTES_OPTION.to_string(), Some(val.to_string()))]));
        let res = f();
        terrio::config::pop_scope();
        res
    };

    // Budget smaller than eager raster refuses before building `.ovr`.
    let err = with_budget(&(asc_bytes - 1).to_string(), &|| add_overviews(asc.to_str().unwrap(), &opts)).unwrap_err();
    assert!(matches!(&err, terrio::Error::ResourceLimit(m) if m.contains(MAX_EAGER_BYTES_OPTION)), "{err:?}");
    assert!(!std::path::Path::new(&format!("{}.ovr", asc.display())).exists());

    // Budget = 0 refuses all eager-only formats, but lazy VRT still streams and succeeds!
    let err = with_budget("0", &|| add_overviews(asc.to_str().unwrap(), &opts)).unwrap_err();
    assert!(matches!(&err, terrio::Error::ResourceLimit(m) if m.contains(MAX_EAGER_BYTES_OPTION)), "{err:?}");
    assert_eq!(with_budget("0", &|| add_overviews(vrt.to_str().unwrap(), &opts)).unwrap(), vec![(16, 12)]);

    // Exact budget allows the eager raster.
    assert_eq!(with_budget(&asc_bytes.to_string(), &|| add_overviews(asc.to_str().unwrap(), &opts)).unwrap(), vec![(16, 12)]);

    // Invalid budget value fails with InvalidArgument naming the option.
    for bad in ["-1", "256M", "abc"] {
        let err = with_budget(bad, &|| add_overviews(asc.to_str().unwrap(), &opts)).unwrap_err();
        assert!(matches!(&err, terrio::Error::InvalidArgument(m) if m.contains(MAX_EAGER_BYTES_OPTION)), "{bad}: {err:?}");
    }
}

/// A local VRT (including a nested VRT-of-VRT) over an eager-only source propagates
/// `TERRIO_OVERVIEW_MAX_EAGER_BYTES` to its deferred source opens, refusing when `0` or too small
/// and succeeding when the budget covers the eager source.
#[test]
fn vrt_over_eager_source_obeys_overview_eager_memory_budget() {
    use terrio::ops::overview::{MAX_EAGER_BYTES_OPTION, OverviewOptions, add_overviews};

    let dir = tempfile::tempdir().unwrap();
    let (w, h) = (32usize, 24usize);
    let png_bytes = write_eager_asc(&dir.path().join("eager.asc"), w, h, 19);

    let direct_vrt = dir.path().join("direct.vrt");
    write_simple_vrt(&direct_vrt, "eager.asc", w, h, 1, "Float32");
    let nested_vrt = dir.path().join("nested.vrt");
    write_simple_vrt(&nested_vrt, "direct.vrt", w, h, 1, "Float32");

    let opts = OverviewOptions { external: true, levels: vec![2], ..Default::default() };
    let with_budget = |val: &str, path: &std::path::Path| {
        terrio::config::push_scope(HashMap::from([(MAX_EAGER_BYTES_OPTION.to_string(), Some(val.to_string()))]));
        let res = add_overviews(path.to_str().unwrap(), &opts);
        terrio::config::pop_scope();
        res
    };

    for (label, vrt) in [("direct", &direct_vrt), ("nested", &nested_vrt)] {
        let ovr_path = format!("{}.ovr", vrt.display());
        for budget in ["0".to_string(), (png_bytes - 1).to_string()] {
            let err = with_budget(&budget, vrt).unwrap_err();
            assert!(
                matches!(&err, terrio::Error::ResourceLimit(m) if m.contains(MAX_EAGER_BYTES_OPTION)),
                "{label} budget={budget}: {err:?}"
            );
            assert!(!std::path::Path::new(&ovr_path).exists(), "{label} budget={budget}: .ovr must not be created");
        }
        assert_eq!(with_budget(&png_bytes.to_string(), vrt).unwrap(), vec![(16, 12)], "{label}: exact budget");
        assert!(std::path::Path::new(&ovr_path).is_file(), "{label}: .ovr created");
    }
}

/// `TERRIO_OVERVIEW_MAX_EAGER_BYTES` bounds the eager sources a VRT holds open together, not
/// each source alone: a mosaic of two eager AAIGrids builds under a budget that fits one of them, and
/// gives the same overview as an unconstrained build, whether the VRT is named `.vrt` or
/// identified by its content.
#[test]
fn eager_budget_bounds_a_vrt_mosaic_of_eager_sources_as_a_whole() {
    use terrio::ops::overview::{MAX_EAGER_BYTES_OPTION, OverviewOptions, add_overviews};

    let dir = tempfile::tempdir().unwrap();
    let (w, h) = (16usize, 12usize);
    let one_source = write_eager_asc(&dir.path().join("left.asc"), w, h, 3);
    write_eager_asc(&dir.path().join("right.asc"), w, h, 7);
    let source = |file: &str, x: usize| {
        format!(
            r#"<SimpleSource><SourceFilename relativeToVRT="1">{file}</SourceFilename><SourceBand>1</SourceBand><SrcRect xOff="0" yOff="0" xSize="{w}" ySize="{h}"/><DstRect xOff="{x}" yOff="0" xSize="{w}" ySize="{h}"/></SimpleSource>"#
        )
    };
    let xml = format!(
        r#"<VRTDataset rasterXSize="{}" rasterYSize="{h}"><VRTRasterBand dataType="Float32" band="1">{}{}</VRTRasterBand></VRTDataset>"#,
        2 * w,
        source("left.asc", 0),
        source("right.asc", w)
    );
    let (bounded, unbounded) = (dir.path().join("bounded.vrt"), dir.path().join("unbounded.vrt"));
    // Named otherwise, a VRT is identified by its content, and bounded the same.
    let by_content = dir.path().join("bounded.xml");
    for path in [&bounded, &unbounded, &by_content] {
        std::fs::write(path, &xml).unwrap();
    }
    let opts = OverviewOptions { external: true, levels: vec![2], ..Default::default() };
    let build = |vrt: &std::path::Path, budget: u64| {
        terrio::config::push_scope(HashMap::from([(MAX_EAGER_BYTES_OPTION.to_string(), Some(budget.to_string()))]));
        let res = add_overviews(vrt.to_str().unwrap(), &opts);
        terrio::config::pop_scope();
        res
    };
    assert_eq!(build(&bounded, one_source).unwrap(), vec![(w, h / 2)]);
    assert_eq!(build(&unbounded, 4 * one_source).unwrap(), vec![(w, h / 2)]);
    let level = |vrt: &std::path::Path| {
        let mut r = terrio::LazyRaster::open(&format!("{}.ovr", vrt.display())).unwrap();
        r.read_window(Window::full(w, h / 2), &WindowOptions { bands: vec![1], overview: None }).unwrap().raster.data.to_f64_vec()
    };
    assert_eq!(level(&bounded), level(&unbounded));
    assert_eq!(build(&by_content, one_source).unwrap(), vec![(w, h / 2)]);
    assert_eq!(level(&by_content), level(&unbounded));
    // A nested VRT holding one source closes with the outer VRT's cache to make room.
    std::fs::write(
        dir.path().join("left.vrt"),
        format!(
            r#"<VRTDataset rasterXSize="{w}" rasterYSize="{h}"><VRTRasterBand dataType="Float32" band="1">{}</VRTRasterBand></VRTDataset>"#,
            source("left.asc", 0)
        ),
    )
    .unwrap();
    let nested = dir.path().join("nested.vrt");
    std::fs::write(&nested, xml.replace("left.asc", "left.vrt")).unwrap();
    assert_eq!(build(&nested, one_source).unwrap(), vec![(w, h / 2)]);
    assert_eq!(level(&nested), level(&unbounded));
    // A source larger than the whole budget is still refused.
    let err = build(&bounded, one_source - 1).unwrap_err();
    assert!(matches!(&err, terrio::Error::ResourceLimit(m) if m.contains(MAX_EAGER_BYTES_OPTION)), "{err:?}");
}

/// The items of a `STACIT:` mosaic a VRT reads are opened under `TERRIO_OVERVIEW_MAX_EAGER_BYTES`:
/// an eager item larger than the budget is refused, and builds once the budget covers it.
#[test]
fn eager_budget_bounds_stacit_mosaic_items_behind_a_vrt() {
    use terrio::ops::overview::{MAX_EAGER_BYTES_OPTION, OverviewOptions, add_overviews};

    let dir = tempfile::tempdir().unwrap();
    let (w, h) = (16usize, 12usize);
    let png = dir.path().join("item.asc");
    let item_bytes = write_eager_asc(&png, w, h, 5);
    let cell = 1.0 / 1024.0;
    let (west, north) = (10.0, 48.0);
    let (east, south) = (west + w as f64 * cell, north - h as f64 * cell);
    let items = serde_json::json!({"type": "FeatureCollection", "links": [], "features": [{
        "type": "Feature", "stac_version": "1.0.0", "id": "x0", "collection": "c",
        "stac_extensions": ["https://stac-extensions.github.io/projection/v1.1.0/schema.json"],
        "properties": {"datetime": "2024-01-01T00:00:00Z", "proj:epsg": 4326},
        "geometry": {"type": "Polygon", "coordinates": [[[west, south], [east, south], [east, north], [west, north], [west, south]]]},
        "bbox": [west, south, east, north], "links": [],
        "assets": {"data": {"href": png.to_str().unwrap(), "type": "application/octet-stream", "roles": ["data"],
            "proj:shape": [h, w], "proj:transform": [cell, 0.0, west, 0.0, -cell, north, 0.0, 0.0, 1.0]}}
    }]});
    let items_path = dir.path().join("items.json");
    std::fs::write(&items_path, items.to_string()).unwrap();
    let mosaic = format!("STACIT:&quot;{}&quot;:asset=data", items_path.display());
    let vrt = dir.path().join("stacit.vrt");
    std::fs::write(
        &vrt,
        format!(
            r#"<VRTDataset rasterXSize="{w}" rasterYSize="{h}"><VRTRasterBand dataType="Float32" band="1"><SimpleSource><SourceFilename relativeToVRT="0">{mosaic}</SourceFilename><SourceBand>1</SourceBand><SrcRect xOff="0" yOff="0" xSize="{w}" ySize="{h}"/><DstRect xOff="0" yOff="0" xSize="{w}" ySize="{h}"/></SimpleSource></VRTRasterBand></VRTDataset>"#
        ),
    )
    .unwrap();
    let opts = OverviewOptions { external: true, levels: vec![2], ..Default::default() };
    let build = |budget: u64| {
        terrio::config::push_scope(HashMap::from([(MAX_EAGER_BYTES_OPTION.to_string(), Some(budget.to_string()))]));
        let res = add_overviews(vrt.to_str().unwrap(), &opts);
        terrio::config::pop_scope();
        res
    };
    let err = build(item_bytes - 1).unwrap_err();
    assert!(matches!(&err, terrio::Error::ResourceLimit(m) if m.contains(MAX_EAGER_BYTES_OPTION)), "{err:?}");
    assert_eq!(build(item_bytes).unwrap(), vec![(w / 2, h / 2)]);
}

/// Internal overviews of a Float32 GeoTIFF compare nodata in Float32, as GDAL 3.13.3's
/// `GDALRegenerateOverviewsEx` does for every driver: samples stored as `0.1f32` are nodata for a
/// declared nodata of `0.1`, so the average skips them (`gdaladdo -r average` gives 2 here, not
/// the 1.05 of comparing in f64).
#[test]
fn float32_geotiff_internal_overviews_compare_nodata_in_float32() {
    use terrio::ops::Resampling;
    use terrio::ops::overview::{OverviewOptions, add_overviews};

    let dir = tempfile::tempdir().unwrap();
    let tif = dir.path().join("f32_nodata.tif");
    let nd = 0.1f32;
    let cfg = RasterConfig { cols: 2, rows: 2, bands: 1, data_type: DataType::F32, nodata: 0.1, ..Default::default() };
    let r = terrio::Raster::from_data_native(cfg, RasterData::F32(vec![nd, nd, 1.0, 3.0])).unwrap();
    terrio::write_raster_dataset(&RasterDataset::new(r, true), tif.to_str().unwrap(), &RasterWriteOptions::default()).unwrap();
    let opts = OverviewOptions { levels: vec![2], resampling: Resampling::Average, ..Default::default() };
    assert_eq!(add_overviews(tif.to_str().unwrap(), &opts).unwrap(), vec![(1, 1)]);
    let mut lazy = terrio::LazyRaster::open(tif.to_str().unwrap()).unwrap();
    assert_eq!(lazy.band_nodata(1), Some(0.1));
    let level = lazy.read_window(Window::full(1, 1), &WindowOptions { bands: vec![1], overview: Some(0) }).unwrap();
    assert_eq!(level.raster.data.to_f64_vec(), vec![2.0]);
}

/// An in-place refresh of a paletted GeoTIFF's internal overviews refuses `Average`, as building
/// them does (GDAL averages palette colors, not indices), leaving the file unchanged.
#[test]
fn paletted_geotiff_internal_refresh_refuses_average() {
    use terrio::ops::Resampling;
    use terrio::ops::overview::{OverviewOptions, RefreshOptions, add_overviews, refresh_overviews};

    let dir = tempfile::tempdir().unwrap();
    let tif = dir.path().join("pal.tif");
    let (w, h) = (8usize, 6usize);
    let cfg = RasterConfig { cols: w, rows: h, bands: 1, data_type: DataType::U8, ..Default::default() };
    let mut ds = RasterDataset::new(
        terrio::Raster::from_data_native(cfg, RasterData::U8((0..w * h).map(|i| (i % 4) as u8).collect())).unwrap(),
        false,
    );
    ds.color_table = vec![[255, 0, 0, 255], [0, 255, 0, 255], [0, 0, 255, 255], [255, 255, 0, 255]];
    let name = tif.to_str().unwrap();
    terrio::write_raster_dataset(&ds, name, &RasterWriteOptions::default()).unwrap();
    let average = OverviewOptions { levels: vec![2], resampling: Resampling::Average, ..Default::default() };
    assert!(matches!(add_overviews(name, &average), Err(terrio::Error::Unsupported(_))));
    let nearest = OverviewOptions { levels: vec![2], resampling: Resampling::Nearest, ..Default::default() };
    assert_eq!(add_overviews(name, &nearest).unwrap(), vec![(4, 3)]);
    let saved = std::fs::read(&tif).unwrap();
    let err = refresh_overviews(name, &RefreshOptions { resampling: Some(Resampling::Average), ..Default::default() }).unwrap_err();
    assert!(matches!(&err, terrio::Error::Unsupported(m) if m.contains("palette")), "{err:?}");
    assert_eq!(std::fs::read(&tif).unwrap(), saved);
    assert_eq!(
        refresh_overviews(name, &RefreshOptions { resampling: Some(Resampling::Mode), ..Default::default() }).unwrap(),
        vec![(4, 3)]
    );
}

/// Refreshing external overviews of a palette raster refuses `Average` without modifying the
/// existing `.ovr`, while `Nearest` and `Mode` refreshes succeed and keep the ColorMap.
#[test]
fn palette_overview_refresh_refuses_average_and_allows_nearest_and_mode() {
    use terrio::ops::Resampling;
    use terrio::ops::overview::{OverviewOptions, RefreshOptions, add_overviews, refresh_overviews};

    let dir = tempfile::tempdir().unwrap();
    let (w, h) = (32usize, 24usize);
    let palette = [[255, 0, 0, 255], [0, 255, 0, 255], [0, 0, 255, 255], [255, 255, 0, 255]];
    let write_pal_png = |path: &std::path::Path, values: &[u8]| {
        let file = std::io::BufWriter::new(std::fs::File::create(path).unwrap());
        let mut enc = png::Encoder::new(file, w as u32, h as u32);
        enc.set_color(png::ColorType::Indexed);
        enc.set_depth(png::BitDepth::Eight);
        enc.set_palette(palette.iter().flat_map(|c| [c[0], c[1], c[2]]).collect::<Vec<u8>>());
        let mut writer = enc.write_header().unwrap();
        writer.write_image_data(values).unwrap();
        writer.finish().unwrap();
    };

    let png = dir.path().join("pal_refresh.png");
    let initial: Vec<u8> = (0..w * h).map(|i| (i % 4) as u8).collect();
    write_pal_png(&png, &initial);
    let name = png.to_str().unwrap();
    let ovr_path = format!("{name}.ovr");

    assert_eq!(
        add_overviews(name, &OverviewOptions { external: true, levels: vec![2, 4], resampling: Resampling::Nearest, ..Default::default() })
            .unwrap(),
        vec![(16, 12), (8, 6)]
    );
    let saved_ovr = std::fs::read(&ovr_path).unwrap();

    // Average refresh must fail with Unsupported before touching `.ovr`.
    let avg_err = refresh_overviews(name, &RefreshOptions { external: true, resampling: Some(Resampling::Average), ..Default::default() })
        .unwrap_err();
    assert!(matches!(&avg_err, terrio::Error::Unsupported(m) if m.contains("palette")), "{avg_err:?}");
    assert_eq!(std::fs::read(&ovr_path).unwrap(), saved_ovr, ".ovr must remain unchanged on refused average refresh");

    // Mutate the source image and verify Nearest and Mode refreshes succeed and preserve ColorMap.
    let updated: Vec<u8> = vec![2; w * h];
    write_pal_png(&png, &updated);
    for method in [Resampling::Nearest, Resampling::Mode] {
        let sizes = refresh_overviews(name, &RefreshOptions { external: true, resampling: Some(method), ..Default::default() }).unwrap();
        assert_eq!(sizes, vec![(16, 12), (8, 6)]);
        let mut r = terrio::LazyRaster::open(name).unwrap();
        let ovr_data = r.read_window(Window::full(16, 12), &WindowOptions { bands: vec![1], overview: Some(0) }).unwrap();
        assert_eq!(ovr_data.raster.data.to_f64_vec(), vec![2.0; 16 * 12]);
        let mut ovr = terrio::LazyRaster::open(&ovr_path).unwrap();
        assert_eq!(ovr.header().band_color_interp(1), "Palette");
        assert_eq!(&ovr.read().unwrap().color_table[..4], &palette[..]);
    }
}

/// Whole external overview refresh rebuilds `.msk.ovr` alongside `.ovr` when a `.msk` sidecar
/// exists, keeping overview validity masks synchronized after the full-resolution `.msk` changes.
#[test]
fn external_overview_refresh_synchronizes_msk_ovr_sidecar() {
    use terrio::ops::Resampling;
    use terrio::ops::overview::{OverviewOptions, RefreshOptions, add_overviews, refresh_overviews};

    let dir = tempfile::tempdir().unwrap();
    let (w, h) = (32usize, 24usize);
    let rgb_pixels: Vec<u8> = (0..3 * w * h).map(|i| ((i * 17 + 11) % 251) as u8).collect();
    let cfg = RasterConfig { cols: w, rows: h, bands: 3, data_type: DataType::U8, ..Default::default() };
    let ds = RasterDataset::new(terrio::Raster::from_data_native(cfg, RasterData::U8(rgb_pixels)).unwrap(), false);
    let png = dir.path().join("masked_refresh.png");
    terrio::write_raster_dataset(&ds, png.to_str().unwrap(), &RasterWriteOptions::default()).unwrap();

    let msk = dir.path().join("masked_refresh.png.msk");
    let write_mask = |vals: Vec<u8>| {
        let mask_cfg = RasterConfig {
            cols: w,
            rows: h,
            bands: 1,
            data_type: DataType::U8,
            metadata: vec![("INTERNAL_MASK_FLAGS_1".into(), "2".into())],
            ..Default::default()
        };
        let mask_ds = RasterDataset::new(terrio::Raster::from_data_native(mask_cfg, RasterData::U8(vals)).unwrap(), false);
        let tmp = dir.path().join("tmp_mask.tif");
        terrio::write_raster_dataset(&mask_ds, tmp.to_str().unwrap(), &RasterWriteOptions::default()).unwrap();
        std::fs::rename(&tmp, &msk).unwrap();
    };

    // Initially top half is invalid (0) and bottom half is valid (255).
    write_mask((0..w * h).map(|i| if (i / w) < h / 2 { 0 } else { 255 }).collect());

    let name = png.to_str().unwrap();
    assert_eq!(
        add_overviews(name, &OverviewOptions { external: true, levels: vec![2, 4], resampling: Resampling::Average, ..Default::default() })
            .unwrap(),
        vec![(16, 12), (8, 6)]
    );
    assert!(std::path::Path::new(&format!("{name}.ovr")).is_file());
    assert!(std::path::Path::new(&format!("{name}.msk.ovr")).is_file());

    // Confirm initial overview masks reflect top=0, bottom=255.
    {
        let mut r = terrio::LazyRaster::open(name).unwrap();
        let m0 = r.read_level_mask(Window::full(16, 12), Some(0)).unwrap().unwrap();
        assert!(m0[..16 * 6].iter().all(|&v| v == 0));
        assert!(m0[16 * 6..].iter().all(|&v| v == 255));
        let m1 = r.read_level_mask(Window::full(8, 6), Some(1)).unwrap().unwrap();
        assert!(m1[..8 * 3].iter().all(|&v| v == 0));
        assert!(m1[8 * 3..].iter().all(|&v| v == 255));
    }

    // Flip `.msk` so top half is valid (255) and bottom half is invalid (0), then refresh whole.
    write_mask((0..w * h).map(|i| if (i / w) < h / 2 { 255 } else { 0 }).collect());
    assert_eq!(refresh_overviews(name, &RefreshOptions { external: true, ..Default::default() }).unwrap(), vec![(16, 12), (8, 6)]);

    // Reopen and verify both overview levels' masks in `.msk.ovr` reflect the updated `.msk`.
    {
        let mut r = terrio::LazyRaster::open(name).unwrap();
        let m0 = r.read_level_mask(Window::full(16, 12), Some(0)).unwrap().unwrap();
        assert!(m0[..16 * 6].iter().all(|&v| v == 255), "level 0 top half should now be valid");
        assert!(m0[16 * 6..].iter().all(|&v| v == 0), "level 0 bottom half should now be invalid");
        let m1 = r.read_level_mask(Window::full(8, 6), Some(1)).unwrap().unwrap();
        assert!(m1[..8 * 3].iter().all(|&v| v == 255), "level 1 top half should now be valid");
        assert!(m1[8 * 3..].iter().all(|&v| v == 0), "level 1 bottom half should now be invalid");
    }

    // Refreshing only level 2 updates level 0's mask while keeping level 1's mask intact.
    write_mask(vec![255; w * h]);
    assert_eq!(refresh_overviews(name, &RefreshOptions { external: true, levels: vec![2], ..Default::default() }).unwrap(), vec![(16, 12)]);
    {
        let mut r = terrio::LazyRaster::open(name).unwrap();
        let m0 = r.read_level_mask(Window::full(16, 12), Some(0)).unwrap().unwrap();
        assert!(m0.iter().all(|&v| v == 255), "level 0 should now be all valid");
        let m1 = r.read_level_mask(Window::full(8, 6), Some(1)).unwrap().unwrap();
        assert!(m1[..8 * 3].iter().all(|&v| v == 255) && m1[8 * 3..].iter().all(|&v| v == 0), "level 1 mask should be preserved");
    }

    // Without a `.msk.ovr`, a refresh rewrites the `.ovr` alone and creates no `.msk.ovr`, even
    // when the `.msk` holds internal overviews (whose external ones could not be added).
    std::fs::remove_file(format!("{name}.msk.ovr")).unwrap();
    let mask_cfg = RasterConfig { cols: w, rows: h, bands: 1, data_type: DataType::U8, ..Default::default() };
    let mask_ds = RasterDataset::new(terrio::Raster::from_data_native(mask_cfg, RasterData::U8(vec![255; w * h])).unwrap(), false);
    let tmp = dir.path().join("tmp_mask_ovr.tif");
    let with_overviews = RasterWriteOptions { overviews: vec![2], ..Default::default() };
    terrio::write_raster_dataset(&mask_ds, tmp.to_str().unwrap(), &with_overviews).unwrap();
    std::fs::rename(&tmp, &msk).unwrap();
    assert_eq!(refresh_overviews(name, &RefreshOptions { external: true, ..Default::default() }).unwrap(), vec![(16, 12), (8, 6)]);
    assert!(!std::path::Path::new(&format!("{name}.msk.ovr")).exists());
}

/// An external refresh over an extent rewrites the `.ovr` there and leaves the `.msk.ovr` as it
/// is, so the mask's levels outside the extent keep their pixels.
#[test]
fn external_refresh_over_an_extent_leaves_the_msk_ovr() {
    use terrio::ops::overview::{OverviewOptions, RefreshOptions, add_overviews, refresh_overviews};

    let dir = tempfile::tempdir().unwrap();
    let (w, h) = (32usize, 24usize);
    let tif = dir.path().join("masked.tif");
    write(&tif, w, h, |i| (i % 13) as u8, Vec::new());
    let msk = dir.path().join("masked.tif.msk");
    let write_mask = |valid: u8| {
        let cfg = RasterConfig {
            cols: w,
            rows: h,
            bands: 1,
            data_type: DataType::U8,
            metadata: vec![("INTERNAL_MASK_FLAGS_1".into(), "2".into())],
            ..Default::default()
        };
        let ds = RasterDataset::new(terrio::Raster::from_data_native(cfg, RasterData::U8(vec![valid; w * h])).unwrap(), false);
        let tmp = dir.path().join("tmp_mask.tif");
        terrio::write_raster_dataset(&ds, tmp.to_str().unwrap(), &RasterWriteOptions::default()).unwrap();
        std::fs::rename(&tmp, &msk).unwrap();
    };
    write_mask(255);
    let name = tif.to_str().unwrap();
    assert_eq!(add_overviews(name, &OverviewOptions { external: true, levels: vec![2], ..Default::default() }).unwrap(), vec![(16, 12)]);
    let msk_ovr = format!("{name}.msk.ovr");
    let saved = std::fs::read(&msk_ovr).unwrap();
    write_mask(0);
    let bounds = terrio::LazyRaster::open(name).unwrap().level_geo_transform(None).unwrap();
    let (x0, y0) = (bounds[0], bounds[3]);
    let bbox = [x0, y0 + 4.0 * bounds[5], x0 + 4.0 * bounds[1], y0];
    let options =
        RefreshOptions { external: true, bbox: vec![[bbox[0], bbox[1].min(bbox[3]), bbox[2], bbox[1].max(bbox[3])]], ..Default::default() };
    assert_eq!(refresh_overviews(name, &options).unwrap(), vec![(16, 12)]);
    assert_eq!(std::fs::read(&msk_ovr).unwrap(), saved);
}

/// Live GDAL 3.13.3 parity test: compares Terrio's external `.ovr` (and `.msk.ovr`) against
/// `gdaladdo -ro -r average|mode|nearest` across VRT, PNG (RGB, RGBA, masked), JPEG, JP2 (RGB and RGBA), and
/// Imagine (`.img`) on odd-sized multi-level fixtures with nodata and masks.
#[test]
#[ignore = "requires gdaladdo, gdalinfo, gdal_translate and GDAL Python bindings"]
fn gdal_parity_for_external_overviews_across_formats() {
    use std::process::Command;
    use terrio::ops::Resampling;
    use terrio::ops::overview::{OverviewOptions, add_overviews};

    let gdal_bin = std::env::var("TERRIO_GDAL_BIN").unwrap_or_default();
    let tool = |name: &str| {
        if gdal_bin.is_empty() { name.to_string() } else { std::path::Path::new(&gdal_bin).join(name).to_string_lossy().into_owned() }
    };
    // Runs a program as named; GDAL's programs are named through `tool`.
    let run_program = |exe: &str, args: &[&str]| {
        let out = Command::new(exe).args(args).output().unwrap_or_else(|e| panic!("{exe}: {e}"));
        assert!(out.status.success(), "{exe} {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        out.stdout
    };
    let run = |exe: &str, args: &[&str]| run_program(&tool(exe), args);

    let dir = tempfile::tempdir().unwrap();
    let (w, h) = (257usize, 193usize);
    let levels_expected = vec![(129, 97), (65, 49), (33, 25)];

    // Generate clean odd-sized fixtures via GDAL Python so we cover VRT, PNG (RGB, RGBA, masked),
    // JPEG, JP2 (lossless), and Imagine (.img) Float32 with nodata.
    let py_script = format!(
        r#"
import os, numpy as np
from osgeo import gdal
gdal.UseExceptions()
import sys
td = sys.argv[1]
w, h = {w}, {h}

# 1. VRT: 2-band Float32 with nodata -9999 and -0.1 mixed
tif_f = os.path.join(td, "src_f32.tif")
ds = gdal.GetDriverByName("GTiff").Create(tif_f, w, h, 2, gdal.GDT_Float32)
ds.SetGeoTransform([100.0, 2.0, 0.0, 500.0, 0.0, -2.0])
for b in range(2):
    arr = ((np.arange(w*h).reshape(h, w) * (b + 1) * 13 + b * 7) % 1009).astype(np.float32) * 0.25 - 50.0
    arr[::7, ::9] = -9999.0
    ds.GetRasterBand(b + 1).SetNoDataValue(-9999.0)
    ds.GetRasterBand(b + 1).WriteArray(arr)
ds = None
for tag in ["gd", "tr"]:
    gdal.BuildVRT(os.path.join(td, f"mosaic_{{tag}}.vrt"), [tif_f]).FlushCache()

# 2. RGB U8 base -> PNG, JPEG, JP2 (lossless)
mem_rgb = gdal.GetDriverByName("MEM").Create("", w, h, 3, gdal.GDT_Byte)
for b in range(3):
    arr = ((np.arange(w*h).reshape(h, w) * (b + 2) * 37 + b * 13) % 256).astype(np.uint8)
    mem_rgb.GetRasterBand(b + 1).WriteArray(arr)
for tag in ["gd", "tr"]:
    gdal.GetDriverByName("PNG").CreateCopy(os.path.join(td, f"rgb_{{tag}}.png"), mem_rgb)
    gdal.GetDriverByName("JPEG").CreateCopy(os.path.join(td, f"rgb_{{tag}}.jpg"), mem_rgb)
    gdal.GetDriverByName("JP2OpenJPEG").CreateCopy(os.path.join(td, f"rgb_{{tag}}.jp2"), mem_rgb, options=["QUALITY=100", "REVERSIBLE=YES"])

# 3. RGBA PNG with alpha=0 pixels
mem_rgba = gdal.GetDriverByName("MEM").Create("", w, h, 4, gdal.GDT_Byte)
for b in range(3):
    arr = ((np.arange(w*h).reshape(h, w) * (b + 2) * 31 + b * 17) % 256).astype(np.uint8)
    mem_rgba.GetRasterBand(b + 1).WriteArray(arr)
alpha = np.full((h, w), 255, dtype=np.uint8)
alpha[::5, ::6] = 0
mem_rgba.GetRasterBand(4).WriteArray(alpha)
mem_rgba.GetRasterBand(4).SetColorInterpretation(gdal.GCI_AlphaBand)
for tag in ["gd", "tr"]:
    gdal.GetDriverByName("PNG").CreateCopy(os.path.join(td, f"rgba_{{tag}}.png"), mem_rgba)
    gdal.GetDriverByName("JP2OpenJPEG").CreateCopy(os.path.join(td, f"rgba_{{tag}}.jp2"), mem_rgba, options=["QUALITY=100", "REVERSIBLE=YES"])

# 4. Masked PNG (RGB PNG + .msk sidecar)
mask = np.full((h, w), 255, dtype=np.uint8)
mask[:40, :50] = 0
mask[::8, ::5] = 0
for tag in ["gd", "tr"]:
    p = os.path.join(td, f"masked_{{tag}}.png")
    gdal.GetDriverByName("PNG").CreateCopy(p, mem_rgb)
    d = gdal.Open(p, gdal.GA_ReadOnly)
    d.CreateMaskBand(gdal.GMF_PER_DATASET)
    d.GetRasterBand(1).GetMaskBand().WriteArray(mask)
    d = None

# 5. Imagine (.img) Float32 with nodata -9999
for tag in ["gd", "tr"]:
    p = os.path.join(td, f"dem_{{tag}}.img")
    d = gdal.GetDriverByName("HFA").Create(p, w, h, 1, gdal.GDT_Float32)
    arr = ((np.arange(w*h).reshape(h, w) * 17 + 5) % 997).astype(np.float32) * 0.5 - 100.0
    arr[::6, ::7] = -9999.0
    d.GetRasterBand(1).SetNoDataValue(-9999.0)
    d.GetRasterBand(1).WriteArray(arr)
    d = None

# 6. VRT with internal <MaskBand> (wrapping a GeoTIFF with an internal per-dataset mask)
tif_m = os.path.join(td, "intmask_src.tif")
dm = gdal.GetDriverByName("GTiff").Create(tif_m, w, h, 1, gdal.GDT_Byte, options=["TILED=YES"])
dm.SetGeoTransform([0.0, 1.0, 0.0, float(h), 0.0, -1.0])
dm.GetRasterBand(1).WriteArray(((np.arange(w*h).reshape(h, w) * 19 + 3) % 256).astype(np.uint8))
gdal.SetConfigOption("GDAL_TIFF_INTERNAL_MASK", "YES")
dm.CreateMaskBand(gdal.GMF_PER_DATASET)
dm.GetRasterBand(1).GetMaskBand().WriteArray(mask)
dm = None
gdal.SetConfigOption("GDAL_TIFF_INTERNAL_MASK", None)
for tag in ["gd", "tr"]:
    gdal.BuildVRT(os.path.join(td, f"vrtmask_{{tag}}.vrt"), [tif_m]).FlushCache()

# 7. Paletted PNG (4-entry palette)
mem_pal = gdal.GetDriverByName("MEM").Create("", w, h, 1, gdal.GDT_Byte)
mem_pal.GetRasterBand(1).WriteArray(((np.arange(w*h).reshape(h, w) * 3 + 1) % 4).astype(np.uint8))
ct = gdal.ColorTable()
ct.SetColorEntry(0, (255, 0, 0, 255))
ct.SetColorEntry(1, (0, 255, 0, 255))
ct.SetColorEntry(2, (0, 0, 255, 255))
ct.SetColorEntry(3, (255, 255, 0, 255))
mem_pal.GetRasterBand(1).SetColorTable(ct)
for tag in ["gd", "tr"]:
    gdal.GetDriverByName("PNG").CreateCopy(os.path.join(td, f"pal_{{tag}}.png"), mem_pal)

# 8. ENVI Float32 with -0.1 nodata
for tag in ["gd", "tr"]:
    p = os.path.join(td, f"envi_{{tag}}.bin")
    d = gdal.GetDriverByName("ENVI").Create(p, w, h, 1, gdal.GDT_Float32)
    arr = ((np.arange(w*h).reshape(h, w) * 11 + 2) % 503).astype(np.float32) * 0.25
    arr[::5, ::7] = -0.1
    d.GetRasterBand(1).SetNoDataValue(-0.1)
    d.GetRasterBand(1).WriteArray(arr)
    d = None
"#
    );
    let python = gdal_python();
    run_program(&python, &["-c", &py_script, dir.path().to_str().unwrap()]);

    let formats = [
        ("vrt", "mosaic", "vrt", 2, DataType::F32, false, false),
        ("vrt_maskband", "vrtmask", "vrt", 1, DataType::U8, false, false),
        ("png_rgb", "rgb", "png", 3, DataType::U8, false, false),
        ("jpg_rgb", "rgb", "jpg", 3, DataType::U8, false, false),
        ("jp2_rgb", "rgb", "jp2", 3, DataType::U8, false, false),
        ("png_rgba", "rgba", "png", 4, DataType::U8, false, false),
        ("jp2_rgba", "rgba", "jp2", 4, DataType::U8, false, false),
        ("png_masked", "masked", "png", 3, DataType::U8, true, false),
        ("png_palette", "pal", "png", 1, DataType::U8, false, true),
        ("imagine", "dem", "img", 1, DataType::F32, false, false),
        ("envi_f32", "envi", "bin", 1, DataType::F32, false, false),
    ];

    for (label, stem, ext, bands, dtype, has_msk, is_palette) in formats {
        let methods: &[(Resampling, &str)] = if is_palette {
            &[(Resampling::Mode, "mode"), (Resampling::Nearest, "nearest")]
        } else {
            &[(Resampling::Average, "average"), (Resampling::Mode, "mode"), (Resampling::Nearest, "nearest")]
        };
        for &(method, gdal_method) in methods {
            for comp in ["NONE", "DEFLATE"] {
                let gd = dir.path().join(format!("{stem}_gd.{ext}"));
                let tr = dir.path().join(format!("{stem}_tr.{ext}"));
                for base in [&gd, &tr] {
                    let _ = std::fs::remove_file(format!("{}.ovr", base.display()));
                    let _ = std::fs::remove_file(format!("{}.msk.ovr", base.display()));
                }
                let (gd_s, tr_s) = (gd.to_str().unwrap(), tr.to_str().unwrap());
                run("gdaladdo", &["-q", "-ro", "-r", gdal_method, "--config", "COMPRESS_OVERVIEW", comp, gd_s, "2", "4", "8"]);
                let opts = OverviewOptions {
                    external: true,
                    levels: vec![2, 4, 8],
                    resampling: method,
                    compression: Some(comp.into()),
                    ..Default::default()
                };
                assert_eq!(add_overviews(tr_s, &opts).unwrap(), levels_expected, "{label} {gdal_method} {comp}");

                // Confirm GDAL reads Terrio's `.ovr` sidecar natively with the exact same overview count & sizes.
                let info: serde_json::Value = serde_json::from_slice(&run("gdalinfo", &["-json", tr_s])).unwrap();
                let ovrs = info["bands"][0]["overviews"].as_array().unwrap();
                assert_eq!(ovrs.len(), 3, "{label} {gdal_method} {comp}");
                for (i, &(ow, oh)) in levels_expected.iter().enumerate() {
                    assert_eq!(ovrs[i]["size"], serde_json::json!([ow, oh]), "{label} {gdal_method} {comp} level {i}");
                }

                // Compare every level & band between GDAL's `.ovr` and Terrio's `.ovr`.
                let mut gd_ovr = terrio::LazyRaster::open(&format!("{gd_s}.ovr")).unwrap();
                let mut tr_ovr = terrio::LazyRaster::open(&format!("{tr_s}.ovr")).unwrap();
                assert_eq!((gd_ovr.width(), gd_ovr.height()), (tr_ovr.width(), tr_ovr.height()));
                assert_eq!(gd_ovr.overviews(), tr_ovr.overviews());
                assert_eq!(gd_ovr.band_count(), bands);
                assert_eq!(tr_ovr.band_count(), bands);
                let tol = if dtype == DataType::F32 { 1e-4 } else { 0.0 };
                let mut max_diff = 0.0_f64;
                for (i, &(ow, oh)) in levels_expected.iter().enumerate() {
                    let level = i.checked_sub(1);
                    let win = Window::full(ow, oh);
                    let g = gd_ovr.read_window(win, &WindowOptions { bands: Vec::new(), overview: level }).unwrap();
                    let t = tr_ovr.read_window(win, &WindowOptions { bands: Vec::new(), overview: level }).unwrap();
                    let gv = g.raster.data.to_f64_vec();
                    let tv = t.raster.data.to_f64_vec();
                    assert_eq!(gv.len(), tv.len(), "{label} {gdal_method} {comp} level {i}");
                    for (px, (a, b)) in gv.iter().zip(tv.iter()).enumerate() {
                        let d = (a - b).abs();
                        if d > max_diff {
                            max_diff = d;
                        }
                        assert!(d <= tol, "{label} {gdal_method} {comp} level {i} pixel {px}: gdal={a} vs terrio={b}");
                    }
                }
                if has_msk {
                    let mut gd_m = terrio::LazyRaster::open(&format!("{gd_s}.msk.ovr")).unwrap();
                    let mut tr_m = terrio::LazyRaster::open(&format!("{tr_s}.msk.ovr")).unwrap();
                    for (i, &(ow, oh)) in levels_expected.iter().enumerate() {
                        let level = i.checked_sub(1);
                        let win = Window::full(ow, oh);
                        let g = gd_m.read_window(win, &WindowOptions { bands: Vec::new(), overview: level }).unwrap();
                        let t = tr_m.read_window(win, &WindowOptions { bands: Vec::new(), overview: level }).unwrap();
                        assert_eq!(g.raster.data.to_f64_vec(), t.raster.data.to_f64_vec(), "{label} {gdal_method} {comp} mask level {i}");
                    }
                }
                eprintln!("PARITY OK: {label:12} {gdal_method:7} {comp:7} max_abs_diff={max_diff:e}");
            }
        }
    }

    // Verify updating an existing GDAL-built `.ovr` (rebuilding level 2 and adding level 8) on VRT & PNG.
    for (stem, ext) in [("mosaic", "vrt"), ("rgb", "png")] {
        let p = dir.path().join(format!("{stem}_gd.{ext}"));
        let p_s = p.to_str().unwrap();
        let _ = std::fs::remove_file(format!("{p_s}.ovr"));
        run("gdaladdo", &["-q", "-ro", "-r", "average", p_s, "2", "4"]);
        let updated = add_overviews(
            p_s,
            &OverviewOptions { external: true, levels: vec![2, 8], resampling: Resampling::Average, ..Default::default() },
        )
        .unwrap();
        assert_eq!(updated, levels_expected, "update existing GDAL .ovr for {stem}.{ext}");
        let info: serde_json::Value = serde_json::from_slice(&run("gdalinfo", &["-json", p_s])).unwrap();
        assert_eq!(info["bands"][0]["overviews"].as_array().unwrap().len(), 3);
    }
}

/// External JPEG and JPEG XL overviews of JPEG 2000 sources of 2, 4 and 5 bands against
/// `gdaladdo -ro` (reference: GDAL 3.13.3, `JP2OpenJPEGDataset::IBuildOverviews`): pixel-interleaved,
/// as GDAL builds them for every band count (JPEG of 5 bands, which libjpeg cannot encode,
/// excepted: GDAL fails, Terrio writes them band-separate), with the same sizes, photometric and
/// extra samples. Lossless JPEG XL levels are identical. JPEG is lossy and encoded by another
/// encoder, so its levels are compared with the exact ones (GDAL's DEFLATE `.ovr`): Terrio's mean
/// absolute error is at most 0.25 above GDAL's (Terrio pads partial edge tiles with zeros, GDAL
/// with the edge pixels). GDAL reads Terrio's `.ovr` as Terrio does.
#[test]
#[ignore = "requires gdaladdo and GDAL 3.13 Python bindings"]
fn gdal_parity_for_interleaved_jpeg_and_jpeg_xl_overviews_of_jpeg_2000() {
    use std::process::Command;
    use terrio::ops::Resampling;
    use terrio::ops::overview::{OverviewOptions, add_overviews};

    let gdal_bin = std::env::var("TERRIO_GDAL_BIN").unwrap_or_default();
    let tool = |name: &str| {
        if gdal_bin.is_empty() { name.to_string() } else { std::path::Path::new(&gdal_bin).join(name).to_string_lossy().into_owned() }
    };
    let run = |exe: &str, args: &[&str]| Command::new(tool(exe)).args(args).output().unwrap_or_else(|e| panic!("{exe}: {e}"));
    let python = gdal_python();
    let run_python = |args: &[&str]| Command::new(&python).args(args).output().unwrap_or_else(|e| panic!("{python}: {e}"));
    let dir = tempfile::tempdir().unwrap();
    let (w, h) = (300usize, 213usize);
    let script = format!(
        r#"
import os, numpy as np
from osgeo import gdal
gdal.UseExceptions()
import sys
td, w, h = sys.argv[1], {w}, {h}
rng = np.random.default_rng(7)
y, x = np.mgrid[0:h, 0:w]
for n in (2, 4, 5):
    mem = gdal.GetDriverByName("MEM").Create("", w, h, n, gdal.GDT_Byte)
    for b in range(n):
        a = (x * (b + 1) + y * 2 + 40 * np.sin((x + y * b) / 17.0) + rng.integers(0, 12, (h, w))) % 256
        mem.GetRasterBand(b + 1).WriteArray(a.astype(np.uint8))
    for tag in ("gd", "tr", "ref"):
        gdal.GetDriverByName("JP2OpenJPEG").CreateCopy(os.path.join(td, f"b{{n}}_{{tag}}.jp2"), mem, options=["QUALITY=100", "REVERSIBLE=YES"])
"#
    );
    let out = run_python(&["-c", &script, dir.path().to_str().unwrap()]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    // Each `.ovr` level as GDAL reads it, band after band.
    let gdal_levels = |ovr: &str| -> Vec<Vec<u8>> {
        let script = "import struct, sys\nfrom osgeo import gdal\ngdal.UseExceptions()\nds = gdal.Open(sys.argv[1])\nlevels = [ds.ReadRaster()]\nfor i in range(ds.GetRasterBand(1).GetOverviewCount()):\n    levels.append(b''.join(ds.GetRasterBand(k + 1).GetOverview(i).ReadRaster() for k in range(ds.RasterCount)))\nfor level in levels:\n    sys.stdout.buffer.write(struct.pack('<Q', len(level)) + level)\n";
        let out = run_python(&["-c", script, ovr]);
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let mut levels: Vec<Vec<u8>> = Vec::new();
        let mut rest = out.stdout.as_slice();
        while let Some((len, tail)) = rest.split_first_chunk::<8>() {
            let len = u64::from_le_bytes(*len) as usize;
            levels.push(tail[..len].to_vec());
            rest = &tail[len..];
        }
        levels
    };
    // Compression, photometric, samples per pixel, planar configuration and extra samples of each
    // image.
    let tags = |ovr: &str| -> Vec<Vec<u64>> {
        use tiff::tags::Tag;
        let mut dec = tiff::decoder::Decoder::new(std::fs::File::open(ovr).unwrap()).unwrap();
        let mut found = Vec::new();
        for image in 0.. {
            if dec.seek_to_image(image).is_err() {
                break;
            }
            for tag in [Tag::Compression, Tag::PhotometricInterpretation, Tag::SamplesPerPixel, Tag::PlanarConfiguration, Tag::ExtraSamples]
            {
                found.push(dec.find_tag(tag).unwrap().map(|v| v.into_u64_vec().unwrap()).unwrap_or_default());
            }
        }
        found
    };

    for (bands, compression) in [(2, "JPEG"), (4, "JPEG"), (5, "JPEG"), (2, "JXL"), (4, "JXL"), (5, "JXL")] {
        for (method, gdal_method) in [(Resampling::Average, "average"), (Resampling::Nearest, "nearest")] {
            let label = format!("{bands} bands {compression} {gdal_method}");
            let (gd, tr) = (dir.path().join(format!("b{bands}_gd.jp2")), dir.path().join(format!("b{bands}_tr.jp2")));
            let (gd, tr) = (gd.to_str().unwrap(), tr.to_str().unwrap());
            for p in [gd, tr] {
                let _ = std::fs::remove_file(format!("{p}.ovr"));
            }
            let gdal = run("gdaladdo", &["-q", "-ro", "-r", gdal_method, "--config", "COMPRESS_OVERVIEW", compression, gd, "2", "4"]);
            let opts = OverviewOptions {
                external: true,
                levels: vec![2, 4],
                resampling: method,
                compression: Some(compression.into()),
                ..Default::default()
            };
            add_overviews(tr, &opts).unwrap();
            let (gd_ovr, tr_ovr) = (format!("{gd}.ovr"), format!("{tr}.ovr"));
            let mut terrio_ovr = terrio::LazyRaster::open(&tr_ovr).unwrap();
            let interleave = terrio_ovr.metadata_item("INTERLEAVE", "IMAGE_STRUCTURE");
            if compression == "JPEG" && bands == 5 {
                // libjpeg encodes 4 components at most: GDAL fails, Terrio separates the bands.
                let stderr = String::from_utf8_lossy(&gdal.stderr);
                assert!(stderr.contains("Too many color components"), "{label}: GDAL did not fail on 5 JPEG components: {stderr}");
                assert_eq!(interleave.as_deref(), Some("BAND"), "{label}");
                eprintln!("PARITY: {label:28} GDAL fails (libjpeg: 4 components at most); Terrio band-separate");
                continue;
            }
            assert!(gdal.status.success(), "{label}: {}", String::from_utf8_lossy(&gdal.stderr));
            assert_eq!(interleave.as_deref(), Some("PIXEL"), "{label}");
            // Each image of both holds the codec asked for: JPEG is 7, and JPEG XL either of its
            // registered codes (GDAL 3.13.3 writes 52546, Terrio 50002, which GDAL reads too).
            let (tr_tags, gd_tags) = (tags(&tr_ovr), tags(&gd_ovr));
            let codes: &[u64] = if compression == "JPEG" { &[7] } else { &[50002, 52546] };
            for (side, found) in [("Terrio", &tr_tags), ("GDAL", &gd_tags)] {
                assert!(
                    found.chunks(5).all(|image| image[0].len() == 1 && codes.contains(&image[0][0])),
                    "{label}: {side} compression {found:?}"
                );
            }
            let layout = |found: &[Vec<u64>]| found.chunks(5).map(|image| image[1..].to_vec()).collect::<Vec<_>>();
            assert_eq!(layout(&tr_tags), layout(&gd_tags), "{label}: layout tags");
            // Terrio's levels, as Terrio and as GDAL read them, against GDAL's.
            // Opened by itself, an `.ovr` of levels 2 and 4 has the level-2 image as its base and the
            // level-4 one as its only overview: two levels.
            let (gd_levels, tr_gdal_levels) = (gdal_levels(&gd_ovr), gdal_levels(&tr_ovr));
            assert_eq!(gd_levels.len(), 2, "{label}");
            assert_eq!(tr_gdal_levels.len(), 2, "{label}");
            // The exact levels, for JPEG.
            let exact = if compression == "JPEG" {
                let reference = dir.path().join(format!("b{bands}_ref.jp2"));
                let reference = reference.to_str().unwrap();
                let _ = std::fs::remove_file(format!("{reference}.ovr"));
                let out =
                    run("gdaladdo", &["-q", "-ro", "-r", gdal_method, "--config", "COMPRESS_OVERVIEW", "DEFLATE", reference, "2", "4"]);
                assert!(out.status.success(), "{label}: {}", String::from_utf8_lossy(&out.stderr));
                gdal_levels(&format!("{reference}.ovr"))
            } else {
                Vec::new()
            };
            let mean_error = |level: &[u8], exact: &[u8]| {
                level.iter().zip(exact).map(|(a, b)| f64::from(a.abs_diff(*b))).sum::<f64>() / level.len() as f64
            };
            let mut max_diff = 0u8;
            let mut errors = Vec::new();
            for (level, (g, t)) in gd_levels.iter().zip(&tr_gdal_levels).enumerate() {
                let (ow, oh) = if level == 0 { (terrio_ovr.width(), terrio_ovr.height()) } else { terrio_ovr.overviews()[level - 1] };
                let own = terrio_ovr
                    .read_window(Window::full(ow, oh), &WindowOptions { bands: Vec::new(), overview: level.checked_sub(1) })
                    .unwrap()
                    .raster
                    .data
                    .to_f64_vec();
                assert_eq!(own, t.iter().map(|&v| f64::from(v)).collect::<Vec<_>>(), "{label} level {level}: GDAL reads Terrio's .ovr");
                assert_eq!(g.len(), t.len(), "{label} level {level}");
                max_diff = max_diff.max(g.iter().zip(t).map(|(a, b)| a.abs_diff(*b)).max().unwrap_or(0));
                if let Some(exact) = exact.get(level) {
                    let (gdal_error, terrio_error) = (mean_error(g, exact), mean_error(t, exact));
                    assert!(
                        terrio_error <= gdal_error + 0.25,
                        "{label} level {level}: mean error {terrio_error} against GDAL's {gdal_error}"
                    );
                    errors.push(format!("{gdal_error:.2}/{terrio_error:.2}"));
                }
            }
            if compression == "JXL" {
                assert_eq!(max_diff, 0, "{label}");
            }
            eprintln!("PARITY: {label:28} PIXEL, same tags, max_abs_diff={max_diff}, mean errors GDAL/Terrio {errors:?}");
        }
    }
}

/// A JPEG's `.ovr` replaces its DCT-scaled overviews, as in GDAL 3.12.1 (`JPGRasterBand`
/// prefers PAM overviews): a 1024 x 768 JPEG lists 512 x 384, 256 x 192 and 128 x 96 alone, and
/// only the `.ovr` level with one beside it. GDAL lists `a.jpg, a.jpg.ovr` as its files.
#[test]
fn a_jpeg_ovr_replaces_its_dct_scaled_overviews() {
    let dir = tempfile::tempdir().unwrap();
    let jpg = dir.path().join("a.jpg");
    write(&jpg, 1024, 768, |i| (i % 251) as u8, Vec::new());
    let r = terrio::open_raster_lazy(jpg.to_str().unwrap()).unwrap();
    assert!(r.is_lazy());
    assert_eq!(r.overviews(), [(512, 384), (256, 192), (128, 96)]);

    write(&dir.path().join("ovr.tif"), 342, 256, |_| 9, Vec::new());
    std::fs::rename(dir.path().join("ovr.tif"), dir.path().join("a.jpg.ovr")).unwrap();
    let r = terrio::open_raster_lazy(jpg.to_str().unwrap()).unwrap();
    assert_eq!(r.overviews(), [(342, 256)]);
    assert_eq!(overview(&jpg, Window::new(0, 0, 2, 1)), [9.0, 9.0]);
    assert_eq!(file_names(jpg.to_str().unwrap()), ["a.jpg", "a.jpg.ovr"]);
}

/// A GeoTIFF whose alpha band lies beyond the 64th extra sample gets band-separate JPEG XL
/// `.ovr` levels: the writer interleaves alpha among the first 64 extra samples only.
#[cfg(feature = "jxl")]
#[test]
fn jpeg_xl_ovr_levels_of_alpha_beyond_the_64th_extra_sample_are_band_separate() {
    use terrio::ops::overview::{OverviewOptions, add_overviews};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("alpha66.tif");
    let copy = dir.path().join("alpha66_deflate.tif");
    let (cols, rows, bands) = (20usize, 18usize, 66usize);
    let cfg = RasterConfig { cols, rows, bands, data_type: DataType::U8, ..Default::default() };
    let data = (0..cols * rows * bands).map(|i| (i * 7 % 251) as u8).collect();
    let r = terrio::Raster::from_data_native(cfg, RasterData::U8(data)).unwrap();
    let options = RasterWriteOptions { creation_options: vec![("ALPHA".into(), "YES".into())], ..Default::default() };
    let ds = RasterDataset::new(r, false);
    terrio::write_raster_dataset(&ds, path.to_str().unwrap(), &options).unwrap();
    terrio::write_raster_dataset(&ds, copy.to_str().unwrap(), &options).unwrap();
    let opts = OverviewOptions { external: true, levels: vec![2], compression: Some("JXL".into()), ..Default::default() };
    add_overviews(path.to_str().unwrap(), &opts).unwrap();
    // The same level, losslessly, from a copy in Deflate: lossless JPEG XL holds the same samples.
    let deflate = OverviewOptions { compression: Some("DEFLATE".into()), ..opts };
    add_overviews(copy.to_str().unwrap(), &deflate).unwrap();
    let ovr = terrio::open_raster_lazy(&format!("{}.ovr", path.display())).unwrap();
    assert_eq!(ovr.metadata_item("INTERLEAVE", "IMAGE_STRUCTURE").as_deref(), Some("BAND"));
    let level = |p: &std::path::Path| {
        let mut src = terrio::open_raster_lazy(p.to_str().unwrap()).unwrap();
        src.read_window(Window::full(10, 9), &WindowOptions { bands: Vec::new(), overview: Some(0) }).unwrap().raster.data.to_f64_vec()
    };
    let (jxl, expected) = (level(&path), level(&copy));
    assert_eq!(jxl.len(), 10 * 9 * bands);
    assert_eq!(jxl, expected);
}
