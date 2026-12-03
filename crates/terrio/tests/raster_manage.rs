//! Managing rasters in place: overviews (`gdaladdo`), with the safety of the updates (a failure
//! leaves the file as it was; read-only, remote and COG inputs are refused).

use std::collections::{BTreeMap, HashMap};
use terrio::ops::Resampling;
use terrio::ops::overview::{
    DeleteOptions, OverviewOptions, RefreshOptions, add_overviews, add_overviews_to_bytes, delete_overviews, refresh_overviews,
    refresh_overviews_in_bytes,
};
use terrio::{DataType, RasterDataset, RasterWriteOptions, Window, WindowOptions};

/// A UInt16 raster of `cols` x `rows` with nodata 0 at every seventh pixel, georeferenced.
fn sample(cols: usize, rows: usize) -> RasterDataset {
    let cfg = terrio::RasterConfig { cols, rows, bands: 1, data_type: DataType::U16, nodata: 0.0, ..Default::default() };
    let values: Vec<f64> = (0..cols * rows).map(|i| if i % 7 == 3 { 0.0 } else { (i * 37 % 1000 + 1) as f64 }).collect();
    let mut ds = RasterDataset::new(terrio::Raster::from_data(cfg, values).unwrap(), true);
    ds.raster.crs.epsg = Some(32613);
    ds.set_geo_transform([500000.0, 30.0, 0.0, 4100000.0, 0.0, -30.0]);
    ds
}

fn write(dir: &std::path::Path, name: &str, ds: &RasterDataset, options: &RasterWriteOptions) -> String {
    let path = dir.join(name).to_string_lossy().into_owned();
    terrio::write_raster_dataset(ds, &path, options).unwrap();
    path
}

fn tiled() -> RasterWriteOptions {
    RasterWriteOptions { compression: Some("DEFLATE".into()), tile_size: Some(64), ..Default::default() }
}

fn level(path: &str, overview: Option<usize>) -> Vec<f64> {
    let mut r = terrio::open_raster_lazy(path).unwrap();
    let (w, h) = overview.map_or((r.width(), r.height()), |i| r.overviews()[i]);
    r.read_window(Window::new(0, 0, w, h), &WindowOptions { bands: vec![], overview }).unwrap().raster.data.to_f64_vec()
}

#[test]
fn internal_overviews_average_valid_pixels_and_keep_the_image() {
    let dir = tempfile::tempdir().unwrap();
    let ds = sample(256, 192);
    let path = write(dir.path(), "a.tif", &ds, &tiled());
    let before = level(&path, None);
    let o = OverviewOptions { levels: vec![2, 4], resampling: Resampling::Average, ..Default::default() };
    assert_eq!(add_overviews(&path, &o).unwrap(), vec![(128, 96), (64, 48)]);
    let mut r = terrio::open_raster_lazy(&path).unwrap();
    assert_eq!(r.overviews(), vec![(128, 96), (64, 48)]);
    assert_eq!(r.nodata(), Some(0.0));
    assert_eq!(r.crs().epsg, Some(32613));
    assert_eq!(level(&path, None), before);
    // Factor 2: the rounded average of the valid pixels of each 2x2 block, as GDAL computes it.
    let first = level(&path, Some(0));
    for (y, x) in [(0, 0), (10, 17), (95, 127)] {
        let block: Vec<f64> =
            [(0, 0), (0, 1), (1, 0), (1, 1)].iter().map(|(dy, dx)| before[(2 * y + dy) * 256 + 2 * x + dx]).filter(|v| *v != 0.0).collect();
        let expected = (block.iter().sum::<f64>() / block.len() as f64 + 0.5).floor();
        assert_eq!(first[y * 128 + x], expected, "({x}, {y})");
    }
    // The resampling is recorded for refreshes, as GDAL records it.
    let ovr = r.read_window(Window::new(0, 0, 4, 4), &WindowOptions { bands: vec![], overview: Some(1) }).unwrap();
    assert_eq!(ovr.raster.cols, 4);
    // Refreshing whole overviews reproduces them.
    let second = level(&path, Some(1));
    assert_eq!(refresh_overviews(&path, &RefreshOptions::default()).unwrap(), vec![(128, 96), (64, 48)]);
    assert_eq!(level(&path, Some(0)), first);
    assert_eq!(level(&path, Some(1)), second);
    // Deleting them leaves the image.
    delete_overviews(&path, &DeleteOptions::default()).unwrap();
    assert!(terrio::open_raster_lazy(&path).unwrap().overviews().is_empty());
    assert_eq!(level(&path, None), before);
}

#[test]
fn external_overviews_are_read_from_the_ovr_sidecar() {
    let dir = tempfile::tempdir().unwrap();
    let ds = sample(200, 150);
    let a = write(dir.path(), "a.tif", &ds, &tiled());
    let b = write(dir.path(), "b.tif", &ds, &tiled());
    let o = OverviewOptions { levels: vec![2, 4, 8], resampling: Resampling::Mode, ..Default::default() };
    add_overviews(&a, &o).unwrap();
    add_overviews(&b, &OverviewOptions { external: true, ..o.clone() }).unwrap();
    assert!(std::path::Path::new(&format!("{b}.ovr")).is_file());
    let r = terrio::open_raster_lazy(&b).unwrap();
    assert_eq!(r.overviews(), vec![(100, 75), (50, 38), (25, 19)]);
    for i in 0..3 {
        assert_eq!(level(&a, Some(i)), level(&b, Some(i)), "overview {i}");
    }
    // External overviews cannot be added next to internal ones.
    assert!(add_overviews(&a, &OverviewOptions { external: true, ..o.clone() }).is_err());
    delete_overviews(&b, &DeleteOptions { external: true, ..Default::default() }).unwrap();
    assert!(!std::path::Path::new(&format!("{b}.ovr")).exists());
    assert!(terrio::open_raster_lazy(&b).unwrap().overviews().is_empty());
}

#[test]
fn automatic_levels_and_masks_follow_gdal() {
    assert_eq!(terrio::ops::overview::automatic_levels(2880, 1773, 256), vec![2, 4, 8, 16]);
    assert_eq!(terrio::ops::overview::automatic_levels(200, 100, 256), Vec::<usize>::new());
    let dir = tempfile::tempdir().unwrap();
    let mut ds = sample(128, 128);
    ds.has_nodata = false;
    ds.band_nodata = vec![None];
    // An internal mask hiding the left half of the image.
    let mask: Vec<u8> = (0..128 * 128).map(|i| if i % 128 < 64 { 0 } else { 255 }).collect();
    let options = RasterWriteOptions { mask: Some(mask), ..tiled() };
    let path = write(dir.path(), "m.tif", &ds, &options);
    let o = OverviewOptions { min_size: 32, resampling: Resampling::Average, ..Default::default() };
    assert_eq!(add_overviews(&path, &o).unwrap(), vec![(64, 64), (32, 32)]);
    let mut r = terrio::open_raster_lazy(&path).unwrap();
    // The mask's overviews: valid where any source pixel is.
    let m = r.read_mask(Window::new(0, 0, 64, 64), Some(0)).unwrap().unwrap();
    assert_eq!(m[0], 0);
    assert_eq!(m[32], 255);
    // Masked pixels stay out of the averages.
    let full = level(&path, None);
    let ovr = level(&path, Some(0));
    let block = [full[64], full[65], full[128 + 64], full[128 + 65]];
    assert_eq!(ovr[32], (block.iter().sum::<f64>() / 4.0 + 0.5).floor());
}

/// The directories of a little-endian classic TIFF: the SHORT and LONG values of each tag.
fn directories(bytes: &[u8]) -> Vec<BTreeMap<u16, Vec<usize>>> {
    assert_eq!(&bytes[..4], b"II*\0", "a little-endian classic TIFF");
    let short = |p: usize| u16::from_le_bytes([bytes[p], bytes[p + 1]]) as usize;
    let long = |p: usize| u32::from_le_bytes(bytes[p..p + 4].try_into().unwrap()) as usize;
    let mut dirs = Vec::new();
    let mut at = long(4);
    while at != 0 {
        let n = short(at);
        let mut dir = BTreeMap::new();
        for e in (0..n).map(|e| at + 2 + 12 * e) {
            let (size, count) = match short(e + 2) {
                3 => (2, long(e + 4)),
                4 => (4, long(e + 4)),
                _ => continue,
            };
            let start = if size * count <= 4 { e + 8 } else { long(e + 8) };
            let values = (0..count).map(|i| if size == 2 { short(start + 2 * i) } else { long(start + 4 * i) }).collect();
            dir.insert(short(e) as u16, values);
        }
        dirs.push(dir);
        at = long(at + 2 + 12 * n);
    }
    dirs
}

/// The `NewSubfileType` of a directory: 1 for an overview, 5 for an overview's mask.
fn subfile(dir: &BTreeMap<u16, Vec<usize>>) -> usize {
    dir.get(&254).map_or(0, |v| v[0])
}

/// The tile offsets of the first mask overview.
fn first_mask_tiles(path: &str) -> Vec<usize> {
    directories(&std::fs::read(path).unwrap()).into_iter().find(|d| subfile(d) == 5).unwrap()[&324].clone()
}

/// Asserts that the TIFF has `levels` mask overviews, each tiled like the overview it masks with
/// a `TileLength` that is a multiple of 16, and each of its tiles whole: `ceil(width / 8) *
/// height` bytes once inflated. libtiff, and so GDAL, fails to read a short tile, which terrio's
/// reader accepts.
fn assert_whole_mask_tiles(bytes: &[u8], levels: usize, case: &str) {
    let dirs = directories(bytes);
    let masks: Vec<_> = dirs.iter().filter(|d| subfile(d) == 5).collect();
    assert_eq!(masks.len(), levels, "{case}: mask overviews");
    for m in masks {
        let size = (m[&256][0], m[&257][0]);
        let data = dirs.iter().find(|d| subfile(d) == 1 && (d[&256][0], d[&257][0]) == size).expect("the overview masked");
        let (tile_w, tile_h) = (m[&322][0], m[&323][0]);
        assert_eq!((tile_w, tile_h), (data[&322][0], data[&323][0]), "{case}: tiles of the {size:?} mask");
        assert!(tile_h.is_multiple_of(16), "{case}: TileLength {tile_h} of the {size:?} mask");
        let (offsets, counts) = (&m[&324], &m[&325]);
        assert_eq!(offsets.len(), size.0.div_ceil(tile_w) * size.1.div_ceil(tile_h), "{case}: tiles of the {size:?} mask");
        for (o, n) in offsets.iter().zip(counts) {
            let mut tile = Vec::new();
            std::io::Read::read_to_end(&mut flate2::read::ZlibDecoder::new(&bytes[*o..o + n]), &mut tile).unwrap();
            assert_eq!(tile.len(), tile_w.div_ceil(8) * tile_h, "{case}: a tile of the {size:?} mask");
        }
    }
}

/// The per-dataset mask of each overview.
fn mask_levels(path: &str) -> Vec<Vec<u8>> {
    let mut r = terrio::open_raster_lazy(path).unwrap();
    r.overviews().into_iter().enumerate().map(|(i, (w, h))| r.read_mask(Window::new(0, 0, w, h), Some(i)).unwrap().unwrap()).collect()
}

#[test]
fn mask_overviews_are_written_in_whole_tiles() {
    let dir = tempfile::tempdir().unwrap();
    let mut ds = sample(256, 200);
    ds.has_nodata = false;
    ds.band_nodata = vec![None];
    let mask: Vec<u8> = (0..256 * 200).map(|i| if i % 256 < 25 || (i % 256 * 7 + i / 256 * 3) % 13 == 0 { 0 } else { 255 }).collect();
    let masked = RasterWriteOptions { mask: Some(mask), ..tiled() };
    // In 64-pixel tiles: the first overview's last block row has 36 rows, and the others are
    // shorter than a tile.
    let nearest = OverviewOptions { levels: vec![2, 4, 8], resampling: Resampling::Nearest, ..Default::default() };
    let added = write(dir.path(), "added.tif", &ds, &masked);
    assert_eq!(add_overviews(&added, &nearest).unwrap(), vec![(128, 100), (64, 50), (32, 25)]);
    let in_memory = add_overviews_to_bytes(&std::fs::read(write(dir.path(), "bytes.tif", &ds, &masked)).unwrap(), &nearest).unwrap();
    assert_whole_mask_tiles(&in_memory, 3, "added in memory");
    assert_whole_mask_tiles(&refresh_overviews_in_bytes(&in_memory, &RefreshOptions::default()).unwrap(), 3, "refreshed in memory");
    // Overviews written with the image, laid out as GDAL lays them out: masks in whole tiles.
    let written = write(dir.path(), "written.tif", &ds, &RasterWriteOptions { overviews: vec![2, 4, 8], ..masked.clone() });
    // An extent over the right tile column of the first overview's last block row.
    let bbox = vec![[500000.0 + 30.0 * 150.0, 4094000.0, 500000.0 + 30.0 * 256.0, 4095000.0]];
    for path in [&added, &written] {
        assert_whole_mask_tiles(&std::fs::read(path).unwrap(), 3, path);
        let masks = mask_levels(path);
        // Existing mask overviews are re-encoded: refreshed whole, over an extent, and added again.
        let whole = RefreshOptions::default();
        refresh_overviews(path, &whole).unwrap();
        assert_whole_mask_tiles(&std::fs::read(path).unwrap(), 3, &format!("{path} refreshed"));
        assert_eq!(mask_levels(path), masks, "{path} refreshed");
        let before = first_mask_tiles(path);
        refresh_overviews(path, &RefreshOptions { bbox: bbox.clone(), ..whole }).unwrap();
        let after = first_mask_tiles(path);
        let replaced: Vec<usize> = (0..after.len()).filter(|&i| after[i] != before[i]).collect();
        assert_eq!(replaced, vec![3], "{path}: the first mask overview's tiles refreshed over the extent");
        assert_whole_mask_tiles(&std::fs::read(path).unwrap(), 3, &format!("{path} refreshed over an extent"));
        assert_eq!(mask_levels(path), masks, "{path} refreshed over an extent");
        assert_eq!(add_overviews(path, &nearest).unwrap(), vec![(128, 100), (64, 50), (32, 25)]);
        assert_whole_mask_tiles(&std::fs::read(path).unwrap(), 3, &format!("{path} added again"));
        assert_eq!(mask_levels(path), masks, "{path} added again");
    }
}

#[test]
fn failed_or_refused_updates_leave_the_file_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let ds = sample(64, 64);
    let path = write(dir.path(), "a.tif", &ds, &tiled());
    let bytes = std::fs::read(&path).unwrap();
    // Methods GDAL's overviews do not offer here are refused before anything is written.
    let o = OverviewOptions { levels: vec![2], resampling: Resampling::Cubic, ..Default::default() };
    assert!(add_overviews(&path, &o).is_err());
    assert!(add_overviews(&path, &OverviewOptions { levels: vec![1], ..Default::default() }).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
    // Remote objects and archive members are not updated in place.
    assert!(add_overviews("https://example.com/a.tif", &OverviewOptions::default()).is_err());
    assert!(add_overviews("/vsizip/a.zip/a.tif", &OverviewOptions::default()).is_err());
    // A COG keeps its layout unless breaking it is allowed, as in GDAL.
    let cog = write(
        dir.path(),
        "c.tif",
        &ds,
        &RasterWriteOptions { driver: Some(terrio::formats::RasterDriver::Cog), tile_size: Some(16), ..Default::default() },
    );
    let cog_bytes = std::fs::read(&cog).unwrap();
    assert!(delete_overviews(&cog, &DeleteOptions::default()).is_err());
    assert_eq!(std::fs::read(&cog).unwrap(), cog_bytes);
    delete_overviews(&cog, &DeleteOptions { ignore_cog_layout_break: true, ..Default::default() }).unwrap();
    let edited = std::fs::read(&cog).unwrap();
    assert!(String::from_utf8_lossy(&edited[..400]).contains("KNOWN_INCOMPATIBLE_EDITION=YES"));
    assert!(terrio::open_raster_lazy(&cog).unwrap().overviews().is_empty());
    assert_eq!(level(&cog, None), level(&path, None));
    // Nothing is left behind next to the files.
    let names: Vec<String> =
        std::fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    assert!(names.iter().all(|n| !n.contains(".terrio-")), "{names:?}");
}

#[cfg(unix)]
#[test]
fn read_only_files_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = write(dir.path(), "a.tif", &sample(64, 64), &tiled());
    let mut perms = std::fs::metadata(&path).unwrap().permissions();
    perms.set_readonly(true);
    std::fs::set_permissions(&path, perms).unwrap();
    let err = add_overviews(&path, &OverviewOptions { levels: vec![2], ..Default::default() }).unwrap_err();
    assert!(err.to_string().contains("read-only"), "{err}");
}

/// External overviews leave the GeoTIFF itself untouched, so it may be read-only, as with
/// `gdaladdo -ro`.
#[cfg(unix)]
#[test]
fn external_overviews_of_read_only_files() {
    let dir = tempfile::tempdir().unwrap();
    let ds = sample(256, 192);
    let writable = write(dir.path(), "w.tif", &ds, &tiled());
    let path = write(dir.path(), "a.tif", &ds, &tiled());
    let mut perms = std::fs::metadata(&path).unwrap().permissions();
    perms.set_readonly(true);
    std::fs::set_permissions(&path, perms).unwrap();
    let bytes = std::fs::read(&path).unwrap();
    let o = OverviewOptions { levels: vec![2, 4], resampling: Resampling::Average, external: true, ..Default::default() };
    assert_eq!(add_overviews(&path, &o).unwrap(), vec![(128, 96), (64, 48)]);
    add_overviews(&writable, &o).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
    assert!(std::fs::metadata(&path).unwrap().permissions().readonly());
    for i in 0..2 {
        assert_eq!(level(&path, Some(i)), level(&writable, Some(i)), "overview {i}");
    }
    // The sidecar is refreshed and deleted with the file read-only too; internal overviews are
    // still refused.
    let refresh = RefreshOptions { external: true, ..Default::default() };
    assert_eq!(refresh_overviews(&path, &refresh).unwrap(), vec![(128, 96), (64, 48)]);
    assert!(add_overviews(&path, &OverviewOptions { external: false, ..o.clone() }).is_err());
    delete_overviews(&path, &DeleteOptions { external: true, ..Default::default() }).unwrap();
    assert!(!std::path::Path::new(&format!("{path}.ovr")).exists());
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
    // An existing sidecar that is read-only is refused, and left as it was.
    add_overviews(&path, &o).unwrap();
    let ovr = format!("{path}.ovr");
    let ovr_bytes = std::fs::read(&ovr).unwrap();
    let mut perms = std::fs::metadata(&ovr).unwrap().permissions();
    perms.set_readonly(true);
    std::fs::set_permissions(&ovr, perms).unwrap();
    let err = add_overviews(&path, &o).unwrap_err();
    assert!(err.to_string().contains("read-only") && err.to_string().contains(".ovr"), "{err}");
    assert_eq!(std::fs::read(&ovr).unwrap(), ovr_bytes);
    let err = refresh_overviews(&path, &refresh).unwrap_err();
    assert!(err.to_string().contains("read-only") && err.to_string().contains(".ovr"), "{err}");
    assert_eq!(std::fs::read(&ovr).unwrap(), ovr_bytes);
    let err = delete_overviews(&path, &DeleteOptions { external: true, ..Default::default() }).unwrap_err();
    assert!(err.to_string().contains("read-only") && err.to_string().contains(".ovr"), "{err}");
    assert_eq!(std::fs::read(&ovr).unwrap(), ovr_bytes);
}

/// `add_overviews_with_progress` reports a fraction that never decreases, from 0 to 1, and a
/// cancellation leaves the files as they were.
#[test]
fn overview_progress_and_cancellation() {
    use terrio::ops::overview::add_overviews_with_progress;
    let dir = tempfile::tempdir().unwrap();
    let ds = sample(256, 192);
    let o = OverviewOptions { levels: vec![2, 4, 8], resampling: Resampling::Average, ..Default::default() };
    for external in [false, true] {
        let o = OverviewOptions { external, ..o.clone() };
        let path = write(dir.path(), &format!("p{external}.tif"), &ds, &tiled());
        let ovr = format!("{path}.ovr");
        let mut seen = Vec::new();
        let sizes = add_overviews_with_progress(&path, &o, &mut |f| {
            seen.push(f);
            true
        })
        .unwrap();
        assert_eq!(sizes, vec![(128, 96), (64, 48), (32, 24)]);
        assert_eq!((seen.first(), seen.last()), (Some(&0.0), Some(&1.0)), "{seen:?}");
        assert!(seen.windows(2).all(|p| p[0] <= p[1]) && seen.len() > 4, "{seen:?}");
        let built = level(&path, Some(2));

        // Cancelled partway: the file, and the sidecar of the overviews built before, are kept.
        let other = write(dir.path(), &format!("c{external}.tif"), &ds, &tiled());
        let other_ovr = format!("{other}.ovr");
        add_overviews(&other, &OverviewOptions { levels: vec![2], ..o.clone() }).unwrap();
        let before = (std::fs::read(&other).unwrap(), std::fs::read(&other_ovr).ok());
        assert_eq!(before.1.is_some(), external);
        let mut calls = Vec::new();
        let err = add_overviews_with_progress(&other, &o, &mut |f| {
            calls.push(f);
            f < 0.3
        })
        .unwrap_err();
        assert!(matches!(err, terrio::Error::Cancelled), "{err}");
        assert!(calls.last().is_some_and(|f| *f >= 0.3 && *f < 1.0), "{calls:?}");
        assert_eq!((std::fs::read(&other).unwrap(), std::fs::read(&other_ovr).ok()), before);
        // A cancellation before any work leaves no sidecar.
        let fresh = write(dir.path(), &format!("f{external}.tif"), &ds, &tiled());
        assert!(matches!(add_overviews_with_progress(&fresh, &o, &mut |_| false), Err(terrio::Error::Cancelled)));
        assert!(!std::path::Path::new(&format!("{fresh}.ovr")).exists());
        assert!(terrio::open_raster_lazy(&fresh).unwrap().overviews().is_empty());

        // Nothing to compute: 0, then 1.
        let no_work_before = std::fs::metadata(&path).unwrap();
        let no_work_bytes = std::fs::read(&path).unwrap();
        let mut seen = Vec::new();
        let none = OverviewOptions { levels: Vec::new(), min_size: 512, ..o.clone() };
        add_overviews_with_progress(&path, &none, &mut |f| {
            seen.push(f);
            true
        })
        .unwrap();
        assert_eq!(seen, vec![0.0, 1.0]);
        // The final report can cancel as well.
        let mut calls = Vec::new();
        let cancelled = add_overviews_with_progress(&path, &none, &mut |f| {
            calls.push(f);
            f < 1.0
        });
        assert!(matches!(cancelled, Err(terrio::Error::Cancelled)), "{calls:?}");
        assert_eq!(calls, vec![0.0, 1.0]);
        let no_work_after = std::fs::metadata(&path).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), no_work_bytes);
        assert_eq!(no_work_after.modified().unwrap(), no_work_before.modified().unwrap());
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(no_work_after.ino(), no_work_before.ino());
        }
        assert_eq!(level(&path, Some(2)), built);
        assert_eq!(std::path::Path::new(&ovr).exists(), external);
    }
    // Nothing is left behind next to the files.
    let names: Vec<String> =
        std::fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    assert!(names.iter().all(|n| !n.contains(".terrio-")), "{names:?}");
}

#[test]
fn overviews_of_tiffs_in_memory() {
    let dir = tempfile::tempdir().unwrap();
    let path = write(dir.path(), "a.tif", &sample(100, 80), &RasterWriteOptions::default());
    let bytes = std::fs::read(&path).unwrap();
    let o = OverviewOptions { levels: vec![2, 4], resampling: Resampling::Nearest, ..Default::default() };
    let out = add_overviews_to_bytes(&bytes, &o).unwrap();
    let mut r = terrio::LazyRaster::from_tiff_bytes(out.clone()).unwrap().unwrap();
    // A striped image gets 128-pixel tiled overviews, as GDAL makes them.
    assert_eq!(r.overviews(), vec![(50, 40), (25, 20)]);
    let o0 =
        r.read_window(Window::new(0, 0, 50, 40), &WindowOptions { bands: vec![], overview: Some(0) }).unwrap().raster.data.to_f64_vec();
    let full = level(&path, None);
    // Nearest: the pixel at 0.5 + 2i.
    assert_eq!(o0[3 * 50 + 7], full[(3 * 2) * 100 + 7 * 2]);
    let cleaned = terrio::ops::overview::delete_overviews_from_bytes(&out, &DeleteOptions::default()).unwrap();
    assert!(terrio::LazyRaster::from_tiff_bytes(cleaned).unwrap().unwrap().overviews().is_empty());
}

#[test]
fn edits_change_georeferencing_and_metadata_but_not_pixels() {
    use terrio::ops::edit::{EditOptions, edit_raster};
    let dir = tempfile::tempdir().unwrap();
    let path = write(dir.path(), "e.tif", &sample(120, 90), &tiled());
    let before = level(&path, None);
    let o = EditOptions {
        crs: Some(terrio::crs::SpatialRef::parse("EPSG:4326").unwrap()),
        bbox: Some([-106.0, 39.0, -105.0, 40.0]),
        nodata: Some(7.0),
        metadata: vec![("SOURCE".into(), "a & <b>".into())],
        stats: true,
        histogram: true,
        ..Default::default()
    };
    edit_raster(&path, &o).unwrap();
    let r = terrio::open_raster_lazy(&path).unwrap();
    assert_eq!(r.crs().epsg, Some(4326));
    assert_eq!(r.geo_transform(), [-106.0, 1.0 / 120.0, 0.0, 40.0, 0.0, -1.0 / 90.0]);
    assert_eq!(r.nodata(), Some(7.0));
    assert!(r.metadata().contains(&("SOURCE".into(), "a & <b>".into())));
    assert_eq!(level(&path, None), before);
    assert!(std::fs::read_to_string(format!("{path}.aux.xml")).unwrap().contains("<HistCounts>"));
    // Unsetting.
    let o = EditOptions { unset_crs: true, unset_nodata: true, unset_metadata: vec!["SOURCE".into()], ..Default::default() };
    edit_raster(&path, &o).unwrap();
    let r = terrio::open_raster_lazy(&path).unwrap();
    assert!(r.crs().is_unknown());
    assert_eq!(r.nodata(), None);
    assert!(!r.metadata().iter().any(|(k, _)| k == "SOURCE"));
    // Contradictory edits are refused before the file is touched.
    let bytes = std::fs::read(&path).unwrap();
    assert!(edit_raster(&path, &EditOptions { nodata: Some(1.0), unset_nodata: true, ..Default::default() }).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
}

#[test]
fn moves_follow_gdalmove() {
    use terrio::ops::edit::{MoveOptions, move_raster};
    let dir = tempfile::tempdir().unwrap();
    let path = write(dir.path(), "m.tif", &sample(100, 100), &tiled());
    let t_srs = terrio::crs::SpatialRef::parse("EPSG:26913").unwrap();
    // Without a threshold, only a report.
    let r = move_raster(&path, &MoveOptions { t_srs: t_srs.clone(), s_srs: None, error_threshold: None, ignore_cog_layout_break: false })
        .unwrap();
    assert!(!r.updated && r.max_error < 0.01, "{r:?}");
    assert_eq!(terrio::open_raster_lazy(&path).unwrap().crs().epsg, Some(32613));
    let r = move_raster(&path, &MoveOptions { t_srs, s_srs: None, error_threshold: Some(0.5), ignore_cog_layout_break: false }).unwrap();
    assert!(r.updated);
    let lazy = terrio::open_raster_lazy(&path).unwrap();
    assert_eq!(lazy.crs().epsg, Some(26913));
    assert_eq!(lazy.geo_transform(), r.geo_transform);
}

#[test]
fn partial_refreshes_recompute_only_the_covered_tiles() {
    use terrio::ops::overview::RefreshOptions;
    let dir = tempfile::tempdir().unwrap();
    let a = write(dir.path(), "a.tif", &sample(256, 192), &tiled());
    add_overviews(&a, &OverviewOptions { levels: vec![2], ..Default::default() }).unwrap();
    let before = level(&a, Some(0));
    let whole = dir.path().join("whole.tif");
    std::fs::copy(&a, &whole).unwrap();
    let average = RefreshOptions { resampling: Some(Resampling::Average), ..Default::default() };
    refresh_overviews(whole.to_str().unwrap(), &average).unwrap();
    let whole = level(whole.to_str().unwrap(), Some(0));
    assert_ne!(whole, before);
    // Overview columns 50..100 and 75..125 (two tile columns, then one) are the refreshed ones.
    for (x0, x1) in [(100.0, 200.0), (150.0, 250.0)] {
        let part = dir.path().join("part.tif");
        std::fs::copy(&a, &part).unwrap();
        let part = part.to_str().unwrap();
        let bbox = vec![[500000.0 + 30.0 * x0, 4094240.0, 500000.0 + 30.0 * x1, 4100000.0]];
        refresh_overviews(part, &RefreshOptions { bbox, resampling: Some(Resampling::Average), ..Default::default() }).unwrap();
        let got = level(part, Some(0));
        let cols = (x0 / 2.0) as usize..(x1 / 2.0) as usize;
        for y in 0..96 {
            for x in 0..128 {
                let i = y * 128 + x;
                let expected = if cols.contains(&x) { whole[i] } else { before[i] };
                assert_eq!(got[i], expected, "({x}, {y}) refreshing {x0}..{x1}");
            }
        }
    }
}

#[test]
fn external_overviews_cannot_be_refreshed_over_an_extent_beside_internal_ones() {
    use terrio::ops::overview::RefreshOptions;
    let dir = tempfile::tempdir().unwrap();
    let b = write(dir.path(), "b.tif", &sample(200, 150), &tiled());
    add_overviews(&b, &OverviewOptions { levels: vec![2], external: true, ..Default::default() }).unwrap();
    add_overviews(&b, &OverviewOptions { levels: vec![4], ..Default::default() }).unwrap();
    let bbox = vec![[500000.0, 4090000.0, 500300.0, 4100000.0]];
    assert!(refresh_overviews(&b, &RefreshOptions { external: true, bbox, ..Default::default() }).is_err());
    assert!(refresh_overviews(&b, &RefreshOptions { external: true, ..Default::default() }).is_ok());
}

/// Commands that manage an external `.ovr` read it under `TERRIO_DISABLE_READDIR_ON_OPEN=EMPTY_DIR`
/// (or `GDAL_DISABLE_READDIR_ON_OPEN=EMPTY_DIR`), which keeps ordinary opens from reading it: a
/// refresh over an extent keeps the `.ovr`'s pixels outside it, and writes the same `.ovr` as
/// without the option.
#[test]
fn external_overviews_are_refreshed_over_an_extent_under_empty_dir() {
    let dir = tempfile::tempdir().unwrap();
    let a = write(dir.path(), "a.tif", &sample(256, 192), &tiled());
    add_overviews(&a, &OverviewOptions { levels: vec![2], external: true, ..Default::default() }).unwrap();
    let copy = |name: &str| {
        let path = write(dir.path(), name, &sample(256, 192), &tiled());
        std::fs::copy(format!("{a}.ovr"), format!("{path}.ovr")).unwrap();
        path
    };
    // Nearest-neighbour overviews, refreshed by average over overview columns 50..100 only.
    let bbox = vec![[500000.0 + 30.0 * 100.0, 4094240.0, 500000.0 + 30.0 * 200.0, 4100000.0]];
    let refresh = RefreshOptions { external: true, bbox, resampling: Some(Resampling::Average), ..Default::default() };
    let plain = copy("plain.tif");
    assert_eq!(refresh_overviews(&plain, &refresh).unwrap(), vec![(128, 96)]);
    let expected = std::fs::read(format!("{plain}.ovr")).unwrap();
    assert_ne!(expected, std::fs::read(format!("{a}.ovr")).unwrap());
    for key in ["TERRIO_DISABLE_READDIR_ON_OPEN", "GDAL_DISABLE_READDIR_ON_OPEN"] {
        let path = copy(&format!("{key}.tif"));
        terrio::config::push_scope(HashMap::from([(key.to_string(), Some("EMPTY_DIR".to_string()))]));
        let refreshed = refresh_overviews(&path, &refresh);
        terrio::config::pop_scope();
        assert_eq!(refreshed.unwrap(), vec![(128, 96)], "{key}");
        assert_eq!(std::fs::read(format!("{path}.ovr")).unwrap(), expected, "{key}");
    }
}

/// Under `TERRIO_DISABLE_READDIR_ON_OPEN=EMPTY_DIR`, a refresh over an extent reads the `.ovr` it
/// refreshes and nothing else beside the GeoTIFF: a `.msk` and an `.aux.xml` (nodata 7), which
/// change the `.ovr` written without the option, leave it as for the GeoTIFF alone, and so does
/// an `.ovr.msk`.
#[test]
fn external_overviews_refreshed_under_empty_dir_read_no_other_sidecar() {
    let dir = tempfile::tempdir().unwrap();
    let a = write(dir.path(), "a.tif", &sample(256, 192), &tiled());
    add_overviews(&a, &OverviewOptions { levels: vec![2], external: true, ..Default::default() }).unwrap();
    // A per-dataset mask of `cols` x `rows`, invalid where `invalid` says.
    let mask = |path: String, cols: usize, rows: usize, invalid: &dyn Fn(usize, usize) -> bool| {
        let cfg = terrio::RasterConfig { cols, rows, bands: 1, data_type: DataType::U8, ..Default::default() };
        let values = (0..cols * rows).map(|i| if invalid(i % cols, i / cols) { 0.0 } else { 255.0 }).collect();
        let ds = RasterDataset::new(terrio::Raster::from_data(cfg, values).unwrap(), false);
        std::fs::rename(write(dir.path(), "mask.tif", &ds, &RasterWriteOptions::default()), path).unwrap();
    };
    // A copy of `a.tif` and its `.ovr`, with the sidecars `sidecars`.
    let copy = |name: &str, sidecars: &[&str]| {
        let path = write(dir.path(), name, &sample(256, 192), &tiled());
        std::fs::copy(format!("{a}.ovr"), format!("{path}.ovr")).unwrap();
        for sidecar in sidecars {
            let file = format!("{path}{sidecar}");
            match *sidecar {
                ".msk" => mask(file, 256, 192, &|c, r| (120..180).contains(&c) && (48..144).contains(&r)),
                ".ovr.msk" => mask(file, 128, 96, &|c, _| c % 3 == 0),
                _ => {
                    std::fs::write(file, r#"<PAMDataset><PAMRasterBand band="1"><NoDataValue>7</NoDataValue></PAMRasterBand></PAMDataset>"#)
                        .unwrap()
                }
            }
        }
        path
    };
    let bbox = vec![[500000.0 + 30.0 * 100.0, 4094240.0, 500000.0 + 30.0 * 200.0, 4100000.0]];
    let refresh = RefreshOptions { external: true, bbox, resampling: Some(Resampling::Average), ..Default::default() };
    let refreshed = |path: String, option: bool| {
        if option {
            terrio::config::push_scope(HashMap::from([("TERRIO_DISABLE_READDIR_ON_OPEN".to_string(), Some("EMPTY_DIR".to_string()))]));
        }
        let sizes = refresh_overviews(&path, &refresh);
        if option {
            terrio::config::pop_scope();
        }
        assert_eq!(sizes.unwrap(), vec![(128, 96)]);
        std::fs::read(format!("{path}.ovr")).unwrap()
    };
    let alone = refreshed(copy("alone.tif", &[]), true);
    for (k, sidecars) in [&[".msk"][..], &[".aux.xml"][..], &[".ovr.msk"][..], &[".msk", ".aux.xml", ".ovr.msk"][..]].iter().enumerate() {
        assert_eq!(refreshed(copy(&format!("under{k}.tif"), sidecars), true), alone, "{sidecars:?} under the option");
    }
    for (k, sidecars) in [&[".msk"][..], &[".aux.xml"][..]].iter().enumerate() {
        assert_ne!(refreshed(copy(&format!("read{k}.tif"), sidecars), false), alone, "{sidecars:?} without the option");
    }
}

#[test]
fn adding_no_overviews_leaves_the_file_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    // Under 256 pixels: GDAL's automatic levels are none.
    let path = write(dir.path(), "small.tif", &sample(200, 100), &tiled());
    let bytes = std::fs::read(&path).unwrap();
    assert_eq!(add_overviews(&path, &OverviewOptions::default()).unwrap(), Vec::<(usize, usize)>::new());
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
}

#[test]
fn cog_layout_is_kept_when_no_overview_changes() {
    use terrio::ops::overview::RefreshOptions;
    let dir = tempfile::tempdir().unwrap();
    let cog = write(
        dir.path(),
        "c.tif",
        &sample(64, 64),
        &RasterWriteOptions {
            driver: Some(terrio::formats::RasterDriver::Cog),
            tile_size: Some(16),
            overviews: vec![2],
            ..Default::default()
        },
    );
    let bytes = std::fs::read(&cog).unwrap();
    // An extent off the raster changes no overview, so the layout is not broken.
    let off = RefreshOptions { bbox: vec![[0.0, 0.0, 1.0, 1.0]], ..Default::default() };
    assert!(refresh_overviews(&cog, &off).unwrap().is_empty());
    assert_eq!(std::fs::read(&cog).unwrap(), bytes);
    // Under 256 pixels there are no automatic levels to add.
    assert_eq!(add_overviews(&cog, &OverviewOptions::default()).unwrap(), vec![(32, 32), (16, 16)]);
    assert_eq!(std::fs::read(&cog).unwrap(), bytes);
}

#[test]
fn refresh_rejects_a_malformed_bounding_box_before_writing() {
    let dir = tempfile::tempdir().unwrap();
    let path = write(dir.path(), "bad_bbox.tif", &sample(64, 64), &tiled());
    add_overviews(&path, &OverviewOptions { levels: vec![2], ..Default::default() }).unwrap();
    let bytes = std::fs::read(&path).unwrap();
    for bbox in [[10.0, 0.0, 0.0, 10.0], [0.0, 10.0, 10.0, 0.0], [0.0, 0.0, f64::NAN, 1.0]] {
        let options = RefreshOptions { bbox: vec![bbox], ..Default::default() };
        assert!(refresh_overviews(&path, &options).is_err(), "{bbox:?}");
        assert!(refresh_overviews_in_bytes(&bytes, &options).is_err(), "{bbox:?}");
    }
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
}

/// A refresh over an extent of an unreferenced GeoTIFF is refused, by path or in memory, leaving it
/// as it is, as by GDAL 3.13.3 `gdaladdo --partial-refresh-from-projwin` ("Dataset has no
/// geotransform"); a whole refresh is not.
#[test]
fn refresh_over_an_extent_of_an_unreferenced_geotiff_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let mut options = tiled();
    options.creation_options.push(("GEOREFERENCED".into(), "NO".into()));
    let path = write(dir.path(), "unreferenced.tif", &sample(64, 64), &options);
    add_overviews(&path, &OverviewOptions { levels: vec![2], ..Default::default() }).unwrap();
    assert!(!terrio::open_raster_lazy(&path).unwrap().has_geo_transform());
    let bytes = std::fs::read(&path).unwrap();
    let partial = RefreshOptions { bbox: vec![[0.0, 0.0, 16.0, 16.0]], ..Default::default() };
    for err in [refresh_overviews(&path, &partial).unwrap_err(), refresh_overviews_in_bytes(&bytes, &partial).unwrap_err()] {
        assert!(matches!(&err, terrio::Error::InvalidArgument(m) if m.contains("has no geotransform")), "{err}");
    }
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
    refresh_overviews_in_bytes(&bytes, &RefreshOptions::default()).unwrap();
}

/// Directory failure is detected before computing external levels (GDAL 3.13.3 reference).
#[cfg(unix)]
#[test]
fn external_overview_directory_failure_precedes_computation() {
    use std::os::unix::fs::PermissionsExt;
    use terrio::ops::overview::add_overviews_with_progress;
    let dir = tempfile::tempdir().unwrap();
    let path = write(dir.path(), "readonly-dir.tif", &sample(256, 192), &tiled());
    let permissions = std::fs::metadata(dir.path()).unwrap().permissions();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o555)).unwrap();
    let mut seen = Vec::new();
    let result = add_overviews_with_progress(
        &path,
        &OverviewOptions { levels: vec![2, 4], external: true, ..Default::default() },
        &mut |fraction| {
            seen.push(fraction);
            true
        },
    );
    std::fs::set_permissions(dir.path(), permissions).unwrap();
    // Root can write through mode bits; ordinary users must fail before any computed progress.
    if result.is_err() {
        assert_eq!(seen, vec![0.0]);
        assert!(!std::path::Path::new(&format!("{path}.ovr")).exists());
    } else {
        assert_eq!(unsafe { libc::geteuid() }, 0, "{seen:?}");
    }
}

/// FNV-1a (64-bit) of the little-endian bytes of Float32 values.
fn fnv1a64(values: &[f64]) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in values.iter().flat_map(|v| (*v as f32).to_le_bytes()) {
        h = (h ^ byte as u64).wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{h:016x}")
}

/// Average overviews of non-integer ratios are GDAL 3.13.2's, external (`gdaladdo -ro -r average
/// --config COMPRESS_OVERVIEW DEFLATE`) and internal (`gdaladdo -r average`), on a two-band
/// pixel-interleaved Float32 raster wide enough that GDAL computes the external overviews band by
/// band from chunks of 256 rows, whose windows it clamps to the chunk: overview row 128 straddles
/// the chunks (`tests/data/odd_overviews`, `scripts/make_odd_overviews_fixtures.py`, which gives
/// why the values do not depend on fused multiply-adds).
#[test]
fn odd_size_average_overviews_are_gdal_overviews() {
    let expected: serde_json::Value = serde_json::from_str(include_str!("data/odd_overviews/expected.json")).expect("the fixture is JSON");
    let (cols, rows, bands) = (8191usize, 511usize, 2usize);
    assert_eq!((expected["width"].as_u64(), expected["height"].as_u64()), (Some(cols as u64), Some(rows as u64)));
    let nodata = -9999.0;
    let mut values = Vec::with_capacity(cols * rows * bands);
    for b in 1..=bands {
        for y in 0..rows {
            for x in 0..cols {
                let invalid = (x / 37 + y / 23) % 11 == 0 || (x * b + y) % 101 == 0;
                values.push(if invalid { nodata as f32 } else { ((x * 7 + y * 13 * b) % 1000 + y) as f32 });
            }
        }
    }
    let cfg = terrio::RasterConfig { cols, rows, bands, data_type: DataType::F32, nodata, ..Default::default() };
    let ds = RasterDataset::new(terrio::Raster::from_data_native(cfg, terrio::raster::RasterData::F32(values)).unwrap(), true);
    let dir = tempfile::tempdir().unwrap();
    let options = RasterWriteOptions {
        compression: Some("DEFLATE".into()),
        tile_size: Some(256),
        creation_options: vec![("INTERLEAVE".into(), "PIXEL".into())],
        ..Default::default()
    };
    for case in expected["cases"].as_array().unwrap() {
        let external = case["external"].as_bool().unwrap();
        let path = write(dir.path(), &format!("{external}.tif"), &ds, &options);
        let o = OverviewOptions {
            levels: vec![2, 4, 8, 16],
            resampling: Resampling::Average,
            external,
            compression: external.then(|| "DEFLATE".into()),
            ..Default::default()
        };
        add_overviews(&path, &o).unwrap();
        let mut r = terrio::open_raster_lazy(&path).unwrap();
        for (i, level) in case["levels"].as_array().unwrap().iter().enumerate() {
            let (w, h) = r.overviews()[i];
            assert_eq!(level["size"], serde_json::json!([w, h]));
            let data = r.read_window(Window::new(0, 0, w, h), &WindowOptions { bands: vec![], overview: Some(i) }).unwrap();
            let data = data.raster.data.to_f64_vec();
            for (b, want) in level["bands"].as_array().unwrap().iter().enumerate() {
                let band = &data[b * w * h..(b + 1) * w * h];
                let sum: f64 = band.iter().filter(|v| **v != nodata).sum();
                let missing = band.iter().filter(|v| **v == nodata).count();
                let case = format!("{} level {i} band {}", if external { "external" } else { "internal" }, b + 1);
                assert_eq!(missing as u64, want["nodata"].as_u64().unwrap(), "{case}: nodata pixels");
                // numpy sums in another order: the sum tells how far apart values that differ are.
                let want_sum = want["sum"].as_f64().unwrap();
                assert!((sum - want_sum).abs() <= 1e-12 * want_sum.abs(), "{case}: sum of the valid pixels {sum}, GDAL {want_sum}");
                assert_eq!(fnv1a64(band), want["fnv1a64"].as_str().unwrap(), "{case}: values");
            }
        }
        if external {
            // GDAL writes the bands of the sidecar's images apart, which is why it computes them
            // band by band.
            assert_eq!(case["ovr_interleave"], "BAND");
            for d in directories(&std::fs::read(format!("{path}.ovr")).unwrap()) {
                assert_eq!(d[&284], [2], "the .ovr images are band-separate");
                assert_eq!(d[&259], [8], "the .ovr images are DEFLATE compressed");
            }
        }
    }
}

/// Issue #1260: a raster so wide (10300 x 520 Float32 in tiles of 256, with an internal mask)
/// that GDAL 3.13.3 computes the levels of an uncompressed `.ovr` block by block
/// (`GDALRegenerateOverviewsMultiBand`) in the order the `.ovr` lists them: after `2 8`,
/// `2 4 8 16` computes the sidecar's `2 8` and the new `4 16`, each from the previous one only
/// when that one is wider (4 from full resolution, after 8), then `2 8` again. The levels' values
/// are GDAL's (`tests/data/ovr_rebuilds`, `scripts/make_ovr_rebuild_fixtures.py`).
#[test]
fn wide_masked_ovr_rebuilds_take_the_sidecar_order() {
    let expected: serde_json::Value = serde_json::from_str(include_str!("data/ovr_rebuilds/expected.json")).expect("the fixture is JSON");
    let wide = &expected["wide"];
    let (cols, rows) = (10300usize, 520usize);
    assert_eq!(wide["size"], serde_json::json!([cols, rows]));
    let mut values = Vec::with_capacity(cols * rows);
    let mut mask = Vec::with_capacity(cols * rows);
    for y in 0..rows {
        for x in 0..cols {
            values.push(((x * 7 + y * 13) % 1000 + y) as f32);
            mask.push(if (x / 37 + y / 23) % 11 == 0 || (x + y) % 101 == 0 { 0 } else { 255 });
        }
    }
    let cfg = terrio::RasterConfig { cols, rows, bands: 1, data_type: DataType::F32, ..Default::default() };
    let ds = RasterDataset::new(terrio::Raster::from_data_native(cfg, terrio::raster::RasterData::F32(values)).unwrap(), false);
    let dir = tempfile::tempdir().unwrap();
    let options = RasterWriteOptions { compression: Some("DEFLATE".into()), tile_size: Some(256), mask: Some(mask), ..Default::default() };
    let path = write(dir.path(), "wide.tif", &ds, &options);
    for levels in wide["steps"].as_array().unwrap() {
        let levels = levels.as_array().unwrap().iter().map(|l| l.as_u64().unwrap() as usize).collect();
        let o = OverviewOptions { levels, resampling: Resampling::Average, external: true, ..Default::default() };
        add_overviews(&path, &o).unwrap();
    }
    let mut r = terrio::open_raster_lazy(&path).unwrap();
    let levels = wide["levels"].as_array().unwrap();
    assert_eq!(r.overviews().len(), levels.len());
    for level in levels {
        let size = (level["size"][0].as_u64().unwrap() as usize, level["size"][1].as_u64().unwrap() as usize);
        let i = r.overviews().iter().position(|s| *s == size).unwrap_or_else(|| panic!("no {size:?} level"));
        let data = r.read_window(Window::new(0, 0, size.0, size.1), &WindowOptions { bands: vec![1], overview: Some(i) }).unwrap();
        assert_eq!(fnv1a64(&data.raster.data.to_f64_vec()), level["fnv1a64"].as_str().unwrap(), "{size:?} level");
    }
}
