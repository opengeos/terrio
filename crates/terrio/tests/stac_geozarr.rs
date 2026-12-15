//! STAC items, collections and mosaics (`STAC:` and `STACIT:` names), and GeoZarr stores.
//!
//! The synthetic tests always run. The tests on real files need `TERRIO_TEST_DATA` (see
//! `scripts/fetch_test_data.sh`); the one that queries Earth Search is ignored by default: run it
//! with `cargo test -- --ignored`. Its expected values come from GDAL 3.12's STACIT driver.

use serde_json::json;
use std::path::Path;
use terrio::info::{Info, InfoOptions};
use terrio::{DataType, Dataset, Raster, RasterConfig, RasterDataset, RasterWriteOptions, Window, WindowOptions};

#[path = "common/test_data.rs"]
mod test_data;
use test_data::data;

/// A 1-band UInt16 tile of `w` x `h` 10 m pixels with its top left corner at `(x0, y1)` in UTM
/// zone 13N, its values `base + column` (0 is nodata).
fn tile(x0: f64, y1: f64, w: usize, h: usize, base: u16, zero_col: Option<usize>) -> RasterDataset {
    let cfg = RasterConfig {
        cols: w,
        rows: h,
        bands: 1,
        x_min: x0,
        y_min: y1 - h as f64 * 10.0,
        cell_size: 10.0,
        nodata: 0.0,
        data_type: DataType::U16,
        crs: terrio::raster::CrsInfo::from_epsg(32613),
        ..Default::default()
    };
    let values: Vec<f64> = (0..w * h).map(|i| if Some(i % w) == zero_col { 0.0 } else { (base as usize + i % w) as f64 }).collect();
    let data = terrio::raster::RasterData::from_f64_vec(DataType::U16, values);
    RasterDataset::new(Raster::from_data_native(cfg, data).unwrap(), true)
}

fn item(id: &str, datetime: &str, x0: f64, y1: f64, w: usize, h: usize, href: &str) -> serde_json::Value {
    json!({
        "type": "Feature",
        "stac_version": "1.0.0",
        "stac_extensions": ["https://stac-extensions.github.io/projection/v1.1.0/schema.json"],
        "id": id,
        "collection": "tiles",
        "properties": {"datetime": datetime, "proj:epsg": 32613, "eo:cloud_cover": 1.5},
        "geometry": {"type": "Polygon", "coordinates": [[[-105.0, 40.0], [-104.9, 40.0], [-104.9, 40.1], [-105.0, 40.0]]]},
        "bbox": [-105.0, 40.0, -104.9, 40.1],
        "links": [],
        "assets": {
            "data": {"href": href, "type": "image/tiff; application=geotiff", "roles": ["data"],
                     "proj:shape": [h, w], "proj:transform": [10.0, 0.0, x0, 0.0, -10.0, y1, 0.0, 0.0, 1.0]},
            "thumbnail": {"href": "thumb.png", "type": "image/png", "roles": ["thumbnail"]},
            "metadata": {"href": "meta.xml", "type": "application/xml", "roles": ["metadata"]}
        }
    })
}

/// Two overlapping tiles and their items: `a` (older) at x 500000, `b` (newer) 40 m east, with a
/// column of nodata.
fn stac_fixture(dir: &Path) -> (String, String) {
    std::fs::create_dir_all(dir.join("tiles")).unwrap();
    let opts = RasterWriteOptions::default();
    terrio::write_raster_dataset(&tile(500000.0, 4400000.0, 8, 6, 100, None), dir.join("tiles/a.tif").to_str().unwrap(), &opts).unwrap();
    terrio::write_raster_dataset(&tile(500040.0, 4400000.0, 8, 6, 200, Some(1)), dir.join("tiles/b.tif").to_str().unwrap(), &opts).unwrap();
    let a = item("a", "2023-07-01T00:00:00Z", 500000.0, 4400000.0, 8, 6, "./tiles/a.tif");
    let b = item("b", "2023-07-05T00:00:00Z", 500040.0, 4400000.0, 8, 6, "tiles/b.tif");
    let item_path = dir.join("a.json");
    std::fs::write(&item_path, serde_json::to_vec(&a).unwrap()).unwrap();
    // Newest first, as STAC APIs sort them: the mosaic draws the oldest first.
    let fc = json!({"type": "FeatureCollection", "features": [b, a], "links": []});
    let fc_path = dir.join("items.json");
    std::fs::write(&fc_path, serde_json::to_vec(&fc).unwrap()).unwrap();
    (item_path.to_string_lossy().into_owned(), fc_path.to_string_lossy().into_owned())
}

#[test]
fn stac_items_and_assets() {
    let dir = tempfile::tempdir().unwrap();
    let (item_path, _) = stac_fixture(dir.path());
    // The item: its footprint, with its STAC members as fields, and its data assets as subdatasets.
    let Info::Vector(v) = terrio::info::info_path(&item_path, &InfoOptions::default()).unwrap() else { panic!() };
    assert_eq!(v.layers[0].feature_count, 1);
    let fields: Vec<&str> = v.layers[0].fields.iter().map(|f| f.name.as_str()).collect();
    for f in ["id", "datetime", "eo:cloud_cover", "stac_version", "assets.data.href", "assets.data.proj:shape", "collection"] {
        assert!(fields.contains(&f), "{f} not in {fields:?}");
    }
    let names: Vec<&str> = v.subdatasets.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, [format!("STAC:\"{item_path}\":data")]);
    // The asset, by both names, read in place.
    for name in [format!("STAC:\"{item_path}\":data"), format!("{item_path}!data")] {
        let mut r = terrio::open_raster_lazy(&name).unwrap();
        assert!(r.is_lazy());
        assert_eq!((r.width(), r.height()), (8, 6));
        let ds = r.read().unwrap();
        assert_eq!(ds.raster.get(0, 0, 3), 103.0);
        let Dataset::Raster(ds) = terrio::open(&name).unwrap() else { panic!() };
        assert_eq!(ds.geo_transform(), [500000.0, 10.0, 0.0, 4400000.0, 0.0, -10.0]);
    }
    assert!(terrio::open(&format!("STAC:\"{item_path}\":nope")).is_err());
}

#[test]
fn stacit_mosaics_items_by_datetime() {
    let dir = tempfile::tempdir().unwrap();
    let (_, fc_path) = stac_fixture(dir.path());
    // The item collection: two footprints, one mosaic per asset (thumbnails and metadata left out).
    let Info::Vector(v) = terrio::info::info_path(&fc_path, &InfoOptions::default()).unwrap() else { panic!() };
    assert_eq!(v.layers[0].feature_count, 2);
    let names: Vec<&str> = v.subdatasets.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, [format!("STACIT:\"{fc_path}\":asset=data")]);
    let name = format!("STACIT:\"{fc_path}\":asset=data");
    let mut r = terrio::open_raster_lazy(&name).unwrap();
    assert_eq!(r.driver(), terrio::formats::RasterDriver::STACIT);
    assert_eq!((r.width(), r.height(), r.nodata()), (12, 6, Some(0.0)));
    assert_eq!(r.geo_transform(), [500000.0, 10.0, 0.0, 4400000.0, 0.0, -10.0]);
    let ds = r.read().unwrap();
    // Columns 0-3: a; 4 onwards: b, except b's nodata column (5), where a shows through.
    let row: Vec<f64> = (0..12).map(|c| ds.raster.get(0, 2, c)).collect();
    assert_eq!(row, [100.0, 101.0, 102.0, 103.0, 200.0, 105.0, 202.0, 203.0, 204.0, 205.0, 206.0, 207.0]);
    // A window reads the same values.
    let w = r.read_window(Window::new(3, 1, 4, 2), &WindowOptions::default()).unwrap();
    assert_eq!((0..4).map(|c| w.raster.get(0, 1, c)).collect::<Vec<_>>(), [103.0, 200.0, 105.0, 202.0]);
    // The whole mosaic in memory, through the CRS filter.
    let Dataset::Raster(m) = terrio::open(&format!("STACIT:\"{fc_path}\":asset=data,crs=EPSG_32613")).unwrap() else { panic!() };
    assert_eq!(m.raster.data.to_f64_vec(), ds.raster.data.to_f64_vec());
    assert!(terrio::open_raster(&format!("STACIT:\"{fc_path}\":asset=data,crs=EPSG_4326")).is_err());
    // As vectors: the footprints.
    let v = terrio::open_vector(&fc_path, &Default::default()).unwrap();
    assert_eq!(v.layers[0].len(), 2);
}

/// A mosaic read at a reduced size reads each item from its overviews, as GDAL's STACIT does (its
/// sources each choose their overview): the newer item over the older, but where its overview
/// holds nodata.
#[test]
fn stacit_reduced_reads_take_the_items_overviews() {
    let dir = tempfile::tempdir().unwrap();
    // 16 x 8 UInt16 tiles of `base + 10 * (column % 2) + 20 * (row % 2)`: their average overviews
    // hold `base + 15`, where sampling full resolution would give `base + 30`. The newer tile, 8
    // pixels east, has nodata (0) in its first 4 columns.
    let write = |name: &str, x0: f64, base: u16, holes: usize| {
        let cfg = RasterConfig {
            cols: 16,
            rows: 8,
            bands: 1,
            x_min: x0,
            y_min: 4400000.0 - 80.0,
            cell_size: 10.0,
            nodata: 0.0,
            data_type: DataType::U16,
            crs: terrio::raster::CrsInfo::from_epsg(32613),
            ..Default::default()
        };
        let values =
            (0..128).map(|i| if i % 16 < holes { 0.0 } else { (base as usize + 10 * (i % 2) + 20 * (i / 16 % 2)) as f64 }).collect();
        let raster = Raster::from_data_native(cfg, terrio::raster::RasterData::from_f64_vec(DataType::U16, values)).unwrap();
        let options = RasterWriteOptions { overviews: vec![2], overview_resampling: Some("average".into()), ..Default::default() };
        terrio::write_raster_dataset(&RasterDataset::new(raster, true), dir.path().join(name).to_str().unwrap(), &options).unwrap();
    };
    write("a.tif", 500000.0, 100, 0);
    write("b.tif", 500080.0, 200, 4);
    let a = item("a", "2023-07-01T00:00:00Z", 500000.0, 4400000.0, 16, 8, "a.tif");
    let b = item("b", "2023-07-05T00:00:00Z", 500080.0, 4400000.0, 16, 8, "b.tif");
    let fc_path = dir.path().join("items.json");
    std::fs::write(&fc_path, serde_json::to_vec(&json!({"type": "FeatureCollection", "features": [b, a], "links": []})).unwrap()).unwrap();
    let mut r = terrio::open_raster_lazy(&format!("STACIT:\"{}\":asset=data", fc_path.display())).unwrap();
    assert_eq!((r.width(), r.height()), (24, 8));
    let half = r.read_resampled(&terrio::ResampledReadOptions { size: (12, 4), ..Default::default() }).unwrap();
    let row: Vec<f64> = (0..12).map(|c| half.raster.get(0, 1, c)).collect();
    assert_eq!(row, [115.0, 115.0, 115.0, 115.0, 115.0, 115.0, 215.0, 215.0, 215.0, 215.0, 215.0, 215.0]);
    // A shared handle reads the same, as does the raster it was taken from.
    let mut alias = r.shared();
    for r in [&mut alias, &mut r] {
        let half = r.read_resampled(&terrio::ResampledReadOptions { size: (12, 4), ..Default::default() }).unwrap();
        assert_eq!((0..12).map(|c| half.raster.get(0, 1, c)).collect::<Vec<_>>(), row);
    }
    // A window of 3.5 x 4 pixels is given to the item as 4 x 4, which takes the overview into 2 x 2;
    // truncated to 3 x 4, it would sample full resolution (120).
    let window = Some((0.0, 0.0, 3.5, 4.0));
    let part = r.read_resampled(&terrio::ResampledReadOptions { window, size: (2, 2), ..Default::default() }).unwrap();
    assert_eq!(part.raster.get(0, 0, 0), 115.0);
}

#[test]
#[ignore = "queries Earth Search and reads Sentinel-2 COGs on AWS"]
fn earth_search_mosaic_matches_gdal_stacit() {
    let q = "https://earth-search.aws.element84.com/v1/search?collections=sentinel-2-l2a&bbox=-105.05,40.5,-104.95,40.6&datetime=2023-07-05T00:00:00Z/2023-07-05T23:59:59Z&limit=10";
    // gdalinfo 'STACIT:"<q>"': 32 subdatasets, one per COG and JPEG 2000 asset.
    let Info::Vector(v) = terrio::info::info_path(&format!("STACIT:\"{q}\""), &InfoOptions::default()).unwrap() else { panic!() };
    assert_eq!(v.subdatasets.len(), 32);
    assert_eq!(v.subdatasets[0].name, format!("STACIT:\"{q}\":asset=aot"));
    let mut r = terrio::open_raster_lazy(&format!("STACIT:\"{q}\":asset=red")).unwrap();
    assert_eq!((r.width(), r.height()), (20982, 20982));
    assert_eq!(r.geo_transform(), [399960.0, 10.0, 0.0, 4600020.0, 0.0, -10.0]);
    assert_eq!(r.crs().epsg, Some(32613));
    // gdal_translate -srcwin 9980 9980 48 48: where four tiles meet.
    let w = r.read_window(Window::new(9980, 9980, 48, 48), &WindowOptions::default()).unwrap();
    let s = terrio::info::band_statistics(&w, 0).unwrap();
    assert_eq!((s.min, s.max, s.valid_count), (10504.0, 12392.0, 2304));
    assert!((s.mean - 11480.295).abs() < 1e-3, "{}", s.mean);
}

/// A GeoZarr v3 store as the conventions' examples lay it out: a multiscales group whose levels
/// are groups holding an array, `proj:code` and `spatial:dimensions` on the group, and each
/// level's `spatial:transform` in the layout.
fn write_spec_store(dir: &Path, node: bool) {
    let arr = |p: &Path, w: usize, h: usize, values: &[f32]| {
        std::fs::create_dir_all(p.join("c/0")).unwrap();
        let meta = json!({
            "zarr_format": 3, "node_type": "array", "shape": [h, w], "data_type": "float32",
            "chunk_grid": {"name": "regular", "configuration": {"chunk_shape": [h, w]}},
            "chunk_key_encoding": {"name": "default", "configuration": {"separator": "/"}},
            "fill_value": "NaN", "codecs": [{"name": "bytes", "configuration": {"endian": "little"}}],
            "attributes": {}, "dimension_names": ["y", "x"]
        });
        std::fs::write(p.join("zarr.json"), meta.to_string()).unwrap();
        let bytes: Vec<u8> = values.iter().flat_map(|v| v.to_le_bytes()).collect();
        std::fs::write(p.join("c/0/0"), bytes).unwrap();
    };
    let group = |p: &Path, attrs: serde_json::Value| {
        std::fs::create_dir_all(p).unwrap();
        std::fs::write(p.join("zarr.json"), json!({"zarr_format": 3, "node_type": "group", "attributes": attrs}).to_string()).unwrap();
    };
    let full: Vec<f32> = (0..6 * 4).map(|i| i as f32).collect();
    let half: Vec<f32> = vec![0.0, 2.0, 4.0, 12.0, 14.0, 16.0];
    let reg = if node { "node" } else { "pixel" };
    group(
        dir,
        json!({
            "zarr_conventions": [
                {"uuid": "d35379db-88df-4056-af3a-620245f8e347", "name": "multiscales"},
                {"uuid": "f17cb550-5864-4468-aeb7-f3180cfb622f", "name": "proj"},
                {"uuid": "689b58e2-cf7b-45e0-9fff-9cfc0883d6b4", "name": "spatial"}
            ],
            "multiscales": {"layout": [
                {"asset": "r10m", "transform": {"scale": [1.0, 1.0], "translation": [0.0, 0.0]},
                 "spatial:shape": [4, 6], "spatial:transform": [10.0, 0.0, 500000.0, 0.0, -10.0, 5000000.0]},
                {"asset": "r20m", "derived_from": "r10m", "transform": {"scale": [2.0, 2.0], "translation": [0.0, 0.0]},
                 "spatial:shape": [2, 3], "spatial:transform": [20.0, 0.0, 500000.0, 0.0, -20.0, 5000000.0]}
            ]},
            "proj:code": "EPSG:32633",
            "spatial:dimensions": ["y", "x"],
            "spatial:registration": reg
        }),
    );
    for (level, w, h, values) in [("r10m", 6, 4, &full), ("r20m", 3, 2, &half)] {
        group(&dir.join(level), json!({}));
        arr(&dir.join(level).join("b04"), w, h, values);
    }
}

#[test]
fn geozarr_conventions_are_read() {
    let dir = tempfile::tempdir().unwrap();
    for node in [false, true] {
        let store = dir.path().join(format!("s2_{node}.zarr"));
        write_spec_store(&store, node);
        let p = store.to_str().unwrap();
        let ds = terrio::open_raster(p).unwrap();
        assert_eq!(ds.crs().epsg, Some(32633));
        assert_eq!((ds.raster.cols, ds.raster.rows), (6, 4));
        // Node registration: the transform locates pixel centres.
        let x0 = if node { 499995.0 } else { 500000.0 };
        let y1 = if node { 5000005.0 } else { 5000000.0 };
        assert_eq!(ds.geo_transform(), [x0, 10.0, 0.0, y1, 0.0, -10.0]);
        // The 20 m level is an overview.
        let mut r = terrio::open_raster_lazy(p).unwrap();
        assert_eq!(r.overviews(), [(3, 2)]);
        let o = r.read_window(Window::new(0, 0, 3, 2), &WindowOptions { bands: vec![], overview: Some(0) }).unwrap();
        assert_eq!(o.raster.data.to_f64_vec(), [0.0, 2.0, 4.0, 12.0, 14.0, 16.0]);
        assert_eq!(o.geo_transform()[1], 20.0);
        let Info::Raster(i) = terrio::info::info_path(p, &InfoOptions::default()).unwrap() else { panic!() };
        assert_eq!(i.overviews, [[3, 2]]);
    }
}

/// The spec store of [`write_spec_store`] with the `spatial:transform` of each layout entry
/// replaced: the full resolution's (`base`) and the 20 m level's (`level`). The 20 m level's
/// `transform.translation` is set as a pyramid of pixel centres would set it; terrio does not
/// read it (the absolute `spatial:transform` places the level).
fn offset_store(dir: &Path, base: [f64; 6], level: [f64; 6]) -> String {
    let store = dir.join("s2_offset.zarr");
    write_spec_store(&store, false);
    let root = store.join("zarr.json");
    let mut meta: serde_json::Value = serde_json::from_slice(&std::fs::read(&root).unwrap()).unwrap();
    let layout = &mut meta["attributes"]["multiscales"]["layout"];
    layout[0]["spatial:transform"] = json!(base);
    layout[1]["transform"]["translation"] = json!([0.5, 0.5]);
    layout[1]["spatial:transform"] = json!(level);
    std::fs::write(&root, meta.to_string()).unwrap();
    store.to_str().unwrap().to_string()
}

/// Window `w` of `r`'s first overview, all bands.
fn overview(r: &mut terrio::LazyRaster, w: Window) -> RasterDataset {
    r.read_window(w, &WindowOptions { bands: vec![], overview: Some(0) }).unwrap()
}

/// A multiscales level placed apart from the full resolution keeps its own position: the
/// `spatial:transform` of its layout entry, which the multiscales convention (v0.1, "Absolute
/// Positioning") makes the level's absolute georeferencing, not the full resolution's transform
/// scaled to the level's size.
#[test]
fn multiscales_levels_keep_their_own_spatial_transform() {
    let dir = tempfile::tempdir().unwrap();
    // The 20 m level offset by half a 10 m pixel (5 m east and south).
    let p = offset_store(dir.path(), [10.0, 0.0, 500000.0, 0.0, -10.0, 5000000.0], [20.0, 0.0, 500005.0, 0.0, -20.0, 4999995.0]);
    let mut r = terrio::open_raster_lazy(&p).unwrap();
    assert_eq!(r.geo_transform(), [500000.0, 10.0, 0.0, 5000000.0, 0.0, -10.0]);
    assert_eq!(r.overviews(), [(3, 2)]);
    assert_eq!(r.level_geo_transform(Some(0)).unwrap(), [500005.0, 20.0, 0.0, 4999995.0, 0.0, -20.0]);
    let whole = overview(&mut r, Window::new(0, 0, 3, 2));
    assert_eq!(whole.geo_transform(), [500005.0, 20.0, 0.0, 4999995.0, 0.0, -20.0]);
    assert_eq!(whole.raster.data.to_f64_vec(), [0.0, 2.0, 4.0, 12.0, 14.0, 16.0]);
    // A window of the level: offset from the level's origin, not the full resolution's.
    let part = overview(&mut r, Window::new(1, 1, 2, 1));
    assert_eq!(part.geo_transform(), [500025.0, 20.0, 0.0, 4999975.0, 0.0, -20.0]);
    assert_eq!(part.raster.data.to_f64_vec(), [14.0, 16.0]);
}

/// A ground window read from an offset multiscales level (`-ovr 0 -projwin`) is the window
/// asked for, on the level's own grid; a pipeline's band selection keeps the level's position.
#[test]
fn ground_windows_and_band_views_of_offset_multiscales_levels() {
    use terrio::ops::overview::OverviewSelection;
    use terrio::ops::pipeline::{Pipeline, PipelineData};
    use terrio::ops::translate::{TranslateOptions, translate_lazy};
    let dir = tempfile::tempdir().unwrap();
    let p = offset_store(dir.path(), [10.0, 0.0, 500000.0, 0.0, -10.0, 5000000.0], [20.0, 0.0, 500005.0, 0.0, -20.0, 4999995.0]);
    let mut r = terrio::open_raster_lazy(&p).unwrap();
    // Full-resolution columns 2..6 and rows 0..4: the output starts where they do, its pixels'
    // centres in the level's columns 1 and 2 and rows 0 and 1.
    let options = TranslateOptions { proj_win: Some((500020.0, 5000000.0, 500060.0, 4999960.0)), ..Default::default() };
    let out = translate_lazy(&mut r, &options, OverviewSelection::Level(0)).unwrap();
    assert_eq!((out.raster.cols, out.raster.rows), (2, 2));
    assert_eq!(out.geo_transform(), [500020.0, 20.0, 0.0, 5000000.0, 0.0, -20.0]);
    assert_eq!(out.raster.data.to_f64_vec(), [2.0, 4.0, 14.0, 16.0]);
    let whole = translate_lazy(&mut r, &TranslateOptions::default(), OverviewSelection::Level(0)).unwrap();
    assert_eq!(whole.geo_transform(), [500005.0, 20.0, 0.0, 4999995.0, 0.0, -20.0]);
    assert_eq!(whole.raster.data.to_f64_vec(), [0.0, 2.0, 4.0, 12.0, 14.0, 16.0]);
    let tokens: Vec<String> = ["read", &p, "!", "select", "1"].iter().map(|s| s.to_string()).collect();
    let Some(PipelineData::Raster(mut view)) = Pipeline::from_tokens(&tokens).unwrap().run().unwrap().data else { panic!("raster") };
    assert_eq!(view.level_geo_transform(Some(0)).unwrap(), [500005.0, 20.0, 0.0, 4999995.0, 0.0, -20.0]);
    let level = overview(&mut view, Window::new(1, 1, 2, 1));
    assert_eq!(level.geo_transform(), [500025.0, 20.0, 0.0, 4999975.0, 0.0, -20.0]);
    assert_eq!(level.raster.data.to_f64_vec(), [14.0, 16.0]);
}

/// A ground window of a level placed three quarters of its pixel from the scaled full resolution
/// (15 m east) is read from the level's own columns through the lazy resampled read: full-resolution
/// column 4 is 1.25 level pixels in, so the output's centre falls in level column 1, not the scaled
/// window's column 2.
#[test]
fn ground_windows_of_offset_multiscales_levels_read_lazily_from_their_own_grid() {
    use terrio::ops::overview::OverviewSelection;
    use terrio::ops::translate::{TranslateOptions, translate_lazy};
    let dir = tempfile::tempdir().unwrap();
    let p = offset_store(dir.path(), [10.0, 0.0, 500000.0, 0.0, -10.0, 5000000.0], [20.0, 0.0, 500015.0, 0.0, -20.0, 5000000.0]);
    let mut r = terrio::open_raster_lazy(&p).unwrap();
    assert_eq!(r.level_geo_transform(Some(0)).unwrap(), [500015.0, 20.0, 0.0, 5000000.0, 0.0, -20.0]);
    let options = TranslateOptions { proj_win: Some((500040.0, 5000000.0, 500060.0, 4999980.0)), ..Default::default() };
    let out = translate_lazy(&mut r, &options, OverviewSelection::Level(0)).unwrap();
    assert_eq!((out.raster.cols, out.raster.rows), (1, 1));
    assert_eq!(out.geo_transform(), [500040.0, 20.0, 0.0, 5000000.0, 0.0, -20.0]);
    assert_eq!(out.raster.data.to_f64_vec(), [2.0]);
}

/// The store of `ground_windows_of_offset_multiscales_levels_read_lazily_from_their_own_grid`: a
/// 20 m level (values 0, 2, 4 over 12, 14, 16) placed 15 m east of the 10 m full resolution's
/// origin, three quarters of its pixel, so that its columns span 500015 to 500075.
fn store_with_a_level_placed_east(dir: &Path) -> String {
    offset_store(dir, [10.0, 0.0, 500000.0, 0.0, -10.0, 5000000.0], [20.0, 0.0, 500015.0, 0.0, -20.0, 5000000.0])
}

/// The values a 3x2 grid of 20 m pixels over the full resolution's extent samples by nearest
/// neighbour from the 15 m-offset level of [`store_with_a_level_placed_east`]: centres at x 500010, 500030 and
/// 500050 are in its columns 0 (500010 is west of the level, whose edge pixel stands for it), 0
/// and 1. Mapped by the ratio of the levels' sizes, they were its columns 0, 1 and 2
/// (`[0, 2, 4, 12, 14, 16]`).
const LEVEL_PLACED_EAST_SAMPLED_ON_ITS_GRID: [f64; 6] = [0.0, 0.0, 2.0, 12.0, 12.0, 14.0];

/// Reads that choose an overview themselves (`RasterIO`'s choice for an output smaller than the
/// window: `read_resampled`, `translate -outsize`) sample a level the store places apart from the
/// scaled full resolution where the output's pixels are.
#[test]
fn resampled_reads_choosing_an_offset_multiscales_level_sample_it_where_their_pixels_are() {
    use terrio::ResampledReadOptions;
    use terrio::ops::overview::OverviewSelection;
    use terrio::ops::translate::{Size, TranslateOptions, translate_lazy};
    let dir = tempfile::tempdir().unwrap();
    let p = store_with_a_level_placed_east(dir.path());
    let mut r = terrio::open_raster_lazy(&p).unwrap();
    let out = r.read_resampled(&ResampledReadOptions { size: (3, 2), ..Default::default() }).unwrap();
    assert_eq!(out.geo_transform(), [500000.0, 20.0, 0.0, 5000000.0, 0.0, -20.0]);
    assert_eq!(out.raster.data.to_f64_vec(), LEVEL_PLACED_EAST_SAMPLED_ON_ITS_GRID);
    let options = TranslateOptions { out_size: Some((Size::Pixels(3), Size::Pixels(2))), ..Default::default() };
    let out = translate_lazy(&mut r, &options, OverviewSelection::Auto).unwrap();
    assert_eq!(out.geo_transform(), [500000.0, 20.0, 0.0, 5000000.0, 0.0, -20.0]);
    assert_eq!(out.raster.data.to_f64_vec(), LEVEL_PLACED_EAST_SAMPLED_ON_ITS_GRID);
    // A window: full-resolution columns 2..6, whose 20 m pixels' centres (500030, 500050) are in
    // the level's columns 0 and 1.
    let window = ResampledReadOptions { window: Some((2.0, 0.0, 4.0, 4.0)), size: (2, 2), ..Default::default() };
    let out = r.read_resampled(&window).unwrap();
    assert_eq!(out.geo_transform(), [500020.0, 20.0, 0.0, 5000000.0, 0.0, -20.0]);
    assert_eq!(out.raster.data.to_f64_vec(), [0.0, 2.0, 12.0, 14.0]);
    // Bilinear: the level's pixel centres are at x 500025, 500045 and 500065, so the output's
    // centres are a quarter of a level pixel east of the first and second (500010 is held at the
    // first, west of the level's first centre).
    let bilinear = ResampledReadOptions { size: (3, 2), resampling: terrio::ops::Resampling::Bilinear, ..Default::default() };
    let out = r.read_resampled(&bilinear).unwrap();
    assert_eq!(out.raster.data.to_f64_vec(), [0.0, 0.25 * 2.0, 2.0 + 0.25 * 2.0, 12.0, 12.5, 14.5]);
}

/// A level placed further from the window read than a level pixel (100 m west: the 20 m level
/// spans 499900 to 499960, west of the 10 m full resolution; or 30 m east) is declined: a resampled read, by a
/// kernel that would read past the level, reads the full resolution, as `-ovr NONE` does.
#[test]
fn resampled_reads_decline_a_multiscales_level_placed_past_their_window() {
    use terrio::ResampledReadOptions;
    use terrio::ops::Resampling;
    use terrio::ops::overview::OverviewSelection;
    use terrio::ops::translate::{Size, TranslateOptions, translate_lazy};
    // So is one that overlaps the window but starts more than a level pixel east of it (30 m: a level
    // pixel and a half), which a read of the window's west edge would read past.
    for (k, x) in [499900.0, 500030.0].into_iter().enumerate() {
        let dir = tempfile::tempdir().unwrap();
        let p = offset_store(dir.path(), [10.0, 0.0, 500000.0, 0.0, -10.0, 5000000.0], [20.0, 0.0, x, 0.0, -20.0, 5000000.0]);
        let mut r = terrio::open_raster_lazy(&p).unwrap();
        for resampling in [Resampling::Bilinear, Resampling::Cubic, Resampling::Nearest] {
            let out = r.read_resampled(&ResampledReadOptions { size: (3, 2), resampling, ..Default::default() }).unwrap();
            let options =
                TranslateOptions { out_size: Some((Size::Pixels(3), Size::Pixels(2))), resampling: Some(resampling), ..Default::default() };
            let full = translate_lazy(&mut r, &options, OverviewSelection::None).unwrap();
            assert_eq!(out.raster.data.to_f64_vec(), full.raster.data.to_f64_vec(), "case {k}: {resampling:?}");
            assert_eq!(
                translate_lazy(&mut r, &options, OverviewSelection::Auto).unwrap().raster.data.to_f64_vec(),
                full.raster.data.to_f64_vec(),
                "case {k}: {resampling:?}"
            );
        }
    }
}

/// A warp choosing an overview level the store places apart from the scaled full resolution
/// warps it from where the level is. As a warp of any source, a pixel whose centre is past the
/// level's edge (x 500010, west of the level's 500015) is nodata, where resampled reads take the
/// level's edge pixel; by the ratio of the levels' sizes, the warp read `[0, 2, 4, 12, 14, 16]`.
#[test]
fn warps_choosing_an_offset_multiscales_level_warp_it_from_where_it_is() {
    use terrio::ops::warp::{WarpOptions, warp_lazy};
    let dir = tempfile::tempdir().unwrap();
    let p = store_with_a_level_placed_east(dir.path());
    let mut r = terrio::open_raster_lazy(&p).unwrap();
    let out = warp_lazy(&mut r, &WarpOptions { resolution: Some((20.0, 20.0)), ..Default::default() }).unwrap();
    assert_eq!(out.geo_transform(), [500000.0, 20.0, 0.0, 5000000.0, 0.0, -20.0]);
    let values = out.raster.data.to_f64_vec();
    assert!(values[0].is_nan() && values[3].is_nan(), "{values:?}");
    assert_eq!([values[1], values[2], values[4], values[5]], [0.0, 2.0, 12.0, 14.0]);
}

/// A pipeline's resize of a store, which warps its raw pixels, reads a level the store places
/// apart from the scaled full resolution from where the level is, as a warp does.
#[test]
fn resizes_choosing_an_offset_multiscales_level_warp_it_from_where_it_is() {
    use terrio::ops::pipeline::{Pipeline, PipelineData};
    let dir = tempfile::tempdir().unwrap();
    let p = store_with_a_level_placed_east(dir.path());
    let tokens: Vec<String> = ["read", &p, "!", "resize", "--size", "3,2"].iter().map(|s| s.to_string()).collect();
    let Some(PipelineData::Raster(mut out)) = Pipeline::from_tokens(&tokens).unwrap().run().unwrap().data else { panic!("raster") };
    let out = out.read_window(Window::new(0, 0, 3, 2), &Default::default()).unwrap();
    assert_eq!(out.geo_transform(), [500000.0, 20.0, 0.0, 5000000.0, 0.0, -20.0]);
    let values = out.raster.data.to_f64_vec();
    assert_eq!([values[1], values[2], values[4], values[5]], [0.0, 2.0, 12.0, 14.0], "{values:?}");
}

/// A pipeline's crop of a store whose level is placed apart from the scaled full resolution keeps
/// the crop's extent at the level's size, sampling the level where the crop's pixels are, as the
/// store itself is sampled.
#[test]
fn crops_of_offset_multiscales_levels_sample_the_level_where_their_pixels_are() {
    use terrio::ResampledReadOptions;
    use terrio::ops::pipeline::{Pipeline, PipelineData};
    let dir = tempfile::tempdir().unwrap();
    let p = store_with_a_level_placed_east(dir.path());
    let tokens: Vec<String> = ["read", &p, "!", "clip", "--bbox", "500020,4999960,500060,5000000"].iter().map(|s| s.to_string()).collect();
    let Some(PipelineData::Raster(mut crop)) = Pipeline::from_tokens(&tokens).unwrap().run().unwrap().data else { panic!("raster") };
    assert_eq!((crop.width(), crop.height()), (4, 4));
    assert_eq!(crop.overviews(), [(2, 2)]);
    // The crop's level is its extent in 20 m pixels, whose centres (500030, 500050) are in the
    // level's columns 0 and 1, not 1 and 2, the crop's window scaled onto the level.
    assert_eq!(crop.level_geo_transform(Some(0)).unwrap(), [500020.0, 20.0, 0.0, 5000000.0, 0.0, -20.0]);
    let level = overview(&mut crop, Window::new(0, 0, 2, 2));
    assert_eq!(level.raster.data.to_f64_vec(), [0.0, 2.0, 12.0, 14.0]);
    let out = crop.read_resampled(&ResampledReadOptions { size: (2, 2), ..Default::default() }).unwrap();
    assert_eq!(out.geo_transform(), [500020.0, 20.0, 0.0, 5000000.0, 0.0, -20.0]);
    assert_eq!(out.raster.data.to_f64_vec(), [0.0, 2.0, 12.0, 14.0]);
}

/// A south-up store (rows stored south first, a positive row step): its levels are read north-up,
/// each at its own `spatial:transform` turned north-up (origin at the level's top).
#[test]
fn south_up_multiscales_levels_keep_their_own_spatial_transform() {
    let dir = tempfile::tempdir().unwrap();
    // Origins at the bottom: the 10 m level spans 4999960 to 5000000, the 20 m level 4999965 to
    // 5000005, offset 5 m east and north.
    let p = offset_store(dir.path(), [10.0, 0.0, 500000.0, 0.0, 10.0, 4999960.0], [20.0, 0.0, 500005.0, 0.0, 20.0, 4999965.0]);
    let mut r = terrio::open_raster_lazy(&p).unwrap();
    assert_eq!(r.geo_transform(), [500000.0, 10.0, 0.0, 5000000.0, 0.0, -10.0]);
    assert_eq!(r.level_geo_transform(Some(0)).unwrap(), [500005.0, 20.0, 0.0, 5000005.0, 0.0, -20.0]);
    let whole = overview(&mut r, Window::new(0, 0, 3, 2));
    assert_eq!(whole.geo_transform(), [500005.0, 20.0, 0.0, 5000005.0, 0.0, -20.0]);
    // The stored rows reversed: the northern row first.
    assert_eq!(whole.raster.data.to_f64_vec(), [12.0, 14.0, 16.0, 0.0, 2.0, 4.0]);
}

/// A south-up store whose level gives its extent as a `spatial:bbox`, which has no row order: the
/// level is placed by it, read north-up as a level placed by its own `spatial:transform` is.
#[test]
fn south_up_multiscales_levels_placed_by_a_bbox_keep_its_extent() {
    let dir = tempfile::tempdir().unwrap();
    let p = offset_store(dir.path(), [10.0, 0.0, 500000.0, 0.0, 10.0, 4999960.0], [20.0, 0.0, 500005.0, 0.0, 20.0, 4999965.0]);
    let root = Path::new(&p).join("zarr.json");
    let mut meta: serde_json::Value = serde_json::from_slice(&std::fs::read(&root).unwrap()).unwrap();
    let level = meta["attributes"]["multiscales"]["layout"][1].as_object_mut().unwrap();
    level.remove("spatial:transform");
    // The extent of the level of `south_up_multiscales_levels_keep_their_own_spatial_transform`.
    level.insert("spatial:bbox".into(), json!([500005.0, 4999965.0, 500065.0, 5000005.0]));
    std::fs::write(&root, meta.to_string()).unwrap();
    let mut r = terrio::open_raster_lazy(&p).unwrap();
    assert_eq!(r.geo_transform(), [500000.0, 10.0, 0.0, 5000000.0, 0.0, -10.0]);
    assert_eq!(r.level_geo_transform(Some(0)).unwrap(), [500005.0, 20.0, 0.0, 5000005.0, 0.0, -20.0]);
    let whole = overview(&mut r, Window::new(0, 0, 3, 2));
    assert_eq!(whole.geo_transform(), [500005.0, 20.0, 0.0, 5000005.0, 0.0, -20.0]);
    // The stored rows reversed: the northern row first.
    assert_eq!(whole.raster.data.to_f64_vec(), [12.0, 14.0, 16.0, 0.0, 2.0, 4.0]);
}

/// A level whose rows run the other way from the full resolution's keeps the full resolution's
/// transform scaled to its size, as a level without a `spatial:transform` of its own.
#[test]
fn a_multiscales_level_flipped_from_the_full_resolution_keeps_the_scaled_transform() {
    let dir = tempfile::tempdir().unwrap();
    let p = offset_store(dir.path(), [10.0, 0.0, 500000.0, 0.0, -10.0, 5000000.0], [20.0, 0.0, 500005.0, 0.0, 20.0, 4999965.0]);
    let mut r = terrio::open_raster_lazy(&p).unwrap();
    assert_eq!(r.level_geo_transform(Some(0)).unwrap(), [500000.0, 20.0, 0.0, 5000000.0, 0.0, -20.0]);
    let whole = overview(&mut r, Window::new(0, 0, 3, 2));
    assert_eq!(whole.geo_transform(), [500000.0, 20.0, 0.0, 5000000.0, 0.0, -20.0]);
    assert_eq!(whole.raster.data.to_f64_vec(), [0.0, 2.0, 4.0, 12.0, 14.0, 16.0]);
}

/// A level's `spatial:transform` with rotation terms is not read (as the full resolution's is
/// not: terrio refuses a rotated grid), so the level keeps the scaled transform, stored north-up
/// or south-up: a south-up level never loses rotation terms it was placed with.
#[test]
fn a_multiscales_level_with_a_rotated_transform_keeps_the_scaled_transform() {
    for (base, level) in [
        ([10.0, 0.0, 500000.0, 0.0, -10.0, 5000000.0], [20.0, 0.5, 500005.0, 0.0, -20.0, 4999995.0]),
        ([10.0, 0.0, 500000.0, 0.0, 10.0, 4999960.0], [20.0, 0.5, 500005.0, 0.0, 20.0, 4999965.0]),
        ([10.0, 0.0, 500000.0, 0.0, -10.0, 5000000.0], [20.0, 0.0, 500005.0, 0.5, -20.0, 4999995.0]),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let p = offset_store(dir.path(), base, level);
        let r = terrio::open_raster_lazy(&p).unwrap();
        assert_eq!(r.overviews(), [(3, 2)], "{level:?}");
        assert_eq!(r.level_geo_transform(Some(0)).unwrap(), [500000.0, 20.0, 0.0, 5000000.0, 0.0, -20.0], "{level:?}");
    }
}

/// A level's `spatial:transform` that does not cover the full resolution's extent (a 10 m
/// transform given to the 3x2 level of the 6x4 10 m grid, as a group holding arrays of several
/// resolutions may give) is not the level's: the level keeps the scaled transform.
#[test]
fn a_multiscales_level_transform_of_another_resolution_keeps_the_scaled_transform() {
    let dir = tempfile::tempdir().unwrap();
    let p = offset_store(dir.path(), [10.0, 0.0, 500000.0, 0.0, -10.0, 5000000.0], [10.0, 0.0, 500000.0, 0.0, -10.0, 5000000.0]);
    let r = terrio::open_raster_lazy(&p).unwrap();
    assert_eq!(r.level_geo_transform(Some(0)).unwrap(), [500000.0, 20.0, 0.0, 5000000.0, 0.0, -20.0]);
}

/// A level array that keeps the full resolution's `spatial:transform` (as attributes copied when
/// a writer coarsens an array) does not place the level: its layout entry's transform does.
#[test]
fn a_multiscales_level_array_keeping_the_full_resolution_transform_is_placed_by_its_layout_entry() {
    let dir = tempfile::tempdir().unwrap();
    let full = [10.0, 0.0, 500000.0, 0.0, -10.0, 5000000.0];
    let p = offset_store(dir.path(), full, [20.0, 0.0, 500005.0, 0.0, -20.0, 4999995.0]);
    let array = Path::new(&p).join("r20m/b04/zarr.json");
    let mut meta: serde_json::Value = serde_json::from_slice(&std::fs::read(&array).unwrap()).unwrap();
    meta["attributes"]["spatial:transform"] = json!(full);
    std::fs::write(&array, meta.to_string()).unwrap();
    let mut r = terrio::open_raster_lazy(&p).unwrap();
    assert_eq!(r.level_geo_transform(Some(0)).unwrap(), [500005.0, 20.0, 0.0, 4999995.0, 0.0, -20.0]);
    let part = overview(&mut r, Window::new(1, 1, 2, 1));
    assert_eq!(part.geo_transform(), [500025.0, 20.0, 0.0, 4999975.0, 0.0, -20.0]);
    assert_eq!(part.raster.data.to_f64_vec(), [14.0, 16.0]);
}

/// A level array that keeps the full resolution's `spatial:transform` beside its own
/// `spatial:bbox` is placed by that bbox, before its layout entry is read.
#[test]
fn a_multiscales_level_array_keeping_the_full_resolution_transform_is_placed_by_its_bbox() {
    let dir = tempfile::tempdir().unwrap();
    let full = [10.0, 0.0, 500000.0, 0.0, -10.0, 5000000.0];
    // The layout entry places the level at the scaled transform; the array's bbox 5 m east and
    // south of it.
    let p = offset_store(dir.path(), full, [20.0, 0.0, 500000.0, 0.0, -20.0, 5000000.0]);
    let array = Path::new(&p).join("r20m/b04/zarr.json");
    let mut meta: serde_json::Value = serde_json::from_slice(&std::fs::read(&array).unwrap()).unwrap();
    meta["attributes"]["spatial:transform"] = json!(full);
    meta["attributes"]["spatial:bbox"] = json!([500005.0, 4999955.0, 500065.0, 4999995.0]);
    std::fs::write(&array, meta.to_string()).unwrap();
    let r = terrio::open_raster_lazy(&p).unwrap();
    assert_eq!(r.level_geo_transform(Some(0)).unwrap(), [500005.0, 20.0, 0.0, 4999995.0, 0.0, -20.0]);
}

/// The spec store of [`write_spec_store`] at `store`, with the 20 m level's `spatial:transform`
/// (`level`) on the group holding its array (`r20m`) in place of its layout entry.
fn group_transform_store(store: &Path, level: [f64; 6]) -> String {
    write_spec_store(store, false);
    let edit = |path: std::path::PathBuf, f: &dyn Fn(&mut serde_json::Value)| {
        let mut meta: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        f(&mut meta);
        std::fs::write(&path, meta.to_string()).unwrap();
    };
    edit(store.join("zarr.json"), &|m| {
        m["attributes"]["multiscales"]["layout"][1].as_object_mut().unwrap().remove("spatial:transform");
    });
    edit(store.join("r20m/zarr.json"), &|m| m["attributes"]["spatial:transform"] = json!(level));
    store.to_str().unwrap().to_string()
}

/// A level that neither its array nor its layout entry places keeps the `spatial:transform` of
/// the group holding it; a group's transform of another resolution (one that does not cover the
/// full resolution's extent at the level's size) is not the level's, which keeps the scaled one.
#[test]
fn a_multiscales_level_placed_by_its_group_keeps_the_group_transform() {
    let dir = tempfile::tempdir().unwrap();
    let offset = [20.0, 0.0, 500005.0, 0.0, -20.0, 4999995.0];
    let mut r = terrio::open_raster_lazy(&group_transform_store(&dir.path().join("offset.zarr"), offset)).unwrap();
    assert_eq!(r.level_geo_transform(Some(0)).unwrap(), [500005.0, 20.0, 0.0, 4999995.0, 0.0, -20.0]);
    let part = overview(&mut r, Window::new(1, 1, 2, 1));
    assert_eq!(part.geo_transform(), [500025.0, 20.0, 0.0, 4999975.0, 0.0, -20.0]);
    assert_eq!(part.raster.data.to_f64_vec(), [14.0, 16.0]);
    let other = [10.0, 0.0, 500000.0, 0.0, -10.0, 5000000.0];
    let r = terrio::open_raster_lazy(&group_transform_store(&dir.path().join("other.zarr"), other)).unwrap();
    assert_eq!(r.level_geo_transform(Some(0)).unwrap(), [500000.0, 20.0, 0.0, 5000000.0, 0.0, -20.0]);
}

/// A level whose layout entry names its array (`r20m/b04`) and that only the group holding it
/// places is not an overview when that group's metadata cannot be read: its position is unknown,
/// and a scaled transform could misplace it.
#[test]
fn a_multiscales_level_whose_group_cannot_be_read_is_not_an_overview() {
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("unreadable.zarr");
    let p = group_transform_store(&store, [20.0, 0.0, 500005.0, 0.0, -20.0, 4999995.0]);
    let root = store.join("zarr.json");
    let mut meta: serde_json::Value = serde_json::from_slice(&std::fs::read(&root).unwrap()).unwrap();
    meta["attributes"]["multiscales"]["layout"][1]["asset"] = json!("r20m/b04");
    std::fs::write(&root, meta.to_string()).unwrap();
    // Its group read: the level is placed by it.
    let r = terrio::open_raster_lazy(&p).unwrap();
    assert_eq!(r.level_geo_transform(Some(0)).unwrap(), [500005.0, 20.0, 0.0, 4999995.0, 0.0, -20.0]);
    // Its group's metadata not JSON: the level is dropped, with a warning.
    std::fs::write(store.join("r20m/zarr.json"), "{").unwrap();
    let _ = terrio::warnings::take();
    let r = terrio::open_raster_lazy(&p).unwrap();
    assert!(r.overviews().is_empty());
    let warnings = terrio::warnings::take();
    assert!(warnings.iter().any(|w| w.contains("overview level") && w.contains("not used")), "{warnings:?}");
}

/// A store whose objects the caller fetches (terrio-js): a level that only its group places, whose
/// group's `zarr.json` is not fetched yet, waits for it (the open runs again), with no warning
/// that it is not used, and is then placed by the group.
#[test]
fn a_multiscales_level_whose_group_is_not_fetched_yet_waits_for_it() {
    use terrio::sparse::{ObjectRange, SparseObjects};
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("fetched.zarr");
    group_transform_store(&store, [20.0, 0.0, 500005.0, 0.0, -20.0, 4999995.0]);
    let root = store.join("zarr.json");
    let mut meta: serde_json::Value = serde_json::from_slice(&std::fs::read(&root).unwrap()).unwrap();
    meta["attributes"]["multiscales"]["layout"][0]["asset"] = json!("r10m/b04");
    meta["attributes"]["multiscales"]["layout"][1]["asset"] = json!("r20m/b04");
    std::fs::write(&root, meta.to_string()).unwrap();
    let objects = std::sync::Arc::new(SparseObjects::new());
    let _ = terrio::warnings::take();
    let mut warnings = Vec::new();
    let r = loop {
        let opened = terrio::LazyRaster::from_zarr_objects(objects.clone(), "fetched.zarr", "r10m/b04");
        warnings.extend(terrio::warnings::take());
        match opened {
            Ok(r) if !objects.has_missing() => break r,
            _ => {
                let missing = objects.missing();
                assert!(!missing.is_empty(), "{:?}", opened.err());
                for (key, range) in missing {
                    assert_eq!(range, ObjectRange::Whole, "{key}");
                    objects.insert(&key, range, std::fs::read(store.join(&key)).ok());
                }
            }
        }
    };
    assert_eq!(r.overviews(), [(3, 2)]);
    assert_eq!(r.level_geo_transform(Some(0)).unwrap(), [500005.0, 20.0, 0.0, 4999995.0, 0.0, -20.0]);
    assert!(!warnings.iter().any(|w| w.contains("overview level")), "{warnings:?}");
}

/// A level of a store keeping its attributes in `.zattrs` (Zarr v2) that neither its array nor
/// its layout entry places keeps the `spatial:transform` of the group holding it, and is not an
/// overview when that `.zattrs` is not JSON.
#[test]
fn a_multiscales_level_placed_by_its_group_zattrs_keeps_the_group_transform() {
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("v2.zarr");
    let write = |p: std::path::PathBuf, v: serde_json::Value| {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, v.to_string()).unwrap();
    };
    let group = |p: &Path, attrs: serde_json::Value| {
        write(p.join(".zgroup"), json!({"zarr_format": 2}));
        write(p.join(".zattrs"), attrs);
    };
    let arr = |p: &Path, w: usize, h: usize, values: &[f32]| {
        write(
            p.join(".zarray"),
            json!({"zarr_format": 2, "shape": [h, w], "chunks": [h, w], "dtype": "<f4", "compressor": null,
                   "fill_value": "NaN", "order": "C", "filters": null}),
        );
        write(p.join(".zattrs"), json!({"_ARRAY_DIMENSIONS": ["y", "x"]}));
        std::fs::write(p.join("0.0"), values.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<u8>>()).unwrap();
    };
    group(
        &store,
        json!({
            "multiscales": {"layout": [
                {"asset": "r10m", "spatial:shape": [4, 6], "spatial:transform": [10.0, 0.0, 500000.0, 0.0, -10.0, 5000000.0]},
                {"asset": "r20m", "derived_from": "r10m", "spatial:shape": [2, 3]}
            ]},
            "proj:code": "EPSG:32633",
            "spatial:dimensions": ["y", "x"]
        }),
    );
    let full: Vec<f32> = (0..6 * 4).map(|i| i as f32).collect();
    group(&store.join("r10m"), json!({}));
    arr(&store.join("r10m/b04"), 6, 4, &full);
    group(&store.join("r20m"), json!({"spatial:transform": [20.0, 0.0, 500005.0, 0.0, -20.0, 4999995.0]}));
    arr(&store.join("r20m/b04"), 3, 2, &[0.0, 2.0, 4.0, 12.0, 14.0, 16.0]);
    let mut r = terrio::open_raster_lazy(store.to_str().unwrap()).unwrap();
    assert_eq!(r.geo_transform(), [500000.0, 10.0, 0.0, 5000000.0, 0.0, -10.0]);
    assert_eq!(r.overviews(), [(3, 2)]);
    assert_eq!(r.level_geo_transform(Some(0)).unwrap(), [500005.0, 20.0, 0.0, 4999995.0, 0.0, -20.0]);
    let part = overview(&mut r, Window::new(1, 1, 2, 1));
    assert_eq!(part.geo_transform(), [500025.0, 20.0, 0.0, 4999975.0, 0.0, -20.0]);
    assert_eq!(part.raster.data.to_f64_vec(), [14.0, 16.0]);
    // The group's `.zattrs` not JSON: the level is dropped, with a warning.
    std::fs::write(store.join("r20m/.zattrs"), "{").unwrap();
    let _ = terrio::warnings::take();
    let r = terrio::open_raster_lazy(store.to_str().unwrap()).unwrap();
    assert!(r.overviews().is_empty());
    let warnings = terrio::warnings::take();
    assert!(warnings.iter().any(|w| w.contains("overview level") && w.contains("not used")), "{warnings:?}");
}

/// A level whose layout entry gives its extent as a `spatial:bbox` (no `spatial:transform`) is
/// placed by it: the bbox spread over the level's shape.
#[test]
fn a_multiscales_level_placed_by_a_layout_bbox_keeps_its_extent() {
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("bbox.zarr");
    write_spec_store(&store, false);
    let root = store.join("zarr.json");
    let mut meta: serde_json::Value = serde_json::from_slice(&std::fs::read(&root).unwrap()).unwrap();
    let level = meta["attributes"]["multiscales"]["layout"][1].as_object_mut().unwrap();
    level.remove("spatial:transform");
    // 3x2 pixels of 20 m from (500005, 4999995), offset 5 m east and south.
    level.insert("spatial:bbox".into(), json!([500005.0, 4999955.0, 500065.0, 4999995.0]));
    std::fs::write(&root, meta.to_string()).unwrap();
    let mut r = terrio::open_raster_lazy(store.to_str().unwrap()).unwrap();
    assert_eq!(r.level_geo_transform(Some(0)).unwrap(), [500005.0, 20.0, 0.0, 4999995.0, 0.0, -20.0]);
    let part = overview(&mut r, Window::new(1, 1, 2, 1));
    assert_eq!(part.geo_transform(), [500025.0, 20.0, 0.0, 4999975.0, 0.0, -20.0]);
    assert_eq!(part.raster.data.to_f64_vec(), [14.0, 16.0]);
}

/// A multiscales store of one row-major float32 array (`b04`, values numbering its pixels) at 10 m
/// in `r10m`, `cols` x `rows` from (500000, 5000000), and in `r20m` its `level` x 1 level placed
/// by `level_gt`.
fn one_level_store(store: &Path, (cols, rows): (usize, usize), level: usize, level_gt: [f64; 6]) -> String {
    let arr = |p: &Path, w: usize, h: usize| {
        std::fs::create_dir_all(p.join("c/0")).unwrap();
        let meta = json!({
            "zarr_format": 3, "node_type": "array", "shape": [h, w], "data_type": "float32",
            "chunk_grid": {"name": "regular", "configuration": {"chunk_shape": [h, w]}},
            "chunk_key_encoding": {"name": "default", "configuration": {"separator": "/"}},
            "fill_value": "NaN", "codecs": [{"name": "bytes", "configuration": {"endian": "little"}}],
            "attributes": {}, "dimension_names": ["y", "x"]
        });
        std::fs::write(p.join("zarr.json"), meta.to_string()).unwrap();
        let bytes: Vec<u8> = (0..w * h).flat_map(|v| (v as f32).to_le_bytes()).collect();
        std::fs::write(p.join("c/0/0"), bytes).unwrap();
    };
    let group = |p: &Path, attrs: serde_json::Value| {
        std::fs::create_dir_all(p).unwrap();
        std::fs::write(p.join("zarr.json"), json!({"zarr_format": 3, "node_type": "group", "attributes": attrs}).to_string()).unwrap();
    };
    group(
        store,
        json!({
            "zarr_conventions": [
                {"uuid": "d35379db-88df-4056-af3a-620245f8e347", "name": "multiscales"},
                {"uuid": "689b58e2-cf7b-45e0-9fff-9cfc0883d6b4", "name": "spatial"}
            ],
            "multiscales": {"layout": [
                {"asset": "r10m", "spatial:shape": [rows, cols], "spatial:transform": [10.0, 0.0, 500000.0, 0.0, -10.0, 5000000.0]},
                {"asset": "r20m", "derived_from": "r10m", "spatial:shape": [1, level], "spatial:transform": level_gt}
            ]},
            "spatial:dimensions": ["y", "x"]
        }),
    );
    for (name, w, h) in [("r10m", cols, rows), ("r20m", level, 1)] {
        group(&store.join(name), json!({}));
        arr(&store.join(name).join("b04"), w, h);
    }
    store.to_str().unwrap().to_string()
}

/// A ground window of a level whose pixel size is not the full resolution's times the size
/// ratio (a 501-pixel 20 m level of a 1001-pixel 10 m grid, a ratio near 1.998) is read at the
/// level's own pixel size: 250 of its 20 m pixels, not 251 of about 19.92 m.
#[test]
fn ground_windows_of_a_multiscales_level_keep_its_pixel_size() {
    use terrio::ops::overview::OverviewSelection;
    use terrio::ops::translate::{TranslateOptions, translate_lazy};
    let dir = tempfile::tempdir().unwrap();
    let p = one_level_store(&dir.path().join("odd.zarr"), (1001, 2), 501, [20.0, 0.0, 500000.0, 0.0, -20.0, 5000000.0]);
    let mut r = terrio::open_raster_lazy(&p).unwrap();
    assert_eq!(r.overviews(), [(501, 1)]);
    assert_eq!(r.level_geo_transform(Some(0)).unwrap(), [500000.0, 20.0, 0.0, 5000000.0, 0.0, -20.0]);
    let options = TranslateOptions { proj_win: Some((500000.0, 5000000.0, 505000.0, 4999980.0)), ..Default::default() };
    let out = translate_lazy(&mut r, &options, OverviewSelection::Level(0)).unwrap();
    assert_eq!((out.raster.cols, out.raster.rows), (250, 1));
    assert_eq!(out.geo_transform(), [500000.0, 20.0, 0.0, 5000000.0, 0.0, -20.0]);
    assert_eq!(out.raster.data.to_f64_vec(), (0..250).map(f64::from).collect::<Vec<_>>());
}

/// A ground window of a level placed as the scaled full resolution to within rounding (a pixel
/// size one bit above 20 m) reads the pixels of the scaled window, as an aligned level does.
#[test]
fn ground_windows_of_a_multiscales_level_aligned_within_rounding() {
    use terrio::ops::overview::OverviewSelection;
    use terrio::ops::translate::{TranslateOptions, translate_lazy};
    let dir = tempfile::tempdir().unwrap();
    let step = f64::from_bits(20.0f64.to_bits() + 1);
    let p = offset_store(dir.path(), [10.0, 0.0, 500000.0, 0.0, -10.0, 5000000.0], [step, 0.0, 500000.0, 0.0, -step, 5000000.0]);
    let mut r = terrio::open_raster_lazy(&p).unwrap();
    assert_eq!(r.level_geo_transform(Some(0)).unwrap(), [500000.0, step, 0.0, 5000000.0, 0.0, -step]);
    let options = TranslateOptions { proj_win: Some((500020.0, 5000000.0, 500060.0, 4999960.0)), ..Default::default() };
    let out = translate_lazy(&mut r, &options, OverviewSelection::Level(0)).unwrap();
    assert_eq!((out.raster.cols, out.raster.rows), (2, 2));
    assert_eq!(out.raster.data.to_f64_vec(), [2.0, 4.0, 14.0, 16.0]);
    assert_eq!(out.geo_transform(), [500000.0 + step, step, 0.0, 5000000.0, 0.0, -step]);
}

/// A level whose origin is a few units in the last place from the scaled full resolution's (a
/// transform rounded at an origin of millions of metres, on a 1 m grid) is aligned: a ground
/// window is translated as from the exactly aligned level, at the level's own origin, not
/// converted onto the level's grid through ground coordinates (which gives the window's origin).
#[test]
fn ground_windows_of_a_multiscales_level_aligned_within_rounding_at_large_origins() {
    use terrio::ops::overview::OverviewSelection;
    use terrio::ops::translate::{TranslateOptions, translate_lazy};
    let options = TranslateOptions { proj_win: Some((500001.0, 5000000.0, 500005.4, 4999998.0)), ..Default::default() };
    let read = |dir: &Path, north: f64| {
        let p = offset_store(dir, [1.0, 0.0, 500000.0, 0.0, -1.0, 5000000.0], [2.0, 0.0, 500000.0, 0.0, -2.0, north]);
        let mut r = terrio::open_raster_lazy(&p).unwrap();
        assert_eq!(r.level_geo_transform(Some(0)).unwrap(), [500000.0, 2.0, 0.0, north, 0.0, -2.0]);
        translate_lazy(&mut r, &options, OverviewSelection::Level(0)).unwrap()
    };
    let (rounded, exact) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let north = f64::from_bits(5000000.0f64.to_bits() + 4);
    let (out, aligned) = (read(rounded.path(), north), read(exact.path(), 5000000.0));
    assert_eq!((aligned.raster.cols, aligned.raster.rows), (3, 1));
    assert_eq!((out.raster.cols, out.raster.rows), (3, 1));
    let (a, o) = (aligned.geo_transform(), out.geo_transform());
    assert_eq!([o[0], o[1], o[2], o[4], o[5]], [a[0], a[1], a[2], a[4], a[5]]);
    assert_eq!(o[3], north);
    assert_eq!(out.raster.data.to_f64_vec(), aligned.raster.data.to_f64_vec());
}

fn sample_raster() -> RasterDataset {
    let cfg = RasterConfig {
        cols: 600,
        rows: 300,
        bands: 1,
        x_min: -110.0,
        y_min: 37.0,
        cell_size: 0.01,
        nodata: -1.0,
        data_type: DataType::F32,
        crs: terrio::raster::CrsInfo::from_epsg(4326),
        ..Default::default()
    };
    let data = terrio::raster::RasterData::from_f64_vec(DataType::F32, (0..600 * 300).map(|i| (i % 977) as f64).collect());
    RasterDataset::new(Raster::from_data_native(cfg, data).unwrap(), true)
}

#[test]
fn geozarr_round_trips_with_overviews() {
    let dir = tempfile::tempdir().unwrap();
    let src = sample_raster();
    let full = src.raster.data.to_f64_vec();
    for convention in ["SPATIAL_PROJ", "CF", "GDAL"] {
        for format in ["ZARR_V2", "ZARR_V3"] {
            let p = dir.path().join(format!("{convention}_{format}.zarr"));
            let p = p.to_str().unwrap();
            let co = vec![
                ("FORMAT".to_string(), format.to_string()),
                ("GEOREFERENCING_CONVENTION".to_string(), convention.to_string()),
                ("OVERVIEW_LEVELS".to_string(), "AUTO".to_string()),
            ];
            terrio::write_raster_dataset(&src, p, &RasterWriteOptions { creation_options: co, ..Default::default() }).unwrap();
            let ds = terrio::open_raster(p).unwrap();
            assert_eq!(ds.raster.data.to_f64_vec(), full, "{p}");
            assert_eq!(ds.crs().epsg, Some(4326), "{p}");
            let gt = ds.geo_transform();
            assert!((gt[0] + 110.0).abs() < 1e-9 && (gt[3] - 40.0).abs() < 1e-9 && (gt[1] - 0.01).abs() < 1e-12, "{p}: {gt:?}");
            // AUTO: halving until 256 pixels, as gdaladdo; nearest-neighbour levels sample the
            // top left pixel of each block, as GDAL's overview builder does.
            let mut r = terrio::open_raster_lazy(p).unwrap();
            assert_eq!(r.overviews(), [(300, 150), (150, 75)], "{p}");
            let o = r.read_window(Window::new(0, 0, 150, 75), &WindowOptions { bands: vec![], overview: Some(1) }).unwrap();
            let expected: Vec<f64> = (0..75).flat_map(|y| (0..150).map(move |x| (((y * 4) * 600 + x * 4) % 977) as f64)).collect();
            assert_eq!(o.raster.data.to_f64_vec(), expected, "{p}");
        }
    }
    let attrs: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dir.path().join("SPATIAL_PROJ_ZARR_V3.zarr/SPATIAL_PROJ_ZARR_V3/zarr.json")).unwrap())
            .unwrap();
    let a = &attrs["attributes"];
    assert_eq!(a["proj:code"], "EPSG:4326");
    assert_eq!(a["spatial:dimensions"], json!(["Y", "X"]));
    assert_eq!(a["spatial:transform"], json!([0.01, 0.0, -110.0, 0.0, -0.01, 40.0]));
    let cf: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dir.path().join("CF_ZARR_V2.zarr/spatial_ref/.zattrs")).unwrap()).unwrap();
    assert!(cf["crs_wkt"].as_str().unwrap().starts_with("GEOGCS[\"WGS 84\""));
    assert_eq!(cf["GeoTransform"], "-110 0.01 0 40 0 -0.01");
}

#[test]
fn geozarr_from_real_rasters() {
    let Some(src) = data("srtm_sub.tif") else { return };
    let dir = tempfile::tempdir().unwrap();
    let ds = terrio::open_raster(&src).unwrap();
    let p = dir.path().join("srtm.zarr");
    let p = p.to_str().unwrap();
    let co = vec![
        ("FORMAT".to_string(), "ZARR_V3".to_string()),
        ("GEOREFERENCING_CONVENTION".to_string(), "SPATIAL_PROJ".to_string()),
        ("OVERVIEW_LEVELS".to_string(), "2".to_string()),
    ];
    terrio::write_raster_dataset(&ds, p, &RasterWriteOptions { creation_options: co, ..Default::default() }).unwrap();
    let back = terrio::open_raster(p).unwrap();
    assert_eq!(back.raster.data.to_f64_vec(), ds.raster.data.to_f64_vec());
    assert_eq!(back.geo_transform(), ds.geo_transform());
    // gdaladdo -r nearest srtm_sub.tif 2: overview checksum 63285, as `gdalinfo -checksum`
    // computes it.
    let mut r = terrio::open_raster_lazy(p).unwrap();
    let o = r.read_window(Window::new(0, 0, 250, 200), &WindowOptions { bands: vec![], overview: Some(0) }).unwrap();
    assert_eq!(gdal_checksum(&o.raster.data.to_f64_vec(), 250, 200), 63285);
}

/// GDAL's band checksum (`GDALChecksumImage()`) of integer values.
fn gdal_checksum(values: &[f64], w: usize, h: usize) -> i32 {
    const PRIMES: [i32; 11] = [7, 11, 13, 17, 19, 23, 29, 31, 37, 41, 43];
    let (mut sum, mut p) = (0i32, 0usize);
    for y in 0..h {
        for x in 0..w {
            sum = sum.wrapping_add(values[y * w + x] as i32 % PRIMES[p]);
            p = (p + 1) % 11;
        }
        sum &= 0xffff;
    }
    sum
}

/// A window of an offset multiscales level (`-ovr 0`) that leaves its own grid is read as one that
/// leaves any raster: wholly outside the level (though inside the full resolution) it is refused,
/// and partly outside, the pixels past the level are its nodata (NaN), on either side.
#[test]
fn windows_leaving_an_offset_multiscales_level() {
    use terrio::ops::overview::OverviewSelection;
    use terrio::ops::translate::{TranslateOptions, translate_lazy};
    let dir = tempfile::tempdir().unwrap();
    // The 20 m level starts 15 m east of the full resolution: its column 0 spans 500015 to 500035.
    let p = offset_store(dir.path(), [10.0, 0.0, 500000.0, 0.0, -10.0, 5000000.0], [20.0, 0.0, 500015.0, 0.0, -20.0, 5000000.0]);
    let mut r = terrio::open_raster_lazy(&p).unwrap();
    let read = |r: &mut terrio::LazyRaster, o: TranslateOptions| translate_lazy(r, &o, OverviewSelection::Level(0));
    // Full-resolution column 0 (500000 to 500010) lies west of the level.
    let west = TranslateOptions { proj_win: Some((500000.0, 5000000.0, 500010.0, 4999980.0)), ..Default::default() };
    let err = read(&mut r, west).unwrap_err().to_string();
    assert!(err.contains("falls completely outside"), "{err}");
    // Past the level's east edge (500075): the third pixel, centred at 500090, is nodata.
    let east = TranslateOptions { proj_win: Some((500040.0, 5000000.0, 500100.0, 4999980.0)), ..Default::default() };
    let out = read(&mut r, east).unwrap();
    assert_eq!(out.geo_transform(), [500040.0, 20.0, 0.0, 5000000.0, 0.0, -20.0]);
    let v = out.raster.data.to_f64_vec();
    assert_eq!(&v[..2], [2.0, 4.0]);
    assert!(v[2].is_nan(), "{v:?}");
    // Two level pixels west of the full resolution: the first, centred at 499995, is nodata.
    let before = TranslateOptions { src_win: Some((-1.5, 0.0, 4.0, 2.0)), ..Default::default() };
    let out = read(&mut r, before).unwrap();
    assert_eq!(out.geo_transform(), [499985.0, 20.0, 0.0, 5000000.0, 0.0, -20.0]);
    let v = out.raster.data.to_f64_vec();
    assert!(v[0].is_nan(), "{v:?}");
    assert_eq!(v[1], 0.0);
}
