//! The dataset metadata, band descriptions and band metadata an ERDAS Imagine (`.img`) file holds,
//! as GDAL reports them with `GDAL_PAM_ENABLED=NO` (`gdalinfo -json`, GDAL 3.12.1; read as GDAL
//! 3.13.3's `HFAGetMetadata` reads them): the `GDAL_MetaData` tables of the root and of each layer,
//! the layer's name as its description and its `LAYER_TYPE`, the same lazily and eagerly, and kept
//! by a copy to GeoTIFF as `gdal_translate` keeps them. The fixture's provenance is in
//! `tests/data/hfa_gdal_metadata.provenance.md`.

use std::path::Path;

fn fixture() -> String {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/hfa_gdal_metadata.img").to_str().unwrap().to_string()
}

fn pairs(items: &[(&str, &str)]) -> Vec<(String, String)> {
    items.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
}

/// A copy of the fixture in a directory of its own, so no `.aux.xml` sidecar beside it adds items.
fn copy(dir: &Path) -> String {
    let path = dir.join("meta.img");
    std::fs::copy(fixture(), &path).unwrap();
    path.to_str().unwrap().to_string()
}

#[test]
fn imagine_dataset_and_band_metadata_match_gdal() {
    let dir = tempfile::tempdir().unwrap();
    let path = copy(dir.path());
    let mut lazy = terrio::open_raster_lazy(&path).unwrap();
    let eager = terrio::open_raster(&path).unwrap();
    let read = lazy.read().unwrap();

    // gdalinfo -json: the root's GDAL_MetaData items, sorted by key.
    assert_eq!(lazy.metadata(), pairs(&[("ANOTHER", "x y"), ("DS_KEY", "ds_value")]));
    let bands = lazy.band_metadata().to_vec();
    assert_eq!(bands.len(), 2);
    for (index, band) in bands.iter().enumerate() {
        let b = index + 1;
        assert_eq!(band.description.as_deref(), Some(format!("band{b}_desc").as_str()));
        let layer_type = if b == 1 { "athematic" } else { "thematic" };
        let time = (100 + b).to_string();
        assert_eq!(band.items, pairs(&[("EMPTY", ""), ("LAYER_TYPE", layer_type), ("NETCDF_DIM_time", &time)]));
        assert_eq!((band.scale, band.offset, band.unit.as_deref()), (None, None, None));
    }
    // The GDAL_MetaData table of band 1 is no attribute table: GDAL reads only the layer's
    // `Descriptor_Table` as one (band 2's, holding its colors).
    assert!(bands[0].rat.is_none());
    assert!(bands[1].rat.is_some());
    for ds in [&eager, &read] {
        assert_eq!(ds.band_metadata, lazy.band_metadata());
        assert_eq!(ds.raster.metadata, lazy.metadata());
    }

    let info = terrio::info::lazy_raster_info(&mut lazy, &Default::default()).unwrap();
    assert_eq!(info.metadata, lazy.metadata());
    assert_eq!(info.bands[1].description.as_deref(), Some("band2_desc"));
    assert_eq!(info.bands[1].metadata, bands[1].items);
}

#[test]
fn imagine_metadata_is_kept_by_a_geotiff_copy() {
    let dir = tempfile::tempdir().unwrap();
    let path = copy(dir.path());
    let out = dir.path().join("copy.tif");
    let out = out.to_str().unwrap();
    // As `terrio convert` copies it: streamed from the lazy reader.
    terrio::open_raster_lazy(&path).unwrap().write(out, &Default::default()).unwrap();
    let copied = terrio::open_raster_lazy(out).unwrap();
    // gdal_translate meta.img copy.tif, read with GDAL_PAM_ENABLED=NO: the dataset and band items
    // and descriptions, empty values aside.
    let dataset: Vec<_> = copied.metadata().into_iter().filter(|(k, _)| k != "AREA_OR_POINT").collect();
    assert_eq!(dataset, pairs(&[("ANOTHER", "x y"), ("DS_KEY", "ds_value")]));
    let eager = dir.path().join("eager.tif");
    terrio::write_raster_dataset(&terrio::open_raster(&path).unwrap(), eager.to_str().unwrap(), &Default::default()).unwrap();
    let eager = terrio::open_raster_lazy(eager.to_str().unwrap()).unwrap();
    assert_eq!(eager.metadata(), copied.metadata());
    assert_eq!(eager.band_metadata(), copied.band_metadata());
    for (index, band) in copied.band_metadata().iter().enumerate() {
        let b = index + 1;
        let layer_type = if b == 1 { "athematic" } else { "thematic" };
        let time = (100 + b).to_string();
        assert_eq!(band.description.as_deref(), Some(format!("band{b}_desc").as_str()));
        let items: Vec<_> = band.items.iter().filter(|(_, v)| !v.is_empty()).cloned().collect();
        assert_eq!(items, pairs(&[("LAYER_TYPE", layer_type), ("NETCDF_DIM_time", &time)]));
    }
}

/// Bytes in memory, as the JavaScript/WebAssembly and Python byte readers open them, give the
/// same metadata as the file.
#[test]
fn imagine_metadata_from_bytes_matches_the_file() {
    let file = terrio::open_raster_lazy(&fixture()).unwrap();
    let bytes = std::fs::read(fixture()).unwrap();
    let lazy = terrio::memory::open_raster_lazy_bytes(bytes, "meta.img").unwrap();
    assert_eq!(lazy.metadata(), file.metadata());
    assert_eq!(lazy.band_metadata(), file.band_metadata());
}
