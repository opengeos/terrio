//! A raster without a geotransform (`GEOREFERENCED=NO`) and without a CRS is written without
//! georeferencing: no GeoJP2 box in a JPEG 2000 file, no world file beside a PNG, JPEG or WebP
//! one, and no `.aux.xml` sidecar an earlier write left. A CRS alone is still written, as before,
//! with the raster's unit-pixel grid.

use terrio::{DataType, Raster, RasterConfig, RasterDataset, RasterWriteOptions};

/// The UUID of a GeoJP2 box.
const GEOJP2: [u8; 16] = [0xb1, 0x4b, 0xf8, 0xbd, 0x08, 0x3d, 0x4b, 0x43, 0xa5, 0xae, 0x8c, 0xd7, 0xd5, 0xa6, 0xce, 0x03];
const EXTENSIONS: [&str; 4] = ["jp2", "png", "jpg", "webp"];

/// The extensions of `extensions` this build writes: WebP needs the `webp` feature.
fn built<const N: usize>(extensions: [&'static str; N]) -> Vec<&'static str> {
    extensions.into_iter().filter(|ext| cfg!(feature = "webp") || *ext != "webp").collect()
}

/// Three Byte bands of 32 x 24 on the unit-pixel grid of a raster without a geotransform, with
/// an EPSG CRS or none.
fn raster(epsg: Option<u32>) -> RasterDataset {
    let (cols, rows) = (32, 24);
    let config = RasterConfig { cols, rows, bands: 3, data_type: DataType::U8, ..Default::default() };
    let data = (0..cols * rows * 3).map(|i| (i % 251) as f64).collect();
    let mut ds = RasterDataset::new(Raster::from_data(config, data).unwrap(), false);
    ds.set_geo_transform([0.0, 1.0, 0.0, rows as f64, 0.0, -1.0]);
    ds.raster.crs.epsg = epsg;
    ds
}

fn unreferenced() -> RasterWriteOptions {
    RasterWriteOptions { creation_options: vec![("GEOREFERENCED".into(), "NO".into())], ..Default::default() }
}

/// The top-level boxes of JPEG 2000 bytes, `(type, contents)`. A box of size 0 runs to the end of
/// the bytes, and one of size 1 gives its size in the 8 bytes after its type. Panics unless the
/// boxes end exactly at the end of the bytes, so that a walk cut short fails the test.
fn boxes(bytes: &[u8]) -> Vec<([u8; 4], &[u8])> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        assert!(i + 8 <= bytes.len(), "a box header is cut short at byte {i} of {}", bytes.len());
        let kind: [u8; 4] = bytes[i + 4..i + 8].try_into().unwrap();
        let (size, header) = match u32::from_be_bytes(bytes[i..i + 4].try_into().unwrap()) {
            0 => (bytes.len() - i, 8),
            1 => {
                assert!(i + 16 <= bytes.len(), "a box size is cut short at byte {i} of {}", bytes.len());
                (u64::from_be_bytes(bytes[i + 8..i + 16].try_into().unwrap()) as usize, 16)
            }
            size => (size as usize, 8),
        };
        assert!(size >= header && size <= bytes.len() - i, "box {kind:?} at byte {i} of {}: size {size}", bytes.len());
        out.push((kind, &bytes[i + header..i + size]));
        i += size;
    }
    assert_eq!(i, bytes.len(), "the boxes end at byte {i} of {}", bytes.len());
    out
}

/// Whether JPEG 2000 bytes hold a GeoJP2 box among their top-level boxes.
fn has_geojp2_box(bytes: &[u8]) -> bool {
    boxes(bytes).iter().any(|(kind, contents)| kind == b"uuid" && contents.starts_with(&GEOJP2))
}

/// The files in a directory, sorted.
fn files(dir: &std::path::Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    names.sort();
    names
}

/// Writes `ds` to `a.<ext>` in a new directory: the directory and the path.
fn write(ds: &RasterDataset, ext: &str, options: &RasterWriteOptions) -> (tempfile::TempDir, String) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(format!("a.{ext}")).to_str().unwrap().to_string();
    terrio::write_raster_dataset(ds, &path, options).unwrap();
    (dir, path)
}

#[test]
fn a_raster_without_a_geotransform_or_a_crs_is_written_without_georeferencing() {
    for ext in built(EXTENSIONS) {
        let (dir, path) = write(&raster(None), ext, &unreferenced());
        assert_eq!(files(dir.path()), [format!("a.{ext}")], "{ext}");
        if ext == "jp2" {
            assert!(!has_geojp2_box(&std::fs::read(&path).unwrap()));
        }
        if ext != "jpg" {
            let back = terrio::open_raster(&path).unwrap();
            assert_eq!(back.raster.data.to_f64_vec(), raster(None).raster.data.to_f64_vec(), "{ext}");
        }
    }
}

#[test]
fn a_crs_without_a_geotransform_and_a_georeferenced_raster_are_written_as_before() {
    for ext in built(EXTENSIONS) {
        for (ds, options) in [(raster(Some(32611)), unreferenced()), (raster(None), RasterWriteOptions::default())] {
            let (dir, path) = write(&ds, ext, &options);
            let names = files(dir.path());
            if ext == "jp2" {
                assert!(has_geojp2_box(&std::fs::read(&path).unwrap()), "{ext}");
            } else {
                assert!(names.contains(&"a.wld".to_string()), "{ext}: {names:?}");
            }
            assert_eq!(terrio::open_raster(&path).unwrap().crs().epsg, ds.raster.crs.epsg, "{ext}");
        }
    }
}

/// An image written over one with a world file, without a geotransform or a CRS, leaves none:
/// it would georeference the new image.
#[test]
fn a_world_file_of_an_earlier_write_is_removed() {
    for ext in built(["png", "jpg", "webp"]) {
        let (dir, path) = write(&raster(None), ext, &RasterWriteOptions::default());
        assert!(dir.path().join("a.wld").exists(), "{ext}");
        terrio::write_raster_dataset(&raster(None), &path, &unreferenced()).unwrap();
        assert_eq!(files(dir.path()), [format!("a.{ext}")], "{ext}");
    }
}

/// An image written over one whose `.aux.xml` sidecar holds a CRS, without a geotransform or a CRS
/// of its own, leaves no sidecar: the earlier image's CRS would be read as the new one's.
#[test]
fn a_crs_sidecar_of_an_earlier_write_is_removed() {
    let mut readings = Vec::new();
    for ext in built(["png", "jpg", "webp"]) {
        let (dir, path) = write(&raster(Some(32611)), ext, &RasterWriteOptions::default());
        let sidecar = format!("a.{ext}.aux.xml");
        assert_eq!(files(dir.path()), [format!("a.{ext}"), sidecar.clone(), "a.wld".into()], "{ext}");
        assert!(std::fs::read_to_string(dir.path().join(&sidecar)).unwrap().contains("<SRS"), "{ext}");
        terrio::write_raster_dataset(&raster(None), &path, &unreferenced()).unwrap();
        let back = terrio::open_raster(&path).unwrap().crs();
        readings.push((ext, back.epsg, back.is_unknown(), files(dir.path())));
    }
    let unreferenced = |ext: &'static str| (ext, None, true, vec![format!("a.{ext}")]);
    assert_eq!(readings, built(["png", "jpg", "webp"]).into_iter().map(unreferenced).collect::<Vec<_>>());
}

/// So does a JPEG 2000 file written over one whose sidecar holds a nodata value, without one of
/// its own: the earlier value would be read as the new image's.
#[test]
fn a_nodata_sidecar_of_an_earlier_write_is_removed() {
    let mut with_nodata = raster(None);
    with_nodata.raster.nodata = 7.0;
    with_nodata.has_nodata = true;
    let (dir, path) = write(&with_nodata, "jp2", &RasterWriteOptions::default());
    assert_eq!(files(dir.path()), ["a.jp2", "a.jp2.aux.xml"]);
    assert_eq!(terrio::open_raster(&path).unwrap().nodata(), Some(7.0));
    terrio::write_raster_dataset(&raster(None), &path, &RasterWriteOptions::default()).unwrap();
    assert_eq!(terrio::open_raster(&path).unwrap().nodata(), None);
    assert_eq!(files(dir.path()), ["a.jp2"]);
}

/// A sidecar that cannot be removed (here a directory of that name) fails the write, rather than
/// being read as the new image's.
#[test]
fn a_sidecar_that_cannot_be_removed_fails_the_write() {
    for ext in built(["png", "jpg", "webp", "jp2"]) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(format!("a.{ext}.aux.xml"))).unwrap();
        let path = dir.path().join(format!("a.{ext}"));
        let written = terrio::write_raster_dataset(&raster(None), path.to_str().unwrap(), &unreferenced());
        assert!(matches!(written, Err(terrio::Error::Io(_))), "{ext}: {written:?}");
        assert!(!path.exists(), "{ext}: failed cleanup left the new image readable");
    }
}

/// A world file that cannot be removed reports failure after the image is written.
#[test]
fn a_world_file_that_cannot_be_removed_reports_failure() {
    for ext in built(["png", "jpg", "webp"]) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("a.wld")).unwrap();
        let path = dir.path().join(format!("a.{ext}"));
        let written = terrio::write_raster_dataset(&raster(None), path.to_str().unwrap(), &unreferenced());
        assert!(matches!(written, Err(terrio::Error::Io(_))), "{ext}: {written:?}");
        assert_eq!(files(dir.path()), [format!("a.{ext}"), "a.wld".into()], "{ext}");
    }
}

/// Written to bytes, an unreferenced PNG is the PNG alone (no world file zipped with it), and a
/// JPEG 2000 file holds no GeoJP2 box.
#[test]
fn bytes_of_an_unreferenced_raster_hold_the_image_alone() {
    let png = terrio::memory::write_raster_bytes(&raster(None), "a.png", &unreferenced()).unwrap();
    assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
    let zipped = terrio::memory::write_raster_bytes(&raster(None), "a.png", &RasterWriteOptions::default()).unwrap();
    assert!(zipped.starts_with(b"PK"));
    let jp2 = terrio::memory::write_raster_bytes(&raster(None), "a.jp2", &unreferenced()).unwrap();
    assert!(jp2.starts_with(b"\x00\x00\x00\x0cjP  \r\n\x87\n") && !has_geojp2_box(&jp2));
    let jp2 = terrio::memory::write_raster_bytes(&raster(None), "a.jp2", &RasterWriteOptions::default()).unwrap();
    assert!(has_geojp2_box(&jp2));
}

/// Failure to write the image must not remove an existing shared world file.
#[test]
fn a_failed_image_write_preserves_the_world_file() {
    for ext in built(["png", "jpg", "webp"]) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(format!("a.{ext}"));
        std::fs::create_dir(&path).unwrap();
        let world = dir.path().join("a.wld");
        std::fs::write(&world, "existing georeferencing").unwrap();
        assert!(terrio::write_raster_dataset(&raster(None), path.to_str().unwrap(), &unreferenced()).is_err());
        assert_eq!(std::fs::read_to_string(world).unwrap(), "existing georeferencing", "{ext}");
    }
}

/// GEOREFERENCED keeps the existing GeoTIFF last-match precedence across output formats.
#[test]
fn the_last_georeferenced_option_wins() {
    for ext in built(["jp2", "png", "jpg", "webp", "tif"]) {
        for (first, second, expected) in [("NO", "YES", true), ("YES", "NO", false)] {
            let options = RasterWriteOptions {
                creation_options: vec![("GEOREFERENCED".into(), first.into()), ("georeferenced".into(), second.into())],
                ..Default::default()
            };
            let (dir, path) = write(&raster(None), ext, &options);
            let present = match ext {
                "jp2" => has_geojp2_box(&std::fs::read(&path).unwrap()),
                "tif" => terrio::open_raster_lazy(&path).unwrap().has_geo_transform(),
                _ => dir.path().join("a.wld").exists(),
            };
            assert_eq!(present, expected, "{ext}: {first}, {second}");
        }
    }
}

/// GDAL 3.13.3 whole reads retain absence separately from a legitimate unit-pixel transform.
#[cfg(feature = "gdal")]
#[test]
fn whole_read_translation_preserves_an_absent_geotransform() {
    use terrio::ops::overview::OverviewSelection;
    use terrio::ops::translate::{TranslateOptions, translate_path_to_file};
    let dir = tempfile::tempdir().unwrap();
    for referenced in [false, true] {
        let src = dir.path().join(format!("source-{referenced}.tif"));
        let options = if referenced { RasterWriteOptions::default() } else { unreferenced() };
        terrio::write_raster_dataset(&raster(None), src.to_str().unwrap(), &options).unwrap();
        let source = format!("GDAL:{}", src.display());
        for ext in built(["jp2", "png", "jpg", "webp", "tif"]) {
            let path = dir.path().join(format!("out-{referenced}.{ext}"));
            translate_path_to_file(
                &source,
                &TranslateOptions::default(),
                OverviewSelection::Auto,
                path.to_str().unwrap(),
                &Default::default(),
            )
            .unwrap();
            let present = match ext {
                "jp2" => has_geojp2_box(&std::fs::read(&path).unwrap()),
                "tif" => terrio::open_raster_lazy(path.to_str().unwrap()).unwrap().has_geo_transform(),
                _ => path.with_extension("wld").exists(),
            };
            assert_eq!(present, referenced, "{ext}: referenced={referenced}");
        }
    }
}

#[test]
fn eager_jp2_reads_preserve_transform_presence_including_a_real_unit_grid() {
    for referenced in [false, true] {
        let options = if referenced { RasterWriteOptions::default() } else { unreferenced() };
        let (_dir, path) = write(&raster(None), "jp2", &options);
        assert_eq!(terrio::open_raster(&path).unwrap().geotransform_present, Some(referenced));
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(terrio::memory::open_raster_bytes(bytes, "a.jp2").unwrap().geotransform_present, Some(referenced));
    }
}

#[test]
fn xyz_rewrite_removes_stale_pam_crs() {
    let config = RasterConfig { cols: 2, rows: 2, bands: 1, data_type: DataType::F64, ..Default::default() };
    let mut ds = RasterDataset::new(Raster::from_data(config, vec![1., 2., 3., 4.]).unwrap(), false);
    ds.raster.crs.epsg = Some(4326);
    let (_dir, path) = write(&ds, "xyz", &RasterWriteOptions::default());
    assert!(std::path::Path::new(&format!("{path}.aux.xml")).exists());
    ds.raster.crs = Default::default();
    terrio::write_raster_dataset(&ds, &path, &RasterWriteOptions::default()).unwrap();
    assert!(!std::path::Path::new(&format!("{path}.aux.xml")).exists());
    assert_eq!(terrio::open_raster(&path).unwrap().raster.crs.epsg, None);
}

#[test]
fn image_and_tiff_readers_report_stored_transform_presence() {
    for ext in built(["png", "jpg", "webp", "tif"]) {
        for referenced in [false, true] {
            let options = if referenced { RasterWriteOptions::default() } else { unreferenced() };
            let (_dir, path) = write(&raster(None), ext, &options);
            assert_eq!(terrio::open_raster(&path).unwrap().geotransform_present, Some(referenced), "{ext}");
            assert_eq!(terrio::open_raster_lazy(&path).unwrap().read().unwrap().geotransform_present, Some(referenced), "{ext}");
        }
    }
}

#[test]
fn vrt_without_a_transform_reports_absence_in_eager_and_lazy_reads() {
    let dir = tempfile::tempdir().unwrap();
    for referenced in [false, true] {
        let transform = if referenced { "<GeoTransform>0,1,0,24,0,-1</GeoTransform>" } else { "" };
        let path = dir.path().join("a.vrt");
        std::fs::write(
            &path,
            format!(
                "<VRTDataset rasterXSize=\"32\" rasterYSize=\"24\">{transform}<VRTRasterBand dataType=\"Byte\" band=\"1\"/></VRTDataset>"
            ),
        )
        .unwrap();
        let path = path.to_str().unwrap();
        assert_eq!(terrio::open_raster(path).unwrap().geotransform_present, Some(referenced));
        assert_eq!(terrio::open_raster_lazy(path).unwrap().read().unwrap().geotransform_present, Some(referenced));
    }
}

/// `LazyRaster::geotransform_present` and `has_geo_transform` report whether the file carries a
/// geotransform: false for a plain PNG or JPEG (no world file) and a TIFF without geo tags, true
/// for a PNG with a world file (`.wld` or `.pgw`) and a GeoTIFF with tie points.
#[test]
fn lazy_readers_report_geotransform_presence_per_file() {
    let dir = tempfile::tempdir().unwrap();
    // A georeferenced raster, written with its georeferencing: GeoTIFF tie points, a PNG world file.
    let mut referenced = raster(Some(32611));
    referenced.set_geo_transform([440000.0, 10.0, 0.0, 4100000.0, 0.0, -10.0]);
    let tif = dir.path().join("ref.tif").to_str().unwrap().to_string();
    terrio::write_raster_dataset(&referenced, &tif, &Default::default()).unwrap();
    let png = dir.path().join("ref.png").to_str().unwrap().to_string();
    terrio::write_raster_dataset(&referenced, &png, &Default::default()).unwrap();
    assert!(dir.path().join("ref.wld").exists(), "the writer's world file");

    // A plain raster, written without georeferencing: no geo tags, no world file.
    let plain = raster(None);
    let plain_tif = dir.path().join("plain.tif").to_str().unwrap().to_string();
    terrio::write_raster_dataset(&plain, &plain_tif, &unreferenced()).unwrap();
    let plain_png = dir.path().join("plain.png").to_str().unwrap().to_string();
    terrio::write_raster_dataset(&plain, &plain_png, &unreferenced()).unwrap();
    let plain_jpg = dir.path().join("plain.jpg").to_str().unwrap().to_string();
    terrio::write_raster_dataset(&plain, &plain_jpg, &unreferenced()).unwrap();
    // A PNG with a `.pgw` world file, as another program writes it.
    let pgw_png = dir.path().join("pgw.png").to_str().unwrap().to_string();
    terrio::write_raster_dataset(&plain, &pgw_png, &unreferenced()).unwrap();
    std::fs::write(dir.path().join("pgw.pgw"), "10.0\n0\n0\n-10.0\n440000.0\n4100000.0\n").unwrap();

    for (path, present) in [(&tif, true), (&png, true), (&plain_tif, false), (&plain_png, false), (&plain_jpg, false), (&pgw_png, true)] {
        let lazy = terrio::open_raster_lazy(path).unwrap();
        assert_eq!(lazy.geotransform_present(), present, "{path}");
        assert_eq!(lazy.has_geo_transform(), present, "{path}");
    }
}

#[test]
fn raw_header_drivers_report_geotransform_presence() {
    let dir = tempfile::tempdir().unwrap();
    let pixels = vec![1u8; 16];

    // EHdr: without location keys, GDAL's (0.5, 0.5, 1, 1) sentinel, CELLSIZE-only, and explicit (0, 1, 0, 4, 0, -1).
    let ehdr_plain = dir.path().join("plain.bil");
    std::fs::write(&ehdr_plain, &pixels).unwrap();
    std::fs::write(dir.path().join("plain.hdr"), "NROWS 4\nNCOLS 4\nNBANDS 1\nNBITS 8\n").unwrap();
    let ehdr_sentinel = dir.path().join("sentinel.bil");
    std::fs::write(&ehdr_sentinel, &pixels).unwrap();
    std::fs::write(dir.path().join("sentinel.hdr"), "NROWS 4\nNCOLS 4\nNBANDS 1\nNBITS 8\nULXMAP 0.5\nULYMAP 0.5\nXDIM 1\nYDIM 1\n")
        .unwrap();
    let ehdr_cellsize = dir.path().join("cellsize.bil");
    std::fs::write(&ehdr_cellsize, &pixels).unwrap();
    std::fs::write(dir.path().join("cellsize.hdr"), "NROWS 4\nNCOLS 4\nNBANDS 1\nNBITS 8\nCELLSIZE 30\n").unwrap();
    let ehdr_ref = dir.path().join("ref.bil");
    std::fs::write(&ehdr_ref, &pixels).unwrap();
    std::fs::write(dir.path().join("ref.hdr"), "NROWS 4\nNCOLS 4\nNBANDS 1\nNBITS 8\nXLLCORNER 0\nYLLCORNER 0\nCELLSIZE 1\n").unwrap();

    // ENVI: without map info vs map info yielding (0, 1, 0, 4, 0, -1), plus PAM override.
    let envi_plain = dir.path().join("plain.bsq");
    std::fs::write(&envi_plain, &pixels).unwrap();
    std::fs::write(dir.path().join("plain.bsq.hdr"), "ENVI\nsamples = 4\nlines = 4\nbands = 1\ndata type = 1\ninterleave = bsq\n").unwrap();
    let envi_ref = dir.path().join("ref.bsq");
    std::fs::write(&envi_ref, &pixels).unwrap();
    std::fs::write(
        dir.path().join("ref.bsq.hdr"),
        "ENVI\nsamples = 4\nlines = 4\nbands = 1\ndata type = 1\ninterleave = bsq\nmap info = {Geographic Lat/Lon, 1, 1, 0, 4, 1, 1, WGS-84}\n",
    )
    .unwrap();
    let envi_pam = dir.path().join("pam.bsq");
    std::fs::write(&envi_pam, &pixels).unwrap();
    std::fs::write(dir.path().join("pam.bsq.hdr"), "ENVI\nsamples = 4\nlines = 4\nbands = 1\ndata type = 1\ninterleave = bsq\n").unwrap();
    std::fs::write(dir.path().join("pam.bsq.aux.xml"), "<PAMDataset><GeoTransform>0, 1, 0, 4, 0, -1</GeoTransform></PAMDataset>").unwrap();

    // ERS: without RegistrationCoord vs explicit RegistrationCoord yielding (0, 1, 0, 4, 0, -1).
    let ers_plain_data = dir.path().join("plain_ers");
    let ers_plain = dir.path().join("plain_ers.ers");
    std::fs::write(&ers_plain_data, &pixels).unwrap();
    std::fs::write(
        &ers_plain,
        "DatasetHeader Begin\n  ByteOrder = LSBFirst\n  RasterInfo Begin\n    CellType = Unsigned8BitInteger\n    NrOfLines = 4\n    NrOfCellsPerLine = 4\n    NrOfBands = 1\n  RasterInfo End\nDatasetHeader End\n",
    )
    .unwrap();
    let ers_ref_data = dir.path().join("ref_ers");
    let ers_ref = dir.path().join("ref_ers.ers");
    std::fs::write(&ers_ref_data, &pixels).unwrap();
    std::fs::write(
        &ers_ref,
        "DatasetHeader Begin\n  ByteOrder = LSBFirst\n  RasterInfo Begin\n    CellType = Unsigned8BitInteger\n    NrOfLines = 4\n    NrOfCellsPerLine = 4\n    NrOfBands = 1\n    CellInfo Begin\n      Xdimension = 1\n      Ydimension = 1\n    CellInfo End\n    RegistrationCoord Begin\n      Eastings = 0\n      Northings = 4\n    RegistrationCoord End\n  RasterInfo End\nDatasetHeader End\n",
    )
    .unwrap();

    // Idrisi RST: without bounds, with partial bounds, and with all four bounds yielding (0, 1, 0, 4, 0, -1).
    let rst_header_base = "file format : IDRISI Raster A.1\nfile title  :\ndata type   : byte\nfile type   : binary\ncolumns     : 4\nrows        : 4\nref. system : plane\nref. units  : m\nunit dist.  : 1.0000000\n";
    let rst_plain = dir.path().join("plain.rst");
    std::fs::write(&rst_plain, &pixels).unwrap();
    std::fs::write(dir.path().join("plain.rdc"), rst_header_base).unwrap();
    let rst_partial = dir.path().join("partial.rst");
    std::fs::write(&rst_partial, &pixels).unwrap();
    std::fs::write(dir.path().join("partial.rdc"), format!("{rst_header_base}min. x      : 0.0\nmax. x      : 4.0\n")).unwrap();
    let rst_ref = dir.path().join("ref.rst");
    std::fs::write(&rst_ref, &pixels).unwrap();
    std::fs::write(
        dir.path().join("ref.rdc"),
        format!("{rst_header_base}min. x      : 0.0\nmax. x      : 4.0\nmin. y      : 0.0\nmax. y      : 4.0\n"),
    )
    .unwrap();

    use terrio::ops::overview::OverviewSelection;
    use terrio::ops::translate::{TranslateOptions, translate_path_to_file};

    for (index, (path, expected, expected_gt)) in [
        (&ehdr_plain, false, None),
        (&ehdr_sentinel, false, None),
        (&ehdr_cellsize, true, Some([-14.5, 30.0, 0.0, 15.5, 0.0, -30.0])),
        (&ehdr_ref, true, Some([0.0, 1.0, 0.0, 4.0, 0.0, -1.0])),
        (&envi_plain, false, None),
        (&envi_ref, true, Some([0.0, 1.0, 0.0, 4.0, 0.0, -1.0])),
        (&envi_pam, true, Some([0.0, 1.0, 0.0, 4.0, 0.0, -1.0])),
        (&ers_plain, false, None),
        (&ers_ref, true, Some([0.0, 1.0, 0.0, 4.0, 0.0, -1.0])),
        (&rst_plain, false, None),
        (&rst_partial, false, None),
        (&rst_ref, true, Some([0.0, 1.0, 0.0, 4.0, 0.0, -1.0])),
    ]
    .into_iter()
    .enumerate()
    {
        let p = path.to_str().unwrap();
        let eager = terrio::open_raster(p).unwrap();
        assert_eq!(eager.geotransform_present, Some(expected), "eager {p}");
        let lazy = terrio::open_raster_lazy(p).unwrap();
        assert_eq!(lazy.geotransform_present(), expected, "lazy geotransform_present {p}");
        assert_eq!(lazy.has_geo_transform(), expected, "lazy has_geo_transform {p}");
        if let Some(gt) = expected_gt {
            assert_eq!(lazy.geo_transform(), gt, "gt {p}");
        }
        // Translating to GeoTIFF preserves georeferencing presence (unreferenced stays unreferenced).
        let tif = dir.path().join(format!("translated-{index}.tif"));
        translate_path_to_file(p, &TranslateOptions::default(), OverviewSelection::Auto, tif.to_str().unwrap(), &Default::default())
            .unwrap();
        let out = terrio::open_raster_lazy(tif.to_str().unwrap()).unwrap();
        assert_eq!(out.geotransform_present(), expected, "translated tif geotransform_present {p}");
        assert_eq!(out.has_geo_transform(), expected, "translated tif has_geo_transform {p}");
        if let Some(gt) = expected_gt {
            assert_eq!(out.geo_transform(), gt, "translated tif gt {p}");
        }
    }
}

#[test]
fn jp2_pam_geotransform_sets_geotransform_present_in_lazy_reads() {
    let (_dir, path) = write(&raster(None), "jp2", &unreferenced());
    let plain = terrio::open_raster_lazy(&path).unwrap();
    assert!(!plain.geotransform_present());
    assert!(!plain.has_geo_transform());

    std::fs::write(format!("{path}.aux.xml"), "<PAMDataset><GeoTransform>0, 1, 0, 24, 0, -1</GeoTransform></PAMDataset>").unwrap();
    let with_pam = terrio::open_raster_lazy(&path).unwrap();
    assert!(with_pam.geotransform_present());
    assert!(with_pam.has_geo_transform());
    assert_eq!(with_pam.geo_transform(), [0.0, 1.0, 0.0, 24.0, 0.0, -1.0]);
}

#[cfg(feature = "zarr")]
#[test]
fn zarr_reports_geotransform_presence() {
    let dir = tempfile::tempdir().unwrap();
    // Plain Zarr v2 array with no coordinate variables or GeoZarr metadata.
    let plain_store = dir.path().join("plain.zarr");
    std::fs::create_dir_all(&plain_store).unwrap();
    std::fs::write(
        plain_store.join(".zarray"),
        r#"{"zarr_format":2,"shape":[4,4],"chunks":[4,4],"dtype":"<u1","compressor":null,"fill_value":0,"order":"C","filters":null}"#,
    )
    .unwrap();
    std::fs::write(plain_store.join("0.0"), vec![7u8; 16]).unwrap();
    let p = plain_store.to_str().unwrap();
    assert_eq!(terrio::open_raster(p).unwrap().geotransform_present, Some(false));
    let lazy_plain = terrio::open_raster_lazy(p).unwrap();
    assert!(!lazy_plain.geotransform_present());
    assert!(!lazy_plain.has_geo_transform());
    let plain_tif = dir.path().join("zarr-plain.tif");
    terrio::ops::translate::translate_path_to_file(
        p,
        &terrio::ops::translate::TranslateOptions::default(),
        terrio::ops::overview::OverviewSelection::Auto,
        plain_tif.to_str().unwrap(),
        &Default::default(),
    )
    .unwrap();
    assert!(!terrio::open_raster_lazy(plain_tif.to_str().unwrap()).unwrap().geotransform_present());

    // Georeferenced Zarr with (0, 1, 0, 4, 0, -1).
    let ref_store = dir.path().join("ref.zarr");
    let cfg = RasterConfig { cols: 4, rows: 4, bands: 1, data_type: DataType::U8, ..Default::default() };
    let mut ds = RasterDataset::new(Raster::from_data(cfg, vec![7.0; 16]).unwrap(), false);
    ds.set_geo_transform([0.0, 1.0, 0.0, 4.0, 0.0, -1.0]);
    ds.raster.crs.epsg = Some(4326);
    terrio::write_raster_dataset(&ds, ref_store.to_str().unwrap(), &RasterWriteOptions::default()).unwrap();
    let rp = ref_store.to_str().unwrap();
    assert_eq!(terrio::open_raster(rp).unwrap().geotransform_present, Some(true));
    let lazy_ref = terrio::open_raster_lazy(rp).unwrap();
    assert!(lazy_ref.geotransform_present());
    assert!(lazy_ref.has_geo_transform());
    assert_eq!(lazy_ref.geo_transform(), [0.0, 1.0, 0.0, 4.0, 0.0, -1.0]);
}

#[cfg(feature = "netcdf-hdf5")]
#[test]
fn netcdf_reports_geotransform_presence() {
    let dir = tempfile::tempdir().unwrap();
    // Georeferenced netCDF with (0, 1, 0, 4, 0, -1).
    let ref_path = dir.path().join("ref.nc");
    let cfg = RasterConfig { cols: 4, rows: 4, bands: 1, data_type: DataType::F32, ..Default::default() };
    let mut ds = RasterDataset::new(Raster::from_data(cfg, vec![1.0; 16]).unwrap(), false);
    ds.set_geo_transform([0.0, 1.0, 0.0, 4.0, 0.0, -1.0]);
    ds.raster.crs.epsg = Some(4326);
    terrio::write_raster_dataset(&ds, ref_path.to_str().unwrap(), &RasterWriteOptions::default()).unwrap();
    let rp = ref_path.to_str().unwrap();
    assert_eq!(terrio::open_raster(rp).unwrap().geotransform_present, Some(true));
    let lazy_ref = terrio::open_raster_lazy(rp).unwrap();
    assert!(lazy_ref.geotransform_present());
    assert!(lazy_ref.has_geo_transform());
    assert_eq!(lazy_ref.geo_transform(), [0.0, 1.0, 0.0, 4.0, 0.0, -1.0]);

    // Plain classic NetCDF-3 file with a 2D variable and no coordinate variables or grid mapping.
    let plain_path = dir.path().join("plain.nc");
    let mut nc = Vec::new();
    nc.extend_from_slice(b"CDF\x01"); // classic format
    nc.extend_from_slice(&0u32.to_be_bytes()); // numrecs
    // dim_list: NC_DIMENSION (10), 2 dims (y=4, x=4)
    nc.extend_from_slice(&10u32.to_be_bytes());
    nc.extend_from_slice(&2u32.to_be_bytes());
    for (name, len) in [(b"y\0\0\0", 4u32), (b"x\0\0\0", 4u32)] {
        nc.extend_from_slice(&1u32.to_be_bytes());
        nc.extend_from_slice(name);
        nc.extend_from_slice(&len.to_be_bytes());
    }
    // gatt_list: ABSENT
    nc.extend_from_slice(&0u32.to_be_bytes());
    nc.extend_from_slice(&0u32.to_be_bytes());
    // var_list: NC_VARIABLE (11), 1 variable "band1" (f32, dims [0, 1])
    nc.extend_from_slice(&11u32.to_be_bytes());
    nc.extend_from_slice(&1u32.to_be_bytes());
    nc.extend_from_slice(&5u32.to_be_bytes());
    nc.extend_from_slice(b"band1\0\0\0");
    nc.extend_from_slice(&2u32.to_be_bytes()); // ndims
    nc.extend_from_slice(&0u32.to_be_bytes()); // dim y
    nc.extend_from_slice(&1u32.to_be_bytes()); // dim x
    nc.extend_from_slice(&0u32.to_be_bytes()); // vatt ABSENT
    nc.extend_from_slice(&0u32.to_be_bytes());
    nc.extend_from_slice(&5u32.to_be_bytes()); // NC_FLOAT
    nc.extend_from_slice(&64u32.to_be_bytes()); // vsize = 16 * 4
    let data_offset = (nc.len() + 4) as u32;
    nc.extend_from_slice(&data_offset.to_be_bytes());
    for i in 0..16 {
        nc.extend_from_slice(&(i as f32).to_be_bytes());
    }
    std::fs::write(&plain_path, &nc).unwrap();
    let pp = plain_path.to_str().unwrap();
    assert_eq!(terrio::open_raster(pp).unwrap().geotransform_present, Some(false));
    let lazy_plain = terrio::open_raster_lazy(pp).unwrap();
    assert!(!lazy_plain.geotransform_present());
    assert!(!lazy_plain.has_geo_transform());
    let plain_tif = dir.path().join("nc-plain.tif");
    terrio::ops::translate::translate_path_to_file(
        pp,
        &terrio::ops::translate::TranslateOptions::default(),
        terrio::ops::overview::OverviewSelection::Auto,
        plain_tif.to_str().unwrap(),
        &Default::default(),
    )
    .unwrap();
    assert!(!terrio::open_raster_lazy(plain_tif.to_str().unwrap()).unwrap().geotransform_present());
}

/// An eager or lazy read of an unreferenced GeoTIFF, or a dataset without a geotransform, is
/// written back without one, with its CRS; a real unit-pixel grid and one the write assigns are kept.
#[test]
fn a_tiff_read_without_a_geotransform_is_written_back_without_one() {
    use terrio::formats::RasterDriver;
    for driver in [RasterDriver::GTiff, RasterDriver::Cog] {
        for epsg in [None, Some(32611)] {
            for referenced in [false, true] {
                let options = if referenced { RasterWriteOptions::default() } else { unreferenced() };
                let (_dir, source) = write(&raster(epsg), "tif", &options);
                for ds in [terrio::open_raster(&source).unwrap(), terrio::open_raster_lazy(&source).unwrap().read().unwrap()] {
                    let plain = RasterWriteOptions { driver: Some(driver), ..Default::default() };
                    let (_dir, path) = write(&ds, "tif", &plain);
                    let back = terrio::open_raster(&path).unwrap();
                    assert_eq!(back.geotransform_present, Some(referenced), "{driver:?} {epsg:?}");
                    assert_eq!(back.crs().epsg, epsg, "{driver:?}");
                    let assigned = RasterWriteOptions { geo_transform: Some([5.0, 2.0, 0.0, 9.0, 0.0, -2.0]), ..plain };
                    let (_dir, path) = write(&ds, "tif", &assigned);
                    let back = terrio::open_raster(&path).unwrap();
                    assert_eq!((back.geotransform_present, back.geo_transform()), (Some(true), [5.0, 2.0, 0.0, 9.0, 0.0, -2.0]));
                }
            }
        }
    }
}

/// A lazy raster read whole has the metadata items of an eager read; a window leaves them out.
#[test]
fn a_whole_lazy_read_of_a_tiff_keeps_the_dataset_items() {
    let items = vec![("SOURCE".to_string(), "survey".to_string())];
    let (_dir, path) = write(&raster(None), "tif", &RasterWriteOptions { metadata: items.clone(), ..Default::default() });
    let mut lazy = terrio::open_raster_lazy(&path).unwrap();
    assert_eq!(lazy.read().unwrap().raster.metadata, terrio::open_raster(&path).unwrap().raster.metadata);
    assert!(items.iter().all(|item| lazy.read().unwrap().raster.metadata.contains(item)));
    let window = lazy.read_window(terrio::Window::new(0, 0, 4, 4), &Default::default()).unwrap();
    assert!(window.raster.metadata.is_empty());
}
