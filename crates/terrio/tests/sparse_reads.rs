//! Remote files read through `terrio::sparse::SparseFile`, as the WebAssembly build reads them
//! with `fetch`: GeoTIFFs by window and overview, PMTiles, COPC by bounds, FlatGeobuf by bounding
//! box (spatial index) and GeoParquet by row group. Each read is compared with the same read of
//! the whole file, and the bytes fetched are counted.
//!
//! Synthetic files always; real files when `TERRIO_TEST_DATA` names the directory filled by
//! `scripts/fetch_test_data.sh` (with GDAL's results for the spatial filters).

use terrio::sparse::{SparseFile, read_with};
use terrio::{VectorOpenOptions, Window, WindowOptions};

fn data_dir() -> Option<std::path::PathBuf> {
    let dir = std::path::PathBuf::from(std::env::var_os("TERRIO_TEST_DATA")?);
    dir.is_dir().then_some(dir)
}

/// Reads with `read`, fetching what it misses from `bytes`. Returns the result and the bytes
/// fetched.
fn sparse<T>(bytes: &[u8], file: &SparseFile, read: impl FnMut() -> terrio::Result<T>) -> (T, u64) {
    let before = file.fetched().0;
    let out = read_with(file, 32, |o, n| Ok(bytes[o as usize..(o + n) as usize].to_vec()), read).unwrap();
    (out, file.fetched().0 - before)
}

fn raster(cols: usize, rows: usize) -> terrio::RasterDataset {
    let data = terrio::raster::RasterData::F32((0..cols * rows).map(|i| (i % 9973) as f32).collect());
    let cfg = terrio::RasterConfig {
        cols,
        rows,
        bands: 1,
        nodata: -1.0,
        data_type: terrio::DataType::F32,
        crs: terrio::crs::SpatialRef::from_epsg(32610).unwrap().to_crs_info(),
        ..Default::default()
    };
    let mut r = terrio::Raster::from_data_native(cfg, data).unwrap();
    r.x_min = 500000.0;
    r.y_min = 4000000.0;
    r.cell_size_x = 10.0;
    r.cell_size_y = 10.0;
    terrio::RasterDataset::new(r, true)
}

/// A COG opens from the start of its first block while the rest of the block still arrives:
/// reads past the bytes arrived are missing (not an end of file), and the open needs no fetch
/// once the header has arrived.
#[test]
fn cog_opens_from_a_block_still_arriving() {
    let ds = raster(2000, 1500);
    let options = terrio::RasterWriteOptions { driver: Some(terrio::formats::RasterDriver::Cog), ..Default::default() };
    let bytes = terrio::memory::write_raster_bytes(&ds, "c.tif", &options).unwrap();
    let file = SparseFile::new(bytes.len() as u64);
    let block = file.block_size() as usize;
    // Too few bytes for the header: the open misses the rest of block 0, and nothing else.
    file.insert_arriving(0, &bytes[..16]);
    assert!(terrio::LazyRaster::from_sparse(file.clone()).is_err());
    assert_eq!(file.missing(), vec![(0, block as u64)]);
    // The header and more, still short of the block: the open needs nothing.
    file.insert_arriving(0, &bytes[..block / 2]);
    let r = terrio::LazyRaster::from_sparse(file.clone()).unwrap().unwrap();
    assert!(file.missing().is_empty());
    assert_eq!((r.width(), r.height()), (2000, 1500));
    // An earlier, shorter body does not replace a longer one; nor is anything counted as fetched.
    file.insert_arriving(0, &bytes[..64]);
    assert_eq!(file.read_exact_at(0, block / 2).unwrap(), bytes[..block / 2]);
    assert_eq!(file.fetched(), (0, 0));
    // A read past the bytes arrived is missing until the block arrives whole.
    assert!(file.read_exact_at(0, block).is_err());
    assert_eq!(file.missing(), vec![(0, block as u64)]);
    file.insert(0, &bytes[..block]);
    assert_eq!(file.read_exact_at(0, block).unwrap(), bytes[..block]);
    assert!(file.missing().is_empty());
}

#[test]
fn cog_by_window_and_overview() {
    let ds = raster(2000, 1500);
    let options = terrio::RasterWriteOptions { driver: Some(terrio::formats::RasterDriver::Cog), ..Default::default() };
    let bytes = terrio::memory::write_raster_bytes(&ds, "c.tif", &options).unwrap();
    let file = SparseFile::new(bytes.len() as u64);
    let (mut r, opened) = sparse(&bytes, &file, || Ok(terrio::LazyRaster::from_sparse(file.clone())?.unwrap()));
    assert_eq!((r.width(), r.height()), (2000, 1500));
    assert!(!r.overviews().is_empty());
    let mut whole = terrio::memory::open_raster_lazy_bytes(bytes.clone(), "c.tif").unwrap();
    for (w, overview) in [(Window::new(700, 300, 300, 200), None), (Window::new(10, 10, 200, 100), Some(0))] {
        let o = WindowOptions { bands: vec![1], overview };
        let (got, fetched) = sparse(&bytes, &file, || r.read_window(w, &o));
        let want = whole.read_window(w, &o).unwrap();
        assert_eq!(got.raster.data.to_f64_vec(), want.raster.data.to_f64_vec());
        assert_eq!(got.geo_transform(), want.geo_transform());
        assert!(fetched < bytes.len() as u64 / 4, "{fetched} of {} bytes", bytes.len());
    }
    assert!(opened <= 2 * terrio::sparse::DEFAULT_BLOCK_SIZE);
}

/// Opened without the CRS engine (terrio-js/cog), a COG reads the samples, overviews and EPSG
/// code a full open reads; a user-defined CRS has no EPSG code and is not resolved.
#[test]
fn cog_samples_and_epsg_without_crs_engine() {
    let ds = raster(2000, 1500);
    let options = terrio::RasterWriteOptions { driver: Some(terrio::formats::RasterDriver::Cog), ..Default::default() };
    let bytes = terrio::memory::write_raster_bytes(&ds, "c.tif", &options).unwrap();
    let file = SparseFile::new(bytes.len() as u64);
    let (mut lean, _) = sparse(&bytes, &file, || Ok(terrio::LazyRaster::from_sparse_epsg_only(file.clone())?.unwrap()));
    let mut whole = terrio::memory::open_raster_lazy_bytes(bytes.clone(), "c.tif").unwrap();
    assert_eq!(lean.geotiff_epsg(), Some(32610));
    assert_eq!((lean.width(), lean.height(), lean.overviews()), (whole.width(), whole.height(), whole.overviews()));
    assert_eq!(lean.geo_transform(), whole.geo_transform());
    for (w, overview) in [(Window::new(700, 300, 300, 200), None), (Window::new(10, 10, 200, 100), Some(0))] {
        let o = WindowOptions { bands: vec![1], overview };
        let (got, _) = sparse(&bytes, &file, || lean.read_geotiff_samples(w, &o));
        assert_eq!(got.to_f64_vec(), whole.read_window(w, &o).unwrap().raster.data.to_f64_vec());
    }
    let o = WindowOptions { bands: vec![2], overview: None };
    assert!(matches!(lean.read_geotiff_samples(Window::new(0, 0, 8, 8), &o), Err(terrio::Error::InvalidArgument(_))));
    let o = WindowOptions { bands: vec![1], overview: Some(9) };
    assert!(matches!(lean.read_geotiff_samples(Window::new(0, 0, 8, 8), &o), Err(terrio::Error::InvalidArgument(_))));
    // Not a GeoTIFF: no EPSG code, and its samples are not read this way.
    let asc = b"ncols 8\nnrows 8\nxllcorner 0\nyllcorner 0\ncellsize 1\n".iter().copied().chain("1 ".repeat(64).into_bytes()).collect();
    let mut memory = terrio::memory::open_raster_lazy_bytes(asc, "c.asc").unwrap();
    assert_eq!(memory.geotiff_epsg(), None);
    let o = WindowOptions::default();
    assert!(matches!(memory.read_geotiff_samples(Window::new(0, 0, 8, 8), &o), Err(terrio::Error::InvalidArgument(_))));

    // A user-defined transverse Mercator: the full open resolves it, the lean one leaves it out.
    let tmerc = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/user_crs/tmerc.tif")).unwrap();
    let file = SparseFile::new(tmerc.len() as u64);
    let (lean, _) = sparse(&tmerc, &file, || Ok(terrio::LazyRaster::from_sparse_epsg_only(file.clone())?.unwrap()));
    assert_eq!(lean.geotiff_epsg(), None);
    assert!(lean.crs().to_wkt().is_none_or(|w| w.is_empty()));
    let file = SparseFile::new(tmerc.len() as u64);
    let (full, _) = sparse(&tmerc, &file, || Ok(terrio::LazyRaster::from_sparse(file.clone())?.unwrap()));
    assert!(full.crs().to_wkt().is_some_and(|w| w.contains("Transverse_Mercator")));
}

/// Opened without the CRS engine, a geographic GeoTIFF (GTModelTypeGeoKey 2) reads its EPSG code
/// from GeographicTypeGeoKey.
#[test]
fn geographic_epsg_without_crs_engine() {
    let cfg = terrio::RasterConfig {
        cols: 16,
        rows: 16,
        bands: 1,
        data_type: terrio::DataType::U8,
        crs: terrio::crs::SpatialRef::from_epsg(4326).unwrap().to_crs_info(),
        cell_size: 0.1,
        ..Default::default()
    };
    let ds = terrio::RasterDataset::new(terrio::Raster::from_data_native(cfg, terrio::raster::RasterData::U8(vec![1; 256])).unwrap(), true);
    let bytes = terrio::memory::write_raster_bytes(&ds, "g.tif", &Default::default()).unwrap();
    let file = SparseFile::new(bytes.len() as u64);
    let (lean, _) = sparse(&bytes, &file, || Ok(terrio::LazyRaster::from_sparse_epsg_only(file.clone())?.unwrap()));
    assert_eq!(lean.geotiff_epsg(), Some(4326));
}

fn countries() -> Vec<terrio::Layer> {
    let mut layer = terrio::Layer::new("squares");
    layer.add_field(terrio::FieldDef::new("id", terrio::FieldType::Integer));
    layer.set_crs_epsg(Some(4326));
    let mut fid = 0;
    for i in 0..60 {
        for j in 0..40 {
            let (x, y) = (-170.0 + i as f64 * 5.0, -80.0 + j as f64 * 4.0);
            let ring = terrio::vector::Ring::new(vec![
                terrio::vector::Coord::xy(x, y),
                terrio::vector::Coord::xy(x + 3.0, y),
                terrio::vector::Coord::xy(x + 3.0, y + 3.0),
                terrio::vector::Coord::xy(x, y + 3.0),
            ]);
            let g = terrio::Geometry::Polygon { exterior: ring, interiors: vec![] };
            layer.push(terrio::Feature { fid, geometry: Some(g), attributes: vec![terrio::FieldValue::Integer(fid as i64)] });
            fid += 1;
        }
    }
    vec![layer]
}

/// The ids of the features that intersect a rectangle, as `ogr2ogr -spat` keeps them.
fn spat(layers: &[terrio::Layer], rect: (f64, f64, f64, f64)) -> Vec<u64> {
    let o = terrio::ops::vector_filter::VectorTranslateOptions { spatial_filter: Some(rect), ..Default::default() };
    terrio::ops::vector_filter::translate(layers, &o).unwrap()[0].features.iter().map(|f| f.fid).collect()
}

#[test]
fn flatgeobuf_by_bbox() {
    let layers = countries();
    let bytes = terrio::memory::write_vector_bytes(&layers, "s.fgb", &Default::default()).unwrap();
    let whole = terrio::memory::open_vector_bytes(bytes.clone(), "s.fgb", &Default::default()).unwrap();
    let file = SparseFile::with_block_size(bytes.len() as u64, 4096);
    let rect = (10.0, 10.0, 22.0, 18.0);
    let ((info, layer), fetched) = sparse(&bytes, &file, || terrio::vector::read_flatgeobuf_sparse(&file, "s.fgb", Some(rect)));
    assert_eq!(info.feature_count, 2400);
    assert!(info.index_size > 0);
    assert_eq!(layer.name, "squares");
    let mut got = spat(std::slice::from_ref(&layer), rect);
    got.sort_unstable();
    let mut want = spat(&whole.layers, rect);
    want.sort_unstable();
    assert_eq!(got, want);
    assert!(!got.is_empty());
    // An inverted rectangle searches the index by its corners' extent: before, no node matched it.
    let inverted = (rect.2, rect.3, rect.0, rect.1);
    let ((_, layer), _) = sparse(&bytes, &file, || terrio::vector::read_flatgeobuf_sparse(&file, "s.fgb", Some(inverted)));
    let mut got = spat(std::slice::from_ref(&layer), inverted);
    got.sort_unstable();
    assert_eq!(got, want);
    // A NaN corner matches nothing: the index search excludes every node.
    let ((_, layer), _) =
        sparse(&bytes, &file, || terrio::vector::read_flatgeobuf_sparse(&file, "s.fgb", Some((f64::NAN, 10.0, 22.0, 18.0))));
    assert!(layer.features.is_empty());
    assert!(fetched < bytes.len() as u64 / 4, "{fetched} of {} bytes", bytes.len());
    // Every feature without a filter.
    let ((_, all), _) = sparse(&bytes, &file, || terrio::vector::read_flatgeobuf_sparse(&file, "s.fgb", None));
    assert_eq!(all.features.len(), 2400);
    assert_eq!(all.features[7].geometry, whole.layers[0].features[7].geometry);
}

/// Offsets and lengths from a corrupt file are errors, not panics or huge allocations.
#[test]
fn corrupt_flatgeobuf_indexes_are_errors() {
    let bytes = terrio::memory::write_vector_bytes(&countries(), "s.fgb", &Default::default()).unwrap();
    let file = SparseFile::new(bytes.len() as u64);
    let ((info, _), _) = sparse(&bytes, &file, || terrio::vector::read_flatgeobuf_header_sparse(&file, "s.fgb"));
    let (start, nodes) = (info.header_size as usize, info.index_size as usize / 40);
    let read = |b: &[u8]| {
        let file = SparseFile::new(b.len() as u64);
        read_with(
            &file,
            32,
            |o, n| Ok(b[o as usize..(o + n) as usize].to_vec()),
            // Use a sub-extent bbox that still includes feature 0 so the read exercises both the
            // spatial index and the first feature's length check (a bbox containing the file's
            // whole extent skips the index and scans sequentially).
            || terrio::vector::read_flatgeobuf_sparse(&file, "s.fgb", Some((-100.0, -80.0, 128.0, 79.0))),
        )
    };
    // The root points outside the next level.
    let mut b = bytes.clone();
    b[start + 32..start + 40].copy_from_slice(&u64::MAX.to_le_bytes());
    assert!(read(&b).unwrap_err().to_string().contains("outside its level"));
    // The leaves point past the end of the file.
    let mut b = bytes.clone();
    for k in nodes - 2400..nodes {
        let at = start + k * 40 + 32;
        b[at..at + 8].copy_from_slice(&(u64::MAX / 2).to_le_bytes());
    }
    assert!(read(&b).unwrap_err().to_string().contains("truncated"));
    // A feature's length past the end of the file.
    let mut b = bytes.clone();
    let data = start + nodes * 40;
    b[data..data + 4].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(read(&b).unwrap_err().to_string().contains("truncated"));
}

#[test]
fn geoparquet_by_row_group() {
    let layers = countries();
    let bytes = terrio::memory::write_vector_bytes(&layers, "s.parquet", &Default::default()).unwrap();
    let file = SparseFile::with_block_size(bytes.len() as u64, 1024);
    let (groups, _) = sparse(&bytes, &file, || terrio::vector::geoparquet_row_groups_sparse(&file));
    let total: u64 = groups.iter().map(|g| g.rows).sum();
    assert_eq!(total, 2400);
    let last = groups.len() - 1;
    let (layer, _) = sparse(&bytes, &file, || terrio::vector::read_geoparquet_sparse(&file, "s.parquet", Some(&[last]), None, None));
    assert_eq!(layer.features.len() as u64, groups[last].rows);
    assert_eq!(layer.features[0].fid, groups[last].first_row);
    let rect = (10.0, 10.0, 22.0, 18.0);
    let (layer, _) = sparse(&bytes, &file, || terrio::vector::read_geoparquet_sparse(&file, "s.parquet", None, Some(rect), None));
    let whole = terrio::memory::open_vector_bytes(bytes.clone(), "s.parquet", &Default::default()).unwrap();
    assert_eq!(spat(std::slice::from_ref(&layer), rect), spat(&whole.layers, rect));
    // An inverted rectangle reads the rows of its corners' extent: before, rows were compared with
    // the corners as given, and the features inside it were dropped.
    let inverted = (rect.2, rect.3, rect.0, rect.1);
    let (layer, _) = sparse(&bytes, &file, || terrio::vector::read_geoparquet_sparse(&file, "s.parquet", None, Some(inverted), None));
    assert_eq!(spat(std::slice::from_ref(&layer), inverted), spat(&whole.layers, rect));
    assert!(!layer.features.is_empty());
}

/// Read without the CRS engine (terrio-js/geoparquet), a GeoParquet file gives the features of
/// a full read, and the EPSG code its `crs` names: EPSG:4326 when it has none.
#[test]
fn geoparquet_epsg_without_crs_engine() {
    for (epsg, name) in [(4326, "s.parquet"), (32610, "utm.parquet")] {
        let mut layers = countries();
        layers[0].set_crs_epsg(Some(epsg));
        let bytes = terrio::memory::write_vector_bytes(&layers, name, &Default::default()).unwrap();
        let read = |lean: bool, row_groups: Option<&[usize]>, rect| {
            let file = SparseFile::with_block_size(bytes.len() as u64, 1024);
            sparse(&bytes, &file, || match lean {
                true => terrio::vector::read_geoparquet_sparse_epsg_only(&file, name, row_groups, rect, None),
                false => terrio::vector::read_geoparquet_sparse(&file, name, row_groups, rect, None),
            })
        };
        let rect = (10.0, 10.0, 22.0, 18.0);
        let ((lean, lean_bytes), (full, full_bytes)) = (read(true, None, Some(rect)), read(false, None, Some(rect)));
        assert_eq!((lean.crs_epsg(), full.crs_epsg()), (Some(epsg), Some(epsg)), "{name}");
        let rows = |l: &terrio::Layer| l.features.iter().map(|f| (f.fid, f.geometry.clone(), f.attributes.clone())).collect::<Vec<_>>();
        assert_eq!((&lean.name, rows(&lean), lean_bytes), (&full.name, rows(&full), full_bytes), "{name}");
        // The rectangle filter of terrio-js/geoparquet keeps what terrio's `translate` spatial filter
        // (`spat`, above) keeps.
        let filter = terrio::ops::vector_filter::SpatialFilter::rect(rect);
        let kept: Vec<u64> =
            lean.features.iter().filter(|f| f.geometry.as_ref().is_some_and(|g| filter.intersects(g))).map(|f| f.fid).collect();
        assert_eq!(kept, spat(std::slice::from_ref(&full), rect), "{name}");
        // An inverted rectangle reads the rows of its corners' extent, as `SpatialFilter` takes it.
        let inverted = Some((rect.2, rect.3, rect.0, rect.1));
        assert_eq!(rows(&read(true, None, inverted).0), rows(&lean), "{name}");
        assert_eq!(rows(&read(false, None, inverted).0), rows(&full), "{name}");
        // No row group: the footer's CRS, without features.
        let (empty, _) = read(true, Some(&[]), None);
        assert_eq!((empty.crs_epsg(), empty.features.len()), (Some(epsg), 0), "{name}");
    }
}

/// A read of some fields fetches the column chunks of those and of the geometry only.
#[test]
fn geoparquet_columns_fetch_only_their_chunks() {
    let mut layers = countries();
    layers[0].add_field(terrio::FieldDef::new("note", terrio::FieldType::Text));
    for f in &mut layers[0].features {
        let note = (0..8).map(|k| format!("{:08x}", (f.fid * 8 + k).wrapping_mul(2_654_435_761) as u32)).collect::<String>();
        f.attributes.push(terrio::FieldValue::Text(note));
    }
    let bytes = terrio::memory::write_vector_bytes(&layers, "s.parquet", &Default::default()).unwrap();
    let read = |columns: Option<&[String]>| {
        let file = SparseFile::with_block_size(bytes.len() as u64, 1024);
        sparse(&bytes, &file, || terrio::vector::read_geoparquet_sparse(&file, "s.parquet", None, None, columns))
    };
    let (all, all_bytes) = read(None);
    let (ids, id_bytes) = read(Some(&["ID".to_string()]));
    assert_eq!(ids.schema.fields().iter().map(|f| f.name.as_str()).collect::<Vec<_>>(), ["id"]);
    assert_eq!(ids.features.len(), all.features.len());
    for (a, b) in all.features.iter().zip(&ids.features) {
        assert_eq!((a.fid, &a.geometry, &a.attributes[..1]), (b.fid, &b.geometry, &b.attributes[..]));
    }
    assert!(id_bytes < all_bytes * 3 / 4, "{id_bytes} of {all_bytes}");
}

/// A full read fetches the column chunks of the fields and the geometry, not those of the covering
/// bbox column, which is no output: the bytes of a read that names every field. Read in batches,
/// the file gives the same features.
#[test]
fn geoparquet_full_read_skips_the_covering_column() {
    // Two row groups of squares at scattered places: their covering values do not compress away.
    let mut layer = terrio::Layer::new("squares");
    layer.add_field(terrio::FieldDef::new("id", terrio::FieldType::Integer));
    layer.set_crs_epsg(Some(4326));
    let scatter = |n: u64| (n.wrapping_mul(2_654_435_761) % 1_000_003) as f64 / 1_000_003.0;
    for fid in 0..70_000u64 {
        let (x, y) = (scatter(2 * fid) * 350.0 - 175.0, scatter(2 * fid + 1) * 170.0 - 85.0);
        let ring = terrio::vector::Ring::new(vec![
            terrio::vector::Coord::xy(x, y),
            terrio::vector::Coord::xy(x + 0.3, y),
            terrio::vector::Coord::xy(x + 0.3, y + 0.2),
            terrio::vector::Coord::xy(x, y + 0.2),
        ]);
        let geometry = Some(terrio::Geometry::Polygon { exterior: ring, interiors: vec![] });
        layer.push(terrio::Feature { fid, geometry, attributes: vec![terrio::FieldValue::Integer(fid as i64)] });
    }
    let layers = vec![layer];
    let bytes = terrio::memory::write_vector_bytes(&layers, "s.parquet", &Default::default()).unwrap();
    let names: Vec<String> = layers[0].schema.fields().iter().map(|f| f.name.clone()).collect();
    let rows = |l: &terrio::Layer| l.features.iter().map(|f| (f.fid, f.geometry.clone(), f.attributes.clone())).collect::<Vec<_>>();
    let read = |columns: Option<&[String]>| {
        let file = SparseFile::with_block_size(bytes.len() as u64, 1024);
        sparse(&bytes, &file, || terrio::vector::read_geoparquet_sparse_epsg_only(&file, "s.parquet", None, None, columns))
    };
    let ((all, all_bytes), (named, named_bytes)) = (read(None), read(Some(&names)));
    assert_eq!(rows(&all), rows(&named));
    assert_eq!(all_bytes, named_bytes);
    assert!(all_bytes < bytes.len() as u64 * 9 / 10, "{all_bytes} of {} bytes", bytes.len());
    // In batches: the same features and bytes.
    let file = SparseFile::with_block_size(bytes.len() as u64, 1024);
    let (batched, batched_bytes) = sparse(&bytes, &file, || {
        let mut batches = terrio::vector::open_geoparquet_sparse_epsg_only(&file, "s.parquet", None, None, None)?;
        let mut layer = batches.layer().clone();
        while let Some(batch) = batches.next_batch()? {
            layer.features.extend(batch);
        }
        Ok(layer)
    });
    assert_eq!((rows(&batched), batched.crs_epsg(), batched_bytes), (rows(&all), all.crs_epsg(), all_bytes));
    // No row group: the layer's CRS, no batch.
    let file = SparseFile::with_block_size(bytes.len() as u64, 1024);
    let (empty, _) = sparse(&bytes, &file, || {
        let mut batches = terrio::vector::open_geoparquet_sparse_epsg_only(&file, "s.parquet", Some(&[]), None, None)?;
        Ok((batches.layer().crs_epsg(), batches.next_batch()?.is_none()))
    });
    assert_eq!(empty, (Some(4326), true));
}

#[test]
fn pmtiles_vector_tiles_by_bbox() {
    let layers = countries();
    let mut options = terrio::VectorWriteOptions::default();
    options.tiles.max_zoom = Some(4);
    let bytes = terrio::memory::write_vector_bytes(&layers, "s.pmtiles", &options).unwrap();
    let file = SparseFile::with_block_size(bytes.len() as u64, 4096);
    let rect = (1_000_000.0, 1_000_000.0, 3_000_000.0, 2_000_000.0);
    let o = VectorOpenOptions { spatial_filter: Some(rect), ..Default::default() };
    let (ds, _) = sparse(&bytes, &file, || terrio::tiles::TileArchive::from_sparse(file.clone())?.into_dataset("s.pmtiles", &o));
    let whole = terrio::tiles::TileArchive::from_bytes(bytes.clone()).unwrap().into_dataset("s.pmtiles", &o).unwrap();
    let (terrio::Dataset::Vector(a), terrio::Dataset::Vector(b)) = (ds, whole) else { panic!("not vector") };
    assert_eq!(a.layers.len(), b.layers.len());
    for (x, y) in a.layers.iter().zip(&b.layers) {
        assert_eq!(x.features.len(), y.features.len());
        assert!(x.features.iter().zip(&y.features).all(|(f, g)| f.geometry == g.geometry));
    }
    // A NaN corner matches nothing in a local archive, which reads every tile of the zoom level.
    let o = VectorOpenOptions { spatial_filter: Some((f64::NAN, 1_000_000.0, 3_000_000.0, 2_000_000.0)), ..Default::default() };
    let terrio::Dataset::Vector(nan) =
        terrio::tiles::TileArchive::from_bytes(bytes.clone()).unwrap().into_dataset("s.pmtiles", &o).unwrap()
    else {
        panic!("not vector")
    };
    assert!(nan.layers.iter().all(|l| l.features.is_empty()));
}

#[test]
fn real_files() {
    let Some(dir) = data_dir() else { return };
    // A COG read by window and overview.
    // A USGS 3DEP tile (a COG) read by window and overview.
    let bytes = std::fs::read(dir.join("usgs_dem.tif")).unwrap();
    let file = SparseFile::new(bytes.len() as u64);
    let (mut r, _) = sparse(&bytes, &file, || Ok(terrio::LazyRaster::from_sparse(file.clone())?.unwrap()));
    let mut whole = terrio::memory::open_raster_lazy_bytes(bytes.clone(), "usgs_dem.tif").unwrap();
    for (w, overview) in [(Window::new(1500, 1500, 512, 512), None), (Window::new(0, 0, 400, 400), Some(1))] {
        let o = WindowOptions { bands: vec![], overview };
        let (got, fetched) = sparse(&bytes, &file, || r.read_window(w, &o));
        assert_eq!(got.raster.data.to_f64_vec(), whole.read_window(w, &o).unwrap().raster.data.to_f64_vec());
        assert!(fetched < bytes.len() as u64 / 4, "{fetched} of {} bytes", bytes.len());
        eprintln!("usgs_dem.tif: {w:?} of overview {overview:?} in {fetched} of {} bytes", bytes.len());
    }

    // FlatGeobuf by bounding box: the features GDAL keeps with -spat.
    let bytes = std::fs::read(dir.join("UScounties.fgb")).unwrap();
    let file = SparseFile::new(bytes.len() as u64);
    let rect = (-100.0, 35.0, -95.0, 40.0);
    let ((_, layer), fetched) = sparse(&bytes, &file, || terrio::vector::read_flatgeobuf_sparse(&file, "UScounties.fgb", Some(rect)));
    let mut fids = spat(std::slice::from_ref(&layer), rect);
    fids.sort_unstable();
    assert_eq!(fids.len(), 138);
    assert_eq!(fids[..5], [714, 715, 716, 717, 718]);
    assert_eq!(fids.iter().sum::<u64>(), 122191);
    assert!(fetched < bytes.len() as u64 / 4, "{fetched} of {} bytes", bytes.len());
    // The same natively, through the spatial filter of open_vector.
    let path = dir.join("UScounties.fgb");
    let o = VectorOpenOptions { spatial_filter: Some(rect), ..Default::default() };
    let native = terrio::open_vector(path.to_str().unwrap(), &o).unwrap();
    let mut n = spat(&native.layers, rect);
    n.sort_unstable();
    assert_eq!(n, fids);

    // GeoParquet in row groups (written by GDAL with ROW_GROUP_SIZE=1000).
    let path = dir.join("ne_places_rg.parquet");
    if path.exists() {
        let bytes = std::fs::read(&path).unwrap();
        let file = SparseFile::new(bytes.len() as u64);
        let (groups, _) = sparse(&bytes, &file, || terrio::vector::geoparquet_row_groups_sparse(&file));
        assert_eq!(groups.iter().map(|g| g.rows).collect::<Vec<_>>(), [1000, 1000, 1000, 1000, 1000, 1000, 1000, 342]);
        let rect = (0.0, 40.0, 20.0, 55.0);
        let (layer, fetched) =
            sparse(&bytes, &file, || terrio::vector::read_geoparquet_sparse(&file, "ne_places_rg.parquet", None, Some(rect), None));
        let fids = spat(std::slice::from_ref(&layer), rect);
        assert_eq!((fids.len(), fids.iter().sum::<u64>()), (306, 921657));
        eprintln!("ne_places_rg.parquet: 306 places in {fetched} of {} bytes", bytes.len());
        let (layer, _) =
            sparse(&bytes, &file, || terrio::vector::read_geoparquet_sparse(&file, "ne_places_rg.parquet", Some(&[7]), None, None));
        assert_eq!((layer.features.len(), layer.features[0].fid), (342, 7000));
    }

    // COPC by bounds and level.
    let bytes = std::fs::read(dir.join("pointcloud/madison.copc.laz")).unwrap();
    let file = SparseFile::new(bytes.len() as u64);
    let (mut pc, _) = sparse(&bytes, &file, || terrio::pointcloud::open_points_sparse(file.clone(), "madison.copc.laz"));
    let h = pc.header().clone();
    let (cx, cy) = ((h.min[0] + h.max[0]) / 2.0, (h.min[1] + h.max[1]) / 2.0);
    let mut options = terrio::pointcloud::PointReadOptions { max_level: Some(3), ..Default::default() };
    options.filter.bounds = Some([cx - 100.0, cy - 100.0, cx + 100.0, cy + 100.0]);
    let (points, fetched) = sparse(&bytes, &file, || pc.read(&options));
    let want = terrio::pointcloud::open_points_bytes(bytes.clone(), "madison.copc.laz").unwrap().read(&options).unwrap();
    assert_eq!(points.len(), want.len());
    assert!(!points.is_empty());
    assert!(fetched < bytes.len() as u64 / 4, "{fetched} of {} bytes", bytes.len());
    eprintln!("madison.copc.laz: {} points in {fetched} of {} bytes", points.len(), bytes.len());
}
