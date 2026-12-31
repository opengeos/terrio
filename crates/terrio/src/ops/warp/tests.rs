use super::*;
use crate::raster::{Raster, RasterConfig};

/// Held by the tests that switch `KEEP_VALID_PLANES`, so that none clears it for another.
static KEEP_PLANES_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Runs `warp` with `KEEP_VALID_PLANES` set, and clears it also when `warp` panics.
fn keeping_planes<R>(warp: impl FnOnce() -> R) -> R {
    struct Clear;
    impl Drop for Clear {
        fn drop(&mut self) {
            KEEP_VALID_PLANES.store(false, Ordering::Relaxed);
        }
    }
    let _clear = Clear;
    KEEP_VALID_PLANES.store(true, Ordering::Relaxed);
    warp()
}

/// RPCs of a 120 x 100 image near (10.0 E, 45.0 N), whose columns move with the height.
fn test_rpc() -> super::super::rpc::Rpc {
    let mut items: Vec<(String, String)> = [
        ("LINE_OFF", "50"),
        ("SAMP_OFF", "60"),
        ("LAT_OFF", "45"),
        ("LONG_OFF", "10"),
        ("HEIGHT_OFF", "500"),
        ("LINE_SCALE", "50"),
        ("SAMP_SCALE", "60"),
        ("LAT_SCALE", "0.05"),
        ("LONG_SCALE", "0.06"),
        ("HEIGHT_SCALE", "1000"),
        ("LINE_NUM_COEFF", "0 0.004 -1 0.05 0.002 0 0 0 -0.01 0 0 0 0 0 0 0 0 0 0 0"),
        ("SAMP_NUM_COEFF", "0 1 0.02 0.08 0.01 0 0 0.005 0 0 0 0 0 0 0 0 0 0 0 0"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    for k in ["LINE_DEN_COEFF", "SAMP_DEN_COEFF"] {
        items.push((k.into(), "1 0.001 -0.002 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0".into()));
    }
    super::super::rpc::Rpc::from_metadata(&items).unwrap()
}

/// Warped by RPCs (nearest), each output pixel holds the source pixel its centre maps to
/// through the RPCs; a file with RPCs and no geotransform is warped by them as `gdalwarp`
/// does; the RPC output window keeps pixels beyond the footprint empty.
#[test]
fn warps_by_rpcs() {
    let rpc = test_rpc();
    let mut src = raster(120, 100, [0.0, 1.0, 0.0, 100.0, 0.0, -1.0], 4326, |c, r| (c + 1000 * r) as f64 + 1.0);
    src.has_nodata = false;
    let ro = super::super::rpc::RpcOptions { height: Some(800.0), ..Default::default() };
    let o = WarpOptions {
        rpc: Some(rpc.clone()),
        rpc_options: ro.clone(),
        error_threshold: 0.0,
        dst_nodata: Nodata::Values(vec![0.0]),
        ..Default::default()
    };
    let out = warp(&[&src], &o).unwrap();
    let t = super::super::rpc::RpcTransformer::new(&rpc, &ro).unwrap();
    let gt = out.geo_transform();
    let (w, h) = (out.raster.cols, out.raster.rows);
    assert!((100..160).contains(&w) && (80..130).contains(&h), "{w} x {h}");
    let mut checked = 0;
    for r in (0..h).step_by(7) {
        for c in (0..w).step_by(5) {
            let (x, y) = apply_gt(&gt, c as f64 + 0.5, r as f64 + 0.5);
            let (p, l) = t.to_pixel(x, y, 0.0).unwrap();
            let v = out.raster.get(0, r as isize, c as isize);
            if p >= 0.0 && l >= 0.0 && p < 120.0 && l < 100.0 {
                assert_eq!(v, (p.floor() + 1000.0 * l.floor()) + 1.0, "{c} {r}");
                checked += 1;
            } else {
                assert_eq!(v, 0.0);
            }
        }
    }
    assert!(checked > 100);

    // A GeoTIFF carrying the RPCs, without a geotransform.
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("rpc.tif");
    let mut unreferenced = src.clone();
    unreferenced.geotransform_present = Some(false);
    let wo = crate::RasterWriteOptions { rpc: rpc.to_tiff_tag(), ..Default::default() };
    crate::write_raster_dataset(&unreferenced, input.to_str().unwrap(), &wo).unwrap();
    let back = super::super::rpc::read_rpc(input.to_str().unwrap()).unwrap().unwrap();
    assert_eq!(back.samp_num_coeff, rpc.samp_num_coeff);
    let file_o = WarpOptions { rpc: None, ..o.clone() };
    let path = dir.path().join("out.tif");
    warp_to_path(&[input.to_str().unwrap().to_string()], &file_o, path.to_str().unwrap(), &Default::default()).unwrap();
    let written = crate::open_raster(path.to_str().unwrap()).unwrap();
    assert_eq!(written.raster.data.to_f64_vec(), out.raster.data.to_f64_vec());

    // A larger output: only the window around the footprint is warped with the RPC window.
    let big = WarpOptions { extent: Some((9.8, 44.8, 10.2, 45.2)), resolution: Some((0.001, 0.001)), ..o.clone() };
    let all = warp(&[&src], &big).unwrap();
    let windowed = warp(&[&src], &WarpOptions { rpc_output_window: true, ..big }).unwrap();
    let (a, b) = (all.raster.data.to_f64_vec(), windowed.raster.data.to_f64_vec());
    assert!(b.iter().filter(|v| **v != 0.0).count() > 1000);
    assert!(a.iter().zip(&b).all(|(x, y)| y == x || *y == 0.0));
}

/// Reference: GDAL 3.13.
/// Checks the local transformed-square scales.
#[test]
fn square_scales_follow_local_geometry() {
    assert_eq!(square_scales([(0.0, 0.0), (2.0, 0.0), (0.0, 4.0), (2.0, 4.0)]), Some((0.5, 0.25)));
    let rotated = square_scales([(0.0, 0.0), (2.0, 2.0), (-2.0, 2.0), (0.0, 4.0)]).unwrap();
    assert!((rotated.0 - 1.0 / 8.0_f64.sqrt()).abs() < 1e-15);
    assert_eq!(rotated.0, rotated.1);
    assert!(square_scales([(0.0, 0.0); 4]).is_none());
    // The shortcut never claims "above half" where square_scales gives a scale at or below it.
    for k in 0..20_000 {
        let f = |i: u32| ((k as u32).wrapping_mul(2_654_435_761).rotate_left(i) % 1000) as f64 / 250.0 - 2.0;
        let p = [(0.0, 0.0), (f(1).abs() + 0.01, f(2) * 0.3), (f(3) * 0.3, f(4).abs() + 0.01), (f(5).abs(), f(6).abs())];
        if square_scales_above_half(p) {
            let (x, y) = square_scales(p).unwrap_or((1.0, 1.0));
            assert!(x > 0.5 && y > 0.5, "{p:?}: {x} {y}");
        }
    }
}

#[test]
fn strict_warp_keeps_projection_domain_failures_as_nodata() {
    let source = raster(36, 36, [-20_000_000.0, 40_000_000.0 / 36.0, 0.0, 20_000_000.0, 0.0, -40_000_000.0 / 36.0], 3857, |_, _| 7.0);
    let options = WarpOptions {
        dst_srs: Some(SpatialRef::parse("EPSG:4326").unwrap()),
        extent: Some((-10.0, 80.0, 10.0, 100.0)),
        size: Some((32, 32)),
        transform_options: TransformOptions { allow_ballpark: Some(false), only_best: true, ..Default::default() },
        error_threshold: 0.0,
        ..Default::default()
    };
    let out = warp(&[&source], &options).unwrap();
    let values = super::super::band_f64(&out.raster, 0);
    assert_eq!(values.iter().filter(|v| **v == 7.0).count(), 256);
    assert_eq!(values.iter().filter(|v| **v != 7.0).count(), 768);
}

/// Reference: GDAL 3.13.3 `ProcessMetadata` copies band descriptions and units by index only
/// when the source and output band counts are equal.
#[test]
fn band_selection_copies_descriptions_and_units_by_index_only_when_counts_are_equal() {
    let cfg = RasterConfig {
        cols: 8,
        rows: 8,
        bands: 2,
        x_min: -1.5,
        y_min: 52.1,
        cell_size: 0.05,
        cell_size_y: Some(0.05),
        nodata: -9999.0,
        data_type: DataType::F32,
        crs: crate::raster::CrsInfo::from_epsg(4326),
        metadata: vec![],
    };
    let mut source = RasterDataset::new(Raster::from_data(cfg, vec![1.0; 128]).unwrap(), false);
    source.band_metadata =
        ["red", "nir"].map(|d| crate::BandMetadata { description: Some(d.into()), unit: Some("m".into()), ..Default::default() }).to_vec();
    source.band_metadata[1].scale = Some(0.5);
    let mut lazy = crate::LazyRaster::from(source);
    let options = WarpOptions { dst_srs: Some(SpatialRef::parse("EPSG:3857").unwrap()), ..Default::default() };
    let mut info = |bands: &[usize]| {
        let out = warp_lazy_bands_working(&mut lazy, bands, &options, None, false, None, None).unwrap();
        (0..out.band_count())
            .map(|b| out.band_metadata.get(b).map_or((None, None), |m| (m.description.clone(), m.unit.clone())))
            .collect::<Vec<_>>()
    };
    let named = |d: &str| (Some(d.to_string()), Some("m".to_string()));
    assert_eq!(info(&[1, 2]), vec![named("red"), named("nir")]);
    // Fewer output bands than source bands: nothing is copied, whichever band is selected.
    assert_eq!(info(&[1]), vec![(None, None)]);
    assert_eq!(info(&[2]), vec![(None, None)]);
    // Equal counts copy by index, not by the selected band, as GDAL 3.11.4's
    // `gdalwarp -srcband 2 -srcband 1` and `-srcband 1 -srcband 1` label their outputs.
    assert_eq!(info(&[2, 1]), vec![named("red"), named("nir")]);
    assert_eq!(info(&[1, 1]), vec![named("red"), named("nir")]);
    // The scale is of the selected band (GDAL 3.13.4).
    let mut scales = |bands: &[usize]| {
        let out = warp_lazy_bands_working(&mut lazy, bands, &options, None, false, None, None).unwrap();
        (0..out.band_count()).map(|b| out.band_metadata.get(b).and_then(|m| m.scale)).collect::<Vec<_>>()
    };
    assert_eq!(scales(&[1, 2]), [None, Some(0.5)]);
    assert_eq!(scales(&[2]), [Some(0.5)]);
    assert_eq!(scales(&[2, 1]), [Some(0.5), None]);
}

/// An 8 x 8 raster `x0` degrees east with dataset items, and a band `elev` in `m` with `band_items`.
fn raster_with_items(x0: f64, items: &[(&str, &str)], band_items: &[(&str, &str)]) -> RasterDataset {
    let own = |items: &[(&str, &str)]| items.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect::<Vec<_>>();
    let mut ds = raster(8, 8, [x0, 0.01, 0.0, 47.08, 0.0, -0.01], 4326, |_, _| 1.0);
    ds.raster.metadata = own(items);
    ds.band_metadata = vec![crate::BandMetadata {
        items: own(band_items),
        description: Some("elev".into()),
        unit: Some("m".into()),
        ..Default::default()
    }];
    ds
}

/// `KEY=value` of each item, sorted.
fn listed(items: &[(String, String)]) -> Vec<String> {
    let mut v: Vec<_> = items.iter().map(|(k, v)| format!("{k}={v}")).collect();
    v.sort();
    v
}

/// References: `gdalwarp` 3.13.3 on GeoTIFFs with these items, but for the dataset's
/// `STATISTICS_MEAN` and those of `copies_item`, which it copies.
#[test]
fn one_source_keeps_its_items_without_statistics_on_every_path() {
    let items = [
        ("AREA_OR_POINT", "Point"),
        ("SENSOR", "ETM"),
        ("NODATA_VALUES", "0"),
        ("CACHE_PATH", "/c"),
        ("STATISTICS_MEAN", "1"),
        ("TERRIO#X", "1"),
        // As the netCDF and GRIB readers list a band's items. After a selection of bands, the
        // number is another band's.
        ("BAND_1#LEVEL", "3"),
        ("NC_GLOBAL#title", "t"),
        ("surfer_prj_text", "t"),
        ("MY_PRJ_TEXT", "t"),
    ];
    let source = raster_with_items(10.0, &items, &[("WAVELENGTH", "0.66"), ("STATISTICS_MEAN", "1")]);
    let options = WarpOptions { dst_srs: Some(SpatialRef::parse("EPSG:3857").unwrap()), ..Default::default() };
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name).to_string_lossy().into_owned();
    crate::write_raster_dataset(&source, &path("in.tif"), &Default::default()).unwrap();
    let all_paths = |o: &WarpOptions| {
        // Read a window at a time, not through the dataset in memory.
        let mut lazy = crate::open_raster_lazy(&path("in.tif")).unwrap();
        warp_to_path(&[path("in.tif")], o, &path("out.tif"), &Default::default()).unwrap();
        let mut outs = vec![warp(&[&source], o).unwrap(), warp_lazy(&mut lazy, o).unwrap(), crate::open_raster(&path("out.tif")).unwrap()];
        if o.dst_alpha == AlphaBand::Auto {
            warp_to_path(&[path("in.tif")], o, &path("out.vrt"), &Default::default()).unwrap();
            outs.push(crate::open_raster(&path("out.vrt")).unwrap());
        }
        outs.into_iter()
            .map(|out| {
                let named: Vec<_> = out.raster.metadata.iter().filter(|(_, v)| v != "Area").cloned().collect();
                let band = out.band_metadata.first().cloned().unwrap_or_default();
                (listed(&named), listed(&band.items), band.description.zip(band.unit))
            })
            .collect::<Vec<_>>()
    };
    for (i, (dataset, band, info)) in all_paths(&options).into_iter().enumerate() {
        assert_eq!(dataset, ["AREA_OR_POINT=Point", "MY_PRJ_TEXT=t", "NODATA_VALUES=0", "SENSOR=ETM"], "path {i}");
        assert_eq!(band, ["WAVELENGTH=0.66"], "path {i}");
        assert_eq!(info, Some(("elev".into(), "m".into())), "path {i}");
    }
    for (i, out) in all_paths(&WarpOptions { copy_metadata: false, ..options.clone() }).into_iter().enumerate() {
        assert_eq!(out, (vec![], vec![], None), "path {i}");
    }
    // The alpha band makes the band counts differ: no band item is copied.
    for (i, (dataset, band, info)) in all_paths(&WarpOptions { dst_alpha: AlphaBand::Last, ..options }).into_iter().enumerate() {
        assert_eq!(dataset, ["AREA_OR_POINT=Point", "MY_PRJ_TEXT=t", "SENSOR=ETM"], "path {i}");
        assert!(band.is_empty() && info.is_none(), "path {i}");
    }
}

/// `gdalwarp -of VRT` 3.13.3 of a raster with this band name leaves the character out. The ENVI
/// reader lists the name among the dataset's items.
#[test]
fn a_warped_vrt_leaves_out_characters_xml_does_not_allow() {
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name).to_string_lossy().into_owned();
    std::fs::write(path("in.img"), [1u8; 64]).unwrap();
    let header = "ENVI\nsamples = 8\nlines = 8\nbands = 1\ndata type = 1\ninterleave = bsq\nbyte order = 0\nband names = {re\u{1}d}\nmap info = {Geographic Lat/Lon, 1, 1, 10, 47, 0.01, 0.01, WGS-84}\n";
    std::fs::write(path("in.hdr"), header).unwrap();
    warp_to_path(&[path("in.img")], &Default::default(), &path("out.vrt"), &Default::default()).unwrap();
    let out = crate::open_raster_lazy(&path("out.vrt")).unwrap();
    assert!(out.metadata().contains(&("band_1_name".into(), "red".into())), "{:?}", out.metadata());
}

/// A PCRaster map's `.prj` text, value scale and cell type are items its writer uses.
#[test]
fn a_warped_pcraster_map_has_the_target_crs_and_type() {
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name).to_string_lossy().into_owned();
    let mut source = typed_raster(DataType::U8, 8, 8, [500000.0, 30.0, 0.0, 4500000.0, 0.0, -30.0], 32613, |x, _| 1.0 + x as f64);
    source.raster.metadata = vec![("pcraster_valuescale".into(), "nominal".into())];
    crate::write_raster_dataset(&source, &path("in.map"), &Default::default()).unwrap();
    // As GDAL names the item, in a GeoTIFF it made of a map.
    source.raster.metadata = vec![("PCRASTER_VALUESCALE".into(), "VS_NOMINAL".into())];
    crate::write_raster_dataset(&source, &path("in.tif"), &Default::default()).unwrap();
    let o = WarpOptions {
        dst_srs: Some(SpatialRef::parse("EPSG:32614").unwrap()),
        output_type: Some(DataType::F32),
        resampling: Resampling::Average,
        resolution: Some((45.0, 45.0)),
        ..Default::default()
    };
    for name in ["in.map", "in.tif"] {
        warp_to_path(&[path(name)], &o, &path("out.map"), &Default::default()).unwrap();
        let out = crate::open_raster(&path("out.map")).unwrap();
        assert_eq!(out.raster.crs.epsg, Some(32614), "{name}");
        assert_eq!(out.raster.data_type, DataType::F32, "{name}");
    }
}

/// Brightness temperatures, which the reader gives in degrees Celsius, at two forecast hours. A
/// GRIB's product items would shift them by 273.15 when written, and be `*` for two sources.
#[cfg(feature = "grib")]
#[test]
fn grib_files_warped_to_grib_keep_their_values_and_a_whole_product_section() {
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name).to_string_lossy().into_owned();
    let source = raster(8, 8, [10.0, 0.01, 0.0, 47.08, 0.0, -0.01], 4326, |x, y| 270.0 + (x + y) as f64);
    for hour in [0, 6] {
        let product = format!("5 7 2 0 96 0 0 0 1 0 0 0 {hour} 1 0 0 0 0 0 255 255 255 255 255 255");
        let options = crate::RasterWriteOptions { creation_options: vec![("PDS_TEMPLATE_NUMBERS".into(), product)], ..Default::default() };
        crate::write_raster_dataset(&source, &path(&format!("{hour}.grib2")), &options).unwrap();
    }
    let read = |name: &str| crate::open_raster(&path(name)).unwrap();
    let expected = read("0.grib2").raster.data.to_f64_vec();
    assert!((expected[0] - (270.0 - 273.15)).abs() < 1e-3, "{}", expected[0]);
    for sources in [vec![path("0.grib2")], vec![path("0.grib2"), path("6.grib2")]] {
        warp_to_path(&sources, &Default::default(), &path("out.grib2"), &Default::default()).unwrap();
        let out = read("out.grib2");
        for (a, b) in out.raster.data.to_f64_vec().iter().zip(&expected) {
            assert!((a - b).abs() < 1e-3, "{} sources: {a} {b}", sources.len());
        }
        let items = &out.band_metadata[0].items;
        let numbers = items.iter().find(|(k, _)| k == "GRIB_PDS_TEMPLATE_NUMBERS").map(|(_, v)| v.split(' ').count());
        assert_eq!(numbers, Some(25), "{} sources", sources.len());
    }
    // With a product of its own (air temperature), an output in degrees Celsius is written in
    // kelvins, unless a `GRIB_UNIT` item says that the values already are.
    let mut celsius = raster(8, 8, [10.0, 0.01, 0.0, 47.08, 0.0, -0.01], 4326, |x, y| (x + y) as f64);
    celsius.band_metadata = vec![crate::BandMetadata { items: vec![("GRIB_UNIT".into(), "[-]".into())], ..Default::default() }];
    crate::write_raster_dataset(&celsius, &path("c.tif"), &Default::default()).unwrap();
    let product = "0 0 2 0 96 0 0 0 1 0 0 0 0 1 0 0 0 0 0 255 255 255 255 255 255";
    let options =
        crate::RasterWriteOptions { creation_options: vec![("PDS_TEMPLATE_NUMBERS".into(), product.into())], ..Default::default() };
    warp_to_path(&[path("c.tif")], &Default::default(), &path("c.grib2"), &options).unwrap();
    for (a, b) in read("c.grib2").raster.data.to_f64_vec().iter().zip(celsius.raster.data.to_f64_vec()) {
        assert!((a - b).abs() < 1e-3, "{a} {b}");
    }
}

/// Both warp their sources, and leave their items out.
#[test]
fn a_reprojected_mosaic_and_a_rendered_tile_copy_no_items() {
    let source = raster_with_items(10.0, &[("AREA_OR_POINT", "Area"), ("SENSOR", "ETM")], &[("GAIN", "2")]);
    let check = |out: RasterDataset| {
        assert!(out.raster.metadata.iter().all(|(k, _)| k == "AREA_OR_POINT"), "{:?}", out.raster.metadata);
        assert!(out.band_metadata.iter().all(|m| m.items.is_empty()));
        assert_eq!(out.band_metadata[0].description.as_deref(), Some("elev"));
    };
    let mosaic_options = crate::ops::mosaic::MosaicOptions { dst_srs: Some(SpatialRef::parse("EPSG:3857").unwrap()), ..Default::default() };
    check(crate::ops::mosaic::mosaic(&[crate::ops::mosaic::MosaicSource { path: "a.tif".into(), ds: &source }], &mosaic_options).unwrap());
    let cell = crate::ops::raster_tile::TileCell { zoom: 0, x: 0, y: 0, size: [8, 8], geo_transform: source.geo_transform() };
    let mut lazy = crate::LazyRaster::from(source.clone());
    check(crate::ops::raster_tile::render_cell(&mut lazy, &cell, &Default::default(), Default::default()).unwrap());
}

/// References: `gdalwarp` 3.13.3 on GeoTIFFs with these items.
#[test]
fn items_the_sources_disagree_on_become_an_asterisk() {
    let a = raster_with_items(
        10.0,
        &[("AREA_OR_POINT", "Point"), ("SENSOR", "ETM"), ("ACQ", "2024"), ("ONLY_A", "1")],
        &[("WAVELENGTH", "0.66"), ("GAIN", "2"), ("A", "1")],
    );
    let b = raster_with_items(
        10.05,
        &[("AREA_OR_POINT", "Area"), ("sensor", "etm"), ("ACQ", "2025"), ("ONLY_B", "1")],
        &[("WAVELENGTH", "0.66"), ("GAIN", "3"), ("B", "1"), ("STATISTICS_MEAN", "1")],
    );
    let out = warp(&[&a, &b], &Default::default()).unwrap();
    assert_eq!(listed(&out.raster.metadata), ["ACQ=*", "AREA_OR_POINT=Area", "ONLY_A=1", "ONLY_B=*", "SENSOR=ETM"]);
    assert_eq!(listed(&out.band_metadata[0].items), ["A=1", "B=*", "GAIN=*", "WAVELENGTH=0.66"]);
    let dir = tempfile::tempdir().unwrap();
    let open = |name: &str, ds: &RasterDataset| {
        let path = dir.path().join(name).to_string_lossy().into_owned();
        crate::write_raster_dataset(ds, &path, &Default::default()).unwrap();
        crate::open_raster_lazy(&path).unwrap()
    };
    let (mut la, mut lb) = (open("a.tif", &a), open("b.tif", &b));
    let lazy = warp_lazy_many(&mut [&mut la, &mut lb], &Default::default()).unwrap();
    assert_eq!(listed(&lazy.raster.metadata), listed(&out.raster.metadata));
    assert_eq!(listed(&lazy.band_metadata[0].items), listed(&out.band_metadata[0].items));

    // A conflicting `AREA_OR_POINT` resolves to `Area` regardless of key case; agreeing values stay.
    let lower_pt = raster_with_items(10.0, &[("area_or_point", "Point")], &[]);
    let upper_area = raster_with_items(10.05, &[("AREA_OR_POINT", "Area")], &[]);
    let upper_pt = raster_with_items(10.05, &[("AREA_OR_POINT", "point")], &[]);
    assert_eq!(listed(&warp(&[&lower_pt, &upper_area], &Default::default()).unwrap().raster.metadata), ["area_or_point=Area"]);
    assert_eq!(listed(&warp(&[&lower_pt, &upper_pt], &Default::default()).unwrap().raster.metadata), ["area_or_point=Point"]);
}

#[test]
fn a_warped_vrt_preserves_leading_whitespace_in_band_description() {
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name).to_string_lossy().into_owned();
    let mut source = raster_with_items(10.0, &[], &[]);
    source.band_metadata[0].description = Some(" elev".into());
    crate::write_raster_dataset(&source, &path("in.tif"), &Default::default()).unwrap();
    warp_to_path(&[path("in.tif")], &Default::default(), &path("out.vrt"), &Default::default()).unwrap();
    let out = crate::open_raster(&path("out.vrt")).unwrap();
    assert_eq!(out.band_metadata[0].description.as_deref(), Some(" elev"));
}

#[test]
fn point_metadata_survives_memory_and_lazy_warp() {
    let mut source = raster(8, 8, [10.0, 0.01, 0.0, 47.0, 0.0, -0.01], 4326, |x, y| (x + y) as f64);
    source.raster.metadata.push(("AREA_OR_POINT".into(), "Point".into()));
    source.raster.metadata.push(("STATISTICS_MINIMUM".into(), "-999".into()));
    let options = WarpOptions { dst_srs: Some(SpatialRef::parse("EPSG:3857").unwrap()), ..Default::default() };
    let out = warp(&[&source], &options).unwrap();
    assert!(out.raster.metadata.iter().any(|(k, v)| k == "AREA_OR_POINT" && v == "Point"));
    assert!(!out.raster.metadata.iter().any(|(k, _)| k == "STATISTICS_MINIMUM"));
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.tif");
    let output = dir.path().join("out.tif");
    crate::write_raster_dataset(&source, input.to_str().unwrap(), &Default::default()).unwrap();
    let mut lazy = crate::open_raster_lazy(input.to_str().unwrap()).unwrap();
    assert!(lazy.header().raster.metadata.iter().any(|(k, _)| k == "STATISTICS_MINIMUM"));
    let window = lazy.read_window(crate::Window::new(1, 1, 4, 4), &Default::default()).unwrap();
    assert!(window.raster.metadata.iter().any(|(k, v)| k == "AREA_OR_POINT" && v == "Point"));
    assert!(!window.raster.metadata.iter().any(|(k, _)| k == "STATISTICS_MINIMUM"));
    warp_to_path(&[input.to_str().unwrap().into()], &options, output.to_str().unwrap(), &Default::default()).unwrap();
    let out = crate::open_raster(output.to_str().unwrap()).unwrap();
    assert!(out.raster.metadata.iter().any(|(k, v)| k == "AREA_OR_POINT" && v == "Point"));
    assert!(!out.raster.metadata.iter().any(|(k, _)| k == "STATISTICS_MINIMUM"));
}

/// A paletted source (ESA WorldCover's layout, #1189) keeps its color table through every warp
/// path, as `gdalwarp` copies it; an output type a GeoTIFF palette cannot hold drops it.
#[test]
fn color_table_survives_memory_lazy_and_streamed_warp() {
    let mut source = typed_raster(DataType::U8, 8, 8, [-1.5, 0.05, 0.0, 52.5, 0.0, -0.05], 4326, |x, y| ((x + y) % 3 + 1) as f64);
    let table = vec![[0, 0, 0, 255], [0, 100, 0, 255], [255, 187, 34, 255], [250, 0, 0, 255]];
    source.color_table = table.clone();
    let options = WarpOptions { dst_srs: Some(SpatialRef::parse("EPSG:27700").unwrap()), ..Default::default() };
    let out = warp(&[&source], &options).unwrap();
    assert_eq!(out.color_table, table);
    assert_eq!(out.band_color_interp(1), "Palette");
    let float = WarpOptions { output_type: Some(DataType::F32), ..options.clone() };
    assert!(warp(&[&source], &float).unwrap().color_table.is_empty());
    // Two bands keep no table: a GeoTIFF palette is one band, so `inherit_color_table` skips them.
    let cfg = RasterConfig {
        cols: 8,
        rows: 8,
        bands: 2,
        x_min: -1.5,
        y_min: 52.1,
        cell_size: 0.05,
        cell_size_y: Some(0.05),
        nodata: -9999.0,
        data_type: DataType::U8,
        crs: crate::raster::CrsInfo::from_epsg(4326),
        metadata: vec![],
    };
    let mut two_bands = RasterDataset::new(Raster::from_data(cfg, vec![1.0; 128]).unwrap(), false);
    two_bands.color_table = table.clone();
    assert!(warp(&[&two_bands], &options).unwrap().color_table.is_empty());
    // A selected band other than the first does not take the first band's table.
    let mut two_lazy = crate::LazyRaster::from(two_bands);
    let first = warp_lazy_bands_working(&mut two_lazy, &[1], &options, None, false, None, None).unwrap();
    assert_eq!(first.color_table, table);
    let second = warp_lazy_bands_working(&mut two_lazy, &[2], &options, None, false, None, None).unwrap();
    assert!(second.color_table.is_empty());
    let _ = crate::warnings::take();
    let bilinear = WarpOptions { resampling: Resampling::Bilinear, ..options.clone() };
    assert_eq!(warp(&[&source], &bilinear).unwrap().color_table, table);
    assert!(crate::warnings::take().iter().any(|w| w.contains("color table")));

    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.tif");
    let output = dir.path().join("out.tif");
    crate::write_raster_dataset(&source, input.to_str().unwrap(), &Default::default()).unwrap();
    let mut lazy = crate::open_raster_lazy(input.to_str().unwrap()).unwrap();
    // A GeoTIFF ColorMap holds 2^bits entries: the reopened table is the source's, padded to 256.
    let lazy_table = warp_lazy(&mut lazy, &options).unwrap().color_table;
    assert_eq!((lazy_table.len(), &lazy_table[..4]), (256, &table[..]));
    warp_to_path(&[input.to_str().unwrap().into()], &options, output.to_str().unwrap(), &Default::default()).unwrap();
    let out = crate::open_raster(output.to_str().unwrap()).unwrap();
    assert_eq!((out.color_table.len(), &out.color_table[..4]), (256, &table[..]));
    assert_eq!(out.band_color_interp(1), "Palette");
}

fn raster(cols: usize, rows: usize, gt: [f64; 6], epsg: u32, f: impl Fn(usize, usize) -> f64) -> RasterDataset {
    typed_raster(DataType::F32, cols, rows, gt, epsg, f)
}

/// [`raster`], of `data_type` pixels.
fn typed_raster(data_type: DataType, cols: usize, rows: usize, gt: [f64; 6], epsg: u32, f: impl Fn(usize, usize) -> f64) -> RasterDataset {
    let cfg = RasterConfig {
        cols,
        rows,
        bands: 1,
        x_min: gt[0],
        y_min: gt[3] + gt[5] * rows as f64,
        cell_size: gt[1],
        cell_size_y: Some(-gt[5]),
        nodata: -9999.0,
        data_type,
        crs: crate::raster::CrsInfo::from_epsg(epsg),
        metadata: vec![],
    };
    let data = (0..rows).flat_map(|r| (0..cols).map(move |c| (r, c))).map(|(r, c)| f(c, r)).collect();
    RasterDataset::new(Raster::from_data(cfg, data).unwrap(), false)
}

/// Area methods into a longitude and latitude grid centred on 180° (41 columns of 40/41° from
/// 20° W of it), from a source of 1° pixels from 160° E to 180° holding their column number
/// plus one, in degrees, radians and grads, in both samplings, whole and in chunks: the column
/// across 180° takes the source inside it, west of 180° (the source's last column, 20), and
/// the column east of it, beyond the source, is left alone; the stable sampling plans to read
/// that last column for it. From the same pixels from 180° to 160° W, in the stable sampling,
/// the column across 180° takes the source's first column (1), and the column west of it is
/// left alone. A coarse pixel 300° wide, whose centre lies between its corners, keeps them and
/// takes the whole source; so does one in the source's own CRS, whose footprint crosses no cut.
#[test]
fn an_area_pixel_across_180_takes_the_source_inside_it_and_a_coarse_one_keeps_its_corners() {
    let methods = [
        (Resampling::Average, 10.5),
        (Resampling::Rms, 143.5_f64.sqrt()),
        (Resampling::Mode, 1.0),
        (Resampling::Min, 1.0),
        (Resampling::Max, 20.0),
        (Resampling::Med, 10.0),
        (Resampling::Q1, 5.0),
        (Resampling::Q3, 15.0),
    ];
    let regional = raster(20, 4, [160., 1., 0., 2., 0., -1.], 4326, |c, _| c as f64 + 1.);
    let eastern = raster(20, 4, [-180., 1., 0., 2., 0., -1.], 4326, |c, _| c as f64 + 1.);
    let coarse = raster(20, 4, [-10., 1., 0., 2., 0., -1.], 4326, |c, _| c as f64 + 1.);
    for (resampling, expected) in methods {
        for (grid_invariant, memory_limit) in [(true, 1024.), (true, 64. * 1024. * 1024.), (false, 1024.), (false, 64. * 1024. * 1024.)] {
            let o = WarpOptions {
                dst_srs: Some(SpatialRef::parse("+proj=longlat +datum=WGS84 +lon_0=180 +no_defs").unwrap()),
                dst_transform: Some([-20., 40. / 41., 0., 2., 0., -1.]),
                size: Some((41, 4)),
                output_type: Some(DataType::F64),
                dst_nodata: Nodata::Values(vec![-999.]),
                error_threshold: 0.,
                memory_limit,
                resampling,
                grid_invariant,
                ..Default::default()
            };
            let label = format!("{resampling:?}, grid_invariant {grid_invariant}, {memory_limit} bytes");
            let out = warp(&[&regional], &o).unwrap().raster.data.to_f64_vec();
            assert_ne!(out[41 + 19], -999., "{label}");
            assert!((out[41 + 20] - 20.).abs() < 1e-9, "{label}: {}", out[41 + 20]);
            assert_eq!(out[41 + 21], -999., "{label}");
            for (unit, radians, degrees) in [("radian", 1.0, 180.0 / std::f64::consts::PI), ("grad", std::f64::consts::PI / 200.0, 0.9)] {
                let wkt = format!(
                    r#"GEOGCS["WGS84 {unit}",DATUM["WGS_1984",SPHEROID["WGS 84",6378137,298.257223563]],PRIMEM["Greenwich",0],UNIT["{unit}",{radians}]]"#
                );
                let srs = SpatialRef::parse(&wkt).unwrap();
                assert!((srs.longitude_period().unwrap() * degrees - 360.0).abs() < 1e-9);
                let mut source = regional.clone();
                source.set_geo_transform([160. / degrees, 1. / degrees, 0., 2. / degrees, 0., -1. / degrees]);
                source.raster.crs = srs.to_crs_info();
                let out = warp(&[&source], &o).unwrap().raster.data.to_f64_vec();
                assert_ne!(out[41 + 19], -999., "{unit}, {label}");
                assert!((out[41 + 20] - 20.).abs() < 1e-9, "{unit}, {label}: {}", out[41 + 20]);
                assert_eq!(out[41 + 21], -999., "{unit}, {label}");
            }
            // In the chunk-dependent sampling, a chunk's window is bounded by points sampled
            // along its edges, and for this grid in one chunk it leaves out this source's first
            // two columns, so that columns 20 and 21 stay empty, as they did before.
            if grid_invariant {
                let out = warp(&[&eastern], &o).unwrap().raster.data.to_f64_vec();
                assert_eq!(out[41 + 19], -999., "from 180°, {label}");
                assert!((out[41 + 20] - 1.).abs() < 1e-9, "from 180°, {label}: {}", out[41 + 20]);
                assert_ne!(out[41 + 21], -999., "from 180°, {label}");
            }
            let o = WarpOptions {
                dst_srs: Some(SpatialRef::parse("+proj=longlat +datum=WGS84 +lon_0=1 +no_defs").unwrap()),
                dst_transform: Some([-151., 300., 0., 2., 0., -4.]),
                size: Some((1, 1)),
                ..o
            };
            let out = warp(&[&coarse], &o).unwrap().raster.data.to_f64_vec();
            assert!((out[0] - expected).abs() < 1e-9, "{label}: {} vs {expected}", out[0]);
            // A same-CRS affine footprint has no normalized longitude discontinuity,
            // even when both halves span more than 180 degrees.
            let o = WarpOptions {
                dst_srs: Some(SpatialRef::from_epsg(4326).unwrap()),
                dst_transform: Some([-200., 400., 0., 2., 0., -4.]),
                ..o
            };
            let out = warp(&[&coarse], &o).unwrap().raster.data.to_f64_vec();
            assert!((out[0] - expected).abs() < 1e-9, "continuous {label}: {}", out[0]);
        }
    }
    // In the stable sampling, a region holding only the column across 180° reads the source's
    // last column, where the column's footprint lies, and no other.
    let grid = SpatialRef::parse("+proj=longlat +datum=WGS84 +lon_0=180 +no_defs").unwrap();
    let region = RegionWarp::new(
        (20, 4),
        [160., 1., 0., 2., 0., -1.],
        &SpatialRef::from_epsg(4326).unwrap(),
        &grid,
        [-20., 40. / 41., 0., 2., 0., -1.],
        Resampling::Average,
        0.,
        DataType::F64,
        vec![None],
        None,
    )
    .unwrap()
    .with_grid_invariance(true);
    assert_eq!(region.source_window((20, 0, 1, 4)), Some((19, 0, 1, 4)));
}

/// The width of the world in metres, in CRSs where x follows longitude alone, wherever they cut
/// it, and none in others.
#[test]
fn the_width_of_the_world_is_known_of_a_cylindrical_source() {
    let width = |srs: &str| {
        let (src, dst) = (SpatialRef::parse(srs).unwrap(), SpatialRef::from_epsg(4326).unwrap());
        GenImgProj::new(IDENTITY, &src, &dst).unwrap().src_world_width()
    };
    let equator = std::f64::consts::TAU * 6_378_137.0;
    for srs in ["EPSG:3857", "EPSG:3832", "EPSG:32662", "+proj=mill +R=6378137", "+proj=eqc +datum=WGS84 +lon_0=77"] {
        assert!(width(srs).is_some_and(|w| (w - equator).abs() < 1e-3), "{srs}: {:?}", width(srs));
    }
    for srs in ["EPSG:32660", "EPSG:3031", "EPSG:3035", "ESRI:54009", "+proj=sinu +datum=WGS84", "EPSG:4267"] {
        assert_eq!(width(srs), None, "{srs}");
    }
}

/// Web Mercator sources into pixels of 7.3 x 7.3 of theirs across 180°, in a Mercator centred
/// there: every area method and `sum` gives what it does from the same source stored in that
/// CRS, in which 180° is no edge, in both samplings, whole and in chunks. The sources hold the
/// whole world (400 columns), or twice that, or the 50 columns west or east of 180°, or end
/// 10 before it, or hold 20 columns beside 180° under pixels of 73, or 4 inside a pixel of 20.
#[test]
fn an_area_pixel_across_180_takes_the_web_mercator_source_inside_it() {
    let edge = 20_037_508.342789244;
    let cell = edge / 200.0;
    let centred =
        SpatialRef::parse("+proj=merc +a=6378137 +b=6378137 +lat_ts=0 +lon_0=180 +x_0=0 +y_0=0 +k=1 +units=m +nadgrids=@null +no_defs")
            .unwrap();
    let value = |c: usize, r: usize| ((c * 37 + r * 101) % 211) as f64;
    for (first, columns, pixel) in [
        (0, 400, 7.3),
        (0, 800, 7.3),
        (350, 50, 7.3),
        (0, 50, 7.3),
        (340, 50, 7.3),
        (10, 50, 7.3),
        (380, 20, 73.0),
        (0, 20, 73.0),
        (3, 4, 20.0),
        (393, 4, 20.0),
    ] {
        let before = if pixel > 30.0 { 2 } else { 5 };
        let gt = |x: f64| [x, cell, 0.0, 20.0 * cell, 0.0, -cell];
        let source = raster(columns, 40, gt(-edge + first as f64 * cell), 3857, |c, r| value((first + c) % 400, r));
        // In the centred CRS the world's column 200 comes first.
        let mut twin = match columns {
            400.. => raster(400, 40, gt(-edge), 3857, |c, r| value((c + 200) % 400, r)),
            _ => raster(columns, 40, gt((first as f64 - if first >= 200 { 400.0 } else { 0.0 }) * cell), 3857, |c, r| value(first + c, r)),
        };
        twin.raster.crs = centred.to_crs_info();
        for resampling in [
            Resampling::Average,
            Resampling::Rms,
            Resampling::Mode,
            Resampling::Min,
            Resampling::Max,
            Resampling::Med,
            Resampling::Q1,
            Resampling::Q3,
            Resampling::Sum,
        ] {
            for (shift, grid_invariant, memory_limit, error_threshold) in [
                (0.1, true, 1.0, 0.0),
                (0.4, true, 67_108_864.0, 0.125),
                (0.8, true, 1.0, 0.125),
                (0.1, false, 67_108_864.0, 0.0),
                (0.4, false, 1.0, 0.0),
                (0.8, false, 67_108_864.0, 0.125),
            ] {
                let o = WarpOptions {
                    dst_srs: Some(centred.clone()),
                    dst_transform: Some([-(before as f64 + shift) * pixel * cell, pixel * cell, 0.0, 16.0 * cell, 0.0, -7.3 * cell]),
                    size: Some((2 * before + 1, 4)),
                    output_type: Some(DataType::F64),
                    dst_nodata: Nodata::Values(vec![-1.0]),
                    error_threshold,
                    memory_limit,
                    resampling,
                    grid_invariant,
                    ..Default::default()
                };
                let want = warp(&[&twin], &o).unwrap().raster.data.to_f64_vec();
                let got = warp(&[&source], &o).unwrap().raster.data.to_f64_vec();
                for (i, (g, w)) in got.iter().zip(&want).enumerate() {
                    assert!(
                        (g - w).abs() <= 1e-6 * w.abs(),
                        "{resampling:?}, columns {first} + {columns}, {shift}, grid_invariant {grid_invariant}, {memory_limit} bytes, \
                             threshold {error_threshold}: pixel {i} holds {g}, not {w}"
                    );
                }
            }
        }
    }
    // Columns stored past the edge of the world (10 to 19) are left out of the pixel that
    // starts one column east of 180°, small or wide, and taken by the one across it.
    let past = raster(20, 40, [edge - 10.0 * cell, cell, 0.0, 20.0 * cell, 0.0, -cell], 3857, |c, _| c as f64);
    for (pixel, across) in [(2.0, 9.5), (73.0, 5.0)] {
        let o = WarpOptions {
            dst_srs: Some(centred.clone()),
            dst_transform: Some([(1.0 - 2.0 * pixel) * cell, pixel * cell, 0.0, 16.0 * cell, 0.0, -7.3 * cell]),
            size: Some((3, 4)),
            output_type: Some(DataType::F64),
            dst_nodata: Nodata::Values(vec![-1.0]),
            error_threshold: 0.0,
            resampling: Resampling::Average,
            ..Default::default()
        };
        let out = warp(&[&past], &o).unwrap().raster.data.to_f64_vec();
        assert!((out[1] - across).abs() < 1e-6, "{pixel}: {}", out[1]);
        assert_eq!(out[2], -1.0, "{pixel}");
    }
    // Of the 50 columns west of 180°, the pixel across it reads the last three.
    let region = RegionWarp::new(
        (50, 40),
        [edge - 50.0 * cell, cell, 0.0, 20.0 * cell, 0.0, -cell],
        &SpatialRef::from_epsg(3857).unwrap(),
        &centred,
        [-5.4 * 7.3 * cell, 7.3 * cell, 0.0, 16.0 * cell, 0.0, -7.3 * cell],
        Resampling::Average,
        0.0,
        DataType::F64,
        vec![None],
        None,
    )
    .unwrap()
    .with_grid_invariance(true);
    let (x, _, w, _) = region.source_window((5, 0, 1, 4)).unwrap();
    assert_eq!((x, w), (47, 3));
}

/// A UTM grid of 20 m pixels across 180°, whose rows it crosses askew, takes nothing from Web
/// Mercator sources of 20 m pixels that end 5 of them before 180°, on either side, there.
#[test]
fn an_area_pixel_across_180_in_utm_leaves_a_web_mercator_source_beside_it_alone() {
    let edge = 20_037_508.342789244;
    let (w, h) = (40, 60);
    let (utm, degrees, mercator) =
        (SpatialRef::from_epsg(32660).unwrap(), SpatialRef::from_epsg(4326).unwrap(), SpatialRef::from_epsg(3857).unwrap());
    let (x, y) = Transformer::new(&degrees, &utm).unwrap().transform(180.0, -17.0).unwrap();
    let grid = [x - 400.0, 20.0, 0.0, y + 600.0, 0.0, -20.0];
    let back = Transformer::new(&utm, &degrees).unwrap();
    let east = |c: usize, r: usize| back.transform(grid[0] + c as f64 * 20.0, grid[3] - r as f64 * 20.0).unwrap().0 < 0.0;
    let top = Transformer::new(&degrees, &mercator).unwrap().transform(180.0, -17.0).unwrap().1 + 2000.0;
    for left in [edge - 205.0 * 20.0, -edge + 5.0 * 20.0] {
        let ds = raster(200, 200, [left, 20.0, 0.0, top, 0.0, -20.0], 3857, |c, _| c as f64 + 1.0);
        for resampling in [Resampling::Average, Resampling::Max, Resampling::Mode, Resampling::Med, Resampling::Sum] {
            for (grid_invariant, memory_limit, error_threshold) in [(true, 1.0, 0.0), (true, 67_108_864.0, 0.125), (false, 1.0, 0.125)] {
                let o = WarpOptions {
                    dst_srs: Some(utm.clone()),
                    dst_transform: Some(grid),
                    size: Some((w, h)),
                    output_type: Some(DataType::F64),
                    dst_nodata: Nodata::Values(vec![-1.0]),
                    error_threshold,
                    memory_limit,
                    resampling,
                    grid_invariant,
                    ..Default::default()
                };
                let out = warp(&[&ds], &o).unwrap().raster.data.to_f64_vec();
                assert!(out.iter().any(|v| *v != -1.0), "{resampling:?}, from {left}: the source is beside the grid");
                for (i, v) in out.iter().enumerate() {
                    let (c, r) = (i % w, i / w);
                    let sides = [east(c, r), east(c + 1, r), east(c, r + 1), east(c + 1, r + 1)];
                    assert!(
                        *v == -1.0 || sides.iter().all(|s| *s == sides[0]),
                        "{resampling:?}, from {left}, {memory_limit} bytes: pixel {c}, {r} holds {v}"
                    );
                }
            }
        }
    }
}

/// A sum into a longitude and latitude grid centred on 180° (555 x 139 pixels from 20° W to
/// 20° E of it, and from 5° N to 5° S), from a source of ones of 0.05° pixels from 160° E to
/// 180° (#764), in both samplings, whole and in chunks: the column across 180° holds the area,
/// in source pixels, of its part west of 180°, and the columns west of it their whole area.
/// From ones from 180° to 160° W, it holds the area of its part east of 180°, and the columns
/// east of it their whole area.
#[test]
fn a_sum_across_180_adds_the_source_inside_it() {
    let ones = raster(400, 200, [160., 0.05, 0., 5., 0., -0.05], 4326, |_, _| 1.);
    let eastern = raster(400, 200, [-180., 0.05, 0., 5., 0., -0.05], 4326, |_, _| 1.);
    let (width, height) = (40. / 555., 10. / 139.);
    // Column 277 is centred on 180°: each of its halves lies on one of the sources.
    let west = -(-20. + 277. * width);
    let (whole, part) = (width / 0.05 * height / 0.05, west / 0.05 * height / 0.05);
    for (grid_invariant, memory_limit) in [(true, 2e5), (true, 64. * 1024. * 1024.), (false, 2e5), (false, 64. * 1024. * 1024.)] {
        let o = WarpOptions {
            dst_srs: Some(SpatialRef::parse("+proj=longlat +datum=WGS84 +lon_0=180 +no_defs").unwrap()),
            dst_transform: Some([-20., width, 0., 5., 0., -height]),
            size: Some((555, 139)),
            output_type: Some(DataType::F64),
            dst_nodata: Nodata::Values(vec![-999.]),
            memory_limit,
            resampling: Resampling::Sum,
            grid_invariant,
            ..Default::default()
        };
        let out = warp(&[&ones], &o).unwrap().raster.data.to_f64_vec();
        let row = &out[69 * 555..70 * 555];
        let label = format!("grid_invariant {grid_invariant}, {memory_limit} bytes");
        assert!((row[276] - whole).abs() < 1e-9 && (row[277] - part).abs() < 1e-9, "{label}: {:?}, not {whole} and {part}", &row[275..279]);
        assert_eq!(row[278], -999., "{label}");
        let out = warp(&[&eastern], &o).unwrap().raster.data.to_f64_vec();
        let row = &out[69 * 555..70 * 555];
        assert!(
            (row[278] - whole).abs() < 1e-9 && (row[277] - part).abs() < 1e-9,
            "from 180°, {label}: {:?}, not {part} and {whole}",
            &row[276..280]
        );
        assert_eq!(row[276], -999., "from 180°, {label}");
    }
}

/// A `sum` adds the parts of a footprint across 180° a row at a time, its part on the source's
/// first columns, then its part on the last ones, each from the left, so that its pixel is the
/// same, bit for bit, read whole and in strips of two heights, in both samplings: a pixel 4°
/// wide centred on 180° and 100° high, over a source of every longitude in Float64 pixels of
/// 1° x 0.5°, whose sum rounds, so that added in another order, it differs.
#[test]
fn a_sum_across_180_adds_its_parts_row_after_row_whatever_its_strips() {
    let dir = tempfile::tempdir().unwrap();
    let value = |c: usize, r: usize| ((c * 7 + r * 13) % 251) as f64 * 0.1 + 0.37;
    let ds = typed_raster(DataType::F64, 360, 200, [-180., 1., 0., 50., 0., -0.5], 4326, value);
    let path = dir.path().join("world.tif").to_str().unwrap().to_string();
    crate::write_raster_dataset(&ds, &path, &Default::default()).unwrap();
    // The source's columns 0 and 1, west of 178° W, and 358 and 359, east of 178° E.
    let expected = (0..200).flat_map(|r| [0, 1, 358, 359].map(|c| value(c, r))).fold(0.0, |sum, v| sum + v);
    for grid_invariant in [true, false] {
        let warped = |memory_limit| {
            let o = WarpOptions {
                dst_srs: Some(SpatialRef::parse("+proj=longlat +datum=WGS84 +lon_0=180 +no_defs").unwrap()),
                dst_transform: Some([-2., 4., 0., 50., 0., -100.]),
                size: Some((1, 1)),
                output_type: Some(DataType::F64),
                resampling: Resampling::Sum,
                memory_limit,
                grid_invariant,
                ..Default::default()
            };
            let mut lazy = crate::open_raster_lazy(&path).unwrap();
            let mut counted = Counted { raster: &mut lazy, reads: Vec::new() };
            let out = warp_sources(&mut [&mut counted], &o).unwrap();
            (out.raster.data.to_f64_vec()[0], counted.reads.len())
        };
        let (whole, reads) = warped(64. * 1024. * 1024.);
        assert_eq!(reads, 1, "grid_invariant {grid_invariant}: the whole window at once");
        assert!((whole - expected).abs() < 1e-9 * expected, "grid_invariant {grid_invariant}: {whole}, not {expected}");
        for memory_limit in [100_000., 20_000.] {
            let (strips, reads) = warped(memory_limit);
            let label = format!("grid_invariant {grid_invariant}, {memory_limit} bytes");
            assert!(reads > 1, "{label}: {reads} reads");
            assert_eq!(strips.to_bits(), whole.to_bits(), "{label}: {strips}, not {whole}");
        }
    }
}

/// A wider-than-turn source supplies both parts once, in memory and from bounded strips.
/// The expected areas are analytic; GDAL 3.12.1 is the comparison reference.
#[test]
fn wider_source_placements_cover_the_missing_area_without_duplicates() {
    let dir = tempfile::tempdir().unwrap();
    let value = |c: usize, r: usize| {
        let edge = match c {
            0 => 2.0,
            1 => 4.0,
            359 => 8.0,
            360 => 1000.0,
            _ => 1.0,
        };
        edge + r as f64 * 0.01
    };
    let source = typed_raster(DataType::F64, 361, 200, [-180.5, 1., 0., 10., 0., -0.05], 4326, value);
    let path = dir.path().join("wide.tif").to_str().unwrap().to_string();
    crate::write_raster_dataset(&source, &path, &Default::default()).unwrap();
    let expected = (0..200).fold(0.0, |s, r| s + value(0, r) + value(1, r) + 0.5 * value(359, r));
    for grid_invariant in [true, false] {
        let options = WarpOptions {
            dst_srs: Some(SpatialRef::parse("+proj=longlat +datum=WGS84 +lon_0=180").unwrap()),
            dst_transform: Some([-1., 2.5, 0., 10., 0., -10.]),
            size: Some((1, 1)),
            output_type: Some(DataType::F64),
            resampling: Resampling::Sum,
            grid_invariant,
            ..Default::default()
        };
        let whole = warp(&[&source], &options).unwrap().raster.data.to_f64_vec()[0];
        assert!((whole - expected).abs() < 1e-9, "{grid_invariant}: {whole} != {expected}");
        for memory_limit in [64e6, 100_000., 20_000.] {
            let mut lazy = crate::open_raster_lazy(&path).unwrap();
            let mut counted = Counted { raster: &mut lazy, reads: Vec::new() };
            let out = warp_sources(&mut [&mut counted], &WarpOptions { memory_limit, ..options.clone() }).unwrap();
            let got = out.raster.data.to_f64_vec()[0];
            assert_eq!(got.to_bits(), whole.to_bits(), "{grid_invariant}, {memory_limit}: {got} != {whole}");
            if memory_limit < 1e6 {
                assert!(counted.reads.len() > 1, "must exercise strips");
            }
        }
    }
}

/// A three-turn file retains bounded strip reads under a 256 KiB planning budget.
#[test]
fn multi_turn_sum_planning_keeps_bounded_strips() {
    let dir = tempfile::tempdir().unwrap();
    let source = typed_raster(DataType::U16, 10_801, 512, [-180.05, 0.1, 0., 25.6, 0., -0.1], 4326, |col, row| {
        if (3599..=3601).contains(&col) { 1.0 } else { (1 + (col * 37 + row * 19) % 60000) as f64 }
    });
    let path = dir.path().join("three-turns.tif").to_str().unwrap().to_string();
    crate::write_raster_dataset(&source, &path, &Default::default()).unwrap();
    for grid_invariant in [true, false] {
        for memory_limit in [64e6, 262_144.] {
            let options = WarpOptions {
                dst_srs: Some(SpatialRef::parse("+proj=longlat +datum=WGS84 +lon_0=180").unwrap()),
                dst_transform: Some([-0.1, 0.2, 0., 5., 0., -10.]),
                size: Some((1, 1)),
                output_type: Some(DataType::F64),
                resampling: Resampling::Sum,
                grid_invariant,
                memory_limit,
                ..Default::default()
            };
            let start = std::time::Instant::now();
            let mut reader = crate::open_raster_lazy(&path).unwrap();
            let mut counted = Counted { raster: &mut reader, reads: Vec::new() };
            let result = warp_sources(&mut [&mut counted], &options).unwrap();
            let value = result.raster.data.to_f64_vec()[0];
            assert!((value - 200.0).abs() < 1e-8, "{grid_invariant}: {value}");
            let bytes: usize = counted.reads.iter().map(|(_, pixels)| pixels * 2).sum();
            assert!(bytes < 10_801 * 512, "read less than half of the source's UInt16 pixel bytes");
            if memory_limit < 1e6 {
                assert!(counted.reads.len() > 1, "must read in strips");
            } else {
                assert_eq!(counted.reads.len(), 1);
            }
            eprintln!(
                "multi-turn reads: invariant={grid_invariant}, budget={memory_limit}, reads={}, decoded_bytes={bytes}, elapsed={:?}",
                counted.reads.len(),
                start.elapsed()
            );
        }
    }
}

/// Vertical placement clips retain the exact area of tilted quadrilaterals in every row.
#[test]
fn clipped_sum_footprints_keep_fractional_column_areas() {
    let q = [(0.1, 0.2), (3.8, 0.6), (3.3, 4.7), (0.6, 4.1)];
    for clip in [(0.0, 2.25), (1.75, 4.0)] {
        let footprint = SumFootprint::new_clipped(q, 4, 5, clip, AREA_TOLERANCE).unwrap();
        let mut areas = Vec::new();
        footprint.shares(footprint.rows, &mut areas);
        // Independently clip the polygon at each vertical boundary, then use the
        // pixel-clipping oracle shared by the other exact-area tests.
        let mut polygon = q.to_vec();
        for (boundary, sign) in [(clip.0, 1.0), (clip.1, -1.0)] {
            let mut clipped = Vec::new();
            for i in 0..polygon.len() {
                let (a, b) = (polygon[i], polygon[(i + 1) % polygon.len()]);
                let (da, db) = ((a.0 - boundary) * sign, (b.0 - boundary) * sign);
                if da >= 0.0 {
                    clipped.push(a);
                }
                if (da >= 0.0) != (db >= 0.0) {
                    let t = da / (da - db);
                    clipped.push((boundary, a.1 + t * (b.1 - a.1)));
                }
            }
            polygon = clipped;
        }
        let nx = footprint.cols.1 - footprint.cols.0;
        for row in footprint.rows.0..footprint.rows.1 {
            let mut strip = Vec::new();
            footprint.shares((row, row + 1), &mut strip);
            assert_eq!(strip, areas[(row - footprint.rows.0) * nx..(row + 1 - footprint.rows.0) * nx]);
            for (i, col) in (footprint.cols.0..footprint.cols.1).enumerate() {
                assert!((strip[i] - clipped_area(&polygon, col as f64, row as f64)).abs() < 1e-12);
            }
        }
    }
}

/// Full-turn longitude seams are interior; regional right edges remain excluded.
#[test]
fn global_point_seams_wrap_but_regional_right_edges_do_not() {
    let world = raster(360, 180, [-180., 1., 0., 90., 0., -1.], 4326, |_, _| 1.);
    let east = raster(180, 180, [0., 1., 0., 90., 0., -1.], 4326, |_, _| 1.);
    for (grid_invariant, memory_limit) in [(true, 2048.), (true, 64e6), (false, 2048.), (false, 64e6)] {
        for resampling in [Resampling::Nearest, Resampling::Bilinear, Resampling::Cubic] {
            for (crs, transform) in [
                ("+proj=longlat +datum=WGS84 +lon_0=180", [-10.5, 1., 0., 60., 0., -1.]),
                ("EPSG:3995", [-262_500., 25_000., 0., 1_250_000., 0., -25_000.]),
            ] {
                let options = WarpOptions {
                    dst_srs: Some(SpatialRef::parse(crs).unwrap()),
                    dst_transform: Some(transform),
                    size: Some((21, 2)),
                    output_type: Some(DataType::F64),
                    dst_nodata: Nodata::Values(vec![-999.]),
                    resampling,
                    grid_invariant,
                    memory_limit,
                    ..Default::default()
                };
                let out = warp(&[&world], &options).unwrap().raster.data.to_f64_vec();
                assert!(out.iter().all(|value| (*value - 1.).abs() < 1e-10), "{crs}, {resampling:?}, invariant={grid_invariant}: {out:?}");
                let regional = warp(&[&east], &options).unwrap().raster.data.to_f64_vec();
                assert_eq!(regional[10], -999., "regional edge: {crs}, {resampling:?}, invariant={grid_invariant}");
            }
        }
    }
}

/// Without `periodic_longitude`, a full-turn source's stored edge is an edge: interpolation
/// does not blend the two edge columns of a field that is not continuous there.
#[test]
fn finite_longitude_edges_keep_interpolation_inside_the_stored_columns() {
    // Each pixel holds its centre longitude: -179.5 and 179.5 meet at the stored edge.
    let world = raster(360, 180, [-180., 1., 0., 90., 0., -1.], 4326, |x, _| x as f64 - 179.5);
    let turn = |d: f64| ((d + 180.).rem_euclid(360.) - 180.).abs();
    for (grid_invariant, memory_limit) in [(true, 2048.), (true, 64e6), (false, 2048.), (false, 64e6)] {
        for (crs, transform) in [
            ("+proj=longlat +datum=WGS84 +lon_0=180", [-10.5, 1., 0., 60., 0., -1.]),
            ("EPSG:3995", [-262_500., 25_000., 0., 1_250_000., 0., -25_000.]),
        ] {
            let run = |resampling, periodic_longitude| {
                let options = WarpOptions {
                    dst_srs: Some(SpatialRef::parse(crs).unwrap()),
                    dst_transform: Some(transform),
                    size: Some((21, 2)),
                    output_type: Some(DataType::F64),
                    dst_nodata: Nodata::Values(vec![-999.]),
                    resampling,
                    grid_invariant,
                    periodic_longitude,
                    memory_limit,
                    ..Default::default()
                };
                warp(&[&world], &options).unwrap().raster.data.to_f64_vec()
            };
            let nearest = run(Resampling::Nearest, false);
            assert_eq!(nearest, run(Resampling::Nearest, true), "{crs}: nearest reads the same pixels either way");
            assert!(nearest.iter().all(|v| *v != -999.), "{crs}: {nearest:?}");
            for resampling in [Resampling::Bilinear, Resampling::Cubic] {
                let label = format!("{crs}, {resampling:?}, invariant={grid_invariant}");
                let worst = |values: &[f64]| values.iter().zip(&nearest).map(|(v, n)| turn(v - n)).fold(0., f64::max);
                let finite = run(resampling, false);
                assert!(finite.iter().all(|v| *v != -999.), "{label}: {finite:?}");
                // Each value stays on its own side of the edge. GDAL's chunk-dependent grid
                // filters a window across the edge over more columns, on that side only.
                assert!(finite.iter().zip(&nearest).all(|(v, n)| v.signum() == n.signum() && v.abs() > 160.), "{label}: {finite:?}");
                if grid_invariant {
                    assert!(worst(&finite) <= 1., "{label}: {finite:?} against {nearest:?}");
                }
                assert!(worst(&run(resampling, true)) > 90., "{label}: the periodic default blends the edge columns");
            }
        }
    }
}

/// A footprint across the stored edge covers both edge columns: area methods and `sum`
/// count both whatever `periodic_longitude` is, so that `sum` loses nothing.
#[test]
fn area_methods_count_both_stored_edges_with_finite_longitude_edges() {
    // Columns 359 and 0 hold 2 and 4; the others 1.
    let world = raster(360, 180, [0., 1., 0., 90., 0., -1.], 4326, |x, _| match x {
        359 => 2.,
        0 => 4.,
        _ => 1.,
    });
    // One output pixel from 0.25 W to 0.75 E: a quarter of column 359 and three of column 0.
    let run = |resampling, periodic_longitude| {
        let options = WarpOptions {
            dst_srs: Some(SpatialRef::parse("+proj=longlat +datum=WGS84 +lon_0=180").unwrap()),
            dst_transform: Some([179.75, 1., 0., 60., 0., -1.]),
            size: Some((1, 1)),
            output_type: Some(DataType::F64),
            resampling,
            periodic_longitude,
            ..Default::default()
        };
        warp(&[&world], &options).unwrap().raster.data.to_f64_vec()[0]
    };
    for (resampling, expected) in [(Resampling::Average, 3.5), (Resampling::Sum, 3.5), (Resampling::Max, 4.), (Resampling::Min, 2.)] {
        for periodic_longitude in [true, false] {
            let value = run(resampling, periodic_longitude);
            assert!((value - expected).abs() < 1e-9, "{resampling:?}, periodic {periodic_longitude}: {value}");
        }
    }
}

#[test]
fn global_longitude_storage_fills_the_same_grid_and_area_footprints() {
    let sources: Vec<_> = [0., -180.]
        .into_iter()
        .map(|west| {
            raster(360, 20, [west, 1., 0., 10., 0., -1.], 4326, |column, _| match (west as i32 + column as i32).rem_euclid(360) {
                359 => 2.,
                0 => 4.,
                _ => 1.,
            })
        })
        .collect();
    for (grid_invariant, memory_limit) in [(true, 2048.), (true, 64e6), (false, 2048.), (false, 64e6)] {
        for resampling in [Resampling::Bilinear, Resampling::Cubic, Resampling::CubicSpline, Resampling::Lanczos] {
            for centre in [-0.2, 0., 0.2] {
                let options = WarpOptions {
                    dst_srs: Some(SpatialRef::from_epsg(4326).unwrap()),
                    dst_transform: Some([centre - 0.05, 0.1, 0., 1., 0., -1.]),
                    size: Some((1, 1)),
                    output_type: Some(DataType::F64),
                    dst_nodata: Nodata::Values(vec![-999.]),
                    resampling,
                    grid_invariant,
                    memory_limit,
                    ..Default::default()
                };
                let expected = warp(&[&sources[1]], &options).unwrap().raster.data.to_f64_vec()[0];
                let actual = warp(&[&sources[0]], &options).unwrap().raster.data.to_f64_vec()[0];
                assert!(
                    (actual - expected).abs() < 1e-9,
                    "{resampling:?}, centre={centre}, invariant={grid_invariant}: {actual}, expected {expected}"
                );
            }
        }
        for resampling in [Resampling::Nearest, Resampling::Bilinear, Resampling::Average, Resampling::Sum] {
            let options = WarpOptions {
                dst_srs: Some(SpatialRef::from_epsg(4326).unwrap()),
                dst_transform: Some([-180., 1., 0., 10., 0., -1.]),
                size: Some((360, 20)),
                output_type: Some(DataType::F64),
                dst_nodata: Nodata::Values(vec![-999.]),
                resampling,
                grid_invariant,
                memory_limit,
                ..Default::default()
            };
            let expected = warp(&[&sources[1]], &options).unwrap().raster.data.to_f64_vec();
            let actual = warp(&[&sources[0]], &options).unwrap().raster.data.to_f64_vec();
            assert_eq!(actual, expected, "{resampling:?}, invariant={grid_invariant}");
            assert!((actual.iter().sum::<f64>() - 7280.).abs() < 1e-8);
        }
        for (resampling, expected) in [(Resampling::Sum, 1.8), (Resampling::Average, 3.6)] {
            let options = WarpOptions {
                dst_srs: Some(SpatialRef::from_epsg(4326).unwrap()),
                dst_transform: Some([-0.1, 0.5, 0., 1., 0., -1.]),
                size: Some((1, 1)),
                output_type: Some(DataType::F64),
                dst_nodata: Nodata::Values(vec![-999.]),
                resampling,
                grid_invariant,
                memory_limit,
                ..Default::default()
            };
            let actual = warp(&[&sources[0]], &options).unwrap().raster.data.to_f64_vec()[0];
            assert!((actual - expected).abs() < 1e-10, "{resampling:?}, invariant={grid_invariant}: {actual}");
        }
    }
}

#[test]
fn global_period_uses_angular_units_and_reversed_columns() {
    for (epsg, width, west, stride, destination, offset) in [(4326, 360, 180., -1., -180., 0), (4807, 400, 0., 1., -200., 200)] {
        let source = raster(width, 2, [west, stride, 0., 1., 0., -1.], epsg, |column, _| {
            if stride < 0. { width as f64 - column as f64 - 0.5 } else { column as f64 + 0.5 }
        });
        for grid_invariant in [true, false] {
            let options = WarpOptions {
                dst_srs: Some(SpatialRef::from_epsg(epsg).unwrap()),
                dst_transform: Some([destination, 1., 0., 1., 0., -1.]),
                size: Some((width, 2)),
                resampling: Resampling::Nearest,
                grid_invariant,
                ..Default::default()
            };
            let actual = warp(&[&source], &options).unwrap().raster.data.to_f64_vec();
            let expected: Vec<_> = (0..width * 2).map(|index| ((index + offset) % width) as f64 + 0.5).collect();
            assert_eq!(actual, expected, "EPSG:{epsg}, invariant={grid_invariant}");
        }
    }
}

/// A 64 x 64 window of UPS North (EPSG:5041), of pixels of 128,443.43 m from 8,220 km to
/// 16,441 km above the pole, 45° of longitude wide west or east of the 180° meridian, which runs
/// up from the pole along x = 2,000,000 m, and `gap` metres from it (across it when negative),
/// warped from `source` in the chunk-dependent sampling with the 3.12 kernel scales and exact
/// transformations. The west window's points sampled on the meridian resolve to 180° E.
fn ups_north_window(source: &RasterDataset, west: bool, gap: f64, resampling: Resampling, periodic_longitude: bool) -> Vec<f64> {
    let s = 8_220_379.675126;
    let options = WarpOptions {
        dst_srs: Some(SpatialRef::from_epsg(5041).unwrap()),
        dst_transform: Some([if west { 2e6 - gap - s } else { 2e6 + gap }, s / 64., 0., 2e6 + 2. * s, 0., -s / 64.]),
        size: Some((64, 64)),
        output_type: Some(DataType::F64),
        dst_nodata: Nodata::Values(vec![-999.]),
        resampling,
        grid_invariant: false,
        kernel_version: KernelVersion::Gdal312,
        periodic_longitude,
        error_threshold: 0.,
        ..Default::default()
    };
    warp(&[source], &options).unwrap().raster.data.to_f64_vec()
}

/// Bilinear and cubic warps of a world source of 1° pixels symmetric about the 180° meridian,
/// stored from 180° W or from 0°, and of a regional one from 120° E to 120° W, into the windows
/// of [`ups_north_window`] on either side of that meridian. The west window's samples on the
/// meridian cross the source's longitude cut. Windows touching the meridian, and windows
/// reaching 1 km across it, give mirrored values. A column of ones at 179.5° W, of the world
/// source or of the regional one, reaches the same three columns of the west window reaching
/// 1 km across the meridian as of the window 1 m short of it, whose samples do not cross the
/// cut, with a largest weight within 0.01.
#[test]
fn chunk_dependent_windows_mirrored_across_the_180th_meridian_get_mirrored_kernels() {
    // Stored from 180° W, column `c` of the world source mirrors column 359 - c; column `c` of
    // the regional one mirrors column 119 - c.
    for (origin, width) in [(-180., 360), (0., 360), (120., 120)] {
        let shift = if origin == 0. { 180 } else { 0 };
        let source = raster(width, 180, [origin, 1., 0., 90., 0., -1.], 4326, |c, r| {
            let c = (c + shift) % width;
            ((c.min(width - 1 - c) * 7 + r * 13) % 17) as f64
        });
        for resampling in [Resampling::Bilinear, Resampling::Cubic] {
            for gap in [0., -1000.] {
                let (w, e) =
                    (ups_north_window(&source, true, gap, resampling, true), ups_north_window(&source, false, gap, resampling, true));
                for (row, (w, e)) in w.chunks(64).zip(e.chunks(64)).enumerate() {
                    for (column, (a, b)) in w.iter().rev().zip(e).enumerate() {
                        assert!(
                            *b != -999. && (a - b).abs() < 1e-9,
                            "stored from {origin}°, {resampling:?}, {gap} m: row {row}, column {column}: {a} mirrored, {b}"
                        );
                    }
                }
            }
        }
    }
    for (origin, width, column) in [(-180., 360, 0), (120., 120, 60)] {
        let impulse = raster(width, 180, [origin, 1., 0., 90., 0., -1.], 4326, |c, _| if c == column { 1. } else { 0. });
        let row = |gap: f64| ups_north_window(&impulse, true, gap, Resampling::Bilinear, true)[32 * 64..33 * 64].to_vec();
        let (across, short) = (row(-1000.), row(1.));
        assert!(across.iter().chain(&short).all(|v| *v >= 0.), "stored from {origin}°: across: {across:?}, short of it: {short:?}");
        let reached = |row: &[f64]| (0..64).filter(|&i| row[i] > 0.).collect::<Vec<_>>();
        let largest = |row: &[f64]| row.iter().fold(0_f64, |a, b| a.max(*b));
        assert_eq!(reached(&short).len(), 3, "stored from {origin}°: short of it: {short:?}");
        assert_eq!(reached(&across), reached(&short), "stored from {origin}°: across: {across:?}, short of it: {short:?}");
        assert!((largest(&across) - largest(&short)).abs() < 0.01, "stored from {origin}°: across: {across:?}, short of it: {short:?}");
    }
}

/// Without `periodic_longitude`, a source covering one turn has the stored edges of a regional
/// source, which interpolation does not cross: the samples of the west window of
/// [`ups_north_window`] touching the 180° meridian, or reaching 1 km across it, reach both
/// stored edges, and its kernel scale keeps the columns between them. A column of ones at
/// 179.5° W then reaches more columns of that window than of the window 1 m short of the
/// meridian, whose samples do not cross the cut.
#[test]
fn chunk_dependent_windows_across_the_180th_meridian_keep_the_stored_span_without_periodic_longitude() {
    let impulse = raster(360, 180, [-180., 1., 0., 90., 0., -1.], 4326, |c, _| if c == 0 { 1. } else { 0. });
    let reached =
        |gap: f64| ups_north_window(&impulse, true, gap, Resampling::Bilinear, false)[32 * 64..33 * 64].iter().filter(|v| **v > 0.).count();
    let short = reached(1.);
    assert_eq!(short, 3, "1 m short of the meridian");
    for gap in [0., -1000.] {
        assert!(reached(gap) > short, "{gap} m from the meridian: {} columns, {short} 1 m short of it", reached(gap));
    }
}

/// The source columns behind the 3.12 kernel scale (`raw_w`) of the west window of
/// [`ups_north_window`] from regional sources of 1° pixels. Touching the 180° meridian, or
/// reaching 1 mm or 1 km across it, the window takes the arc its samples span across the
/// meridian, placed in the stored columns a turn away, rounded and cut at the stored edges as
/// the window 1 m short of the meridian has its samples' columns. From 120° E to 160° W, the
/// east edge leaves 20 of the arc's 45 columns (21 from 1 km across the meridian, whose samples
/// reach into the column west of 180°): both scales upsample, so values do not show the cut.
/// From 160° W to 180° E, with a gap from 180° to 160° W, the arc keeps its 45 columns, until
/// from 1 km across the meridian it reaches both stored edges and keeps the 340 columns between
/// them.
#[test]
fn a_regional_chunk_across_the_180th_meridian_places_its_arc_in_the_stored_columns() {
    let s = 8_220_379.675126;
    let raw_w = |west: f64, width: usize, gap: f64| {
        RegionWarp::new(
            (width, 180),
            [west, 1., 0., 90., 0., -1.],
            &SpatialRef::from_epsg(4326).unwrap(),
            &SpatialRef::from_epsg(5041).unwrap(),
            [2e6 - gap - s, s / 64., 0., 2e6 + 2. * s, 0., -s / 64.],
            Resampling::Bilinear,
            0.,
            DataType::F64,
            vec![None],
            None,
        )
        .unwrap()
        .with_grid_invariance(false)
        .context()
        .source_window(0, 0, 64, 64)
        .unwrap()
        .5
    };
    let [short, touching, hair, across] = [1., 0., -0.001, -1000.].map(|gap| raw_w(120., 80, gap));
    assert_eq!((short, touching, hair, across), (20., 20., 20., 21.), "from 120° E to 160° W");
    let [short, touching, across] = [1., 0., -1000.].map(|gap| raw_w(-160., 340, gap));
    assert!((short - 45.).abs() < 1e-3 && touching == 45. && across == 340., "from 160° W to 180° E: {short}, {touching}, {across}");
}

/// GDAL 3.12's window-ratio kernel spans the stored columns when a single destination pixel
/// covers a full turn. Sampling its two endpoints must give the same scale as dense sampling.
#[test]
fn a_whole_turn_pixel_keeps_its_kernel_span_with_endpoint_sampling() {
    let srs = SpatialRef::from_epsg(4326).unwrap();
    for (west, width, step) in
        [(120., 120, 1.), (100., 100, 1.), (-180., 360, 1.), (100.1, 1000, 0.1), (-179.9, 3600, 0.1), (-1.0000002e-7, 1000, 1e-7)]
    {
        let rw = RegionWarp::new(
            (width, 100),
            [west, step, 0., 5., 0., -0.1],
            &srs,
            &srs,
            [0., 360., 0., 5., 0., -5.],
            Resampling::Bilinear,
            0.,
            DataType::F64,
            vec![None],
            None,
        )
        .unwrap()
        .with_grid_invariance(false)
        .with_kernel_version(KernelVersion::Gdal312);
        for all in [false, true] {
            let mut ctx = rw.context();
            ctx.sample_all = all;
            // At least five perimeter samples are required before a window is planned.
            let (sx, sy, sw, sh, _, raw_w, raw_h) = ctx.source_window(0, 0, 1, 2).unwrap();
            assert!((raw_w - width as f64).abs() < 1e-9, "source {west} + {width}, all {all}: {raw_w}");
            let scales = ctx.scales(&Chunk { dx: 0, dy: 0, dw: 1, dh: 2, sx, sy, sw, sh, raw_w, raw_h, frame: None });
            assert!((scales.0 - 1. / width as f64).abs() < 1e-14, "source {west} + {width}, all {all}: {scales:?}");
        }
    }
}

/// A regional source's east-side gap produces an empty window. Both sampling policies
/// skip a destination wholly outside the source before planning its kernel scale.
#[test]
fn a_window_beyond_the_regional_east_edge_is_empty() {
    let srs = SpatialRef::from_epsg(4326).unwrap();
    let rw = RegionWarp::new(
        (120, 10),
        [120., 1., 0., 5., 0., -1.],
        &srs,
        &srs,
        [250., 10., 0., 5., 0., -5.],
        Resampling::Bilinear,
        0.,
        DataType::F64,
        vec![None],
        None,
    )
    .unwrap()
    .with_grid_invariance(false);
    for all in [false, true] {
        let mut ctx = rw.context();
        ctx.sample_all = all;
        let (_, _, width, height, ..) = ctx.source_window(0, 0, 1, 2).unwrap();
        assert_eq!((width, height), (0, 0), "all {all}");
    }
}

/// Full-turn area footprints take both stored edges, including a cut at zero longitude.
/// Regional and wider-than-one-turn sources retain their existing placement rules.
#[test]
fn a_pixel_across_180_takes_a_source_of_every_longitude_on_both_sides() {
    let world = raster(360, 10, [-180., 1., 0., 5., 0., -1.], 4326, |c, _| match c {
        359 => 2.,
        0 => 4.,
        _ => 1.,
    });
    let side = 20. / 81.;
    let methods = [
        (Resampling::Sum, (2. + 4.) * side * 0.5),
        (Resampling::Average, 3.),
        (Resampling::Rms, 10_f64.sqrt()),
        (Resampling::Min, 2.),
        (Resampling::Max, 4.),
        (Resampling::Mode, f64::NAN),
        (Resampling::Med, f64::NAN),
        (Resampling::Q1, f64::NAN),
        (Resampling::Q3, f64::NAN),
    ];
    for (resampling, expected) in methods {
        for (grid_invariant, memory_limit) in [(true, 2048.), (true, 64. * 1024. * 1024.), (false, 2048.), (false, 64. * 1024. * 1024.)] {
            let o = WarpOptions {
                dst_srs: Some(SpatialRef::parse("+proj=longlat +datum=WGS84 +lon_0=180 +no_defs").unwrap()),
                dst_transform: Some([-20., 40. / 81., 0., 5., 0., -0.5]),
                size: Some((81, 20)),
                output_type: Some(DataType::F64),
                dst_nodata: Nodata::Values(vec![-999.]),
                memory_limit,
                resampling,
                grid_invariant,
                ..Default::default()
            };
            let out = warp(&[&world], &o).unwrap().raster.data.to_f64_vec();
            let label = format!("{resampling:?}, grid_invariant {grid_invariant}, {memory_limit} bytes");
            let v = out[5 * 81 + 40];
            if expected.is_nan() {
                assert!(v == 2. || v == 4., "{label}: {v}");
            } else {
                assert!((v - expected).abs() < 1e-9, "{label}: {v}, not {expected}");
            }
        }
    }
    // Pixels 179° and 181° wide centred on 180°, from a source holding the absolute value of
    // the longitude of its pixels' centres: the average of |longitude| from 90.5° to 180°, and
    // from 0° to 89.5°.
    let lon = raster(360, 10, [-180., 1., 0., 5., 0., -1.], 4326, |c, _| (c as f64 - 179.5).abs());
    for grid_invariant in [true, false] {
        for (wide, mean) in [(179., (90.5 + 180.) / 2.), (181., 89.5 / 2.)] {
            let o = WarpOptions {
                dst_srs: Some(SpatialRef::parse("+proj=longlat +datum=WGS84 +lon_0=180 +no_defs").unwrap()),
                dst_transform: Some([-wide / 2., wide, 0., 5., 0., -10.]),
                size: Some((1, 1)),
                output_type: Some(DataType::F64),
                dst_nodata: Nodata::Values(vec![-999.]),
                resampling: Resampling::Average,
                grid_invariant,
                ..Default::default()
            };
            let v = warp(&[&lon], &o).unwrap().raster.data.to_f64_vec()[0];
            assert!((v - mean).abs() < 0.01, "{wide}° wide, grid_invariant {grid_invariant}: {v}, not {mean}");
        }
    }
    let east = raster(360, 10, [0., 1., 0., 5., 0., -1.], 4326, |c, _| match c {
        359 => 2.,
        0 => 4.,
        _ => 1.,
    });
    for (resampling, expected) in [(Resampling::Sum, (2. + 4.) * side * 0.5), (Resampling::Average, 3.)] {
        for grid_invariant in [true, false] {
            // Column 40 of 81 columns of 40/81° from 20° W, in a grid centred on 90° E, is
            // centred on 0°.
            let o = WarpOptions {
                dst_srs: Some(SpatialRef::parse("+proj=longlat +datum=WGS84 +lon_0=90 +no_defs").unwrap()),
                dst_transform: Some([-110., 40. / 81., 0., 5., 0., -0.5]),
                size: Some((81, 20)),
                output_type: Some(DataType::F64),
                dst_nodata: Nodata::Values(vec![-999.]),
                resampling,
                grid_invariant,
                ..Default::default()
            };
            let v = warp(&[&east], &o).unwrap().raster.data.to_f64_vec()[5 * 81 + 40];
            assert!((v - expected).abs() < 1e-9, "from 0°, {resampling:?}, grid_invariant {grid_invariant}: {v}, not {expected}");
        }
    }
    // A source of 361 columns from 180.5° W holds the longitudes beside 180° twice, in its
    // first and last columns: the column across 180° adds its area of ones once.
    let wider = raster(361, 10, [-180.5, 1., 0., 5., 0., -1.], 4326, |_, _| 1.);
    for grid_invariant in [true, false] {
        let o = WarpOptions {
            dst_srs: Some(SpatialRef::parse("+proj=longlat +datum=WGS84 +lon_0=180 +no_defs").unwrap()),
            dst_transform: Some([-20., 40. / 81., 0., 5., 0., -0.5]),
            size: Some((81, 20)),
            output_type: Some(DataType::F64),
            dst_nodata: Nodata::Values(vec![-999.]),
            resampling: Resampling::Sum,
            grid_invariant,
            ..Default::default()
        };
        let v = warp(&[&wider], &o).unwrap().raster.data.to_f64_vec()[5 * 81 + 40];
        assert!((v - 2. * side * 0.5).abs() < 1e-9, "361 columns, grid_invariant {grid_invariant}: {v}, not {}", 2. * side * 0.5);
    }
    // From one of 361 columns from 179° W, a pixel from 179.95° E to 179.55° W, whose centre
    // lies at 179.8° W, is made continuous west of the source's first column: a turn east, on
    // the source's last columns, it takes 0.5 of a column of ones by 10 rows.
    let wider = raster(361, 10, [-179., 1., 0., 5., 0., -1.], 4326, |_, _| 1.);
    for (resampling, expected) in [(Resampling::Sum, 5.), (Resampling::Average, 1.)] {
        for grid_invariant in [true, false] {
            let o = WarpOptions {
                dst_srs: Some(SpatialRef::parse("+proj=longlat +datum=WGS84 +lon_0=180 +no_defs").unwrap()),
                dst_transform: Some([-0.05, 0.5, 0., 5., 0., -10.]),
                size: Some((1, 1)),
                output_type: Some(DataType::F64),
                dst_nodata: Nodata::Values(vec![-999.]),
                resampling,
                grid_invariant,
                ..Default::default()
            };
            let v = warp(&[&wider], &o).unwrap().raster.data.to_f64_vec()[0];
            let label = format!("361 columns from 179° W, {resampling:?}, grid_invariant {grid_invariant}");
            assert!((v - expected).abs() < 1e-9, "{label}: {v}, not {expected}");
        }
    }
    // From one of 361 columns from 180.5° W, which holds the longitudes from 179.5° E to
    // 179.5° W twice, a pixel 1.4° wide from 179.5° E, or one to 179.5° W, lies on the source
    // whole at one move and 1.0° of it at the other: it adds 1.4 columns of ones by 10 rows.
    let wider = raster(361, 10, [-180.5, 1., 0., 5., 0., -1.], 4326, |_, _| 1.);
    for west in [-0.5, -0.9] {
        for grid_invariant in [true, false] {
            let o = WarpOptions {
                dst_srs: Some(SpatialRef::parse("+proj=longlat +datum=WGS84 +lon_0=180 +no_defs").unwrap()),
                dst_transform: Some([west, 1.4, 0., 5., 0., -10.]),
                size: Some((1, 1)),
                output_type: Some(DataType::F64),
                dst_nodata: Nodata::Values(vec![-999.]),
                resampling: Resampling::Sum,
                grid_invariant,
                ..Default::default()
            };
            let v = warp(&[&wider], &o).unwrap().raster.data.to_f64_vec()[0];
            let label = format!("361 columns from 180.5° W, a pixel from {west}° of 180°, grid_invariant {grid_invariant}");
            assert!((v - 14.).abs() < 1e-9, "{label}: {v}, not 14");
        }
    }
}

/// The column across 180° of a longitude and latitude grid centred on 180° (81 columns of
/// 0.5°, 5 rows of 2° from 5° N), over a source of every longitude in 1° pixels holding 2 in its
/// last column, west of 180°, 4 in its first, east of it, and 1 elsewhere, covering 0.1° of the
/// one and 0.4° of the other, then 0.4° and 0.1°, in both samplings, whole and in chunks:
/// `average`, `rms` and `mode` weigh each side by the width the pixel covers of it, and `sum`
/// adds the area it covers of each. `min`, `max`, `med`, `q1` and `q3`, which take the values
/// of the source pixels whatever their weights (the quantiles by count), give the same for both.
#[test]
fn a_pixel_across_180_weighs_each_side_by_the_width_it_covers() {
    let world = raster(360, 10, [-180., 1., 0., 5., 0., -1.], 4326, |c, _| match c {
        359 => 2.,
        0 => 4.,
        _ => 1.,
    });
    for (west, east) in [(0.1_f64, 0.4_f64), (0.4, 0.1)] {
        let methods = [
            (Resampling::Average, (2. * west + 4. * east) / (west + east)),
            (Resampling::Rms, ((4. * west + 16. * east) / (west + east)).sqrt()),
            (Resampling::Mode, if west > east { 2. } else { 4. }),
            // Two source rows.
            (Resampling::Sum, 2. * (2. * west + 4. * east)),
            (Resampling::Min, 2.),
            (Resampling::Max, 4.),
            (Resampling::Med, 2.),
            (Resampling::Q1, 2.),
            (Resampling::Q3, 4.),
        ];
        for (resampling, expected) in methods {
            for (grid_invariant, memory_limit) in [(true, 2048.), (true, 64. * 1024. * 1024.), (false, 2048.), (false, 64. * 1024. * 1024.)]
            {
                // Column 40 spans from `west`° west of 180° to `east`° east of it.
                let o = WarpOptions {
                    dst_srs: Some(SpatialRef::parse("+proj=longlat +datum=WGS84 +lon_0=180 +no_defs").unwrap()),
                    dst_transform: Some([-20. - west, 0.5, 0., 5., 0., -2.]),
                    size: Some((81, 5)),
                    output_type: Some(DataType::F64),
                    dst_nodata: Nodata::Values(vec![-999.]),
                    memory_limit,
                    resampling,
                    grid_invariant,
                    ..Default::default()
                };
                let v = warp(&[&world], &o).unwrap().raster.data.to_f64_vec()[81 + 40];
                let label = format!("{west}° west, {east}° east, {resampling:?}, grid_invariant {grid_invariant}, {memory_limit} bytes");
                assert!((v - expected).abs() < 1e-9, "{label}: {v}, not {expected}");
            }
        }
    }
}

/// A coarse pixel whose centre lies between its corners keeps them, even where one of them lies
/// more than half a turn from the centre: the one pixel of a sinusoidal grid on a sphere from
/// 3° west to 16° east of 0° at the equator, and from 89° N to the equator, whose corners lie
/// at 171.9° W (top left, at 89° N) and 16° E (bottom right) and whose centre lies at 9.1° E,
/// takes the source between its corners, around 0°, in both samplings.
#[test]
fn a_coarse_pixel_whose_centre_lies_between_its_corners_keeps_them() {
    let lon = raster(360, 180, [-180., 1., 0., 90., 0., -1.], 4326, |c, _| c as f64 + 0.5 - 180.);
    let degree = 6_371_000. * std::f64::consts::PI / 180.;
    for grid_invariant in [true, false] {
        for (resampling, expected) in [(Resampling::Min, -171.5), (Resampling::Max, 15.5)] {
            let o = WarpOptions {
                dst_srs: Some(SpatialRef::parse("+proj=sinu +lon_0=0 +R=6371000 +units=m +no_defs").unwrap()),
                dst_transform: Some([-3. * degree, 19. * degree, 0., 89. * degree, 0., -89. * degree]),
                size: Some((1, 1)),
                output_type: Some(DataType::F64),
                dst_nodata: Nodata::Values(vec![-999.]),
                resampling,
                grid_invariant,
                ..Default::default()
            };
            let v = warp(&[&lon], &o).unwrap().raster.data.to_f64_vec()[0];
            assert_eq!(v, expected, "{resampling:?}, grid_invariant {grid_invariant}");
        }
    }
}

/// A source warped a chunk at a time, read by windows and written as its rows are done (as a
/// GeoTIFF, and in another format), is the warp of the whole source.
#[test]
fn chunks_read_by_windows_give_the_whole_warp() {
    let dir = tempfile::tempdir().unwrap();
    let mut ds = raster(37, 29, [500000.0, 30.0, 0.0, 4000000.0, 0.0, -30.0], 32610, |c, r| ((c * 7 + r * 13) % 50) as f64 + 0.25);
    ds.has_nodata = true;
    ds.raster.set(0, 5, 6, -9999.0).unwrap();
    let input = dir.path().join("src.tif");
    crate::write_raster_dataset(&ds, input.to_str().unwrap(), &Default::default()).unwrap();
    let paths = [input.to_str().unwrap().to_string()];
    let utm11 = SpatialRef::parse("EPSG:32611").unwrap();
    for resampling in [Resampling::Nearest, Resampling::Bilinear, Resampling::Cubic, Resampling::Average] {
        for (memory_limit, ext) in [(64.0 * 1024.0 * 1024.0, "tif"), (2000.0, "tif"), (500.0, "tif"), (2000.0, "asc")] {
            let o = WarpOptions {
                dst_srs: Some(utm11.clone()),
                resampling,
                memory_limit,
                output_type: Some(DataType::F64),
                ..Default::default()
            };
            let whole = dir.path().join(format!("whole.{ext}"));
            crate::write_raster_dataset(&warp(&[&ds], &o).unwrap(), whole.to_str().unwrap(), &Default::default()).unwrap();
            let out = dir.path().join(format!("out.{ext}"));
            warp_to_path(&paths, &o, out.to_str().unwrap(), &Default::default()).unwrap();
            let (a, b) = (crate::open_raster(whole.to_str().unwrap()).unwrap(), crate::open_raster(out.to_str().unwrap()).unwrap());
            assert_eq!((a.raster.cols, a.raster.rows, a.geo_transform()), (b.raster.cols, b.raster.rows, b.geo_transform()));
            assert_eq!(a.raster.data.to_f64_vec(), b.raster.data.to_f64_vec(), "{resampling:?} {memory_limit} {ext}");
        }
    }
}

#[test]
fn bilinear_clamped_at_the_first_column_ignores_the_next() {
    // A sample a quarter pixel inside the source's first column is clamped to it: the second
    // column has weight zero and lies outside the sample's footprint. A NaN there (no nodata)
    // must not reach the sample, whatever window its chunk reads (the whole source in memory,
    // a guessed window from a file, or GDAL's chunk window).
    let dir = tempfile::tempdir().unwrap();
    let mut ds = typed_raster(DataType::F64, 4, 4, [0.0, 1.0, 0.0, 4.0, 0.0, -1.0], 32631, |_, _| 7.0);
    ds.raster.set(0, 1, 1, f64::NAN).unwrap();
    let input = dir.path().join("nan.tif");
    crate::write_raster_dataset(&ds, input.to_str().unwrap(), &Default::default()).unwrap();
    for kernel_version in [KernelVersion::Gdal312, KernelVersion::Gdal313] {
        for grid_invariant in [true, false] {
            let o = WarpOptions {
                dst_transform: Some([-0.25, 1.0, 0.0, 3.0, 0.0, -1.0]),
                size: Some((1, 1)),
                resampling: Resampling::Bilinear,
                src_nodata: Nodata::None,
                kernel_version,
                grid_invariant,
                ..Default::default()
            };
            let whole = warp(&[&ds], &o).unwrap().raster.data.to_f64_vec();
            let mut lazy = crate::open_raster_lazy(input.to_str().unwrap()).unwrap();
            let lazily = warp_lazy(&mut lazy, &o).unwrap().raster.data.to_f64_vec();
            assert_eq!((whole[0], lazily[0]), (7.0, 7.0), "{kernel_version:?} grid_invariant {grid_invariant}");
        }
    }
}

#[test]
fn guessed_windows_missing_taps_warp_again_from_exact_ones() {
    // Reader paths guess each chunk's window from its edges; a chunk whose guess misses a tap
    // is warped again from its exact window. Shrunk guesses miss on purpose: the output must
    // still be the in-memory warp's, which needs no window.
    let dir = tempfile::tempdir().unwrap();
    let mut utm = raster(97, 83, [500000.0, 30.0, 0.0, 4000000.0, 0.0, -30.0], 32610, |c, r| ((c * 7 + r * 13) % 50) as f64 + 0.25);
    utm.has_nodata = true;
    utm.raster.set(0, 40, 30, -9999.0).unwrap();
    // A regional lon/lat source near the pole, warped to polar stereographic: chunk edges
    // bound their interiors poorly there.
    let polar = raster(120, 40, [-30.0, 0.5, 0.0, 89.0, 0.0, -0.5], 4326, |c, r| ((c * 3 + r * 5) % 41) as f64 + 0.5);
    for (name, ds, dst) in [("utm", &utm, "EPSG:32611"), ("polar", &polar, "EPSG:3413")] {
        let input = dir.path().join(format!("{name}.tif"));
        crate::write_raster_dataset(ds, input.to_str().unwrap(), &Default::default()).unwrap();
        for resampling in [Resampling::Nearest, Resampling::Bilinear, Resampling::Cubic, Resampling::Lanczos] {
            for kernel_version in [KernelVersion::Gdal312, KernelVersion::Gdal313] {
                let o = WarpOptions {
                    dst_srs: Some(SpatialRef::parse(dst).unwrap()),
                    resampling,
                    kernel_version,
                    memory_limit: 4000.0,
                    output_type: Some(DataType::F64),
                    ..Default::default()
                };
                let whole = warp(&[ds], &o).unwrap().raster.data.to_f64_vec();
                for shrink in [0, 3] {
                    GUESS_SHRINK.with(|s| s.set(shrink));
                    GUESS_RETRIES.with(|n| n.set(0));
                    let mut lazy = crate::open_raster_lazy(input.to_str().unwrap()).unwrap();
                    let lazily = warp_lazy(&mut lazy, &o).unwrap().raster.data.to_f64_vec();
                    let out = dir.path().join(format!("{name}-out.tif"));
                    let _ = std::fs::remove_file(&out);
                    warp_to_path(&[input.to_str().unwrap().to_string()], &o, out.to_str().unwrap(), &Default::default()).unwrap();
                    let written = crate::open_raster(out.to_str().unwrap()).unwrap().raster.data.to_f64_vec();
                    GUESS_SHRINK.with(|s| s.set(0));
                    if shrink > 0 {
                        // The shrunk guesses did miss: the retry path ran.
                        assert!(GUESS_RETRIES.with(std::cell::Cell::get) > 0, "{name} {resampling:?} {kernel_version:?}: no retry");
                    }
                    let same = |a: &[f64], b: &[f64]| a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.to_bits() == y.to_bits());
                    assert!(same(&whole, &lazily), "{name} {resampling:?} {kernel_version:?} shrink {shrink}: lazy");
                    assert!(same(&whole, &written), "{name} {resampling:?} {kernel_version:?} shrink {shrink}: written");
                }
            }
        }
    }
}

#[test]
fn lazy_warp_gives_the_whole_warp() {
    let dir = tempfile::tempdir().unwrap();
    let mut ds = raster(97, 83, [500000.0, 30.0, 0.0, 4000000.0, 0.0, -30.0], 32610, |c, r| ((c * 7 + r * 13) % 50) as f64 + 0.25);
    ds.has_nodata = true;
    ds.raster.set(0, 40, 30, -9999.0).unwrap();
    let input = dir.path().join("src.tif");
    crate::write_raster_dataset(&ds, input.to_str().unwrap(), &Default::default()).unwrap();
    let th = 30f64.to_radians();
    let rotated = [500900.0, 40.0 * th.cos(), 40.0 * th.sin(), 3998200.0, 40.0 * th.sin(), -40.0 * th.cos()];
    for resampling in [Resampling::Nearest, Resampling::Bilinear, Resampling::Cubic, Resampling::Average] {
        for (dst_transform, size, memory_limit) in [
            (None, None, 64.0 * 1024.0 * 1024.0),
            (None, None, 2000.0),
            (Some(rotated), Some((20, 16)), 64.0 * 1024.0 * 1024.0),
            (Some(rotated), Some((20, 16)), 500.0),
        ] {
            let o = WarpOptions {
                dst_srs: Some(SpatialRef::parse("EPSG:32611").unwrap()),
                dst_transform,
                size,
                resampling,
                memory_limit,
                ..Default::default()
            };
            let whole = warp(&[&ds], &o).unwrap();
            let mut lazy = crate::open_raster_lazy(input.to_str().unwrap()).unwrap();
            let out = warp_lazy(&mut lazy, &o).unwrap();
            assert_eq!(whole.geo_transform(), out.geo_transform());
            assert_eq!(whole.raster.data.to_f64_vec(), out.raster.data.to_f64_vec(), "{resampling:?} {memory_limit}");
        }
    }
    // Georeferenced by GCPs, with each of GDAL's transformers.
    let gcp = |pixel: f64, line: f64, x: f64, y: f64| crate::Gcp { pixel, line, x, y, ..Default::default() };
    let gcps = vec![
        gcp(0.0, 0.0, 500000.0, 4000000.0),
        gcp(97.0, 0.0, 502910.0, 4000050.0),
        gcp(0.0, 83.0, 499950.0, 3997510.0),
        gcp(97.0, 83.0, 502890.0, 3997480.0),
        gcp(48.0, 40.0, 501445.0, 3998790.0),
        gcp(20.0, 70.0, 500610.0, 3997905.0),
    ];
    for gcp_method in [super::super::gcp::GcpMethod::Polynomial, super::super::gcp::GcpMethod::Tps] {
        for memory_limit in [64.0 * 1024.0 * 1024.0, 2000.0] {
            let o = WarpOptions { gcps: gcps.clone(), gcp_method, resampling: Resampling::Bilinear, memory_limit, ..Default::default() };
            let whole = warp(&[&ds], &o).unwrap();
            let mut lazy = crate::open_raster_lazy(input.to_str().unwrap()).unwrap();
            let out = warp_lazy(&mut lazy, &o).unwrap();
            assert_eq!(whole.geo_transform(), out.geo_transform());
            assert_eq!(whole.raster.data.to_f64_vec(), out.raster.data.to_f64_vec(), "{gcp_method:?} {memory_limit}");
        }
    }
}

#[test]
fn rotated_output_grid() {
    // A 90° rotation of the source grid onto itself: output pixel (c, r) is source pixel
    // (r, c), read by nearest neighbour exactly.
    let ds = raster(6, 4, [0.0, 1.0, 0.0, 4.0, 0.0, -1.0], 32610, |c, r| (c * 10 + r) as f64);
    let o = WarpOptions { dst_transform: Some([0.0, 0.0, 1.0, 4.0, -1.0, 0.0]), size: Some((4, 6)), ..Default::default() };
    let out = warp(&[&ds], &o).unwrap();
    assert_eq!(out.geo_transform(), [0.0, 0.0, 1.0, 4.0, -1.0, 0.0]);
    assert_eq!((out.raster.cols, out.raster.rows), (4, 6));
    for r in 0..6 {
        for c in 0..4 {
            assert_eq!(out.raster.get(0, r as isize, c as isize), (r * 10 + c) as f64, "({c}, {r})");
        }
    }
    // A geotransform needs a size, and excludes an extent.
    assert!(warp(&[&ds], &WarpOptions { dst_transform: o.dst_transform, ..Default::default() }).is_err());
    assert!(warp(&[&ds], &WarpOptions { extent: Some((0.0, 0.0, 1.0, 1.0)), ..o.clone() }).is_err());
}

/// Sides below the limit whose pixels fit `usize`, but not those of five bands together.
#[test]
fn an_output_that_overflows_usize_is_refused() {
    let side = isize::MAX.unsigned_abs().isqrt().min(i32::MAX as usize - 1);
    assert_eq!(band_len(side, side, 1, DataType::U8).unwrap(), side * side);
    assert!(band_len(side, side, 5, DataType::U8).unwrap_err().to_string().contains("too large for memory"));
}

#[test]
fn an_output_whose_bytes_overflow_is_refused() {
    // Its pixels can be counted, but not the 8 bytes of each.
    let ds = raster(8, 8, [0.0, 1.0, 0.0, 8.0, 0.0, -1.0], 32610, |c, r| (c + r) as f64);
    let o = WarpOptions { size: Some((1_200_000_000, 1_200_000_000)), output_type: Some(DataType::F64), ..Default::default() };
    let e = warp(&[&ds], &o).unwrap_err().to_string();
    assert!(e.contains("too large for memory"), "{e}");
}

#[test]
fn an_output_size_past_the_limit_is_refused() {
    // 1e-9 over 8 x 8 asks for 8e9 pixels per side: an error, not an allocation of the blank-edge search.
    let ds = raster(8, 8, [0.0, 1.0, 0.0, 8.0, 0.0, -1.0], 32610, |c, r| (c + r) as f64);
    for (extent, tap) in [(None, false), (None, true), (Some((0.0, 0.0, 8.0, 8.0)), false)] {
        let o = WarpOptions { resolution: Some((1e-9, 1e-9)), extent, target_aligned_pixels: tap, ..Default::default() };
        let e = warp(&[&ds], &o).unwrap_err().to_string();
        assert!(e.contains("invalid computed output raster size"), "{e}");
    }
    // So is a size given as such.
    let o = WarpOptions { size: Some((i32::MAX as usize, 1)), ..Default::default() };
    let e = warp(&[&ds], &o).unwrap_err().to_string();
    assert!(e.contains("invalid computed output raster size"), "{e}");
}

#[test]
fn a_resolution_that_is_not_a_positive_number_is_refused() {
    let ds = raster(8, 8, [0.0, 1.0, 0.0, 8.0, 0.0, -1.0], 32610, |c, r| (c + r) as f64);
    for res in [(f64::NAN, 1.0), (1.0, f64::NAN), (f64::INFINITY, f64::INFINITY), (1.0, f64::NEG_INFINITY), (-1.0, 1.0), (1.0, -1.0)] {
        for extent in [None, Some((0.0, 0.0, 8.0, 8.0))] {
            let o = WarpOptions { resolution: Some(res), extent, ..Default::default() };
            let e = warp(&[&ds], &o).unwrap_err().to_string();
            assert!(e.contains("invalid output resolution"), "{res:?} {extent:?}: {e}");
        }
    }
}

#[test]
fn same_crs_identity() {
    let ds = raster(20, 10, [500000.0, 30.0, 0.0, 4000000.0, 0.0, -30.0], 32610, |c, r| (c * 100 + r) as f64);
    let out = warp(&[&ds], &WarpOptions::default()).unwrap();
    assert_eq!((out.raster.cols, out.raster.rows), (20, 10));
    assert_eq!(out.geo_transform(), ds.geo_transform());
    assert_eq!(out.raster.data.to_f64_vec(), ds.raster.data.to_f64_vec());
}

#[test]
fn resample_by_two() {
    // Halving the resolution with average: each output pixel is the mean of 2×2 inputs.
    let ds = raster(8, 8, [0.0, 1.0, 0.0, 8.0, 0.0, -1.0], 32610, |c, r| (c + 8 * r) as f64);
    let o = WarpOptions { resolution: Some((2.0, 2.0)), resampling: Resampling::Average, ..Default::default() };
    let out = warp(&[&ds], &o).unwrap();
    assert_eq!((out.raster.cols, out.raster.rows), (4, 4));
    let v = out.raster.data.to_f64_vec();
    assert_eq!(v[0], (0.0 + 1.0 + 8.0 + 9.0) / 4.0);
    let o = WarpOptions { resolution: Some((2.0, 2.0)), resampling: Resampling::Nearest, ..Default::default() };
    let out = warp(&[&ds], &o).unwrap();
    // Output pixel centre (1, 1) falls on the corner between four inputs: GDAL takes (1, 1).
    assert_eq!(out.raster.data.to_f64_vec()[0], 9.0);
}

/// The `sum` of output pixel `(c, r)` of the axis-aligned grid `gt`: each valid pixel of `src`
/// (in the same CRS) times the share of its area inside the output pixel, from the
/// intersections of their rectangles. `None` when no valid pixel overlaps it.
fn rectangle_sum(src: &RasterDataset, gt: [f64; 6], c: usize, r: usize) -> Option<f64> {
    let s = src.geo_transform();
    let overlap = |a0: f64, a1: f64, b0: f64, b1: f64| (a1.min(b1) - a0.max(b0)).max(0.0);
    let (x0, x1, y0, y1) =
        (gt[0] + c as f64 * gt[1], gt[0] + (c + 1) as f64 * gt[1], gt[3] + (r + 1) as f64 * gt[5], gt[3] + r as f64 * gt[5]);
    let mut sum = None;
    for sr in 0..src.raster.rows {
        for sc in 0..src.raster.cols {
            let v = src.raster.get(0, sr as isize, sc as isize);
            let (sx0, sx1, sy0, sy1) =
                (s[0] + sc as f64 * s[1], s[0] + (sc + 1) as f64 * s[1], s[3] + (sr + 1) as f64 * s[5], s[3] + sr as f64 * s[5]);
            let share = overlap(x0, x1, sx0, sx1) * overlap(y0, y1, sy0, sy1) / (s[1] * -s[5]);
            if share > 0.0 && (!src.has_nodata || Some(v) != src.nodata()) {
                *sum.get_or_insert(0.0) += v * share;
            }
        }
    }
    sum
}

#[test]
fn sum_weights_each_source_pixel_by_its_area_inside_the_output_pixel() {
    let whole = raster(6, 4, [0.0, 1.0, 0.0, 4.0, 0.0, -1.0], 32610, |c, r| (1 + c + 7 * r) as f64);
    let mut holes = whole.clone();
    holes.has_nodata = true;
    holes.raster.set(0, 1, 2, -9999.0).unwrap();
    holes.raster.set(0, 2, 4, -9999.0).unwrap();
    let grids = [
        // Upsampled by 2: each output pixel holds a quarter of a source pixel.
        ([0.0, 0.5, 0.0, 4.0, 0.0, -0.5], (12, 8)),
        // Downsampled by 2: each output pixel holds four source pixels whole.
        ([0.0, 2.0, 0.0, 4.0, 0.0, -2.0], (3, 2)),
        // 1.5 source pixels per output pixel, shifted by a quarter pixel: output pixels hold
        // parts of source pixels, and those of the edges overhang the source.
        ([-0.25, 1.5, 0.0, 4.25, 0.0, -1.5], (5, 3)),
    ];
    for (name, src) in [("whole", &whole), ("with nodata", &holes)] {
        for (gt, size) in grids {
            let o = WarpOptions {
                dst_transform: Some(gt),
                size: Some(size),
                resampling: Resampling::Sum,
                output_type: Some(DataType::F64),
                ..Default::default()
            };
            let out = warp(&[src], &o).unwrap();
            for r in 0..size.1 {
                for c in 0..size.0 {
                    let got = out.raster.get(0, r as isize, c as isize);
                    match rectangle_sum(src, gt, c, r) {
                        Some(want) => assert!((got - want).abs() < 1e-9, "{name} {gt:?} ({c}, {r}): {got}, not {want}"),
                        None => assert_eq!(Some(got), out.nodata(), "{name} {gt:?} ({c}, {r}) has no valid source pixel"),
                    }
                }
            }
        }
    }
}

/// The area of the convex polygon `poly` inside pixel `[x, x + 1] × [y, y + 1]`: the polygon
/// clipped by each side of the pixel in turn, then the shoelace formula.
fn clipped_area(poly: &[(f64, f64)], x: f64, y: f64) -> f64 {
    let mut p = poly.to_vec();
    let inside: [&dyn Fn((f64, f64)) -> f64; 4] = [&|p| p.0 - x, &|p| x + 1.0 - p.0, &|p| p.1 - y, &|p| y + 1.0 - p.1];
    for f in inside {
        let mut clipped = Vec::new();
        for i in 0..p.len() {
            let (a, b) = (p[i], p[(i + 1) % p.len()]);
            if f(a) >= 0.0 {
                clipped.push(a);
            }
            if (f(a) >= 0.0) != (f(b) >= 0.0) {
                let t = f(a) / (f(a) - f(b));
                clipped.push((a.0 + t * (b.0 - a.0), a.1 + t * (b.1 - a.1)));
            }
        }
        p = clipped;
    }
    0.5 * (0..p.len()).map(|i| p[i].0 * p[(i + 1) % p.len()].1 - p[(i + 1) % p.len()].0 * p[i].1).sum::<f64>().abs()
}

#[test]
fn floating_mode_uses_overlap_weights_and_keeps_equal_weight_ties() {
    let mut values = [(1.25, 0.1), (2.5, 0.7), (3.75, 0.2)];
    assert_eq!(area_value(Resampling::Mode, &mut values, false), Some(2.5));
    let mut ties = [(2.5, 0.5), (1.25, 0.5)];
    assert_eq!(area_value(Resampling::Mode, &mut ties, false), Some(2.5));
    let mut repeated = [(1.25, 0.4), (2.5, 0.7), (1.25, 0.4)];
    assert_eq!(area_value(Resampling::Mode, &mut repeated, false), Some(1.25));
}

#[test]
fn angular_pole_polygon_shares_match_independent_clipping() {
    let polygon = [(0.3, 0.1), (3.7, 0.1), (3.7, 1.2), (1.6, 3.8), (0.3, 2.1)];
    let q = [polygon[0], polygon[1], polygon[2], polygon[3], polygon[4], polygon[4], polygon[4], polygon[4]];
    for clip in [(0.0, 5.0), (0.6, 3.4)] {
        let mut reference = polygon.to_vec();
        for (bound, sign) in [(clip.0, 1.0), (clip.1, -1.0)] {
            let mut clipped = Vec::new();
            for j in 0..reference.len() {
                let (a, b) = (reference[j], reference[(j + 1) % reference.len()]);
                let (da, db) = (sign * (a.0 - bound), sign * (b.0 - bound));
                if da >= 0.0 {
                    clipped.push(a);
                }
                if (da >= 0.0) != (db >= 0.0) {
                    let t = da / (da - db);
                    clipped.push((bound, a.1 + t * (b.1 - a.1)));
                }
            }
            reference = clipped;
        }
        for q in [q, std::array::from_fn(|i| q[7 - i])] {
            let footprint = SumFootprint::new_angular_clipped(q, 5, 5, clip, AREA_TOLERANCE).unwrap();
            let mut shares = Vec::new();
            footprint.shares(footprint.rows, &mut shares);
            let mut index = 0;
            for y in footprint.rows.0..footprint.rows.1 {
                for x in footprint.cols.0..footprint.cols.1 {
                    let expected = clipped_area(&reference, x as f64, y as f64);
                    assert!((shares[index] - expected).abs() < 1e-12, "({x}, {y}): {} != {expected}", shares[index]);
                    index += 1;
                }
            }
        }
    }
}

/// Output pixels turned on the source grid (by 10 degrees, and by 45) are quadrilaterals: the
/// `sum` takes each source pixel times the area of it inside the output pixel's quadrilateral.
#[test]
fn sum_of_a_turned_output_pixel_takes_the_part_of_each_source_pixel_inside_it() {
    let ds = raster(24, 24, [0.0, 1.0, 0.0, 24.0, 0.0, -1.0], 32610, |c, r| (1 + c + 25 * r) as f64);
    // 8 x 8 output pixels of 0.9 and of 2.5 source pixels, which the grid overhangs in part.
    for (degrees, size) in [(10.0f64, 0.9), (45.0, 0.9), (10.0, 2.5)] {
        let (s, c) = degrees.to_radians().sin_cos();
        let gt = [2.3, size * c, size * s, 21.7, size * s, -size * c];
        let o = WarpOptions {
            dst_transform: Some(gt),
            size: Some((8, 8)),
            resampling: Resampling::Sum,
            output_type: Some(DataType::F64),
            dst_nodata: Nodata::Values(vec![-1.0]),
            ..Default::default()
        };
        let out = warp(&[&ds], &o).unwrap();
        // A corner of the output grid, in source pixels.
        let corner =
            |i: usize, j: usize| (gt[0] + i as f64 * gt[1] + j as f64 * gt[2], 24.0 - (gt[3] + i as f64 * gt[4] + j as f64 * gt[5]));
        for j in 0..8 {
            for i in 0..8 {
                let quad = [corner(i, j), corner(i + 1, j), corner(i + 1, j + 1), corner(i, j + 1)];
                let mut want = None;
                for y in 0..24 {
                    for x in 0..24 {
                        let area = clipped_area(&quad, x as f64, y as f64);
                        if area > 0.0 {
                            *want.get_or_insert(0.0) += area * ds.raster.get(0, y, x);
                        }
                    }
                }
                let got = out.raster.get(0, j as isize, i as isize);
                match want {
                    Some(want) => assert!((got - want).abs() < 1e-9, "{degrees} degrees, {size} ({i}, {j}): {got}, not {want}"),
                    None => assert_eq!(Some(got), out.nodata(), "{degrees} degrees, {size} ({i}, {j}) covers no source pixel"),
                }
            }
        }
    }
}

/// Over an output grid that covers a source whole, a floating-point `sum` keeps the source's
/// total, up to floating-point rounding, across a change of CRS too, where output pixels are
/// quadrilaterals on the source's grid: warped in memory (in one chunk and in many), read
/// lazily, and written as it is warped; for a source whose output is a block, also with an
/// error threshold below zero (which must not narrow a chunk's source window), and for one
/// whose output is a strip wider than two batches of corners.
#[test]
fn sum_keeps_the_total_of_a_source_it_covers_across_a_reprojection() {
    let dir = tempfile::tempdir().unwrap();
    for (cols, rows, thresholds) in [(64, 48, &[0.125, -2.0][..]), (1100, 4, &[0.125][..])] {
        // 2.2 degrees west of the zone's central meridian, where its grid is turned by about
        // 1.3 degrees from longitude and latitude.
        let ds = raster(cols, rows, [300000.0, 30.0, 0.0, 4000000.0, 0.0, -30.0], 32610, |c, r| ((c * 7 + r * 13) % 50) as f64 + 0.25);
        let total: f64 = ds.raster.data.to_f64_vec().iter().sum();
        let input = dir.path().join("src.tif");
        crate::write_raster_dataset(&ds, input.to_str().unwrap(), &Default::default()).unwrap();
        // The source's footprint and 0.002 degrees around it, in output pixels a little
        // smaller than the source's (30 m).
        let geographic = SpatialRef::from_epsg(4326).unwrap();
        let footprint = warp(&[&ds], &WarpOptions { dst_srs: Some(geographic.clone()), ..Default::default() }).unwrap();
        let (gt, (w, h)) = (footprint.geo_transform(), (footprint.raster.cols as f64, footprint.raster.rows as f64));
        let extent = (gt[0] - 0.002, gt[3] + h * gt[5] - 0.002, gt[0] + w * gt[1] + 0.002, gt[3] + 0.002);
        for (&error_threshold, memory_limit) in thresholds.iter().flat_map(|t| [(t, 64.0 * 1024.0 * 1024.0), (t, 2000.0)]) {
            let o = WarpOptions {
                dst_srs: Some(geographic.clone()),
                extent: Some(extent),
                resolution: Some((0.0003, 0.00025)),
                resampling: Resampling::Sum,
                output_type: Some(DataType::F64),
                dst_nodata: Nodata::Values(vec![f64::NAN]),
                memory_limit,
                error_threshold,
                ..Default::default()
            };
            let streamed = dir.path().join("out.tif");
            warp_to_path(&[input.to_str().unwrap().into()], &o, streamed.to_str().unwrap(), &Default::default()).unwrap();
            let mut lazy = crate::open_raster_lazy(input.to_str().unwrap()).unwrap();
            for (path, out) in [
                ("memory", warp(&[&ds], &o).unwrap()),
                ("lazy", warp_lazy(&mut lazy, &o).unwrap()),
                ("streamed", crate::open_raster(streamed.to_str().unwrap()).unwrap()),
            ] {
                let sum: f64 = out.raster.data.to_f64_vec().iter().filter(|v| !v.is_nan()).sum();
                // Rounding apart (under 1e-15 of the total here), the sums are the total.
                assert!(
                    ((sum - total) / total).abs() < 1e-12,
                    "{cols} x {rows} source, {path}, {memory_limit} bytes, error threshold {error_threshold}, {} x {} output: {sum}, not {total}",
                    out.raster.cols,
                    out.raster.rows
                );
            }
        }
    }
}

/// Without a size, a resolution or an extent, `sum` rounds the suggested output's size up, as
/// `gdalwarp -r sum` asks `GDALSuggestedWarpOutput2()` to (`GDAL_SWO_ROUND_UP_SIZE`): the
/// output covers the whole source and keeps its total. Rounded to the nearest, the last row
/// (and column) of these outputs was missing, and with them part of the total. Sizes and
/// totals are those of GDAL 3.13.3 for the same 41 x 37 Float32 UTM 15N raster.
#[test]
fn sum_rounds_the_suggested_size_up_to_cover_the_whole_source() {
    let ds = raster(41, 37, [100.0, 10.0, 0.0, 500.0, 0.0, -10.0], 32615, |c, r| ((c * 7 + r * 13) % 50) as f64 + 0.25);
    let total = 37537.25;
    assert_eq!(ds.raster.data.to_f64_vec().iter().sum::<f64>(), total);
    for (epsg, sum_size, near_size, origin) in [
        (4326, (41, 38), (41, 37), (-97.48784799800276, 0.004509716313918138)),
        (32616, (42, 38), (41, 37), (-673652.1899873905, 506.9841153833499)),
        (3857, (41, 38), (41, 37), (-10852297.59766972, 502.0193242058349)),
    ] {
        let dst = SpatialRef::from_epsg(epsg).unwrap();
        for (resampling, size) in [(Resampling::Sum, sum_size), (Resampling::Nearest, near_size)] {
            let o = WarpOptions { dst_srs: Some(dst.clone()), resampling, output_type: Some(DataType::F64), ..Default::default() };
            let out = warp(&[&ds], &o).unwrap();
            assert_eq!((out.raster.cols, out.raster.rows), size, "EPSG:{epsg} {resampling:?}");
            let gt = out.geo_transform();
            assert!((gt[0] - origin.0).abs() <= 1e-9 * origin.0.abs() && (gt[3] - origin.1).abs() <= 1e-9, "EPSG:{epsg}: {gt:?}");
            if resampling == Resampling::Sum {
                let sum: f64 = out.raster.data.to_f64_vec().iter().filter(|v| **v != -9999.0).sum();
                assert!(((sum - total) / total).abs() < 1e-9, "EPSG:{epsg}: {sum}, not {total}");
            }
        }
    }
}

/// An output pixel much larger than the source holds the part of the source inside it, however
/// far its corners lie beyond the source: one source pixel inside it, and a few source pixels
/// across the line between two output pixels.
#[test]
fn sum_of_an_output_pixel_much_larger_than_the_source_takes_the_source_inside_it() {
    // Output pixels of 1 km; source pixels of 10 m, the 3 x 2 source's first column west of
    // the line between the output's columns, at x = 1000 m.
    let o = WarpOptions {
        dst_transform: Some([0.0, 1000.0, 0.0, 3000.0, 0.0, -1000.0]),
        size: Some((2, 2)),
        resampling: Resampling::Sum,
        output_type: Some(DataType::F64),
        dst_nodata: Nodata::Values(vec![-1.0]),
        ..Default::default()
    };
    for (x, (cols, rows), want) in
        [(1200.0, (1, 1), [-1.0, -1.0, -1.0, 7.0]), (990.0, (3, 2), [-1.0, -1.0, 7.0 + 10.0, 8.0 + 9.0 + 11.0 + 12.0])]
    {
        let ds = raster(cols, rows, [x, 10.0, 0.0, 1800.0, 0.0, -10.0], 32610, |c, r| (7 + c + 3 * r) as f64);
        let got = warp(&[&ds], &o).unwrap().raster.data.to_f64_vec();
        assert!(got.iter().zip(want).all(|(g, w)| (g - w).abs() < 1e-9), "{cols} x {rows} source: {got:?}, not {want:?}");
    }
}

/// The area methods other than `sum` summarize the source inside each output pixel, each source
/// pixel weighed by its part inside both the output pixel and the source window, whatever the
/// extent of the output grid. 200 x 200 source pixels of 10 m, each holding its column number,
/// whose edges cut 100 m output pixels in half: on grids of 40, 100 and 1000 such pixels, each
/// method writes the 21 x 21 output pixels the source meets, and row 15's columns 10, 11 and 30
/// summarize source columns 0 to 4, 5 to 14 and 195 to 199, ten rows each.
#[test]
fn area_methods_take_the_source_inside_an_output_pixel_whatever_the_grid() {
    let ds = raster(200, 200, [1050.0, 10.0, 0.0, 9050.0, 0.0, -10.0], 32610, |c, _| c as f64);
    let methods = [
        (Resampling::Average, [2.0, 9.5, 197.0]),
        (Resampling::Rms, [6f64.sqrt(), 98.5f64.sqrt(), 38811f64.sqrt()]),
        (Resampling::Mode, [0.0, 5.0, 195.0]),
        (Resampling::Min, [0.0, 5.0, 195.0]),
        (Resampling::Max, [4.0, 14.0, 199.0]),
        (Resampling::Med, [2.0, 9.0, 197.0]),
        (Resampling::Q1, [1.0, 7.0, 196.0]),
        (Resampling::Q3, [3.0, 12.0, 198.0]),
    ];
    let mut wrong = Vec::new();
    for n in [40, 100, 1000] {
        for (resampling, want) in methods {
            let o = WarpOptions {
                dst_transform: Some([0.0, 100.0, 0.0, 10000.0, 0.0, -100.0]),
                size: Some((n, n)),
                resampling,
                output_type: Some(DataType::F64),
                dst_nodata: Nodata::Values(vec![-1.0]),
                ..Default::default()
            };
            let got = warp(&[&ds], &o).unwrap().raster.data.to_f64_vec();
            let written = got.iter().filter(|v| **v != -1.0).count();
            let row = [10, 11, 30].map(|c| got[15 * n + c]);
            if written != 441 || row.iter().zip(want).any(|(g, w)| (g - w).abs() > 1e-9) {
                wrong.push(format!("{n} x {n}, {resampling:?}: {written} written, {row:?} for {want:?}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// An output pixel much larger than the source holds, by every area method, the source inside
/// it: the 3 x 2 source of 10 m pixels lies across the line between two output pixels of 1 km,
/// its first column `[7, 10]` west of it and `[8, 9, 11, 12]` east of it.
#[test]
fn area_methods_of_an_output_pixel_much_larger_than_the_source_take_the_source_inside_it() {
    let ds = raster(3, 2, [990.0, 10.0, 0.0, 1800.0, 0.0, -10.0], 32610, |c, r| (7 + c + 3 * r) as f64);
    let mut wrong = Vec::new();
    for (resampling, west, east) in [
        (Resampling::Average, 8.5, 10.0),
        (Resampling::Rms, 74.5f64.sqrt(), 102.5f64.sqrt()),
        (Resampling::Mode, 7.0, 8.0),
        (Resampling::Min, 7.0, 8.0),
        (Resampling::Max, 10.0, 12.0),
        (Resampling::Med, 7.0, 9.0),
        (Resampling::Q1, 7.0, 8.0),
        (Resampling::Q3, 10.0, 11.0),
    ] {
        let o = WarpOptions {
            dst_transform: Some([0.0, 1000.0, 0.0, 3000.0, 0.0, -1000.0]),
            size: Some((2, 2)),
            resampling,
            output_type: Some(DataType::F64),
            dst_nodata: Nodata::Values(vec![-1.0]),
            ..Default::default()
        };
        let got = warp(&[&ds], &o).unwrap().raster.data.to_f64_vec();
        let want = [-1.0, -1.0, west, east];
        if got.iter().zip(want).any(|(g, w)| (g - w).abs() > 1e-9) {
            wrong.push(format!("{resampling:?}: {got:?}, not {want:?}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// An output pixel whose footprint holds no source is left alone by every area method, as by
/// `sum`, on every side of the source: 4 x 4 source pixels of 1 m, values 0 to 15, under 2 m
/// output pixels from (-2, 6), whose first and last rows and columns lie just outside it.
#[test]
fn area_methods_leave_output_pixels_beside_the_source_alone() {
    let ds = raster(4, 4, [0.0, 1.0, 0.0, 4.0, 0.0, -1.0], 32610, |c, r| (c + 4 * r) as f64);
    let mut wrong = Vec::new();
    for (resampling, inside) in [
        (Resampling::Average, [2.5, 4.5, 10.5, 12.5]),
        (Resampling::Rms, [10.5f64.sqrt(), 24.5f64.sqrt(), 114.5f64.sqrt(), 160.5f64.sqrt()]),
        (Resampling::Mode, [0.0, 2.0, 8.0, 10.0]),
        (Resampling::Min, [0.0, 2.0, 8.0, 10.0]),
        (Resampling::Max, [5.0, 7.0, 13.0, 15.0]),
        (Resampling::Med, [1.0, 3.0, 9.0, 11.0]),
        (Resampling::Q1, [0.0, 2.0, 8.0, 10.0]),
        (Resampling::Q3, [4.0, 6.0, 12.0, 14.0]),
        (Resampling::Sum, [10.0, 18.0, 42.0, 50.0]),
    ] {
        let o = WarpOptions {
            dst_transform: Some([-2.0, 2.0, 0.0, 6.0, 0.0, -2.0]),
            size: Some((4, 4)),
            resampling,
            output_type: Some(DataType::F64),
            dst_nodata: Nodata::Values(vec![-1.0]),
            ..Default::default()
        };
        let got = warp(&[&ds], &o).unwrap().raster.data.to_f64_vec();
        let mut want = [-1.0; 16];
        (want[5], want[6], want[9], want[10]) = (inside[0], inside[1], inside[2], inside[3]);
        if got.iter().zip(want).any(|(g, w)| (g - w).abs() > 1e-9) {
            wrong.push(format!("{resampling:?}: {got:?}, not {want:?}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// A `sum` leaves an output pixel alone when its footprint passes the edge of a valid source pixel
/// by rounding only, as the other area methods do: 0.37 m output pixels that reach 1e-13 m into
/// each side of a block of valid pixels, from 4 m to 8 m both ways, amid nodata.
#[test]
fn sum_ignores_a_sliver_of_rounding_past_a_source_edge() {
    let inside = |i: usize| (4..8).contains(&i);
    let ds = raster(12, 12, [0.0, 1.0, 0.0, 0.0, 0.0, -1.0], 32610, |c, r| if inside(c) && inside(r) { 90.0 } else { -1.0 });
    let (size, sliver) = (0.37, 1e-13);
    let (before, after) = (4.0 - size + sliver, 8.0 - sliver);
    for (resampling, value) in [(Resampling::Sum, 90.0 * size * size), (Resampling::Average, 90.0)] {
        for (x, y, want) in [(before, 5.1, -1.0), (after, 5.1, -1.0), (5.1, before, -1.0), (5.1, after, -1.0), (5.1, 5.1, value)] {
            let o = WarpOptions {
                dst_transform: Some([x, size, 0.0, -y, 0.0, -size]),
                size: Some((1, 1)),
                resampling,
                src_nodata: Nodata::Values(vec![-1.0]),
                dst_nodata: Nodata::Values(vec![-1.0]),
                output_type: Some(DataType::F64),
                error_threshold: 0.0,
                ..Default::default()
            };
            let got = warp(&[&ds], &o).unwrap().raster.data.to_f64_vec()[0];
            assert!((got - want).abs() < 1e-9, "{resampling:?} at ({x}, {y}): {got}, not {want}");
        }
    }
}

/// A `sum` over a footprint too thin to tell from rounding keeps what it holds: 128 source pixels
/// long and 2^-36 high, inside one row of ones, it sums to its area, north-up and slightly
/// turned (its height at 2^-30 there, for the turn to stay in the row).
#[test]
fn a_sum_over_a_long_thin_output_pixel_is_its_area() {
    let ds = raster(128, 2, [0.0, 1.0, 0.0, 0.0, 0.0, -1.0], 32610, |_, _| 1.0);
    for (height, turn) in [(2f64.powi(-36), 0.0), (2f64.powi(-30), 1e-3)] {
        let o = WarpOptions {
            dst_transform: Some([0.0, 128.0, 0.0, -0.25, turn, -height]),
            size: Some((1, 1)),
            resampling: Resampling::Sum,
            dst_nodata: Nodata::Values(vec![-1.0]),
            output_type: Some(DataType::F64),
            error_threshold: 0.0,
            ..Default::default()
        };
        let got = warp(&[&ds], &o).unwrap().raster.data.to_f64_vec()[0];
        let area = 128.0 * height;
        assert!((got / area - 1.0).abs() < 1e-3, "height {height}, turn {turn}: {got}, not {area}");
    }
}

/// An output grid 7 times finer than the source, its lines on the source's, fills exactly the
/// valid source pixels, by every area method: with 0.1 m pixels at UTM coordinates, rounding
/// moves the output pixels' edges by more than 1e-10 of a source pixel, onto the pixels beside
/// them, as GDAL 3.13.3 fills them. The grids are north-up and turned by 33 degrees. `sum`
/// keeps the total, short of what rounding puts in the pixels beside the valid ones.
#[test]
fn area_methods_ignore_the_rounding_of_fine_pixels_at_large_coordinates() {
    let (n, k) = (12, 7);
    let valid = |c: usize, r: usize| (3..8).contains(&c) && (4..9).contains(&r);
    let (sin, cos) = 33f64.to_radians().sin_cos();
    for (a, b) in [(0.1, 0.0), (0.1 * cos, 0.1 * sin)] {
        let gt = [500000.1, a, b, 4100000.3, b, -a];
        let mut ds = raster(n, n, gt, 32610, |c, r| if valid(c, r) { 90.0 } else { -1.0 });
        ds.set_geo_transform(gt);
        let fine = f64::from(k as u32);
        for resampling in [
            Resampling::Sum,
            Resampling::Average,
            Resampling::Rms,
            Resampling::Mode,
            Resampling::Min,
            Resampling::Max,
            Resampling::Med,
            Resampling::Q1,
            Resampling::Q3,
        ] {
            let o = WarpOptions {
                dst_transform: Some([gt[0], a / fine, b / fine, gt[3], b / fine, -a / fine]),
                size: Some((n * k, n * k)),
                resampling,
                src_nodata: Nodata::Values(vec![-1.0]),
                dst_nodata: Nodata::Values(vec![-1.0]),
                output_type: Some(DataType::F64),
                error_threshold: 0.0,
                ..Default::default()
            };
            let got = warp(&[&ds], &o).unwrap().raster.data.to_f64_vec();
            let wrong = (0..n * k * n * k).filter(|i| (got[*i] != -1.0) != valid(i % (n * k) / k, i / (n * k) / k)).count();
            assert_eq!(wrong, 0, "{resampling:?}, pixel vector ({a}, {b})");
            if resampling == Resampling::Sum {
                let total: f64 = got.iter().filter(|v| **v != -1.0).sum();
                assert!((total / (25.0 * 90.0) - 1.0).abs() < 1e-8, "total {total}");
            }
        }
    }
}

/// An output pixel with a corner that cannot be transformed is left alone by every area
/// method, and one whose footprint on the source grid has no width still takes the source
/// pixel under it. Under 10-degree pixels of longitude and latitude, over a source in an
/// orthographic projection centred on (0, 0): from 80 degrees north to 80 south, the points
/// past 90 degrees east or west lie beyond its horizon, and the 288 pixels there stay empty
/// while the 288 between are written; from pole to pole, the two pixels between a pole and
/// the central meridian have both corners on the meridian, and are written.
#[test]
fn area_methods_leave_output_pixels_whose_corners_do_not_transform_alone() {
    let ds = raster(128, 128, [-6.4e6, 1e5, 0.0, 6.4e6, 0.0, -1e5], 4326, |_, _| 1.0);
    let ortho = SpatialRef::parse("+proj=ortho +lat_0=0 +lon_0=0 +datum=WGS84 +units=m +no_defs").unwrap();
    let mut wrong = Vec::new();
    for resampling in [
        Resampling::Average,
        Resampling::Rms,
        Resampling::Mode,
        Resampling::Min,
        Resampling::Max,
        Resampling::Med,
        Resampling::Q1,
        Resampling::Q3,
    ] {
        let warped = |top: f64, rows: usize| {
            let o = WarpOptions {
                src_srs: Some(ortho.clone()),
                dst_srs: Some(SpatialRef::parse("EPSG:4326").unwrap()),
                dst_transform: Some([-180.0, 10.0, 0.0, top, 0.0, -10.0]),
                size: Some((36, rows)),
                resampling,
                output_type: Some(DataType::F64),
                dst_nodata: Nodata::Values(vec![-1.0]),
                ..Default::default()
            };
            warp(&[&ds], &o).unwrap().raster.data.to_f64_vec()
        };
        // Columns 9 to 26 span longitudes -90 to 90.
        let got = warped(80.0, 16);
        let near = |i: usize| (9..27).contains(&(i % 36));
        let beyond = got.iter().enumerate().filter(|&(i, v)| !near(i) && *v != -1.0).count();
        let written = got.iter().enumerate().filter(|&(i, v)| near(i) && *v == 1.0).count();
        // Beside the central meridian, by the poles: row 0, column 17 (80° N to 90° N, 10° W to
        // 0°) and row 17, column 18 (90° S to 80° S, 0° to 10° E). Their two corners lie on the
        // meridian, so their footprints have no width.
        let poles = warped(90.0, 18);
        let (by_north_pole, by_south_pole) = (poles[17], poles[17 * 36 + 18]);
        let meridian = [by_north_pole, by_south_pole];
        if (beyond, written, meridian) != (0, 288, [1.0, 1.0]) {
            wrong.push(format!(
                "{resampling:?}: {beyond} written beyond the horizon, {written} of 288 within it, {meridian:?} by the poles"
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// A footprint without width or height takes the source pixel it lies on, each pixel holding
/// its left and top edges. From a polar stereographic source whose top left corner is the
/// pole, between the meridians 45° W (its left edge) and 45° E (its top edge), the EPSG:4326
/// pixels by the pole from 50° W to 45° W and from 40° E to 45° E have both corners on one of
/// those edges, and take the source's first column or row. The pixel from 45° W to 40° W,
/// whose footprint lies inside the source, takes it too, and the pixels beside the source, west
/// and east of them, are left alone.
#[test]
fn area_methods_take_a_footprint_without_width_on_the_source_left_or_top_edge() {
    let ds = raster(100, 100, [0.0, 1e4, 0.0, 0.0, 0.0, -1e4], 3413, |_, _| 1.0);
    let mut wrong = Vec::new();
    for resampling in [
        Resampling::Average,
        Resampling::Rms,
        Resampling::Mode,
        Resampling::Min,
        Resampling::Max,
        Resampling::Med,
        Resampling::Q1,
        Resampling::Q3,
    ] {
        let o = WarpOptions {
            dst_srs: Some(SpatialRef::from_epsg(4326).unwrap()),
            dst_transform: Some([-180.0, 5.0, 0.0, 90.0, 0.0, -5.0]),
            size: Some((72, 1)),
            resampling,
            output_type: Some(DataType::F64),
            dst_nodata: Nodata::Values(vec![-1.0]),
            error_threshold: 0.0,
            ..Default::default()
        };
        let row = warp(&[&ds], &o).unwrap().raster.data.to_f64_vec();
        // 55° W to 50° W, 50° W to 45° W, 45° W to 40° W; 40° E to 45° E, 45° E to 50° E.
        let got = [25, 26, 27, 44, 45].map(|i| row[i]);
        if got != [-1.0, 1.0, 1.0, 1.0, -1.0] {
            wrong.push(format!("{resampling:?}: {got:?}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// A turned output pixel whose corners lie about 2e19 source pixels from the source, beyond
/// the range of a 64-bit integer, still holds the source inside it whole.
#[test]
fn sum_of_an_output_pixel_with_corners_beyond_the_integer_range_takes_the_source_inside_it() {
    // 2 x 2 source pixels of 1e-15 m at the origin, in one output pixel of 40 km turned by 10
    // degrees and centred on them.
    let ds = raster(2, 2, [0.0, 1e-15, 0.0, 2e-15, 0.0, -1e-15], 32610, |c, r| (1 + c + 2 * r) as f64);
    let (s, c) = 10f64.to_radians().sin_cos();
    let size = 40000.0;
    let o = WarpOptions {
        dst_transform: Some([-0.5 * size * (c + s), size * c, size * s, -0.5 * size * (s - c), size * s, -size * c]),
        size: Some((1, 1)),
        resampling: Resampling::Sum,
        output_type: Some(DataType::F64),
        dst_nodata: Nodata::Values(vec![-1.0]),
        ..Default::default()
    };
    assert_eq!(warp(&[&ds], &o).unwrap().raster.data.to_f64_vec(), [1.0 + 2.0 + 3.0 + 4.0]);
}

/// A `sum`'s corners are transformed exactly, whatever the error threshold. A Web Mercator tile
/// at z13 (13/4419/2617) over 10 m UTM 33N pixels, about 1.1 of them across an output pixel, of
/// values that rise along y: the default threshold gives the pixels of an exact
/// transformation, bit for bit. Interpolated across a 512-column batch, which a 256-column
/// tile only half fills, the corners followed a chord of each row's curve on the source grid,
/// off it by up to 0.09 pixels and on one side, which moved the footprints about 0.06 pixels
/// up and the total by -5.2e-5.
#[test]
fn a_sum_transforms_its_corners_exactly_whatever_the_threshold() {
    let ds = raster(400, 400, [447090.0, 10.0, 0.0, 6022390.0, 0.0, -10.0], 32633, |_, r| 1000.0 + r as f64);
    let px = 19.109257071294063;
    let warped = |error_threshold: f64| {
        let o = WarpOptions {
            dst_srs: Some(SpatialRef::from_epsg(3857).unwrap()),
            dst_transform: Some([1580106.248711165, px, 0.0, 7235223.349361643, 0.0, -px]),
            size: Some((256, 256)),
            resampling: Resampling::Sum,
            output_type: Some(DataType::F64),
            error_threshold,
            ..Default::default()
        };
        warp(&[&ds], &o).unwrap().raster.data.to_f64_vec()
    };
    let exact = warped(0.0);
    for threshold in [0.125, 4.0] {
        let actual = warped(threshold);
        assert_eq!(actual, exact, "threshold {threshold}");
    }
}

/// GDAL 3.13.3's sampled source window is insufficient for exact sum footprints near
/// polar extrema: its 18-degree samples miss extrema at 45-degree longitudes by 41 pixels.
/// The region spans several corner batches and begins off their boundaries.
#[test]
fn sum_source_window_contains_curved_footprints() {
    let src = SpatialRef::from_epsg(3413).unwrap();
    let dst = SpatialRef::from_epsg(4326).unwrap();
    let gt = [-5_000_000.0, 1000.0, 0.0, 5_000_000.0, 0.0, -1000.0];
    let rw = RegionWarp::new(
        (10000, 10000),
        gt,
        &src,
        &dst,
        [-181.75, 0.25, 0.0, 61.0, 0.0, -1.0],
        Resampling::Sum,
        0.125,
        DataType::F64,
        vec![None],
        None,
    )
    .unwrap();
    let (sx, sy, sw, sh) = rw.source_window((7, 0, 1440, 1)).unwrap();
    assert!(sw < 9000 && sh < 9000, "must not use the whole-source fallback");
    let ctx = rw.context();
    let mut scratch = CornerBatch::default();
    for y in 0..=1 {
        let row = ctx.sum_corner_row(7, y, 1440, &mut scratch);
        for ((x, y), ok) in row.x.into_iter().zip(row.y).zip(row.ok) {
            if ok {
                assert!(x >= sx as f64 && x <= (sx + sw) as f64, "x={x}, window {sx}+{sw}");
                assert!(y >= sy as f64 && y <= (sy + sh) as f64, "y={y}, window {sy}+{sh}");
            }
        }
    }
}

/// A polar stereographic CRS projects the pole it is centred on to its origin, so a `sum` into
/// a longitude and latitude grid whose edge is that pole writes the row along it, whose pixels
/// have two corners on the pole, and keeps the total of the source it covers: 1,000 km of
/// 10 km pixels centred on the North Pole (EPSG:3413) into 1° pixels from 80° N to 90° N, and
/// on the South Pole (EPSG:3031) into 1° pixels from 90° S to 80° S.
#[test]
fn sum_into_a_grid_whose_edge_is_a_pole_writes_the_row_along_it() {
    let geographic = SpatialRef::from_epsg(4326).unwrap();
    for (epsg, top, edge_row) in [(3413, 90.0, 0), (3031, -80.0, 9)] {
        let ds = raster(100, 100, [-500_000.0, 10_000.0, 0.0, 500_000.0, 0.0, -10_000.0], epsg, |_, _| 1.0);
        let o = WarpOptions {
            dst_srs: Some(geographic.clone()),
            dst_transform: Some([-180.0, 1.0, 0.0, top, 0.0, -1.0]),
            size: Some((360, 10)),
            resampling: Resampling::Sum,
            output_type: Some(DataType::F64),
            dst_nodata: Nodata::Values(vec![f64::NAN]),
            ..Default::default()
        };
        let out = warp(&[&ds], &o).unwrap().raster.data.to_f64_vec();
        let written = out[edge_row * 360..(edge_row + 1) * 360].iter().filter(|v| !v.is_nan()).count();
        let total: f64 = out.iter().filter(|v| !v.is_nan()).sum();
        assert!(
            written == 360 && ((total - 10_000.0) / 10_000.0).abs() < 1e-9,
            "EPSG:{epsg}: {written} of the 360 pixels along the pole written, total {total} of 10000"
        );
    }
}

/// The longitude and latitude grid suggested for a polar stereographic raster that covers the
/// pole it is centred on takes in every longitude, and reaches both that pole and the latitude
/// of the raster's boundary farthest from it, each to within one of its pixels, as its size is
/// rounded to whole pixels: 10,000 km of 10 km pixels centred on the North Pole (EPSG:3413)
/// and on the South Pole (EPSG:3031).
#[test]
fn suggested_longitude_and_latitude_grid_of_a_polar_raster_reaches_its_pole() {
    let geographic = SpatialRef::from_epsg(4326).unwrap();
    for (epsg, pole) in [(3413, 90.0), (3031, -90.0)] {
        let src = SpatialRef::from_epsg(epsg).unwrap();
        // The latitude of the raster's boundary farthest from the pole, every 10 km along it.
        let to_geographic = Transformer::new(&src, &geographic).unwrap();
        let far = (0..=1000)
            .flat_map(|i| {
                let t = -5_000_000.0 + i as f64 * 10_000.0;
                [(t, -5_000_000.0), (t, 5_000_000.0), (-5_000_000.0, t), (5_000_000.0, t)]
            })
            .map(|(x, y)| to_geographic.transform(x, y).unwrap().1)
            .fold(pole, |far: f64, lat| if pole > 0.0 { far.min(lat) } else { far.max(lat) });
        let gt = [-5_000_000.0, 10_000.0, 0.0, 5_000_000.0, 0.0, -10_000.0];
        let (gt, w, h) = suggested_grid(1000, 1000, gt, &src, &geographic).unwrap();
        let (left, right, top, bottom) = (gt[0], gt[0] + w as f64 * gt[1], gt[3], gt[3] + h as f64 * gt[5]);
        let (pole_edge, far_edge) = if pole > 0.0 { (top, bottom) } else { (bottom, top) };
        // The North Pole edge lands on the pole exactly. The South Pole edge can fall short of
        // it by up to a pixel, as the grid's height is rounded from the top edge.
        assert!(
            (pole_edge - pole).abs() < -gt[5]
                && (far_edge - far).abs() < -gt[5]
                && (left + 180.0).abs() < 1e-9
                && (right - 180.0).abs() < 1e-9,
            "EPSG:{epsg}: {w} x {h} pixels over longitudes {left} to {right} and latitudes {bottom} to {top}, for a raster \
                 reaching {far}"
        );
    }
}

/// The polar aspect of the Lambert azimuthal equal-area projection takes the whole Earth onto a
/// disk whose rim is the opposite pole, and the default grid of a world warped into it is the
/// square around that disk, whose edges lie beyond the rim but where they touch it: the
/// pixels of its corners, more than a pixel beyond the rim, are left nodata, and every pixel
/// more than a pixel within it is written. A world of 1° pixels (3 along 90° N, 2 along 90° S,
/// 1 elsewhere) into the WGS 84 EASE-Grid 2.0 South (EPSG:6932) and the North Pole LAEA
/// Atlantic (EPSG:3574).
#[test]
fn world_warped_into_a_polar_lambert_azimuthal_equal_area_disk_fills_the_disk_only() {
    let geographic = SpatialRef::from_epsg(4326).unwrap();
    let world = raster(360, 180, [-180.0, 1.0, 0.0, 90.0, 0.0, -1.0], 4326, |_, r| match r {
        0 => 3.0,
        179 => 2.0,
        _ => 1.0,
    });
    for (epsg, opposite) in [(6932, 90.0), (3574, -90.0)] {
        let dst = SpatialRef::from_epsg(epsg).unwrap();
        let (x, y) = Transformer::new(&geographic, &dst).unwrap().transform(0.0, opposite * 0.999_999_99).unwrap();
        let rim = x.hypot(y);
        let o = WarpOptions {
            dst_srs: Some(dst),
            resampling: Resampling::Nearest,
            dst_nodata: Nodata::Values(vec![0.0]),
            ..Default::default()
        };
        let out = warp(&[&world], &o).unwrap();
        let (gt, w, h) = (out.geo_transform(), out.raster.cols, out.raster.rows);
        let values = out.raster.data.to_f64_vec();
        let (mut outside, mut written_outside, mut inside, mut written_inside) = (0, 0, 0, 0);
        for r in 0..h {
            for c in 0..w {
                let (x, y) = apply_gt(&gt, c as f64 + 0.5, r as f64 + 0.5);
                let written = usize::from(values[r * w + c] != 0.0);
                if x.hypot(y) > rim + gt[1] {
                    (outside, written_outside) = (outside + 1, written_outside + written);
                } else if x.hypot(y) < rim - gt[1] {
                    (inside, written_inside) = (inside + 1, written_inside + written);
                }
            }
        }
        assert!(
            outside > 0 && written_outside == 0 && written_inside == inside,
            "EPSG:{epsg}: {w} x {h} pixels; {written_outside} of the {outside} beyond the rim written, {written_inside} \
                 of the {inside} within it"
        );
    }
}

/// The source rows that the centres of an output's pixels lie in: for a grid of `size`
/// pixels of `px` metres from `origin` in `epsg`, and a longitude and latitude source of
/// `res`-degree rows from latitude `north` to `south`, each pixel's row, or `None` for a
/// centre outside the source.
fn centre_rows(epsg: u32, origin: (f64, f64), size: (usize, usize), px: f64, (north, south, res): (f64, f64, f64)) -> Vec<Option<f64>> {
    let back = Transformer::new(&SpatialRef::from_epsg(epsg).unwrap(), &SpatialRef::from_epsg(4326).unwrap()).unwrap();
    (0..size.0 * size.1)
        .map(|k| {
            let (x, y) = (origin.0 + ((k % size.0) as f64 + 0.5) * px, origin.1 - ((k / size.0) as f64 + 0.5) * px);
            let (_, lat) = back.transform(x, y).ok()?;
            let row = ((north - lat) / res).floor();
            (row >= 0.0 && row < ((north - south) / res).round()).then_some(row)
        })
        .collect()
}

/// The two samplings a warp plans its source windows in: the default, stable one, and the
/// chunk-dependent one of `grid_invariant: false`, whose windows (but a `sum`'s) are bounded by
/// points sampled along their edges and by the poles of the source's CRS
/// (`estimate_source_window`).
const SAMPLINGS: [(bool, &str); 2] = [(true, "stable"), (false, "chunk-dependent")];

/// A warp of a longitude and latitude source of `res`-degree pixels from latitude `north` to
/// `south`, at every longitude, each holding its row number plus one, by `resampling` into a
/// grid of `size` pixels of `px` metres from `origin` in `epsg`, with 0 as nodata, in the
/// sampling `grid_invariant` selects.
#[allow(clippy::too_many_arguments)]
fn warp_rows_into(
    epsg: u32,
    origin: (f64, f64),
    size: (usize, usize),
    px: f64,
    (north, south, res): (f64, f64, f64),
    resampling: Resampling,
    memory_limit: f64,
    grid_invariant: bool,
) -> Vec<f64> {
    let (cols, rows) = ((360.0 / res).round() as usize, ((north - south) / res).round() as usize);
    let src = typed_raster(DataType::F32, cols, rows, [-180.0, res, 0.0, north, 0.0, -res], 4326, |_, r| (r + 1) as f64);
    let o = WarpOptions {
        dst_srs: Some(SpatialRef::from_epsg(epsg).unwrap()),
        dst_transform: Some([origin.0, px, 0.0, origin.1, 0.0, -px]),
        size: Some(size),
        resampling,
        dst_nodata: Nodata::Values(vec![0.0]),
        memory_limit,
        grid_invariant,
        ..Default::default()
    };
    warp(&[&src], &o).unwrap().raster.data.to_f64_vec()
}

/// Every pixel whose centre lies in the source is written; by nearest neighbour, with the
/// row its centre lies in, or the next one (the transformation is approximated to within an
/// eighth of a pixel).
fn assert_written_up_to_the_pole(label: &str, rows: &[Option<f64>], out: &[f64], nearest: bool) {
    let covered = rows.iter().flatten().count();
    let unwritten = rows.iter().zip(out).filter(|(r, v)| r.is_some() && **v == 0.0).count();
    assert!(covered > 0 && unwritten == 0, "{label}: {unwritten} of the {covered} pixels the source covers unwritten");
    if nearest {
        for (k, (r, v)) in rows.iter().zip(out).enumerate() {
            if let Some(r) = r {
                assert!((v - (r + 1.0)).abs() <= 1.0, "{label}: pixel {k} holds row {}, its centre lies in row {r}", v - 1.0);
            }
        }
    }
}

/// NSIDC's 25 km polar stereographic grids, north (EPSG:3413, 304 x 448 pixels) and south
/// (EPSG:3976, 316 x 332), each with its pole inside, warped from a longitude and latitude
/// source of 1° pixels from 90° N to 30° N and from 60° S to 90° S, in both samplings
/// (`SAMPLINGS`): every pixel the source covers is written, by every method, and by nearest
/// neighbour with its centre's row or the next. So is the same grid warped as four parts
/// whose corners meet at the pole, and warped in chunks under memory limits that split it.
/// The eight area methods other than `sum` take most of the time: they write 50 km pixels, not
/// 25 km ones, over the same extent, with the pole at a corner of four pixels too.
#[test]
fn a_warp_into_a_polar_grid_holding_the_pole_writes_up_to_it() {
    let grids = [
        ("north", 3413, (-3_850_000.0, 5_850_000.0), (304, 448), (90.0, 30.0, 1.0)),
        ("south", 3976, (-3_950_000.0, 4_350_000.0), (316, 332), (-60.0, -90.0, 1.0)),
    ];
    let unlimited = WarpOptions::default().memory_limit;
    for (grid_invariant, sampling) in SAMPLINGS {
        for (label, epsg, origin, size, src) in grids {
            let rows = centre_rows(epsg, origin, size, 25_000.0, src);
            let half = (size.0 / 2, size.1 / 2);
            let half_rows = centre_rows(epsg, origin, half, 50_000.0, src);
            for m in [
                Resampling::Nearest,
                Resampling::Bilinear,
                Resampling::Cubic,
                Resampling::CubicSpline,
                Resampling::Lanczos,
                Resampling::Average,
                Resampling::Rms,
                Resampling::Mode,
                Resampling::Min,
                Resampling::Max,
                Resampling::Med,
                Resampling::Q1,
                Resampling::Q3,
                Resampling::Sum,
            ] {
                let (size, px, rows) =
                    if m.is_area_based() && m != Resampling::Sum { (half, 50_000.0, &half_rows) } else { (size, 25_000.0, &rows) };
                let out = warp_rows_into(epsg, origin, size, px, src, m, unlimited, grid_invariant);
                assert_written_up_to_the_pole(&format!("{sampling}, {label} {m:?}"), rows, &out, m == Resampling::Nearest);
            }
            for limit in [200_000.0, 60_000.0] {
                let out = warp_rows_into(epsg, origin, size, 25_000.0, src, Resampling::Nearest, limit, grid_invariant);
                assert_written_up_to_the_pole(&format!("{sampling}, {label} in chunks of {limit} bytes"), &rows, &out, true);
            }
            // Four parts, split at the pixel boundaries through the pole.
            let (pc, pr) = ((-origin.0 / 25_000.0) as usize, (origin.1 / 25_000.0) as usize);
            let mut parts = vec![0.0; size.0 * size.1];
            for (c0, c1, r0, r1) in [(0, pc, 0, pr), (pc, size.0, 0, pr), (0, pc, pr, size.1), (pc, size.0, pr, size.1)] {
                let corner = (origin.0 + c0 as f64 * 25_000.0, origin.1 - r0 as f64 * 25_000.0);
                let part = warp_rows_into(epsg, corner, (c1 - c0, r1 - r0), 25_000.0, src, Resampling::Nearest, unlimited, grid_invariant);
                for r in r0..r1 {
                    parts[r * size.0 + c0..r * size.0 + c1].copy_from_slice(&part[(r - r0) * (c1 - c0)..(r - r0 + 1) * (c1 - c0)]);
                }
            }
            assert_written_up_to_the_pole(&format!("{sampling}, {label} in four parts"), &rows, &parts, true);
        }
    }
}

/// Windows around the North Pole, of 25 km pixels, from a source of 0.05° pixels from 90° N to
/// 85° N: of 20 x 20 pixels (a pixel between the points sampled along an edge), one holding
/// it at its centre, one with its corner on it, and ones missing it by a quarter of a pixel
/// past a corner or an edge, by a pixel and by two; of 100 x 20 (five pixels between those
/// points along the long edges), one with its long edge through it and one missing it by a
/// quarter of a pixel past that edge, each between two of those points; and a grid of 400 x
/// 400 pixels from a source of 1° pixels from 90° N to 30° N, warped in four chunks of which
/// the first holds the pole at its centre. In both samplings (`SAMPLINGS`), each pixel the
/// source covers is written, with its centre's row or the next.
#[test]
fn a_warp_window_holding_or_just_missing_the_pole_writes_up_to_it() {
    let (cap, rows_of_1) = ((90.0, 85.0, 0.05), (90.0, 30.0, 1.0));
    let unlimited = WarpOptions::default().memory_limit;
    for (grid_invariant, sampling) in SAMPLINGS {
        for (label, origin, size, src, limit) in [
            ("holding it at its centre", (-500_000.0, 500_000.0), (40, 40), cap, unlimited),
            ("with its corner on it", (-500_000.0, 500_000.0), (20, 20), cap, unlimited),
            ("missing it by a quarter of a pixel past its corner", (-506_250.0, 506_250.0), (20, 20), cap, unlimited),
            ("missing it by a quarter of a pixel past its edge", (-506_250.0, 250_000.0), (20, 20), cap, unlimited),
            ("missing it by a pixel past its corner", (-525_000.0, 525_000.0), (20, 20), cap, unlimited),
            ("missing it by two pixels past its edge", (-550_000.0, 250_000.0), (20, 20), cap, unlimited),
            ("with its edge through it, between two sampled points", (-1_312_500.0, 0.0), (100, 20), cap, unlimited),
            ("missing it by a quarter of a pixel, between two sampled points", (-1_312_500.0, -6_250.0), (100, 20), cap, unlimited),
            ("in four chunks, the first holding it at its centre", (-2_500_000.0, 2_500_000.0), (400, 400), rows_of_1, 300_000.0),
        ] {
            let rows = centre_rows(3413, origin, size, 25_000.0, src);
            let out = warp_rows_into(3413, origin, size, 25_000.0, src, Resampling::Nearest, limit, grid_invariant);
            assert_written_up_to_the_pole(&format!("{sampling}, {label}"), &rows, &out, true);
        }
    }
}

/// A grid of 400 x 200 pixels of 25 km below the North Pole (EPSG:3413), its top edge ten
/// pixels from the pole, which lies midway between two of the points sampled along that edge
/// (twenty pixels apart), warped whole from a longitude and latitude source of 1° pixels from
/// 90° N to 90° S. The pixel centres nearest the pole lie closer to it than those points, in a
/// source row above theirs. In both samplings (`SAMPLINGS`), each pixel is written, by nearest
/// neighbour with its centre's row or the next, and by `average`.
#[test]
fn a_warp_window_whose_edge_passes_near_the_pole_writes_up_to_it() {
    let (world, origin, size) = ((90.0, -90.0, 1.0), (-4_750_000.0, -250_000.0), (400, 200));
    let rows = centre_rows(3413, origin, size, 25_000.0, world);
    let unlimited = WarpOptions::default().memory_limit;
    for (grid_invariant, sampling) in SAMPLINGS {
        for m in [Resampling::Nearest, Resampling::Average] {
            let out = warp_rows_into(3413, origin, size, 25_000.0, world, m, unlimited, grid_invariant);
            assert_written_up_to_the_pole(&format!("{sampling}, {m:?}"), &rows, &out, m == Resampling::Nearest);
        }
    }
}

/// NSIDC's north grid (EPSG:3413, 304 x 448 pixels of 25 km), moved a quarter of a pixel
/// east so that no pixel centre lies on the 180° meridian, the source's edge, from the 1°
/// source of 90° N to 30° N given in radians and in grads, whose pole lies a quarter of the
/// CRS's longitude period from its equator, in its own unit. In both samplings
/// (`SAMPLINGS`), each pixel the source covers is written, by nearest neighbour with its
/// centre's row or the next.
#[test]
fn a_polar_grid_from_a_source_in_radians_or_grads_is_written_up_to_the_pole() {
    let (origin, size) = ((-3_856_250.0, 5_850_000.0), (304, 448));
    let rows = centre_rows(3413, origin, size, 25_000.0, (90.0, 30.0, 1.0));
    let degrees = typed_raster(DataType::F32, 360, 60, [-180.0, 1.0, 0.0, 90.0, 0.0, -1.0], 4326, |_, r| (r + 1) as f64);
    for (unit, radians) in [("radian", 1.0), ("grad", std::f64::consts::PI / 200.0)] {
        let wkt = format!(
            r#"GEOGCS["WGS84 {unit}",DATUM["WGS_1984",SPHEROID["WGS 84",6378137,298.257223563]],PRIMEM["Greenwich",0],UNIT["{unit}",{radians}]]"#
        );
        let srs = SpatialRef::parse(&wkt).unwrap();
        let per_degree = 1f64.to_radians() / radians;
        assert!((srs.longitude_period().unwrap() - 360.0 * per_degree).abs() < 1e-9, "{unit}");
        let mut source = degrees.clone();
        source.set_geo_transform([-180.0 * per_degree, per_degree, 0.0, 90.0 * per_degree, 0.0, -per_degree]);
        source.raster.crs = srs.to_crs_info();
        for (grid_invariant, sampling) in SAMPLINGS {
            let o = WarpOptions {
                dst_srs: Some(SpatialRef::from_epsg(3413).unwrap()),
                dst_transform: Some([origin.0, 25_000.0, 0.0, origin.1, 0.0, -25_000.0]),
                size: Some(size),
                resampling: Resampling::Nearest,
                dst_nodata: Nodata::Values(vec![0.0]),
                grid_invariant,
                ..Default::default()
            };
            let out = warp(&[&source], &o).unwrap().raster.data.to_f64_vec();
            assert_written_up_to_the_pole(&format!("{sampling}, {unit}"), &rows, &out, true);
        }
    }
}

/// A rotated-pole source (`+proj=ob_tran`, whose coordinates are degrees and which has no
/// longitude period), its grid's north pole at 60° N 0° E, of 1° pixels from rotated latitude
/// 90° to 30°, at every rotated longitude, warped into a Lambert azimuthal equal-area grid
/// centred on that pole (200 x 200 pixels of 25 km). In both samplings (`SAMPLINGS`), each
/// pixel the source covers is written, by nearest neighbour with its centre's row or the next.
#[test]
fn a_grid_holding_the_pole_of_a_rotated_pole_source_is_written_up_to_it() {
    let rotated = SpatialRef::parse("+proj=ob_tran +o_proj=longlat +o_lon_p=0 +o_lat_p=60 +lon_0=180 +datum=WGS84 +no_defs").unwrap();
    assert!(rotated.is_rotated_pole() && rotated.longitude_period().is_none());
    let laea = SpatialRef::parse("+proj=laea +lat_0=60 +lon_0=0 +datum=WGS84 +units=m +no_defs").unwrap();
    let (origin, size, px) = ((-2_500_000.0, 2_500_000.0), (200, 200), 25_000.0);
    let back = Transformer::new(&laea, &rotated).unwrap();
    let rows: Vec<Option<f64>> = (0..size.0 * size.1)
        .map(|k| {
            let (x, y) = (origin.0 + ((k % size.0) as f64 + 0.5) * px, origin.1 - ((k / size.0) as f64 + 0.5) * px);
            let (_, latitude) = back.transform(x, y).ok()?;
            let row = (90.0 - latitude).floor();
            (0.0..60.0).contains(&row).then_some(row)
        })
        .collect();
    let mut source = typed_raster(DataType::F32, 360, 60, [-180.0, 1.0, 0.0, 90.0, 0.0, -1.0], 4326, |_, r| (r + 1) as f64);
    source.raster.crs = rotated.to_crs_info();
    for (grid_invariant, sampling) in SAMPLINGS {
        let o = WarpOptions {
            dst_srs: Some(laea.clone()),
            dst_transform: Some([origin.0, px, 0.0, origin.1, 0.0, -px]),
            size: Some(size),
            resampling: Resampling::Nearest,
            dst_nodata: Nodata::Values(vec![0.0]),
            grid_invariant,
            ..Default::default()
        };
        let out = warp(&[&source], &o).unwrap().raster.data.to_f64_vec();
        assert_written_up_to_the_pole(&format!("{sampling}, rotated pole"), &rows, &out, true);
    }
}

/// NSIDC's north grid (EPSG:3413, 304 x 448 pixels of 25 km), warped whole from longitude and
/// latitude sources of 1° pixels holding every longitude and latitude, whose geotransforms
/// turn their axes: one transposed (`[-180, 0, 1, 90, -1, 0]`, longitude down its rows) and
/// one rotated by 30° (402 x 336 pixels about 0° E 0° N). In both samplings (`SAMPLINGS`),
/// every pixel whose centre lies in the source is written: the window of the chunk holding the
/// pole reaches it at every longitude the source's corners span.
#[test]
fn a_polar_grid_from_a_transposed_or_rotated_source_is_written_up_to_the_pole() {
    let back = Transformer::new(&SpatialRef::from_epsg(3413).unwrap(), &SpatialRef::from_epsg(4326).unwrap()).unwrap();
    let (origin, size, px) = ((-3_850_000.0, 5_850_000.0), (304, 448), 25_000.0);
    // The rotated grid's half widths along its axes: the world's corners lie within them.
    let ((sin, cos), (u, v)) = (30f64.to_radians().sin_cos(), (201.0, 168.0));
    for (label, (w, h), gt) in [
        ("transposed", (180, 360), [-180.0, 0.0, 1.0, 90.0, -1.0, 0.0]),
        ("rotated by 30°", (402, 336), [-u * cos - v * sin, cos, sin, -u * sin + v * cos, sin, -cos]),
    ] {
        let inv = invert_gt(&gt).unwrap();
        let covered: Vec<bool> = (0..size.0 * size.1)
            .map(|k| {
                let (x, y) = (origin.0 + ((k % size.0) as f64 + 0.5) * px, origin.1 - ((k / size.0) as f64 + 0.5) * px);
                back.transform(x, y).is_ok_and(|(lon, lat)| {
                    let (c, r) = apply_gt(&inv, lon, lat);
                    (0.0..w as f64).contains(&c) && (0.0..h as f64).contains(&r)
                })
            })
            .collect();
        let mut source = typed_raster(DataType::F32, w, h, [-180.0, 1.0, 0.0, 90.0, 0.0, -1.0], 4326, |_, _| 1.0);
        source.set_geo_transform(gt);
        for (grid_invariant, sampling) in SAMPLINGS {
            let o = WarpOptions {
                dst_srs: Some(SpatialRef::from_epsg(3413).unwrap()),
                dst_transform: Some([origin.0, px, 0.0, origin.1, 0.0, -px]),
                size: Some(size),
                resampling: Resampling::Nearest,
                dst_nodata: Nodata::Values(vec![0.0]),
                grid_invariant,
                ..Default::default()
            };
            let out = warp(&[&source], &o).unwrap().raster.data.to_f64_vec();
            let n = covered.iter().filter(|c| **c).count();
            let unwritten = covered.iter().zip(&out).filter(|(c, v)| **c && **v == 0.0).count();
            assert!(n > 0 && unwritten == 0, "{sampling}, {label}: {unwritten} of the {n} pixels the source covers unwritten");
        }
    }
}

/// The poles of a source's CRS are looked for only when a window of the chunk-dependent
/// sampling first needs them: neither when the transformer is made nor for the stable
/// sampling's windows. They are never looked for in a source georeferenced by GCPs, whether
/// given to `RegionWarp::with_gcps` or in a warp's options.
#[test]
fn a_sources_poles_are_looked_for_only_when_a_chunk_dependent_window_needs_them() {
    let (geographic, polar) = (SpatialRef::from_epsg(4326).unwrap(), SpatialRef::from_epsg(3413).unwrap());
    let dst_gt = [-3_850_000.0, 25_000.0, 0.0, 5_850_000.0, 0.0, -25_000.0];
    let (size, src_gt, region) = ((360, 60), [-180.0, 1.0, 0.0, 90.0, 0.0, -1.0], (0, 0, 304, 448));
    let new = |grid_invariant: bool| {
        RegionWarp::new(size, src_gt, &geographic, &polar, dst_gt, Resampling::Nearest, 0.125, DataType::F32, vec![None], Some(0.0))
            .unwrap()
            .with_grid_invariance(grid_invariant)
    };
    let stable = new(true);
    assert!(stable.t.src_poles.get().is_none(), "looked for when the transformer was made");
    assert!(stable.source_window(region).is_some());
    assert!(stable.t.src_poles.get().is_none(), "looked for by a window of the stable sampling");
    let chunk_dependent = new(false);
    assert!(chunk_dependent.source_window(region).is_some());
    assert!(matches!(chunk_dependent.t.src_poles.get(), Some(SourcePoles::Angular(q)) if *q == 90.0));
    let gcp = |pixel: f64, line: f64| crate::Gcp { pixel, line, x: -180.0 + pixel, y: 90.0 - line, ..Default::default() };
    let gcps = [gcp(0.0, 0.0), gcp(360.0, 0.0), gcp(0.0, 60.0), gcp(360.0, 60.0), gcp(180.0, 30.0)];
    let transformer = super::super::gcp::GcpTransformer::new(&gcps, super::super::gcp::GcpMethod::Auto, 0).unwrap();
    let with_gcps = RegionWarp::with_gcps(
        size,
        transformer,
        &geographic,
        &polar,
        dst_gt,
        Resampling::Nearest,
        0.125,
        DataType::F32,
        vec![None],
        Some(0.0),
    )
    .unwrap()
    .with_grid_invariance(false);
    assert!(with_gcps.source_window(region).is_some());
    assert!(matches!(with_gcps.t.src_poles(), SourcePoles::None), "looked for in a source with GCPs (RegionWarp)");
    let source = typed_raster(DataType::F32, size.0, size.1, src_gt, 4326, |_, _| 1.0);
    let o = WarpOptions {
        gcps: gcps.to_vec(),
        dst_srs: Some(polar.clone()),
        dst_transform: Some(dst_gt),
        size: Some((304, 448)),
        grid_invariant: false,
        ..Default::default()
    };
    let plan = Plan::new(&[&source], &o).unwrap();
    assert!(matches!(plan.transformer(0).unwrap().src_poles(), SourcePoles::None), "looked for in a source with GCPs (warp)");
}

/// A region of an NSIDC north grid (EPSG:3413, 25 km pixels) in the chunk-dependent sampling
/// (`grid_invariant: false`), from a longitude and latitude source of 1° pixels from 90° N (or
/// from 80° N, short of the pole) to 30° N. Its source window reaches the pole's row (or the
/// source's first) and every column, its bounds too, when the region holds the pole inside;
/// with the pole on its corner, the pole's row, and not every column unless its quarter holds
/// the 180° meridian; a region away from the pole does not reach it. The kernel scale of that
/// quarter takes the 90 columns its samples span across the meridian, not the longitude its
/// point on the pole resolves to (45° W); the other quarters', whose samples do not cross the
/// meridian, take the columns their windows read, that point included.
#[test]
fn a_source_window_reaches_a_pole_inside_its_region() {
    let geographic = SpatialRef::from_epsg(4326).unwrap();
    let polar = SpatialRef::from_epsg(3413).unwrap();
    let dst_gt = [-3_850_000.0, 25_000.0, 0.0, 5_850_000.0, 0.0, -25_000.0];
    for north in [90.0, 80.0] {
        let rows = (north - 30.0) as usize;
        let rw = RegionWarp::new(
            (360, rows),
            [-180.0, 1.0, 0.0, north, 0.0, -1.0],
            &geographic,
            &polar,
            dst_gt,
            Resampling::Nearest,
            0.125,
            DataType::F32,
            vec![None],
            Some(0.0),
        )
        .unwrap()
        .with_grid_invariance(false);
        // The pole is at the corner of pixels (153, 233) and (154, 234). Of the regions with
        // their corner on it, the one up and left of it holds the 180° meridian, and reads
        // every column: the others hold a quarter of the longitudes.
        for region in [(0, 0, 304, 448), (104, 184, 100, 100)] {
            let (sx, sy, sw, _) = rw.source_window(region).unwrap();
            assert_eq!((sx, sy, sw), (0, 0, 360), "{north}° N, region {region:?}");
            let (_, _, _, _, _, raw_w, _) = rw.context().source_window(region.0, region.1, region.2, region.3).unwrap();
            assert_eq!(raw_w, 360.0, "{north}° N, region {region:?}");
        }
        for region in [(154, 234, 100, 100), (54, 234, 100, 100), (154, 134, 100, 100), (54, 134, 100, 100)] {
            let (_, sy, sw, _) = rw.source_window(region).unwrap();
            assert!(sy == 0 && (sw < 360 || region == (54, 134, 100, 100)), "{north}° N, region {region:?}: rows from {sy}, {sw} columns");
            if region != (54, 134, 100, 100) {
                // Nearest pads none: the window is the sampled columns, rounded out.
                let (_, _, _, _, _, raw_w, _) = rw.context().source_window(region.0, region.1, region.2, region.3).unwrap();
                assert!(raw_w <= sw as f64 && raw_w > sw as f64 - 2.0, "{north}° N, region {region:?}: {raw_w} of {sw} columns");
            }
        }
        let (_, _, _, _, _, raw_w, _) = rw.context().source_window(54, 134, 100, 100).unwrap();
        assert!((raw_w - 90.0).abs() < 1e-9, "{north}° N, the quarter holding the 180° meridian: {raw_w} columns");
        let (_, sy, _, _) = rw.source_window((0, 0, 100, 100)).unwrap();
        assert!(sy > 10, "{north}° N: a region away from the pole read from row {sy}");
    }
}

/// A region of an NSIDC north grid (EPSG:3413, 25 km pixels) in the chunk-dependent sampling
/// (`grid_invariant: false`), from a longitude and latitude source of 0.01° pixels from 90° N
/// to 70° N, for regions of 100 x 20 pixels (five pixels between the points sampled along a
/// long edge) with the pole on or below their bottom edge. When the pole is on that edge
/// between two sampled points, or 3 pixels below it and 2 along from the nearest of them, no
/// sampled point reaches the source rows of the region's pixel centres nearest the pole: the
/// window reaches the source row of the point nearest the pole on the line through its bottom
/// pixel centres, which is no farther from the pole than those centres. With the pole on a
/// sampled point, it reaches the pole's row. With the pole 4 pixels below, the sampled points
/// reach that row, and the window stops there, short of the row of the edge's point nearest
/// the pole.
#[test]
fn a_source_window_reaches_the_pixel_centre_nearest_a_pole_on_or_just_outside_it() {
    let geographic = SpatialRef::from_epsg(4326).unwrap();
    let polar = SpatialRef::from_epsg(3413).unwrap();
    let dst_gt = [-3_850_000.0, 25_000.0, 0.0, 5_850_000.0, 0.0, -25_000.0];
    let rw = RegionWarp::new(
        (36_000, 2_000),
        [-180.0, 0.01, 0.0, 90.0, 0.0, -0.01],
        &geographic,
        &polar,
        dst_gt,
        Resampling::Nearest,
        0.125,
        DataType::F32,
        vec![None],
        Some(0.0),
    )
    .unwrap()
    .with_grid_invariance(false);
    let back = Transformer::new(&polar, &geographic).unwrap();
    // The source row of the point (154, y) of the grid, 154 being the pole's column.
    let row = |y: f64| {
        let (_, lat) = back.transform(-3_850_000.0 + 154.0 * 25_000.0, 5_850_000.0 - y * 25_000.0).unwrap();
        ((90.0 - lat) / 0.01).floor() as usize
    };
    // The pole is at the corner of pixels (153, 233) and (154, 234).
    let (_, sy, _, _) = rw.source_window((102, 214, 100, 20)).unwrap();
    assert!(sy <= row(233.5), "on the edge, between two sampled points: rows from {sy}, the centres' line's is {}", row(233.5));
    let (_, sy, _, _) = rw.source_window((104, 214, 100, 20)).unwrap();
    assert_eq!(sy, 0, "on the edge, on a sampled point");
    let (_, sy, _, _) = rw.source_window((102, 211, 100, 20)).unwrap();
    assert!(sy <= row(230.5), "3 pixels past the edge: rows from {sy}, the centres' line's is {}", row(230.5));
    let (_, sy, _, _) = rw.source_window((102, 210, 100, 20)).unwrap();
    assert!(sy <= row(229.5) && sy > row(230.0), "4 pixels past the edge: rows from {sy}, the centres' line's is {}", row(229.5));
}

/// Regions of sheared grids in NSIDC's north CRS (EPSG:3413), with the North Pole beside each
/// of their four edges. Each grid steps 25 km east from column to column and 25 km south from
/// row to row, and one of its axes is sheared by 25 km: its rows step east as they step south
/// (the pole above or below a region of 100 x 20 pixels), or its columns step south as they
/// step east (the pole left or right of a region of 20 x 100). The pixel centre nearest the
/// pole is 37.5 km from it, or 39.5 km beside the bottom and right edges, where the point
/// nearest the pole of the box through the centres lies between two of them. The pole clamped
/// per axis is 53 km from it, in a source row farther from the pole. From longitude and
/// latitude sources from 90° N to 70° N, in both samplings, the window reaches the source row
/// of the nearest centre (0.01° and 0.05° pixels), and by nearest neighbour every pixel of the
/// region is written (0.05° pixels).
#[test]
fn a_source_window_reaches_the_pixel_centre_nearest_a_pole_beside_a_sheared_grid() {
    let geographic = SpatialRef::from_epsg(4326).unwrap();
    let polar = SpatialRef::from_epsg(3413).unwrap();
    let back = Transformer::new(&polar, &geographic).unwrap();
    // A geotransform's steps (its terms 1, 2, 4 and 5): rows sheared east, or columns south.
    let (rows_sheared, columns_sheared) = ([25_000.0, 25_000.0, 0.0, -25_000.0], [25_000.0, 0.0, -25_000.0, -25_000.0]);
    // The edge, the steps, the pole's pixel position, the region, the pixel centre nearest the
    // pole, and the pole clamped per axis.
    for (edge, [g1, g2, g4, g5], (u0, v0), region, nearest, clamped) in [
        ("top", rows_sheared, (49.0, -1.0), (0, 0, 100, 20), (47.5, 0.5), (49.0, 0.5)),
        ("left", columns_sheared, (-1.0, 49.0), (0, 0, 20, 100), (0.5, 47.5), (0.5, 49.0)),
        ("bottom", rows_sheared, (47.5, 21.0), (0, 0, 100, 20), (48.5, 19.5), (47.5, 19.5)),
        ("right", columns_sheared, (21.0, 47.5), (0, 0, 20, 100), (19.5, 48.5), (19.5, 47.5)),
    ] {
        let dst_gt = [-(u0 * g1 + v0 * g2), g1, g2, -(u0 * g4 + v0 * g5), g4, g5];
        // The source row, in pixels of `res` degrees, of the point (u, v) of the grid.
        let row = |(u, v): (f64, f64), res: f64| {
            let (x, y) = (dst_gt[0] + u * g1 + v * g2, dst_gt[3] + u * g4 + v * g5);
            ((90.0 - back.transform(x, y).unwrap().1) / res).floor() as usize
        };
        for (grid_invariant, sampling) in SAMPLINGS {
            for res in [0.01, 0.05] {
                let near = row(nearest, res);
                assert!(row(clamped, res) > near, "{edge}, {res}° pixels: the pole clamped per axis lies in row {}", row(clamped, res));
                let rw = RegionWarp::new(
                    ((360.0 / res).round() as usize, (20.0 / res).round() as usize),
                    [-180.0, res, 0.0, 90.0, 0.0, -res],
                    &geographic,
                    &polar,
                    dst_gt,
                    Resampling::Nearest,
                    0.125,
                    DataType::F32,
                    vec![None],
                    Some(0.0),
                )
                .unwrap()
                .with_grid_invariance(grid_invariant);
                let (sx, sy, sw, sh) = rw.source_window(region).unwrap();
                assert!(sy <= near, "{edge}, {sampling}, {res}° pixels: rows from {sy}, the nearest centre's is {near}");
                if res == 0.05 {
                    // Each source pixel holds its row plus one.
                    let data: Vec<f32> = (0..sw * sh).map(|k| (sy + k / sw + 1) as f32).collect();
                    let (_, written) = rw.warp(region, (sx, sy, sw, sh), &RasterData::F32(data), None, 0.0, false).unwrap();
                    let unwritten = written.iter().filter(|w| !**w).count();
                    assert_eq!(unwritten, 0, "{edge}, {sampling}, {res}° pixels: {unwritten} of the region's 2000 pixels unwritten");
                }
            }
        }
    }
}

/// A region with no column or no row has no pixel centre for its window to reach a pole for.
/// In NSIDC's north grid (EPSG:3413, 25 km pixels), which has the North Pole as a point, from
/// a longitude and latitude source of 1° pixels from 90° N to 30° N, such regions through the
/// pole, beside it and away from it get a source window by every resampling in the
/// chunk-dependent sampling (`grid_invariant: false`), rather than a panic. In the stable
/// sampling, which bounds each pixel's own kernel or footprint, they get none, but by `sum`.
/// The window is the one the points sampled along the region's edges give: the region with no
/// column along the meridian through the pole (x = 0), from 34 pixels above the pole to 16
/// below it, holds two longitudes, 135° E above the pole and 45° W below it, and by nearest
/// neighbour its window holds their source columns, 135 to 315, and no other.
#[test]
fn an_empty_region_of_a_grid_holding_a_pole_is_planned_without_a_panic() {
    let geographic = SpatialRef::from_epsg(4326).unwrap();
    let polar = SpatialRef::from_epsg(3413).unwrap();
    let dst_gt = [-3_850_000.0, 25_000.0, 0.0, 5_850_000.0, 0.0, -25_000.0];
    for (grid_invariant, sampling) in SAMPLINGS {
        for m in [
            Resampling::Nearest,
            Resampling::Bilinear,
            Resampling::Cubic,
            Resampling::CubicSpline,
            Resampling::Lanczos,
            Resampling::Average,
            Resampling::Rms,
            Resampling::Mode,
            Resampling::Min,
            Resampling::Max,
            Resampling::Med,
            Resampling::Q1,
            Resampling::Q3,
            Resampling::Sum,
        ] {
            let rw = RegionWarp::new(
                (360, 60),
                [-180.0, 1.0, 0.0, 90.0, 0.0, -1.0],
                &geographic,
                &polar,
                dst_gt,
                m,
                0.125,
                DataType::F32,
                vec![None],
                Some(0.0),
            )
            .unwrap()
            .with_grid_invariance(grid_invariant);
            // Exercise the internal planner's pole guard even though the public API
            // now short-circuits empty regions before constructing a context.
            let source_window = |(x, y, w, h)| rw.context().source_window(x, y, w, h).map(|(x, y, w, h, ..)| (x, y, w, h));
            // The pole is at the corner of pixels (153, 233) and (154, 234).
            for region in [(154, 200, 0, 50), (100, 234, 50, 0), (154, 234, 0, 0), (0, 0, 0, 448), (0, 0, 304, 0), (10, 10, 0, 10)] {
                let window = source_window(region);
                assert_eq!(window.is_some(), !grid_invariant || m == Resampling::Sum, "{sampling}, {m:?}, region {region:?}: {window:?}");
            }
            if !grid_invariant && m == Resampling::Nearest {
                assert_eq!(source_window((154, 200, 0, 50)), Some((135, 0, 180, 8)), "{sampling}: along the meridian");
            }
        }
    }
}

/// A region of an NSIDC north grid (EPSG:3413, 25 km pixels) in the chunk-dependent sampling
/// (`grid_invariant: false`), from a longitude and latitude source of 1° pixels from 90° N to
/// 30° N, with the pole on a corner or on an edge of the region, exactly, a ten-millionth of a
/// pixel inside it, or a hundred-thousandth of a pixel inside it. A pole less than a millionth
/// of a pixel inside counts as on the corner or the edge: the window reaches the pole's row,
/// but not every column (with the pole exactly on them, the columns of the longitudes the
/// region holds: a quarter of them past the corner, half past the edge). Farther inside, the
/// window reaches every column.
#[test]
fn a_source_window_reads_every_column_only_for_a_pole_inside_its_region() {
    let geographic = SpatialRef::from_epsg(4326).unwrap();
    let polar = SpatialRef::from_epsg(3413).unwrap();
    // The pole lands on (154 + d, 234 + d): the top-left corner of the region (154, 234, 100,
    // 100), whose pixels lie between 45° W and 45° E, and the middle of the top edge of (104,
    // 234, 100, 100), between 135° W and 45° E, for d = 0.
    for (d, inside) in [(0.0, false), (1e-7, false), (1e-5, true)] {
        let dst_gt = [-3_850_000.0 - d * 25_000.0, 25_000.0, 0.0, 5_850_000.0 + d * 25_000.0, 0.0, -25_000.0];
        let rw = RegionWarp::new(
            (360, 60),
            [-180.0, 1.0, 0.0, 90.0, 0.0, -1.0],
            &geographic,
            &polar,
            dst_gt,
            Resampling::Nearest,
            0.125,
            DataType::F32,
            vec![None],
            Some(0.0),
        )
        .unwrap()
        .with_grid_invariance(false);
        for (region, part) in [((154, 234, 100, 100), "corner"), ((104, 234, 100, 100), "edge")] {
            let (sx, sy, sw, _, _, raw_w, _) = rw.context().source_window(region.0, region.1, region.2, region.3).unwrap();
            if inside {
                assert_eq!((sx, sy, sw, raw_w), (0, 0, 360, 360.0), "{d} px inside the {part}");
            } else {
                assert!(sy == 0 && sw < 360 && raw_w < 360.0, "{d} px inside the {part}: rows from {sy}, {sw} columns ({raw_w})");
            }
        }
    }
}

/// A pole the output has as a line, as an equidistant cylindrical grid (EPSG:4087) has, adds
/// no column to a window in the chunk-dependent sampling (`grid_invariant: false`): a region
/// holding a point of it reads the columns of the longitudes it holds, from a longitude and
/// latitude source of 1° pixels from 0° to 90° E and from 90° N to the equator, not every
/// column.
#[test]
fn a_source_window_reads_no_more_columns_for_a_pole_the_output_has_as_a_line() {
    let geographic = SpatialRef::from_epsg(4326).unwrap();
    let cylindrical = SpatialRef::from_epsg(4087).unwrap();
    // 100 km pixels from 1,000 km west of the prime meridian and 500 km north of the pole's
    // line (10,002 km): the region (0, 0, 40, 20) holds the pole's point at 0° (pixel 10, 5)
    // and the longitudes from 9° W to 27° E.
    let rw = RegionWarp::new(
        (90, 90),
        [0.0, 1.0, 0.0, 90.0, 0.0, -1.0],
        &geographic,
        &cylindrical,
        [-1_000_000.0, 100_000.0, 0.0, 10_500_000.0, 0.0, -100_000.0],
        Resampling::Nearest,
        0.125,
        DataType::F32,
        vec![None],
        Some(0.0),
    )
    .unwrap()
    .with_grid_invariance(false);
    let (sx, sy, sw, _) = rw.source_window((0, 0, 40, 20)).unwrap();
    assert!(sx == 0 && sy == 0 && sw < 40, "columns {sx} to {}, rows from {sy}", sx + sw);
}

/// The poles extend the estimated source window only in the chunk-dependent sampling
/// (`grid_invariant: false`), and not for a `sum`. In the stable sampling, which bounds each
/// pixel's own kernel or footprint and uses the estimate only to size its memory chunks, and
/// for a `sum`, which bounds every corner of its footprints in both samplings, the estimate is
/// bounded as before. NSIDC's north grid (EPSG:3413, 25 km pixels), with the North Pole on
/// the centre of pixel (154, 234), from a longitude and latitude source of 0.01° pixels from
/// 90° N to the equator (so that the grid's rows span less than 90% of the source's, which
/// the estimate would read whole): the whole grid's estimate starts at the pole's row for
/// nearest neighbour in the chunk-dependent sampling; in the stable sampling, at the source
/// row the points sampled along the grid's edges reach (56.38° N, row 3362); for a `sum`, in
/// both samplings, at the rows of the corners nearest the pole, 0.16° from it, less the
/// estimate's margin of two.
#[test]
fn a_window_estimate_reaches_a_pole_only_for_the_chunk_dependent_samplings_kernels_other_than_sum() {
    let geographic = SpatialRef::from_epsg(4326).unwrap();
    let polar = SpatialRef::from_epsg(3413).unwrap();
    let dst_gt = [-3_862_500.0, 25_000.0, 0.0, 5_862_500.0, 0.0, -25_000.0];
    let first_row = |resampling: Resampling, grid_invariant: bool| {
        let rw = RegionWarp::new(
            (36_000, 9_000),
            [-180.0, 0.01, 0.0, 90.0, 0.0, -0.01],
            &geographic,
            &polar,
            dst_gt,
            resampling,
            0.125,
            DataType::F32,
            vec![None],
            Some(0.0),
        )
        .unwrap()
        .with_grid_invariance(grid_invariant);
        rw.context().estimate_source_window(0, 0, 304, 448).unwrap().1
    };
    let rows = [
        first_row(Resampling::Nearest, false),
        first_row(Resampling::Nearest, true),
        first_row(Resampling::Sum, false),
        first_row(Resampling::Sum, true),
    ];
    assert_eq!(rows, [0, 3362, 14, 14], "nearest neighbour, chunk-dependent and stable; sum, chunk-dependent and stable");
}

/// Worlds in projected CRSs warped into NSIDC's north grid, whose interior holds the North
/// Pole: in Mercator (EPSG:3857, to 85.05° N and S), which takes the pole beyond its edge,
/// and in Eckert IV (ESRI:54012), which takes it to a line, its first row. In both samplings
/// (`SAMPLINGS`), every pixel the source covers is written (for Eckert IV, north of 50° N: by
/// the 180° meridian, where it splits the world, 52 pixels at the grid's left edge, at 43° N,
/// are not, whatever the poles); in the chunk-dependent one, the source window of the grid
/// starts at the source's first row and, for Mercator, is no taller than the rows it reads.
#[test]
fn a_projected_source_warped_into_a_polar_grid_is_written_up_to_its_edge() {
    const EDGE: f64 = 20_037_508.342_789_244;
    // Eckert IV's extent: 4 pi R / sqrt(pi (4 + pi)) wide each side of its central meridian
    // and 2 sqrt(pi / (4 + pi)) R high each side of the equator, R = 6,378,137 m.
    let (r, pi) = (6_378_137.0, std::f64::consts::PI);
    let (eck_x, eck_y) = (4.0 * pi * r / (pi * (4.0 + pi)).sqrt(), 2.0 * (pi / (4.0 + pi)).sqrt() * r);
    let worlds = [
        ("Mercator", SpatialRef::from_epsg(3857).unwrap(), (400, 400), [-EDGE, EDGE / 200.0, 0.0, EDGE, 0.0, -EDGE / 200.0]),
        ("Eckert IV", SpatialRef::from_esri(54012).unwrap(), (400, 200), [-eck_x, eck_x / 200.0, 0.0, eck_y, 0.0, -eck_y / 100.0]),
    ];
    let polar = SpatialRef::from_epsg(3413).unwrap();
    let (origin, size) = ((-3_850_000.0, 5_850_000.0), (304, 448));
    let dst_gt = [origin.0, 25_000.0, 0.0, origin.1, 0.0, -25_000.0];
    for (label, srs, (cols, rows), gt) in worlds {
        let src = typed_raster(DataType::F32, cols, rows, gt, 3857, |_, r| (r + 1) as f64);
        let back = Transformer::new(&polar, &srs).unwrap();
        let geographic = Transformer::new(&polar, &SpatialRef::from_epsg(4326).unwrap()).unwrap();
        for (grid_invariant, sampling) in SAMPLINGS {
            let o = WarpOptions {
                src_srs: Some(srs.clone()),
                dst_srs: Some(polar.clone()),
                dst_transform: Some(dst_gt),
                size: Some(size),
                resampling: Resampling::Nearest,
                dst_nodata: Nodata::Values(vec![0.0]),
                grid_invariant,
                ..Default::default()
            };
            let out = warp(&[&src], &o).unwrap().raster.data.to_f64_vec();
            let (mut covered, mut unwritten) = (0, 0);
            for (k, v) in out.iter().enumerate() {
                let (x, y) = (origin.0 + ((k % size.0) as f64 + 0.5) * 25_000.0, origin.1 - ((k / size.0) as f64 + 0.5) * 25_000.0);
                let north_of_50 = geographic.transform(x, y).is_ok_and(|(_, lat)| lat >= 50.0);
                if back.transform(x, y).is_ok_and(|(sx, sy)| sx.abs() < gt[0].abs() && sy.abs() < gt[3])
                    && (label == "Mercator" || north_of_50)
                {
                    covered += 1;
                    unwritten += usize::from(*v == 0.0);
                }
            }
            assert!(covered > 0 && unwritten == 0, "{sampling}, {label}: {unwritten} of the {covered} pixels the source covers unwritten");
        }
        let rw = RegionWarp::new((cols, rows), gt, &srs, &polar, dst_gt, Resampling::Nearest, 0.125, DataType::F32, vec![None], Some(0.0))
            .unwrap()
            .with_grid_invariance(false);
        let (_, sy, _, sh, _, _, raw_h) = rw.context().source_window(0, 0, size.0, size.1).unwrap();
        assert_eq!(sy, 0, "chunk-dependent, {label}: the first row of the grid's source window");
        if label == "Mercator" {
            assert!(raw_h <= sh as f64, "chunk-dependent, {label}: the window's bounds are {raw_h} rows tall, it reads {sh}");
        }
    }
}

/// Where a change of CRS bends the output's rows across the source's grid, the corners of a
/// `sum`'s output pixels do not depend on the chunks the output is warped in: in two chunks,
/// and in chunks of other shapes under smaller memory limits, the output is the same, bit for
/// bit, with the default error threshold and with one of 4 pixels.
#[test]
fn sum_across_a_reprojection_is_the_same_whatever_the_chunks() {
    // Half-degree pixels over 60 degrees of longitude and 40 of latitude, to a polar
    // stereographic grid: along its rows, longitude and latitude vary far from linearly.
    let ds = raster(120, 80, [-120.0, 0.5, 0.0, 70.0, 0.0, -0.5], 4326, |c, r| ((c * 7 + r * 13) % 50) as f64 + 0.25);
    let polar = SpatialRef::from_epsg(3413).unwrap();
    for error_threshold in [0.125, 4.0] {
        let warped = |memory_limit: f64| {
            let o = WarpOptions {
                dst_srs: Some(polar.clone()),
                resolution: Some((40000.0, 40000.0)),
                resampling: Resampling::Sum,
                output_type: Some(DataType::F64),
                dst_nodata: Nodata::Values(vec![f64::NAN]),
                memory_limit,
                error_threshold,
                ..Default::default()
            };
            warp(&[&ds], &o).unwrap().raster.data.to_f64_vec()
        };
        let whole = warped(64.0 * 1024.0 * 1024.0);
        for memory_limit in [40000.0, 6000.0] {
            let chunked = warped(memory_limit);
            let differ: Vec<f64> =
                whole.iter().zip(&chunked).filter(|(a, b)| a.to_bits() != b.to_bits()).map(|(a, b)| (a - b).abs()).collect();
            assert!(
                differ.is_empty(),
                "error threshold {error_threshold}, {memory_limit} bytes: {} pixels differ, by up to {}",
                differ.len(),
                differ.iter().fold(0.0f64, |m, d| m.max(*d))
            );
        }
    }
}

#[test]
fn grid_configuration_warns_and_falls_back_for_unknown_values() {
    for (value, expected, warns) in [("GDAL", false, false), (" gdal ", false, false), ("STABLE", true, false), ("gdl", true, true)] {
        let _ = crate::warnings::take();
        crate::config::push_scope(std::collections::HashMap::from([("TERRIO_WARP_GRID".into(), Some(value.into()))]));
        let actual = grid_invariant_configured();
        let warnings = crate::warnings::take();
        crate::config::pop_scope();
        assert_eq!(actual, expected, "{value}");
        assert_eq!(!warnings.is_empty(), warns, "{value}: {warnings:?}");
        if warns {
            assert!(warnings[0].contains("not GDAL or STABLE"));
        }
    }
}

#[test]
fn kernel_version_configuration_warns_and_falls_back_for_unknown_values() {
    for (value, expected, warns) in [
        (None, KernelVersion::Gdal313, false),
        (Some("3.12"), KernelVersion::Gdal312, false),
        (Some(" 3.13 "), KernelVersion::Gdal313, false),
        (Some("9.99"), KernelVersion::Gdal313, true),
    ] {
        let _ = crate::warnings::take();
        crate::config::push_scope(std::collections::HashMap::from([(GDAL_COMPAT_OPTION.into(), value.map(Into::into))]));
        let actual = KernelVersion::configured();
        let warnings = crate::warnings::take();
        crate::config::pop_scope();
        assert_eq!(actual, expected, "{value:?}");
        assert_eq!(!warnings.is_empty(), warns, "{value:?}: {warnings:?}");
        if warns {
            assert!(warnings[0].contains("GDAL 3.13 behavior is used"), "{warnings:?}");
        }
    }
}

/// With stable sampling (`grid_invariant: true`), each method's pixels in about 15 chunks and in
/// more than 100 are within 1e-7 of those in one chunk, in both kernel versions, with the
/// coordinates transformed exactly and interpolated.
///
/// One test for each version: together they take more than 30 s on a slow CI runner.
fn reprojected_samples_are_invariant_to_memory_chunks(version: KernelVersion) {
    let ds = raster(120, 80, [-120.0, 0.5, 0.0, 70.0, 0.0, -0.5], 4326, |c, r| ((c * 7 + r * 13) % 50) as f64 + 0.25);
    let polar = SpatialRef::from_epsg(3413).unwrap();
    let methods = [
        Resampling::Nearest,
        Resampling::Bilinear,
        Resampling::Cubic,
        Resampling::CubicSpline,
        Resampling::Lanczos,
        Resampling::Average,
        Resampling::Rms,
        Resampling::Mode,
        Resampling::Min,
        Resampling::Max,
        Resampling::Med,
        Resampling::Q1,
        Resampling::Q3,
        Resampling::Sum,
    ];
    for error_threshold in [0.0, 0.125] {
        for resampling in methods {
            let warped = |memory_limit: f64| {
                let options = WarpOptions {
                    dst_srs: Some(polar.clone()),
                    resolution: Some((80000.0, 80000.0)),
                    resampling,
                    output_type: Some(DataType::F64),
                    dst_nodata: Nodata::Values(vec![f64::NAN]),
                    memory_limit,
                    error_threshold,
                    kernel_version: version,
                    grid_invariant: true,
                    ..Default::default()
                };
                warp(&[&ds], &options).unwrap().raster.data.to_f64_vec()
            };
            let whole = warped(64.0 * 1024.0 * 1024.0);
            for memory_limit in [20000.0, 3000.0] {
                let chunked = warped(memory_limit);
                assert_eq!(whole.len(), chunked.len());
                for (i, (&a, &b)) in whole.iter().zip(&chunked).enumerate() {
                    assert!(
                        (a.is_nan() && b.is_nan()) || (a - b).abs() < 1e-7,
                        "{version:?} {resampling:?}, et={error_threshold}, memory={memory_limit}, pixel {i}: {a} != {b}"
                    );
                }
            }
        }
    }
}

#[test]
fn reprojected_samples_are_invariant_to_memory_chunks_gdal312() {
    reprojected_samples_are_invariant_to_memory_chunks(KernelVersion::Gdal312);
}

#[test]
fn reprojected_samples_are_invariant_to_memory_chunks_gdal313() {
    reprojected_samples_are_invariant_to_memory_chunks(KernelVersion::Gdal313);
}

/// Through the RPCs of a source and a DEM, whose long rows of points sample the DEM together,
/// a `sum` does not depend on the chunks either: in one chunk and in many, with the corners
/// transformed exactly and interpolated, the output is the same, bit for bit.
fn sum_through_rpcs_and_a_dem_is_the_same_whatever_the_chunks(error_thresholds: &[f64]) {
    use super::super::rpc::{RpcOptions, tests};
    let dir = tempfile::tempdir().unwrap();
    let dem = tests::dem(dir.path()).to_str().unwrap().to_string();
    let mut src = raster(100, 100, [0.0, 1.0, 0.0, 100.0, 0.0, -1.0], 4326, |c, r| ((c * 7 + r * 13) % 50) as f64 + 0.25);
    src.has_nodata = false;
    for &error_threshold in error_thresholds {
        let warped = |memory_limit: f64| {
            let o = WarpOptions {
                rpc: Some(tests::rpc()),
                rpc_options: RpcOptions {
                    dem: Some(dem.clone()),
                    height: Some(10.0),
                    height_scale: 10.0,
                    // Beyond the DEM, which the batches of corners reach: else they fail
                    // there, and every corner is transformed exactly.
                    dem_missing_value: Some(0.0),
                    ..Default::default()
                },
                resampling: Resampling::Sum,
                output_type: Some(DataType::F64),
                dst_nodata: Nodata::Values(vec![f64::NAN]),
                memory_limit,
                error_threshold,
                ..Default::default()
            };
            warp(&[&src], &o).unwrap().raster.data.to_f64_vec()
        };
        let whole = warped(64.0 * 1024.0 * 1024.0);
        for memory_limit in [40000.0, 6000.0] {
            let differ = whole.iter().zip(&warped(memory_limit)).filter(|(a, b)| a.to_bits() != b.to_bits()).count();
            assert_eq!(differ, 0, "error threshold {error_threshold}, {memory_limit} bytes");
        }
    }
}

// Two tests, so that neither is over the 30 s after which `.config/nextest.toml` lists it as slow.
#[test]
fn sum_through_rpcs_and_a_dem_is_the_same_whatever_the_chunks_exact() {
    sum_through_rpcs_and_a_dem_is_the_same_whatever_the_chunks(&[0.0]);
}

#[test]
fn sum_through_rpcs_and_a_dem_is_the_same_whatever_the_chunks_interpolated() {
    sum_through_rpcs_and_a_dem_is_the_same_whatever_the_chunks(&[0.125, 4.0]);
}

/// The shares of a `sum` footprint's pixels, computed a few rows at a time, are the same, bit
/// for bit, whichever rows are computed together: one at a time, or the footprint split in two
/// anywhere. Footprints on every path: axis-aligned rectangles, pixels turned by a few degrees
/// inside the window, quadrilaterals within 2 x 2 pixels, and others (turned further, with
/// their corners moved, or running past the window).
#[test]
fn sum_shares_are_the_same_whatever_rows_are_computed_together() {
    // xorshift: a fixed sequence of numbers in [0, 1).
    let mut state = 0x2545_f491_4f6c_dd1d_u64;
    let mut random = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state >> 11) as f64 / (1u64 << 53) as f64
    };
    let (sw, sh) = (24, 20);
    let mut paths = [0; 4];
    for case in 0..800 {
        // A pixel of side `s` turned by `degrees` around `(cx, cy)`, its corners moved by up to
        // half of `moved` along each axis: half of them smaller than 1.5 source pixels.
        let (cx, cy) = (random() * 34.0 - 5.0, random() * 30.0 - 5.0);
        let s = if case % 2 == 0 { 0.2 + random() * 1.3 } else { 0.3 + random() * 12.0 };
        let degrees = match case % 3 {
            0 => 0.0,
            1 => random() * 4.0 - 2.0,
            _ => random() * 360.0,
        };
        let moved = if case % 4 == 3 { random() * 2.0 } else { 0.0 };
        let (sin, cos) = f64::to_radians(degrees).sin_cos();
        let q = [(-0.5, -0.5), (0.5, -0.5), (0.5, 0.5), (-0.5, 0.5)].map(|(u, v)| {
            (cx + s * (u * cos - v * sin) + moved * (random() - 0.5), cy + s * (u * sin + v * cos) + moved * (random() - 0.5))
        });
        let Some(f) = SumFootprint::new(q, sw, sh) else {
            continue;
        };
        paths[match f.shares {
            Shares::Rectangle => 0,
            Shares::Clean(_) => 1,
            Shares::Block(_) => 2,
            Shares::General(_) => 3,
            Shares::Angular(_) => unreachable!("sum footprints keep their quadrilateral geometry"),
        }] += 1;
        let nx = f.cols.1 - f.cols.0;
        let (mut whole, mut part) = (Vec::new(), Vec::new());
        f.shares(f.rows, &mut whole);
        assert_eq!(whole.len(), nx * (f.rows.1 - f.rows.0), "{q:?}");
        let rows = f.rows.0..f.rows.1;
        let together = rows.clone().map(|r| (r, r + 1)).chain(rows.flat_map(|r| [(f.rows.0, r + 1), (r, f.rows.1)]));
        for (r0, r1) in together {
            f.shares((r0, r1), &mut part);
            let want = &whole[(r0 - f.rows.0) * nx..(r1 - f.rows.0) * nx];
            let same = part.len() == want.len() && part.iter().zip(want).all(|(a, b)| a.to_bits() == b.to_bits());
            assert!(same, "{q:?}, rows {r0}..{r1}: {part:?}, not {want:?}");
        }
    }
    assert!(paths.iter().all(|n| *n >= 20), "footprints on each path: {paths:?}");
}

/// A `sum` adds the valid source pixels of a footprint row after row, each row from the left,
/// as before shares were computed a few rows at a time: a 1 x 1 output over 6000 x 200 pixels,
/// whose shares take two blocks of rows, holds the sum of the pixels in that order, bit for
/// bit, warped in memory, read whole, and read in strips of two heights. The pixels are
/// Float64, whose sum rounds, so that added in another order, it differs.
#[test]
fn a_sum_adds_a_footprint_row_after_row_whatever_its_blocks_and_strips() {
    let dir = tempfile::tempdir().unwrap();
    let gt = [500000.0, 30.0, 0.0, 4000000.0, 0.0, -30.0];
    let ds = typed_raster(DataType::F64, 6000, 200, gt, 32610, |c, r| ((c * 7 + r * 13) % 251) as f64 * 0.1 + 0.37);
    let expected = ds.raster.data.to_f64_vec().iter().fold(0.0, |sum, v| sum + v);
    let path = dir.path().join("src.tif").to_str().unwrap().to_string();
    crate::write_raster_dataset(&ds, &path, &Default::default()).unwrap();
    let o = |memory_limit| WarpOptions {
        size: Some((1, 1)),
        resampling: Resampling::Sum,
        output_type: Some(DataType::F64),
        memory_limit,
        ..Default::default()
    };
    let mut got = vec![("in memory".to_string(), warp(&[&ds], &o(64.0 * 1024.0 * 1024.0)).unwrap().raster.data.to_f64_vec()[0])];
    for memory_limit in [64.0 * 1024.0 * 1024.0, 2_000_000.0, 300_000.0] {
        let out = warp_lazy(&mut crate::open_raster_lazy(&path).unwrap(), &o(memory_limit)).unwrap();
        got.push((format!("read within {memory_limit} bytes"), out.raster.data.to_f64_vec()[0]));
    }
    for (how, sum) in got {
        assert_eq!(sum.to_bits(), expected.to_bits(), "{how}: {sum}, not {expected}");
    }
}

/// A `sum` chunk whose source window's working memory exceeds the limit (an output of 2 x 2
/// pixels or fewer, which is not split into smaller chunks) reads and sums its window a strip
/// of rows at a time, as many rows as fit the limit, and its pixels are the same, bit for bit,
/// as from the whole window, whatever the strips' height: in the source's CRS and across a
/// change of CRS, with output pixels turned on the source's grid, for two bands with nodata
/// pixels and for a source with its own mask; read lazily, and, for north-up outputs, streamed
/// to a file and through a serialized warped VRT.
#[test]
fn a_coarse_sum_reads_its_source_a_strip_at_a_time_with_the_same_pixels() {
    let dir = tempfile::tempdir().unwrap();
    let (cols, rows, gt) = (300, 200, [500000.0, 30.0, 0.0, 4000000.0, 0.0, -30.0]);
    let value = |b: usize, c: usize, r: usize| {
        if (c + 3 * r + b).is_multiple_of(97) { -9999.0 } else { ((c * 7 + r * 13 + b * 5) % 50) as f64 + 0.25 }
    };
    let cfg = RasterConfig {
        cols,
        rows,
        bands: 2,
        x_min: gt[0],
        y_min: gt[3] + gt[5] * rows as f64,
        cell_size: gt[1],
        cell_size_y: Some(-gt[5]),
        nodata: -9999.0,
        data_type: DataType::F32,
        crs: crate::raster::CrsInfo::from_epsg(32610),
        metadata: vec![],
    };
    let data = (0..2).flat_map(|b| (0..rows).flat_map(move |r| (0..cols).map(move |c| value(b, c, r)))).collect();
    let mut ds = RasterDataset::new(Raster::from_data(cfg, data).unwrap(), false);
    ds.has_nodata = true;
    let nodata = dir.path().join("nodata.tif").to_str().unwrap().to_string();
    crate::write_raster_dataset(&ds, &nodata, &Default::default()).unwrap();
    // The same pixels without a nodata value, every 89th left out by the source's own mask.
    let mut unmasked = ds.clone();
    unmasked.has_nodata = false;
    let mask = (0..cols * rows).map(|i| if i % 89 == 0 { 0 } else { 255 }).collect();
    let masked = dir.path().join("masked.tif").to_str().unwrap().to_string();
    crate::write_raster_dataset(&unmasked, &masked, &crate::RasterWriteOptions { mask: Some(mask), ..Default::default() }).unwrap();
    let geographic = SpatialRef::from_epsg(4326).unwrap();
    // 2 x 2 output pixels of 2500 m inside the source, turned by 0.2 degrees (less than a source
    // pixel along each side) and by 20 degrees.
    let turned = |degrees: f64| {
        let (s, c) = degrees.to_radians().sin_cos();
        [501000.0, 2500.0 * c, 2500.0 * s, 3999500.0, 2500.0 * s, -2500.0 * c]
    };
    let grids = [
        ("1 x 1", WarpOptions { size: Some((1, 1)), ..Default::default() }),
        ("2 x 2", WarpOptions { size: Some((2, 2)), ..Default::default() }),
        ("2 x 2 turned by 0.2 degrees", WarpOptions { dst_transform: Some(turned(0.2)), size: Some((2, 2)), ..Default::default() }),
        ("2 x 2 turned by 20 degrees", WarpOptions { dst_transform: Some(turned(20.0)), size: Some((2, 2)), ..Default::default() }),
        ("1 x 1 in EPSG:4326", WarpOptions { dst_srs: Some(geographic.clone()), size: Some((1, 1)), ..Default::default() }),
        ("2 x 2 in EPSG:4326", WarpOptions { dst_srs: Some(geographic.clone()), size: Some((2, 2)), ..Default::default() }),
    ];
    let bits = |ds: RasterDataset| ds.raster.data.to_f64_vec().iter().map(|v| v.to_bits()).collect::<Vec<_>>();
    for (path, source) in [(&nodata, "nodata values"), (&masked, "a mask")] {
        for (grid, base) in &grids {
            let o =
                |memory_limit| WarpOptions { resampling: Resampling::Sum, output_type: Some(DataType::F64), memory_limit, ..base.clone() };
            // The output, and the pixels of each window read.
            let warped = |memory_limit| {
                let mut lazy = crate::open_raster_lazy(path).unwrap();
                let mut counted = Counted { raster: &mut lazy, reads: Vec::new() };
                let out = warp_sources(&mut [&mut counted], &o(memory_limit)).unwrap();
                (bits(out), counted.reads.iter().map(|(_, pixels)| *pixels).collect::<Vec<_>>())
            };
            let (whole, reads) = warped(64.0 * 1024.0 * 1024.0);
            assert_eq!(reads.len(), 1, "{source}, {grid}: the whole window at once");
            if path == &nodata {
                assert_eq!(bits(warp(&[&ds], &o(64.0 * 1024.0 * 1024.0)).unwrap()), whole, "{grid}: in memory");
            }
            for memory_limit in [100_000.0, 20_000.0, 5_000.0] {
                let (strips, strip_reads) = warped(memory_limit);
                // Two bands of 8 bytes in the working type: each strip's pixels within the limit,
                // and each pixel of the window read once.
                let fits = strip_reads.iter().all(|pixels| (16 * pixels) as f64 <= memory_limit);
                assert!(strip_reads.len() > 1 && fits, "{source}, {grid}, {memory_limit} bytes: {strip_reads:?}");
                assert_eq!(strip_reads.iter().sum::<usize>(), reads[0], "{source}, {grid}, {memory_limit} bytes");
                assert_eq!(strips, whole, "{source}, {grid}, {memory_limit} bytes");
                for name in ["streamed.tif", "serialized.vrt"].into_iter().filter(|_| base.dst_transform.is_none()) {
                    let out = dir.path().join(name).to_str().unwrap().to_string();
                    warp_to_path(std::slice::from_ref(path), &o(memory_limit), &out, &Default::default()).unwrap();
                    let read = crate::open_raster_lazy(&out).unwrap().read().unwrap();
                    assert_eq!(bits(read), whole, "{source}, {grid}, {memory_limit} bytes: {name}");
                }
            }
        }
    }
}

/// Larger source/conversion storage must split the output before choosing strips. The
/// planning-only header avoids allocating the 2600-square input or millions of footprints.
#[test]
fn sum_chunk_planning_counts_read_buffers_before_allocating_footprints() {
    let gt = [500000.0, 1.0, 0.0, 4000000.0, 0.0, -1.0];
    for (dtype, source_bytes) in [(DataType::F32, 8), (DataType::F32, 13), (DataType::F64, 12)] {
        let mut header = raster(1, 1, gt, 32610, |_, _| 1.0);
        header.raster.cols = 2600;
        header.raster.rows = 2600;
        let source_type = if source_bytes == 8 { DataType::F64 } else { dtype };
        header.raster.data_type = source_type;
        header.raster.data = RasterData::new_filled(source_type, 0, 0.0);
        header.set_geo_transform(gt);
        header.has_nodata = false;
        let options = WarpOptions { resampling: Resampling::Sum, output_type: Some(dtype), ..Default::default() };
        let plan = Plan::new(&[&header], &options).unwrap();
        let transform = plan.transformer(0).unwrap();
        let (context, chunks, _) = plan.context(0, &transform, &options, Held::Window(source_bytes), &mut Vec::new());
        assert!(chunks.len() > 1, "{dtype:?}, {source_bytes} source bytes: output was not split");
        for chunk in chunks {
            assert!(context.sum_strip_rows(&chunk) == chunk.sh || (chunk.dw <= 2 && chunk.dh <= 2));
        }
    }
}

/// Conversion peaks include the original samples and f64 intermediary as well as the
/// final strip. Keep each read within the limit and retain the same sum for both conversions.
#[test]
fn sum_strips_include_source_and_conversion_buffers() {
    let dir = tempfile::tempdir().unwrap();
    for (source_type, working, bytes_per_pixel) in [(DataType::F32, DataType::F64, 12), (DataType::U8, DataType::F32, 13)] {
        let mut ds = raster(32, 32, [500000.0, 1.0, 0.0, 4000000.0, 0.0, -1.0], 32610, |_, _| 1.0);
        ds.has_nodata = false;
        ds.raster.data_type = source_type;
        ds.raster.data = RasterData::new_filled(source_type, 1024, 1.0);
        let path = dir.path().join(format!("{source_type:?}.tif"));
        crate::write_raster_dataset(&ds, path.to_str().unwrap(), &Default::default()).unwrap();
        let mut source = crate::open_raster_lazy(path.to_str().unwrap()).unwrap();
        let mut counted = Counted { raster: &mut source, reads: Vec::new() };
        let options = WarpOptions {
            size: Some((1, 1)),
            resampling: Resampling::Sum,
            output_type: Some(working),
            memory_limit: 2000.0,
            ..Default::default()
        };
        let result = warp_reader_selected(&mut counted, &options, None, Some(working), false, None, None, None).unwrap();
        assert_eq!(result.raster.data.to_f64_vec(), [1024.0]);
        assert!(counted.reads.len() > 1);
        assert_eq!(counted.reads.iter().map(|(_, pixels)| *pixels).sum::<usize>(), 1024);
        for (_, pixels) in counted.reads {
            assert!(pixels * bytes_per_pixel <= 2000, "{source_type:?} to {working:?}: {pixels} pixels exceed the conversion budget");
        }
    }
}

/// A coarse `sum` of a VRT reads it a strip of rows at a time too, and the VRT gives each strip
/// the rows its whole window holds, sources with fractional and scaled rectangles included
/// (#702): the pixels are the same, bit for bit, whatever the strips' height, and the same as
/// the warp of the VRT read whole into memory.
#[test]
fn a_coarse_sum_of_a_vrt_with_fractional_rectangles_is_the_same_in_strips() {
    let dir = tempfile::tempdir().unwrap();
    let ds = raster(120, 90, [500000.0, 30.0, 0.0, 4000000.0, 0.0, -30.0], 32610, |c, r| ((c * 7 + r * 13) % 50) as f64 + 0.25);
    let src = dir.path().join("src.tif").to_str().unwrap().to_string();
    crate::write_raster_dataset(&ds, &src, &Default::default()).unwrap();
    // 180 x 150 pixels of 20 m: four sources, each a part of the raster from a fractional
    // offset into a part of the VRT at a fractional offset, by one method: three scaled, and
    // one of the same size.
    let source = |method: &str, [sx, sy, sw, sh]: [f64; 4], [dx, dy, dw, dh]: [f64; 4]| {
        format!(
            "<ComplexSource resampling=\"{method}\"><SourceFilename relativeToVRT=\"0\">{src}</SourceFilename>\
                 <SourceBand>1</SourceBand><SrcRect xOff=\"{sx}\" yOff=\"{sy}\" xSize=\"{sw}\" ySize=\"{sh}\"/>\
                 <DstRect xOff=\"{dx}\" yOff=\"{dy}\" xSize=\"{dw}\" ySize=\"{dh}\"/></ComplexSource>"
        )
    };
    let vrt = format!(
        "<VRTDataset rasterXSize=\"180\" rasterYSize=\"150\"><SRS>EPSG:32610</SRS>\
             <GeoTransform>500000, 20, 0, 4000000, 0, -20</GeoTransform><VRTRasterBand dataType=\"Float32\" band=\"1\">\
             <NoDataValue>-9999</NoDataValue>{}{}{}{}</VRTRasterBand></VRTDataset>",
        source("nearest", [0.5, 0.25, 59.5, 44.75], [0.3, 0.6, 89.4, 74.2]),
        source("bilinear", [60.25, 0.5, 59.5, 89.0], [90.5, 0.25, 89.2, 149.5]),
        source("average", [0.75, 45.5, 59.0, 44.25], [0.0, 75.5, 90.0, 74.25]),
        source("bilinear", [10.5, 50.25, 40.0, 30.0], [100.3, 100.6, 40.0, 30.0]),
    );
    let path = dir.path().join("fractional.vrt").to_str().unwrap().to_string();
    std::fs::write(&path, vrt).unwrap();
    let o = |memory_limit| WarpOptions {
        size: Some((2, 2)),
        resampling: Resampling::Sum,
        output_type: Some(DataType::F64),
        memory_limit,
        ..Default::default()
    };
    let bits = |ds: RasterDataset| ds.raster.data.to_f64_vec().iter().map(|v| v.to_bits()).collect::<Vec<_>>();
    // The output, and the windows read.
    let warped = |memory_limit| {
        let mut lazy = crate::open_raster_lazy(&path).unwrap();
        let mut counted = Counted { raster: &mut lazy, reads: Vec::new() };
        let out = warp_sources(&mut [&mut counted], &o(memory_limit)).unwrap();
        (bits(out), counted.reads.len())
    };
    let (whole, reads) = warped(64.0 * 1024.0 * 1024.0);
    assert_eq!(reads, 1, "the whole window at once");
    let read = crate::open_raster(&path).unwrap();
    assert_eq!(bits(warp(&[&read], &o(64.0 * 1024.0 * 1024.0)).unwrap()), whole, "the VRT read whole");
    for memory_limit in [20_000.0, 3_000.0] {
        let (strips, reads) = warped(memory_limit);
        assert!(reads > 1, "{memory_limit} bytes: {reads} read");
        assert_eq!(strips, whole, "{memory_limit} bytes");
    }
}

/// Writes `n` x `m` pixels of `f` to `dir/name`, with overviews at the factors `levels`
/// resampled by `resampling`, and returns the path.
fn write_with_overviews(
    dir: &std::path::Path,
    name: &str,
    (n, m): (usize, usize),
    levels: Vec<usize>,
    resampling: &str,
    f: impl Fn(usize, usize) -> f64,
) -> String {
    let path = dir.join(name).to_str().unwrap().to_string();
    let ds = raster(n, m, [500000.0, 30.0, 0.0, 4000000.0, 0.0, -30.0], 32610, f);
    let o = crate::RasterWriteOptions { overviews: levels, overview_resampling: Some(resampling.into()), ..Default::default() };
    crate::write_raster_dataset(&ds, &path, &o).unwrap();
    path
}

/// The 2 x 2 output of the raster at `path`, as Float64, the same through every path that reads
/// the source by window: a lazy warp, a warp of several sources, a streamed warp, and a
/// serialized warped VRT (written to `dir`), which reads its source at the level it records.
fn warped_every_way(dir: &std::path::Path, path: &str, resampling: Resampling, overview: OverviewSelection) -> Vec<f64> {
    let o = WarpOptions { size: Some((2, 2)), resampling, overview, output_type: Some(DataType::F64), ..Default::default() };
    let lazy = warp_lazy(&mut crate::open_raster_lazy(path).unwrap(), &o).unwrap().raster.data.to_f64_vec();
    let many = warp_paths(&[path.into(), path.into()], &o).unwrap().raster.data.to_f64_vec();
    assert_eq!(many, lazy, "{path}, {resampling:?}, {overview:?}: several sources");
    for name in ["streamed.tif", "serialized.vrt"] {
        let out = dir.join(name).to_str().unwrap().to_string();
        warp_to_path(&[path.into()], &o, &out, &Default::default()).unwrap();
        let read = crate::open_raster_lazy(&out).unwrap().read().unwrap().raster.data.to_f64_vec();
        assert_eq!(read, lazy, "{path}, {resampling:?}, {overview:?}: {name}");
    }
    lazy
}

/// A `sum` that reads an overview counts each of its pixels for the source pixels it stands
/// for, `(W / w) * (H / h)` for a `w` x `h` overview of a `W` x `H` source, so that it
/// estimates the source's total: whether the automatic choice gives the overview or a level is
/// given, in a lazy warp, a warp of several sources, a streamed warp and a serialized warped
/// VRT. `NONE` sums the full resolution.
#[test]
fn a_sum_counts_each_overview_pixel_for_the_source_pixels_it_stands_for() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let ones = write_with_overviews(d, "ones.tif", (4, 4), vec![2], "average", |_, _| 1.0);
    let deep = write_with_overviews(d, "deep.tif", (8, 8), vec![2, 4], "average", |_, _| 1.0);
    // 10 x 10 pixels and an overview of 3 x 3: each overview pixel stands for 10/3 x 10/3.
    let odd = write_with_overviews(d, "odd.tif", (10, 10), vec![4], "average", |_, _| 1.0);
    let ramp = write_with_overviews(d, "ramp.tif", (4, 4), vec![2], "nearest", |c, r| (c + 4 * r) as f64);
    let warped = |path: &str, resampling: Resampling, overview: OverviewSelection| warped_every_way(d, path, resampling, overview);
    let total = |path: &str, overview| warped(path, Resampling::Sum, overview).iter().sum::<f64>();
    assert_eq!(total(&ones, OverviewSelection::Auto), 16.0);
    assert_eq!(total(&ones, OverviewSelection::None), 16.0);
    assert_eq!(total(&ones, OverviewSelection::Level(0)), 16.0);
    assert_eq!(total(&deep, OverviewSelection::AutoOffset(1)), 64.0);
    assert_eq!(total(&deep, OverviewSelection::Level(0)), 64.0);
    assert_eq!(total(&deep, OverviewSelection::Level(1)), 64.0);
    // The ratios are exact: 9 pixels of 100 / 9 source pixels each, not of 3 x 3.
    let odd_total = total(&odd, OverviewSelection::Level(0));
    assert!((odd_total - 100.0).abs() < 1e-12, "{odd_total}");
    // The overview of the ramp holds one source pixel of each 2 x 2 block: the automatic choice
    // sums those four pixels, each counted for its block, and `NONE` the 16 pixels.
    let level = crate::open_raster_lazy(&ramp)
        .unwrap()
        .read_window(crate::Window::full(2, 2), &crate::WindowOptions { overview: Some(0), bands: Vec::new() })
        .unwrap();
    let sampled: f64 = level.raster.data.to_f64_vec().iter().sum();
    assert_eq!(total(&ramp, OverviewSelection::Auto), 4.0 * sampled);
    assert_eq!(warped(&ramp, Resampling::Sum, OverviewSelection::Auto), warped(&ramp, Resampling::Sum, OverviewSelection::Level(0)));
    assert_eq!(total(&ramp, OverviewSelection::None), 120.0);
    assert_ne!(4.0 * sampled, 120.0);
    let average = |overview| warped(&ramp, Resampling::Average, overview);
    assert_eq!(average(OverviewSelection::Auto), average(OverviewSelection::Level(0)));
    assert_ne!(average(OverviewSelection::Auto), average(OverviewSelection::None));
}

/// Each axis of an overview has its own ratio, and a `sum` counts each overview pixel for their
/// product: a 9 x 5 source has an overview of 5 x 3 at 2, whose pixels stand for 9/5 by 5/3
/// source pixels, 3 in all, where the ratio of one axis squared would give 3.24 or 2.78. The
/// total is the source's, up to the rounding of the overview's Float32 means, through every
/// path that reads the source by window, whether a level is given or the automatic choice
/// gives it.
#[test]
fn a_sum_counts_each_axis_of_an_overview_by_its_own_ratio() {
    let dir = tempfile::tempdir().unwrap();
    let f = |c: usize, r: usize| ((c * 3 + r * 7) % 11) as f64 + 0.5;
    let path = write_with_overviews(dir.path(), "oblong.tif", (9, 5), vec![2], "average", f);
    assert_eq!(crate::open_raster_lazy(&path).unwrap().overviews(), [(5, 3)]);
    let exact: f64 = (0..5).flat_map(|r| (0..9).map(move |c| f(c, r))).sum();
    let level = warped_every_way(dir.path(), &path, Resampling::Sum, OverviewSelection::Level(0));
    assert_eq!(warped_every_way(dir.path(), &path, Resampling::Sum, OverviewSelection::Auto), level);
    let total: f64 = level.iter().sum();
    assert!(((total - exact) / exact).abs() < 1e-6, "{total}, not {exact}");
}

/// A source that records the level and the number of pixels of each window read from it.
struct Counted<'a> {
    raster: &'a mut crate::LazyRaster,
    reads: Vec<(Option<usize>, usize)>,
}

impl WarpSource for Counted<'_> {
    fn info(&mut self) -> Result<WarpSourceInfo> {
        WarpSource::info(&mut *self.raster)
    }
    fn has_mask(&mut self) -> Result<bool> {
        WarpSource::has_mask(&mut *self.raster)
    }
    fn read_mask(&mut self, window: crate::Window, overview: Option<usize>) -> Result<Option<Vec<u8>>> {
        WarpSource::read_mask(&mut *self.raster, window, overview)
    }
    fn read_window(&mut self, window: crate::Window, options: &crate::WindowOptions) -> Result<RasterDataset> {
        self.reads.push((options.overview, window.width * window.height));
        WarpSource::read_window(&mut *self.raster, window, options)
    }
}

/// A coarse `sum` with the automatic choice reads only the overview that choice gives, 64 times
/// fewer pixels than the full resolution here, and its total is the source's, up to rounding
/// (under 1e-12 of it), on an output grid whose pixels straddle the overview's.
#[test]
fn an_automatic_sum_reads_the_chosen_overview_and_estimates_the_total() {
    let dir = tempfile::tempdir().unwrap();
    let f = |c: usize, r: usize| ((c * 7 + r * 13) % 50) as f64 + 0.25;
    let path = write_with_overviews(dir.path(), "src.tif", (64, 64), vec![2, 4, 8], "average", f);
    let exact: f64 = (0..64).flat_map(|r| (0..64).map(move |c| f(c, r))).sum();
    // 7 x 7 output pixels of 64/7 source pixels: the automatic choice is the overview at 8.
    let run = |overview: OverviewSelection| {
        let mut lazy = crate::open_raster_lazy(&path).unwrap();
        let mut source = Counted { raster: &mut lazy, reads: Vec::new() };
        let o = WarpOptions {
            size: Some((7, 7)),
            resampling: Resampling::Sum,
            overview,
            output_type: Some(DataType::F64),
            ..Default::default()
        };
        let out = warp_sources(&mut [&mut source as &mut dyn WarpSource], &o).unwrap().raster.data.to_f64_vec();
        let levels: std::collections::BTreeSet<Option<usize>> = source.reads.iter().map(|r| r.0).collect();
        (out, levels, source.reads.iter().map(|r| r.1).sum::<usize>())
    };
    let (auto, auto_levels, auto_pixels) = run(OverviewSelection::Auto);
    let (full, full_levels, full_pixels) = run(OverviewSelection::None);
    let (finer, finer_levels, _) = run(OverviewSelection::AutoOffset(1));
    assert_eq!(auto_levels, std::collections::BTreeSet::from([Some(2)]), "the automatic choice reads the overview at 8");
    assert_eq!(finer_levels, std::collections::BTreeSet::from([Some(1)]), "AUTO-1 reads the overview at 4");
    assert_eq!(full_levels, std::collections::BTreeSet::from([None]), "NONE reads the full resolution");
    assert_eq!((auto_pixels, full_pixels), (64, 4096));
    for (name, out) in [("AUTO", &auto), ("AUTO-1", &finer), ("NONE", &full)] {
        let total: f64 = out.iter().sum();
        assert!(((total - exact) / exact).abs() < 1e-12, "{name}: {total}, not {exact}");
    }
    // An estimate: the output pixels are not those of the full resolution.
    assert_ne!(auto, full);
}

/// An average overview pixel is the mean of the valid pixels of its block, and a `sum` counts
/// it for the whole block: a block partly nodata counts as if its nodata pixels held that
/// mean, and a block wholly nodata stays nodata. `NONE` sums the valid pixels alone.
#[test]
fn a_sum_counts_the_overview_pixel_of_a_partly_nodata_block_for_the_whole_block() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("holes.tif").to_str().unwrap().to_string();
    // 2 x 2 blocks: 2s with one nodata pixel, 1s, nodata, and 3s.
    let mut ds = raster(4, 4, [500000.0, 30.0, 0.0, 4000000.0, 0.0, -30.0], 32610, |c, r| match (c / 2, r / 2) {
        (0, 0) if (c, r) == (1, 1) => -9999.0,
        (0, 0) => 2.0,
        (1, 0) => 1.0,
        (0, 1) => -9999.0,
        _ => 3.0,
    });
    ds.has_nodata = true;
    let o = crate::RasterWriteOptions { overviews: vec![2], overview_resampling: Some("average".into()), ..Default::default() };
    crate::write_raster_dataset(&ds, &path, &o).unwrap();
    let warped = |overview| {
        let o = WarpOptions {
            size: Some((2, 2)),
            resampling: Resampling::Sum,
            overview,
            output_type: Some(DataType::F64),
            ..Default::default()
        };
        warp_lazy(&mut crate::open_raster_lazy(&path).unwrap(), &o).unwrap().raster.data.to_f64_vec()
    };
    assert_eq!(warped(OverviewSelection::Auto), [8.0, 4.0, -9999.0, 12.0]);
    assert_eq!(warped(OverviewSelection::Level(0)), [8.0, 4.0, -9999.0, 12.0]);
    assert_eq!(warped(OverviewSelection::None), [6.0, 4.0, -9999.0, 12.0]);
}

/// Sources that are themselves an overview, warped from memory, count each pixel for the
/// source pixels [`WarpOptions::sum_scale`] says it stands for; the other resamplings ignore it,
/// and a scale that is not a positive number is refused.
#[test]
fn a_sum_of_sources_given_a_scale_counts_each_pixel_that_many_times() {
    let ds = raster(4, 4, [0.0, 1.0, 0.0, 4.0, 0.0, -1.0], 32610, |c, r| (1 + c + 4 * r) as f64);
    let warped = |resampling, sum_scale| {
        let o = WarpOptions { size: Some((2, 2)), resampling, sum_scale, output_type: Some(DataType::F64), ..Default::default() };
        warp(&[&ds], &o).map(|out| out.raster.data.to_f64_vec())
    };
    let once = warped(Resampling::Sum, 1.0).unwrap();
    assert_eq!(once.iter().sum::<f64>(), 136.0);
    assert_eq!(warped(Resampling::Sum, 2.5).unwrap(), once.iter().map(|v| v * 2.5).collect::<Vec<_>>());
    assert_eq!(warped(Resampling::Average, 2.5).unwrap(), warped(Resampling::Average, 1.0).unwrap());
    for bad in [0.0, -1.0, f64::NAN, f64::INFINITY] {
        assert!(matches!(warped(Resampling::Sum, bad), Err(Error::InvalidArgument(_))), "{bad}");
    }
}

#[test]
fn nodata_and_bilinear() {
    let ds = raster(4, 4, [0.0, 1.0, 0.0, 4.0, 0.0, -1.0], 32610, |c, _| if c == 0 { -9999.0 } else { c as f64 });
    let ds = RasterDataset { has_nodata: true, ..ds };
    let o = WarpOptions { extent: Some((0.5, 0.0, 3.5, 4.0)), size: Some((3, 4)), resampling: Resampling::Bilinear, ..Default::default() };
    let out = warp(&[&ds], &o).unwrap();
    let v = out.raster.data.to_f64_vec();
    // Centre x = 1.0 lies between column 0 (nodata) and column 1: only column 1 counts.
    assert_eq!(&v[..3], &[1.0, 1.5, 2.5]);
    assert_eq!(out.nodata(), Some(-9999.0));
    // Centre x = 0.75 lies in column 0, which is nodata: GDAL leaves the pixel nodata rather
    // than renormalising over column 1 (#307), with one band too and whatever
    // UNIFIED_SRC_NODATA says. Values from gdalwarp 3.12.2 and 3.13.1.
    for (resampling, unified) in [(Resampling::Bilinear, None), (Resampling::Bilinear, Some(false)), (Resampling::Cubic, None)] {
        let o = WarpOptions {
            extent: Some((0.25, 0.0, 3.25, 4.0)),
            size: Some((3, 4)),
            resampling,
            unified_src_nodata: unified,
            ..Default::default()
        };
        let v = warp(&[&ds], &o).unwrap().raster.data.to_f64_vec();
        assert_eq!(&v[..3], &[-9999.0, 1.25, 2.25], "{resampling:?}, unified {unified:?}");
    }
}

#[test]
fn utm_to_geographic_grid() {
    let ds = raster(100, 100, [500000.0, 30.0, 0.0, 4000000.0, 0.0, -30.0], 32610, |c, r| (c + r) as f64);
    let o = WarpOptions { dst_srs: Some(SpatialRef::from_epsg(4326).unwrap()), ..Default::default() };
    let out = warp(&[&ds], &o).unwrap();
    let gt = out.geo_transform();
    assert!((gt[0] - -123.0).abs() < 0.01, "{gt:?}");
    assert!(out.raster.cols > 90 && out.raster.cols < 130, "{}", out.raster.cols);
    assert!((gt[1] + gt[5]).abs() < 1e-12, "square pixels");
}

#[test]
fn approx_transformer_matches_exact_within_threshold() {
    let src = SpatialRef::from_epsg(32610).unwrap();
    let dst = SpatialRef::from_epsg(4326).unwrap();
    let mut t = GenImgProj::new([500000.0, 30.0, 0.0, 4000000.0, 0.0, -30.0], &src, &dst).unwrap();
    t.set_dst_gt([-123.0, 0.0003, 0.0, 36.2, 0.0, -0.0003]);
    let a = Approx { base: &t, max_error: 0.125, check_aliasing: false };
    let n = 1000;
    let mut xs: Vec<f64> = (0..n).map(|i| i as f64 + 0.5).collect();
    let mut ys = vec![10.5; n];
    let mut ok = vec![false; n];
    a.transform(true, &mut xs, &mut ys, &mut ok);
    for i in 0..n {
        let (ex, ey) = t.point(true, i as f64 + 0.5, 10.5).unwrap();
        assert!((xs[i] - ex).abs() + (ys[i] - ey).abs() <= 0.25, "{i}");
    }
}

/// The approximate transformer gives each point of a part of a row as it gives it with the
/// whole row, whatever the part: the interpolation follows the row's ends and the points it is
/// checked at, which every part transforms. Along a row of a polar stereographic grid, which
/// bends across a longitude and latitude source, it splits the row many times.
#[test]
fn approx_transformer_gives_a_part_of_a_row_as_the_whole_row() {
    let ds = raster(120, 80, [-120.0, 0.5, 0.0, 70.0, 0.0, -0.5], 4326, |_, _| 0.0);
    let (polar, geographic) = (SpatialRef::from_epsg(3413).unwrap(), SpatialRef::from_epsg(4326).unwrap());
    let (gt, ..) = suggested_output(&ds, &polar).unwrap();
    let mut t = GenImgProj::new(ds.geo_transform(), &geographic, &polar).unwrap();
    t.set_dst_gt(gt);
    let n = SUM_CORNER_BATCH + 1;
    let row = || ((0..n).map(|i| i as f64).collect::<Vec<f64>>(), vec![30.0; n], vec![false; n]);
    for max_error in [0.125, 4.0, 0.0] {
        let a = Approx { base: &t, max_error, check_aliasing: false };
        let (mut wx, mut wy, mut wok) = row();
        a.transform(true, &mut wx, &mut wy, &mut wok);
        for need in [0..1, 0..n, 3..40, 100..101, 200..n, n - 2..n, 255..258] {
            let (mut px, mut py, mut pok) = row();
            a.transform_part(true, &mut px, &mut py, &mut pok, need.clone());
            for i in need {
                let (part, whole) = ((px[i].to_bits(), py[i].to_bits(), pok[i]), (wx[i].to_bits(), wy[i].to_bits(), wok[i]));
                assert_eq!(part, whole, "threshold {max_error}, point {i}: ({}, {}), not ({}, {})", px[i], py[i], wx[i], wy[i]);
            }
        }
    }
}

/// With an RPC source and a DEM, a row of 10 points or more samples the DEM together, which
/// can move its points: a part of a row is then transformed exactly with its whole row, and
/// comes out as with the whole row, also where the DEM's ridges make the interpolation split
/// the row down to a few points.
#[test]
fn approx_transformer_transforms_whole_rows_for_an_rpc_source_with_a_dem() {
    use super::super::rpc::{RpcOptions, RpcTransformer, tests};
    let dir = tempfile::tempdir().unwrap();
    let options = RpcOptions {
        dem: Some(tests::dem(dir.path()).to_str().unwrap().into()),
        height: Some(10.0),
        height_scale: 10.0,
        ..Default::default()
    };
    let geographic = SpatialRef::from_epsg(4326).unwrap();
    let rpc = std::sync::Arc::new(RpcTransformer::new(&tests::rpc(), &options).unwrap());
    let mut t = GenImgProj::with_georef(&geographic, &geographic, Georef::Rpc(rpc), &Default::default()).unwrap();
    t.set_dst_gt([9.88, 0.0005, 0.0, 45.02, 0.0, -0.0005]);
    assert!(!t.pointwise(true) && t.pointwise(false));
    let n = SUM_CORNER_BATCH + 1;
    let row = || ((0..n).map(|i| i as f64).collect::<Vec<f64>>(), vec![0.0; n], vec![false; n]);
    for max_error in [0.0, 0.125, 4.0] {
        let a = Approx { base: &t, max_error, check_aliasing: false };
        let (mut wx, mut wy, mut wok) = row();
        a.transform(true, &mut wx, &mut wy, &mut wok);
        for need in [3..8, 0..1, 0..n, 3..40, 100..101, 200..n, n - 2..n, 255..258] {
            let (mut px, mut py, mut pok) = row();
            a.transform_part(true, &mut px, &mut py, &mut pok, need.clone());
            for i in need {
                let (part, whole) = ((px[i].to_bits(), py[i].to_bits(), pok[i]), (wx[i].to_bits(), wy[i].to_bits(), wok[i]));
                assert_eq!(part, whole, "threshold {max_error}, point {i}: ({}, {}), not ({}, {})", px[i], py[i], wx[i], wy[i]);
            }
        }
    }
}

#[test]
fn rasterizes_pixel_centres() {
    let square = vec![vec![(1.0, 1.0), (3.0, 1.0), (3.0, 3.0), (1.0, 3.0), (1.0, 1.0)]];
    let m = rasterize_polygons(&[square], 4, 4);
    let on: Vec<usize> = m.iter().enumerate().filter(|(_, b)| **b).map(|(i, _)| i).collect();
    assert_eq!(on, vec![5, 6, 9, 10]);
}

/// Compare typed output storage with the previous Float64 buffer representation,
/// retaining the same logical output type, resampling, nodata and chunk planning.
#[test]
fn typed_output_keeps_values() {
    let a = raster(60, 40, [500000.0, 30.0, 0.0, 4000000.0, 0.0, -30.0], 32610, |c, r| (c * 7 + r * 3) as f64 + 0.37);
    let b = raster(50, 30, [500600.0, 30.0, 0.0, 3999400.0, 0.0, -30.0], 32610, |c, r| {
        if (c + r) % 5 == 0 { -9999.0 } else { 1000.0 - (c * 3 + r) as f64 * 1.5 }
    });
    for (resampling, out_type) in
        [(Resampling::Bilinear, DataType::I16), (Resampling::Cubic, DataType::U8), (Resampling::Nearest, DataType::F32)]
    {
        for memory_limit in [1e9, 4096.0] {
            let options = WarpOptions {
                dst_srs: Some(SpatialRef::from_epsg(4326).unwrap()),
                resampling,
                output_type: Some(out_type),
                src_nodata: Nodata::Values(vec![-9999.0]),
                memory_limit,
                error_threshold: 0.0,
                ..Default::default()
            };
            let sources = [&a, &b];
            let actual = warp(&sources, &options).unwrap();
            let plan = Plan::new(&sources, &options).unwrap();
            let reference = warp_data_with_storage(&plan, &sources, &options, None, DataType::F64).unwrap();
            assert_eq!(actual.raster.data_type, out_type);
            assert_eq!(actual.raster.data.data_type(), out_type);
            assert_eq!(reference.raster.data.data_type(), DataType::F64);
            assert_eq!((actual.raster.cols, actual.raster.rows), (reference.raster.cols, reference.raster.rows));
            assert_eq!(actual.geo_transform(), reference.geo_transform());
            assert_eq!(
                super::super::band_f64(&actual.raster, 0),
                super::super::band_f64(&reference.raster, 0),
                "{resampling:?}, memory {memory_limit}"
            );
        }
    }
}

#[test]
fn region_sum_rejects_invalid_pixel_scales() {
    let srs = SpatialRef::from_epsg(3857).unwrap();
    let gt = [0., 1., 0., 2., 0., -1.];
    let data = RasterData::F64(vec![1.; 4]);
    let region = || RegionWarp::new((2, 2), gt, &srs, &srs, gt, Resampling::Sum, 0., DataType::F64, vec![None], None).unwrap();
    for scale in [0., -1., f64::NAN, f64::INFINITY] {
        let result = region().with_sum_scale(scale).warp((0, 0, 2, 2), (0, 0, 2, 2), &data, None, 0., false);
        assert!(matches!(result, Err(Error::InvalidArgument(_))), "scale {scale}: {result:?}");
    }
    let (actual, _) = region().with_sum_scale(2.).warp((0, 0, 2, 2), (0, 0, 2, 2), &data, None, 0., false).unwrap();
    assert_eq!(actual.to_f64_vec(), vec![2.; 4]);
}

/// Several `RegionWarp`s made from one `Arc<RpcTransformer>` share it (one loaded DEM) and warp
/// exactly as one made from a transformer of its own; a plain `RpcTransformer` is still
/// accepted, wrapped in an `Arc`.
#[test]
fn region_warp_with_rpc_shares_one_transformer() {
    use super::super::rpc::{RpcOptions, RpcTransformer};
    let rpc = test_rpc();
    let ro = RpcOptions { height: Some(800.0), ..Default::default() };
    let geographic = SpatialRef::from_epsg(4326).unwrap();
    // A grid over the RPCs' footprint (9.937..10.060 E, 44.950..45.051 N).
    let dst_gt = [9.94, 0.0002, 0.0, 45.04, 0.0, -0.0002];
    let shared = std::sync::Arc::new(RpcTransformer::new(&rpc, &ro).unwrap());
    // The transformer a warp holds.
    let held = |rw: &RegionWarp| match &rw.t.src_gcp {
        Some(Georef::Rpc(t)) => t.clone(),
        _ => panic!("not an RPC warp"),
    };
    let mk = |rpc: std::sync::Arc<RpcTransformer>| {
        RegionWarp::with_rpc(
            (120, 100),
            rpc,
            &geographic,
            &geographic,
            dst_gt,
            Resampling::Nearest,
            0.0,
            DataType::F64,
            vec![None],
            Some(0.0),
        )
        .unwrap()
    };
    let a = mk(shared.clone());
    let b = mk(shared.clone());
    assert!(std::sync::Arc::ptr_eq(&held(&a), &shared) && std::sync::Arc::ptr_eq(&held(&b), &shared), "the warps share one transformer");
    let by_value = RegionWarp::with_rpc(
        (120, 100),
        RpcTransformer::new(&rpc, &ro).unwrap(),
        &geographic,
        &geographic,
        dst_gt,
        Resampling::Nearest,
        0.0,
        DataType::F64,
        vec![None],
        Some(0.0),
    )
    .unwrap();
    let region = (0, 0, 60, 40);
    let window = a.source_window(region);
    assert_eq!(window, b.source_window(region));
    assert_eq!(window, by_value.source_window(region));
    let window = window.unwrap();
    assert!(window.2 > 0 && window.3 > 0, "the region is outside the RPCs' footprint: {window:?}");
    let (sx, sy, sw, sh) = window;
    let value = |c: usize, r: usize| ((c + 1000 * r) % 977) as f64 + 1.0;
    let data = RasterData::F64((0..sh).flat_map(|r| (0..sw).map(move |c| value(sx + c, sy + r))).collect());
    let (reference, reference_valid) = a.warp(region, window, &data, None, 0.0, false).unwrap();
    assert!(reference_valid.iter().any(|v| *v), "the region warps no pixels");
    for rw in [&b, &by_value] {
        let (out, valid) = rw.warp(region, window, &data, None, 0.0, false).unwrap();
        assert_eq!(out.to_f64_vec(), reference.to_f64_vec());
        assert_eq!(valid, reference_valid);
    }
}

/// An RPC warp of an overview level (`with_src_scale`) transforms the overview's pixels as the
/// full-resolution pixels they stand for: its source window for a region is the
/// full-resolution warp's divided by the scale, within the RPCs' curvature over the region, and
/// its warp matches the full-resolution warp's. Invalid scales are rejected before any output
/// is allocated.
#[test]
fn region_warp_rpc_with_src_scale_warps_an_overview() {
    use super::super::rpc::{RpcOptions, RpcTransformer};
    let rpc = test_rpc();
    let ro = RpcOptions { height: Some(800.0), ..Default::default() };
    let geographic = SpatialRef::from_epsg(4326).unwrap();
    // A grid over the RPCs' footprint (9.937..10.060 E, 44.950..45.051 N).
    let dst_gt = [9.94, 0.0002, 0.0, 45.04, 0.0, -0.0002];
    let mk = |size, scale| {
        RegionWarp::with_rpc(
            size,
            RpcTransformer::new(&rpc, &ro).unwrap(),
            &geographic,
            &geographic,
            dst_gt,
            Resampling::Nearest,
            0.0,
            DataType::F64,
            vec![None],
            Some(0.0),
        )
        .unwrap()
        .with_src_scale(scale)
    };
    let full = mk((120, 100), (1.0, 1.0));
    let over = mk((60, 50), (2.0, 2.0));
    let region = (0, 0, 60, 40);
    let wf = full.source_window(region).unwrap();
    let wo = over.source_window(region).unwrap();
    for (a, b) in [(wf.0, wo.0), (wf.1, wo.1), (wf.2, wo.2), (wf.3, wo.3)] {
        assert!((a as f64 - 2.0 * b as f64).abs() <= 2.0, "window {wf:?} vs {wo:?}");
    }
    // The overview holds the full-resolution pixel of twice its coordinates; a nearest warp of
    // the same region then agrees with the full-resolution warp within 0.5 + 0.25 = 0.75 on this
    // ramp (one column and one row together): the overview pixel covers 2 x 2.
    let value = |c: usize, r: usize| c as f64 * 0.5 + r as f64 * 0.25 + 1.0;
    let data = |w: (usize, usize, usize, usize), scale: usize| {
        RasterData::F64((0..w.3).flat_map(|r| (0..w.2).map(move |c| value((w.0 + c) * scale, (w.1 + r) * scale))).collect())
    };
    let (a, va) = full.warp(region, wf, &data(wf, 1), None, 0.0, false).unwrap();
    let (b, vb) = over.warp(region, wo, &data(wo, 2), None, 0.0, false).unwrap();
    let (av, bv) = (a.to_f64_vec(), b.to_f64_vec());
    let mut both = 0;
    for i in 0..av.len() {
        if va[i] && vb[i] {
            both += 1;
            assert!((av[i] - bv[i]).abs() <= 0.75, "pixel {i}: {} vs {}", av[i], bv[i]);
        }
    }
    assert!(both > av.len() / 2, "{both} of {} pixels warped by both (windows {wf:?} and {wo:?})", av.len());
    // Invalid scales are rejected.
    for scale in [(0.0, 1.0), (1.0, -1.0), (f64::NAN, 1.0), (1.0, f64::INFINITY)] {
        let rw = mk((60, 50), scale);
        assert_eq!(rw.source_window(region), None, "scale {scale:?}");
        let result = rw.warp(region, (0, 0, 1, 1), &RasterData::F64(vec![0.0]), None, 0.0, false);
        assert!(matches!(result, Err(Error::InvalidArgument(_))), "scale {scale:?}: {result:?}");
    }
}

/// Re-targeting one `RegionWarp` to another grid (`set_dst_gt`, as
/// `GDALSetGenImgProjTransformerDstGeoTransform()` re-targets a transformer) gives the same
/// source windows and warps as a fresh `RegionWarp` for each grid: a reprojected grid, the
/// source's own grid, one shifted from it by whole pixels (a pixel translation), and
/// re-targets between a pixel translation and a grid shifted by half a pixel (not one), which
/// a stale translation flag would warp with nearest neighbour and other source windows.
#[test]
fn region_warp_set_dst_gt_warps_as_a_fresh_warp() {
    let (geographic, web) = (SpatialRef::from_epsg(4326).unwrap(), SpatialRef::from_epsg(3857).unwrap());
    let src_gt = [-10.0, 0.01, 0.0, 50.0, 0.0, -0.01];
    let size = (20, 20);
    let value = |c: usize, r: usize| ((c * 3 + r * 17) % 251) as f64 + 0.5;
    let src = raster(size.0, size.1, src_gt, 4326, value);
    let (web_gt, web_w, web_h, _) = suggested_output(&src, &web).unwrap();
    let shifted = [-9.98, 0.01, 0.0, 50.02, 0.0, -0.01];
    let web_shifted = [web_gt[0] + web_gt[1], web_gt[1], 0.0, web_gt[3] + web_gt[5], 0.0, web_gt[5]];
    // Each case re-targets a warp made for another grid (`initial`) to `gt`, and compares with
    // a fresh warp for `gt`.
    let half = [-9.975, 0.01, 0.0, 50.025, 0.0, -0.01];
    let check_with =
        |resampling: Resampling, dst_srs: &SpatialRef, gt: [f64; 6], initial: [f64; 6], regions: &[(usize, usize, usize, usize)]| {
            let warp = |dst_gt: [f64; 6]| {
                RegionWarp::new(size, src_gt, &geographic, dst_srs, dst_gt, resampling, 0.125, DataType::F64, vec![None], Some(0.0))
                    .unwrap()
                    .with_grid_invariance(false)
            };
            let mut reused = warp(initial);
            reused.set_dst_gt(gt);
            let fresh = warp(gt);
            assert_eq!(reused.translation, fresh.translation, "gt {gt:?}");
            for region in regions {
                assert_eq!(reused.source_window(*region), fresh.source_window(*region), "region {region:?} gt {gt:?}");
                let Some((sx, sy, sw, sh)) = reused.source_window(*region) else { continue };
                if sw == 0 || sh == 0 {
                    continue;
                }
                let data = RasterData::F64((0..sh).flat_map(|r| (0..sw).map(move |c| value(sx + c, sy + r))).collect());
                let (a, va) = reused.warp(*region, (sx, sy, sw, sh), &data, None, 0.0, false).unwrap();
                let (b, vb) = fresh.warp(*region, (sx, sy, sw, sh), &data, None, 0.0, false).unwrap();
                assert_eq!(a.to_f64_vec(), b.to_f64_vec(), "region {region:?} gt {gt:?}");
                assert_eq!(va, vb, "region {region:?} gt {gt:?}");
            }
        };
    let check = |dst_srs: &SpatialRef, gt, initial, regions: &[_]| check_with(Resampling::Nearest, dst_srs, gt, initial, regions);
    check(&geographic, src_gt, shifted, &[(0, 0, 20, 20), (5, 5, 10, 10)]);
    check(&geographic, shifted, src_gt, &[(0, 0, 20, 20), (2, 2, 8, 8)]);
    check(&web, web_gt, web_shifted, &[(0, 0, web_w.min(16), web_h.min(16)), (web_w / 2, web_h / 2, 8, 8)]);
    check_with(Resampling::Bilinear, &geographic, half, shifted, &[(0, 0, 20, 20), (3, 3, 8, 8)]);
    check_with(Resampling::Bilinear, &geographic, shifted, half, &[(0, 0, 20, 20), (3, 3, 8, 8)]);
}

/// A destination grid rotated from an unrotated source is not a pixel translation, even with
/// the source's pixel sizes and a whole-pixel origin, as in GDAL 3.12's
/// `GDALTransformIsTranslationOnPixelBoundaries()`.
#[test]
fn rotated_destination_is_not_a_pixel_translation() {
    let src = [100.0, 1.0, 0.0, 200.0, 0.0, -1.0];
    assert!(is_pixel_translation(&src, &[103.0, 1.0, 0.0, 198.0, 0.0, -1.0]));
    assert!(!is_pixel_translation(&src, &[103.0, 1.0, 0.25, 198.0, 0.0, -1.0]));
    assert!(!is_pixel_translation(&src, &[103.0, 1.0, 0.0, 198.0, 0.25, -1.0]));
}

/// `source_window` records what it computed and `warp` reuses it for the same region under the
/// same destination grid instead of transforming the region's pixels again, while still
/// rejecting a window that does not match — also when another region's window was cached last
/// (the cache holds one region, so the earlier region's warp recomputes and validates).
#[test]
fn region_warp_reuses_and_still_validates_the_cached_source_window() {
    let srs = SpatialRef::from_epsg(4326).unwrap();
    let gt = [-10.0, 0.01, 0.0, 50.0, 0.0, -0.01];
    let mk = || RegionWarp::new((40, 30), gt, &srs, &srs, gt, Resampling::Bilinear, 0.125, DataType::F64, vec![None], Some(0.0)).unwrap();
    let rw = mk();
    let r1 = (0, 0, 10, 10);
    WINDOW_COMPUTATIONS.with(|n| n.set(0));
    let w1 = rw.source_window(r1).unwrap();
    assert_eq!(WINDOW_COMPUTATIONS.with(std::cell::Cell::get), 1, "the first call computes the window");
    // A cache hit (same region asked again) does not recompute it.
    let w1_again = rw.source_window(r1).unwrap();
    assert_eq!(w1_again, w1);
    assert_eq!(WINDOW_COMPUTATIONS.with(std::cell::Cell::get), 1, "the cached window was not recomputed");
    // Another region cached last: the first region's warp recomputes and still validates.
    let r2 = (5, 5, 10, 10);
    let _w2 = rw.source_window(r2).unwrap();
    assert_eq!(WINDOW_COMPUTATIONS.with(std::cell::Cell::get), 2);
    let value = |c: usize, r: usize| (c * 3 + r * 17) as f64 + 0.5;
    let data =
        |w: (usize, usize, usize, usize)| RasterData::F64((0..w.3).flat_map(|r| (0..w.2).map(move |c| value(w.0 + c, w.1 + r))).collect());
    let (a, va) = rw.warp(r1, w1, &data(w1), None, 0.0, false).unwrap();
    // The cache held the other region, so this warp recomputed (and re-cached) r1's window.
    assert_eq!(WINDOW_COMPUTATIONS.with(std::cell::Cell::get), 3);
    // A cache hit (same region asked again) gives the same warp as a fresh one.
    let (c, vc) = rw.warp(r1, w1_again, &data(w1_again), None, 0.0, false).unwrap();
    assert_eq!(WINDOW_COMPUTATIONS.with(std::cell::Cell::get), 3, "warp reuses the cached window");
    let fresh = mk();
    let (b, vb) = fresh.warp(r1, w1, &data(w1), None, 0.0, false).unwrap();
    assert_eq!(a.to_f64_vec(), b.to_f64_vec());
    assert_eq!(va, vb);
    assert_eq!(c.to_f64_vec(), b.to_f64_vec());
    assert_eq!(vc, vb);
    // A window that does not match the region's is still rejected.
    let wrong = (w1.0, w1.1, w1.2 + 1, w1.3);
    assert!(rw.warp(r1, wrong, &data(wrong), None, 0.0, false).is_err());
    // Every window-affecting builder and set_dst_gt drop the cache, so the next call recomputes.
    let builders: Vec<Box<dyn Fn(RegionWarp) -> RegionWarp>> = vec![
        Box::new(|rw: RegionWarp| rw.with_kernel_version(KernelVersion::Gdal313)),
        Box::new(|rw: RegionWarp| rw.with_grid_invariance(false)),
        Box::new(|rw: RegionWarp| rw.with_periodic_longitude(false)),
        Box::new(|rw: RegionWarp| rw.with_sum_scale(2.0)),
        Box::new(|rw: RegionWarp| rw.with_src_scale((2.0, 2.0))),
        Box::new(|mut rw: RegionWarp| {
            // A different grid: set_dst_gt drops the cache, so the next call recomputes.
            rw.set_dst_gt([gt[0] + gt[1], gt[1], 0.0, gt[3] + gt[5], 0.0, gt[5]]);
            rw
        }),
    ];
    for b in builders {
        let rw = mk();
        let _ = rw.source_window(r1).unwrap();
        let before = WINDOW_COMPUTATIONS.with(std::cell::Cell::get);
        let rw = b(rw);
        let _ = rw.source_window(r1).unwrap();
        assert_eq!(WINDOW_COMPUTATIONS.with(std::cell::Cell::get), before + 1, "the builder must drop the cached window");
    }
}

/// Large regions read the windows that every [`SAMPLED_ROWS`]th row of corners bounds: they hold
/// the windows bounded pixel by pixel, and the regions warp as the whole grid does, bit for bit.
///
/// One test for each kernel version: together they take more than 30 s on a slow CI runner.
fn sampled_source_windows_hold_every_pixel_read(kernel_version: KernelVersion, methods: [Resampling; 2]) {
    let value = |c: usize, r: usize| ((c * 7 + r * 13) % 251) as f64 + 0.25;
    let th = 20f64.to_radians();
    let rotated = [968_000.0, 60.0 * th.cos(), 60.0 * th.sin(), 5_008_000.0, 60.0 * th.sin(), -60.0 * th.cos()];
    // (name, source size, geotransform, CRS, destination geotransform, CRS, how many pixels a
    // window inside the source may exceed the exact one by on each side, None for a warp whose
    // regions do not all have a sampled window)
    #[allow(clippy::type_complexity)]
    let cases: [(&str, (usize, usize), [f64; 6], u32, [f64; 6], u32, Option<usize>); 10] = [
        (
            "utm zones",
            (500, 450),
            [500_000.0, 60.0, 0.0, 5_000_000.0, 0.0, -60.0],
            32631,
            [28_000.0, 60.0, 0.0, 5_012_000.0, 0.0, -60.0],
            32632,
            Some(12),
        ),
        (
            "coarser",
            (2400, 2400),
            [499_000.0, 10.0, 0.0, 5_000_000.0, 0.0, -10.0],
            32631,
            [28_000.0, 52.0, 0.0, 5_002_000.0, 0.0, -52.0],
            32632,
            Some(40),
        ),
        (
            "half",
            (1000, 1000),
            [500_000.0, 30.0, 0.0, 5_000_000.0, 0.0, -30.0],
            32631,
            [28_000.0, 59.9, 0.0, 5_002_000.0, 0.0, -59.9],
            32632,
            Some(16),
        ),
        (
            "finer",
            (90, 90),
            [500_000.0, 300.0, 0.0, 5_000_000.0, 0.0, -300.0],
            32631,
            [28_000.0, 60.0, 0.0, 5_002_000.0, 0.0, -60.0],
            32632,
            Some(12),
        ),
        ("rotated", (500, 450), [500_000.0, 60.0, 0.0, 5_000_000.0, 0.0, -60.0], 32632, rotated, 32631, Some(40)),
        (
            "regional degrees",
            (400, 400),
            [2.0, 0.001, 0.0, 45.4, 0.0, -0.001],
            4326,
            [420_000.0, 100.0, 0.0, 5_030_000.0, 0.0, -100.0],
            32631,
            Some(12),
        ),
        (
            "regional degrees from 0 to 360",
            (400, 400),
            [357.8, 0.001, 0.0, 45.4, 0.0, -0.001],
            4326,
            [-246_000.0, 120.0, 0.0, 5_690_000.0, 0.0, -120.0],
            3857,
            Some(12),
        ),
        (
            "world",
            (720, 360),
            [-180.0, 0.5, 0.0, 90.0, 0.0, -0.5],
            4326,
            [-20_000_000.0, 60_000.0, 0.0, 20_000_000.0, 0.0, -60_000.0],
            3857,
            None,
        ),
        (
            "across the edge of a world from 0 to 360",
            (720, 360),
            [0.0, 0.5, 0.0, 90.0, 0.0, -0.5],
            4326,
            [-2_000_000.0, 10_000.0, 0.0, 5_000_000.0, 0.0, -10_000.0],
            3857,
            Some(12),
        ),
        (
            "pole",
            (360, 60),
            [-180.0, 1.0, 0.0, 90.0, 0.0, -1.0],
            4326,
            [-3_850_000.0, 25_000.0, 0.0, 5_850_000.0, 0.0, -25_000.0],
            3413,
            None,
        ),
    ];
    for (name, (sw, sh), src_gt, src, dst_gt, dst, excess) in cases {
        let (width, height) = (260, 280);
        let mut ds = typed_raster(DataType::F64, sw, sh, src_gt, src, value);
        ds.has_nodata = true;
        ds.raster.set(0, sh as isize / 2, sw as isize / 2, -9999.0).unwrap();
        let (src_srs, dst_srs) = (SpatialRef::from_epsg(src).unwrap(), SpatialRef::from_epsg(dst).unwrap());
        for resampling in methods {
            let at = format!("{name} {resampling:?} {kernel_version:?}");
            let o = WarpOptions {
                dst_srs: Some(dst_srs.clone()),
                dst_transform: Some(dst_gt),
                size: Some((width, height)),
                resampling,
                kernel_version,
                grid_invariant: true,
                ..Default::default()
            };
            let whole = warp(&[&ds], &o).unwrap().raster.data.to_f64_vec();
            let rw = RegionWarp::new(
                (sw, sh),
                src_gt,
                &src_srs,
                &dst_srs,
                dst_gt,
                resampling,
                0.125,
                DataType::F64,
                vec![Some(-9999.0)],
                Some(-9999.0),
            )
            .unwrap()
            .with_kernel_version(kernel_version)
            .with_grid_invariance(true);
            let (mut sampled, mut warped) = (0, 0);
            for region in [(0, 0, 260, 280), (0, 0, 80, 280), (80, 0, 180, 129), (80, 129, 180, 151), (7, 150, 1, 130)] {
                let (dx, dy, dw, dh) = region;
                let ctx = rw.context();
                let exact = ctx.source_window(dx, dy, dw, dh);
                if let Some(window) = ctx.sampled_source_window(dx, dy, dw, dh) {
                    sampled += 1;
                    let (x, y, w, h, ..) = exact.unwrap();
                    let (wx, wy, ww, wh, ..) = window;
                    if w > 0 && h > 0 {
                        assert!(
                            wx <= x && wy <= y && wx + ww >= x + w && wy + wh >= y + h,
                            "{at} {region:?}: {window:?} does not hold {exact:?}"
                        );
                        // Regions that leave the source also read along its edge.
                        let most = excess.unwrap_or(0) + 2 * SAMPLED_ROWS;
                        assert!(ww <= w + 2 * most && wh <= h + 2 * most, "{at} {region:?}: {window:?} for {exact:?}");
                    }
                }
                let Some(window) = rw.source_window(region).filter(|w| w.2 > 0 && w.3 > 0) else { continue };
                let (wx, wy, ww, wh) = window;
                let data = ds.raster.data.to_f64_vec();
                let data = (wy..wy + wh).flat_map(|r| data[r * sw + wx..r * sw + wx + ww].iter().copied()).collect();
                let (out, _) = rw.warp(region, window, &RasterData::F64(data), None, -9999.0, false).unwrap();
                for (i, v) in out.to_f64_vec().into_iter().enumerate() {
                    let full = whole[(dy + i / dw) * width + dx + i % dw];
                    assert_eq!(v.to_bits(), full.to_bits(), "{at} {region:?}: pixel {i}, {v} for {full}");
                    warped += usize::from(v != -9999.0);
                }
            }
            assert!(warped > 10_000, "{at}: {warped} pixels warped");
            assert!(if excess.is_some() { sampled >= 4 } else { sampled < 5 }, "{at}: {sampled} sampled windows");
        }
    }
}

#[test]
fn sampled_source_windows_hold_every_pixel_read_gdal312() {
    sampled_source_windows_hold_every_pixel_read(KernelVersion::Gdal312, [Resampling::Bilinear, Resampling::Lanczos]);
}

#[test]
fn sampled_source_windows_hold_every_pixel_read_gdal313() {
    sampled_source_windows_hold_every_pixel_read(KernelVersion::Gdal313, [Resampling::Nearest, Resampling::Cubic]);
}

/// A pixel's centre can lie inside the source, or far from the line between its corners, when
/// the corners do not show it: columns of 180° pixels over a polar source read what the
/// window bounded pixel by pixel holds.
#[test]
fn source_windows_of_narrow_regions_hold_every_pixel_read() {
    let (src, dst) = (SpatialRef::from_epsg(3413).unwrap(), SpatialRef::from_epsg(4326).unwrap());
    for west in [-135.0, -100.0] {
        let rw = RegionWarp::new(
            (2000, 2000),
            [-1e6, 1000.0, 0.0, -9e5, 0.0, -1000.0],
            &src,
            &dst,
            [west, 180.0, 0.0, 85.0, 0.0, -15.0 / 400.0],
            Resampling::Nearest,
            0.125,
            DataType::F32,
            vec![None],
            None,
        )
        .unwrap()
        .with_grid_invariance(true);
        let region = (0, 0, 1, 400);
        let window = rw.source_window(region).unwrap();
        assert!(window.2 > 0 && window.3 > 0, "{west}: {window:?}");
        let data = RasterData::F32(vec![1.0; window.2 * window.3]);
        let (out, _) = rw.warp(region, window, &data, None, 0.0, false).unwrap();
        assert!(out.to_f64_vec().iter().sum::<f64>() > 100.0, "{west}: the column crosses the source");
    }
}

/// A nodata or masked pixel that only the margin of a sampled window holds changes no value: the region
/// warps as from its window bounded pixel by pixel.
#[test]
fn invalid_pixels_in_the_margin_of_a_sampled_source_window_changes_nothing() {
    let (src, dst) = (SpatialRef::from_epsg(32631).unwrap(), SpatialRef::from_epsg(32632).unwrap());
    let src_gt = [500_000.0, 60.0, 0.0, 5_000_000.0, 0.0, -60.0];
    let dst_gt = [28_000.0, 60.0, 0.0, 5_002_000.0, 0.0, -60.0];
    let region = (100, 100, 150, 150);
    for (resampling, bands, masked) in [
        (Resampling::Bilinear, 1, false),
        (Resampling::Cubic, 1, false),
        (Resampling::Bilinear, 3, false),
        (Resampling::Cubic, 3, false),
        (Resampling::Bilinear, 1, true),
        (Resampling::Cubic, 1, true),
    ] {
        let at = format!("{resampling:?}, {bands} bands, masked {masked}");
        let nodata = vec![(!masked).then_some(0.0); bands];
        // `reproject` warps masked bands with the resolved working type.
        let rw = RegionWarp::new((500, 450), src_gt, &src, &dst, dst_gt, resampling, 0.125, DataType::U8, nodata, Some(2.0))
            .unwrap()
            .with_grid_invariance(true)
            .with_resolved_working_type(masked);
        let sampled = rw.source_window(region).unwrap();
        let full = rw.context().source_window(region.0, region.1, region.2, region.3).unwrap();
        let exact = (full.0, full.1, full.2, full.3);
        assert!(sampled.0 < exact.0, "{sampled:?} has a margin around {exact:?}");
        let warped = |window: (usize, usize, usize, usize), invalid: (usize, usize), always_mask: bool| {
            let (x, y, w, h) = window;
            let value = |b: usize, c: usize, r: usize| {
                if (c, r) == invalid && !masked { 0 } else { ((c * 7 + r * 3 + b) % 5 + 1) as u8 }
            };
            let data = (0..bands).flat_map(|b| (y..y + h).flat_map(move |r| (x..x + w).map(move |c| value(b, c, r)))).collect();
            let mask: Vec<bool> = (y..y + h).flat_map(|r| (x..x + w).map(move |c| (c, r) != invalid)).collect();
            let mask = (masked && (always_mask || mask.contains(&false))).then_some(mask.as_slice());
            rw.warp(region, window, &RasterData::U8(data), mask, 7.0, false).unwrap().0.to_f64_vec()
        };
        let (margin, inside) = ((exact.0 - 1, exact.1 + 70), (exact.0 + 60, exact.1 + 70));
        let from_sampled = [margin, inside].map(|invalid| warped(sampled, invalid, true));
        *rw.window_cache.lock().unwrap() = Some(WindowCache { region, dst_gt, full, sampled: false });
        let from_exact = [margin, inside].map(|invalid| warped(exact, invalid, true));
        assert_eq!(from_sampled, from_exact, "{at}");
        assert_eq!(warped(exact, margin, false), from_exact[0], "{at}: a mask valid everywhere is no mask");
        assert_ne!(from_exact[0], from_exact[1], "{at}: an invalid pixel that the region reads counts");
    }
}

/// A sampled window that missed a source pixel would give wrong values: the warp refuses it.
#[test]
fn a_sampled_source_window_that_misses_a_pixel_is_refused() {
    let (src, dst) = (SpatialRef::from_epsg(32631).unwrap(), SpatialRef::from_epsg(32632).unwrap());
    let src_gt = [500_000.0, 60.0, 0.0, 5_000_000.0, 0.0, -60.0];
    let dst_gt = [28_000.0, 60.0, 0.0, 5_002_000.0, 0.0, -60.0];
    let region = (100, 100, 150, 150);
    for resampling in [Resampling::Nearest, Resampling::Bilinear] {
        let rw = RegionWarp::new((500, 450), src_gt, &src, &dst, dst_gt, resampling, 0.125, DataType::F64, vec![None], None)
            .unwrap()
            .with_grid_invariance(true);
        let data = |w: (usize, usize, usize, usize)| RasterData::F64(vec![1.0; w.2 * w.3]);
        let window = rw.source_window(region).unwrap();
        assert!(rw.warp(region, window, &data(window), None, 0.0, false).is_ok());
        let short = (window.0, window.1, window.2 - 20, window.3);
        let cached = |w: &mut Option<WindowCache>| w.as_mut().map(|c| (c.full.2 -= 20, c.sampled)).unwrap().1;
        assert!(cached(&mut rw.window_cache.lock().unwrap()), "the region's window is a sampled one");
        let refused = rw.warp(region, short, &data(short), None, 0.0, false);
        assert!(matches!(refused, Err(Error::Unsupported(_))), "{resampling:?}: {refused:?}");
    }
}

/// The same warps' values, pinned: checksums of terrio's results in one chunk and in many
/// (GDAL's kernels, working type and rounding), so that a change to them is seen even where it
/// changes the typed and the `f64` storage alike.
#[test]
fn typed_output_values_are_pinned() {
    let a = raster(60, 40, [500000.0, 30.0, 0.0, 4000000.0, 0.0, -30.0], 32610, |c, r| (c * 7 + r * 3) as f64 + 0.37);
    let b = raster(50, 30, [500600.0, 30.0, 0.0, 3999400.0, 0.0, -30.0], 32610, |c, r| {
        if (c + r) % 5 == 0 { -9999.0 } else { 1000.0 - (c * 3 + r) as f64 * 1.5 }
    });
    let expected = [
        (Resampling::Bilinear, DataType::I16, 0xde648369ef65765d_u64, 0xf34e7b69ef65765d_u64),
        (Resampling::Cubic, DataType::U8, 0xe5d1a0e9ef65765d, 0xe5d1a0e9ef65765d),
        (Resampling::Nearest, DataType::F32, 0xfcbcca5b6f65765d, 0xfcbcca5b6f65765d),
    ];
    for (resampling, out_type, one_chunk, many_chunks) in expected {
        let o = |memory_limit: f64| WarpOptions {
            dst_srs: Some(SpatialRef::from_epsg(4326).unwrap()),
            resampling,
            output_type: Some(out_type),
            src_nodata: Nodata::Values(vec![-9999.0]),
            memory_limit,
            error_threshold: 0.0,
            // Historical GDAL 3.12 chunk-dependent checksums stay exact in reference mode.
            grid_invariant: false,
            kernel_version: KernelVersion::Gdal312,
            ..Default::default()
        };
        let sum = |d: &RasterDataset| {
            super::super::band_f64(&d.raster, 0).iter().fold(0xcbf29ce484222325u64, |h, x| (h ^ x.to_bits()).wrapping_mul(0x100000001b3))
        };
        let one = warp(&[&a, &b], &o(1e9)).unwrap();
        let many = warp(&[&a, &b], &o(4096.0)).unwrap();
        assert_eq!(one.raster.data_type, out_type);
        assert_eq!((sum(&one), sum(&many)), (one_chunk, many_chunks), "{resampling:?}");
    }
}

/// GDAL 3.12's kernels move a warped value equal to the output nodata value off it, except
/// the kernels without any mask, which `PerformWarp()` has for some types and methods and
/// picks when there is neither a source mask nor an output validity mask.
#[test]
fn values_avoid_the_output_nodata_as_gdals_kernels() {
    use DataType::{F32, F64, I32, U8};
    use Resampling::{Average, Cubic, CubicSpline, Lanczos, Nearest};
    // Without an output nodata value there is nothing to avoid.
    assert!(!avoids_nodata(F64, Lanczos, None, 3, 0.0, true));
    // One band, no source mask, an output starting off its nodata value, a mask-free kernel.
    assert!(!avoids_nodata(U8, Nearest, Some(255.0), 1, 0.0, false));
    assert!(!avoids_nodata(F32, Cubic, Some(-1.0), 1, 0.0, false));
    // A source mask; several bands; an output starting at its nodata value.
    assert!(avoids_nodata(U8, Nearest, Some(255.0), 1, 0.0, true));
    assert!(avoids_nodata(U8, Nearest, Some(255.0), 2, 0.0, false));
    assert!(avoids_nodata(U8, Nearest, Some(255.0), 1, 255.0, false));
    // No mask-free kernel for the type or the method.
    assert!(avoids_nodata(F64, Nearest, Some(9999.0), 1, 0.0, false));
    assert!(avoids_nodata(I32, Nearest, Some(-1.0), 1, 0.0, false));
    assert!(avoids_nodata(F32, CubicSpline, Some(-1.0), 1, 0.0, false));
    assert!(avoids_nodata(U8, Lanczos, Some(255.0), 1, 0.0, false));
    assert!(avoids_nodata(U8, Average, Some(255.0), 1, 0.0, false));
}

/// A region warped as GDAL 3.12's warped VRT warps it with rasterio's `UNIFIED_SRC_NODATA=YES`:
/// a band without nodata pixels in the window makes every pixel valid, so another band's
/// nodata values there are warped and moved off the output nodata value; otherwise a pixel
/// is valid where any band is. One band without source nodata avoids the output nodata value
/// when the output starts at it.
#[test]
fn region_warp_unifies_validity_and_avoids_the_output_nodata() {
    let srs = SpatialRef::from_epsg(4326).unwrap();
    let gt = [10.0, 0.25, 0.0, 50.0, 0.0, -0.25];
    let (w, h) = (6, 4);
    let n = w * h;
    let region = (0, 0, w, h);
    let window = |rw: &RegionWarp| rw.source_window(region).unwrap();
    let cut = |b: &[f64], (sx, sy, sw, sh): (usize, usize, usize, usize)| -> Vec<f64> {
        (sy..sy + sh).flat_map(|r| (sx..sx + sw).map(move |c| b[r * w + c])).collect()
    };
    let two = RegionWarp::new((w, h), gt, &srs, &srs, gt, Resampling::Nearest, 0.125, DataType::F64, vec![Some(9999.0); 2], Some(9999.0))
        .unwrap();
    let win = window(&two);
    let run = |b1: &[f64], b2: &[f64]| {
        let data = RasterData::F64([cut(b1, win), cut(b2, win)].concat());
        let (out, written) = two.warp(region, win, &data, None, 9999.0, false).unwrap();
        (out.to_f64_vec(), written)
    };
    let mut b1: Vec<f64> = (0..n).map(|i| i as f64).collect();
    b1[0] = 9999.0;
    b1[1] = 9999.0;
    // Band 2 valid everywhere: band 1's nodata values are warped and stay at the nodata value.
    let (v, written) = run(&b1, &vec![1.0; n]);
    assert_eq!(&v[..3], &[9999.0, 9999.0, 2.0]);
    assert_eq!(&v[n..n + 3], &[1.0, 1.0, 1.0]);
    assert!(written.iter().all(|x| *x));
    // Band 2 nodata at pixels 0 and 5: pixel 0 is invalid (nodata in both bands), pixels 1
    // and 5 are valid (one band each), their nodata values warped and left at it.
    let mut b2 = vec![1.0; n];
    b2[0] = 9999.0;
    b2[5] = 9999.0;
    let (v, written) = run(&b1, &b2);
    assert_eq!(&v[..3], &[9999.0, 9999.0, 2.0]);
    assert_eq!(&v[n..n + 6], &[9999.0, 1.0, 1.0, 1.0, 1.0, 9999.0]);
    assert_eq!(&written[..3], &[false, true, true]);
    // One band without source nodata: 255s become 254s when the output starts at 255.
    let one = RegionWarp::new((w, h), gt, &srs, &srs, gt, Resampling::Nearest, 0.125, DataType::U8, vec![None], Some(255.0)).unwrap();
    let win = window(&one);
    let data = RasterData::U8(cut(&(0..n).map(|i| (250 + i % 6) as f64).collect::<Vec<_>>(), win).iter().map(|x| *x as u8).collect());
    let first_row = |init: f64| one.warp(region, win, &data, None, init, false).unwrap().0.to_f64_vec()[..w].to_vec();
    assert_eq!(first_row(255.0), [250.0, 251.0, 252.0, 253.0, 254.0, 254.0]);
    assert_eq!(first_row(0.0), [250.0, 251.0, 252.0, 253.0, 254.0, 255.0]);
}

/// `warp()` moves values equal to the output nodata value off it as GDAL's kernels do: one
/// band without source nodata, its output starting at the nodata value, gets a masked kernel.
#[test]
fn warp_avoids_the_output_nodata() {
    let mut ds = raster(4, 3, [500000.0, 30.0, 0.0, 4000000.0, 0.0, -30.0], 32610, |c, r| (c + 4 * r) as f64);
    ds.has_nodata = false;
    let out = warp(&[&ds], &WarpOptions { dst_nodata: Nodata::Values(vec![5.0]), ..Default::default() }).unwrap();
    let v = out.raster.data.to_f64_vec();
    assert_eq!(out.nodata(), Some(5.0));
    assert_eq!(&v[4..7], &[4.0, f64::from(f32::from_bits(5.0f32.to_bits() + 1)), 6.0]);
}

/// A 64 x 48 Byte source of `value`s but for a diagonal of 3s (no nodata of its own), the
/// options warping it to Byte on its own grid, one column wider, with output nodata `value`
/// and a memory limit that makes several chunks; and the chunks.
fn nodata_case(value: f64, r: Resampling) -> (RasterDataset, WarpOptions, Vec<Chunk>) {
    let gt = [500000.0, 30.0, 0.0, 4000000.0, 0.0, -30.0];
    let mut ds = raster(64, 48, gt, 32610, |c, r| if c == r { 3.0 } else { value });
    ds.has_nodata = false;
    // A Byte source, so that GDAL's kernels work in Byte (see `working_type`).
    ds.raster.data = RasterData::from_f64_vec(DataType::U8, ds.raster.data.to_f64_vec());
    ds.raster.data_type = DataType::U8;
    let o = WarpOptions {
        dst_nodata: Nodata::Values(vec![value]),
        output_type: Some(DataType::U8),
        resampling: r,
        dst_transform: Some(gt),
        size: Some((65, 48)),
        memory_limit: 2000.0,
        ..Default::default()
    };
    let p = Plan::new(&[&ds], &o).unwrap();
    let t = p.transformer(0).unwrap();
    let (_, chunks, _) = p.context(0, &t, &o, Held::Whole { read: false }, &mut Vec::new());
    assert!(chunks.len() > 1, "{} chunks", chunks.len());
    (ds, o, chunks)
}

/// Warped onto values (GDAL without `INIT_DEST`): pixels nothing is warped to keep them; and a
/// kernel without masks (nearest, Byte) moves warped values off the output nodata only in the
/// chunks with a nodata value among those they start with, where GDAL makes an output validity
/// mask. Kernels with masks always do.
#[test]
fn warp_onto_keeps_values_and_avoids_the_nodata_per_chunk() {
    let (ds, o, chunks) = nodata_case(255.0, Resampling::Nearest);
    let (w, h) = (65, 48);
    let starting = |nodata_at: Option<usize>| {
        let mut v = vec![7u8; w * h];
        if let Some(i) = nodata_at {
            v[i] = 255;
        }
        RasterData::U8(v)
    };
    let warped = |init: &RasterData, o: &WarpOptions| warp_onto(&[&ds], o, init).unwrap().raster.data.to_f64_vec();
    // No nodata value to start with: nothing moves, and the column outside the source keeps 7.
    let v = warped(&starting(None), &o);
    assert_eq!((v[0], v[1], v[64], v[65]), (3.0, 255.0, 7.0, 255.0));
    assert_eq!(v.iter().filter(|x| **x == 254.0).count(), 0);
    // A nodata value in the last chunk's column outside the source: that chunk's values move.
    let last = chunks.iter().find(|c| c.dx + c.dw == w).unwrap();
    let v = warped(&starting(Some(last.dy * w + w - 1)), &o);
    assert_eq!(v[last.dy * w + w - 1], 255.0);
    for c in &chunks {
        for (row, col) in (c.dy..c.dy + c.dh).flat_map(|r| (c.dx..(c.dx + c.dw).min(64)).map(move |x| (r, x))) {
            let expected = if row == col {
                3.0
            } else if std::ptr::eq(c, last) {
                254.0
            } else {
                255.0
            };
            assert_eq!(v[row * w + col], expected, "row {row} col {col}");
        }
    }
    // Average has no kernel without masks: every chunk's values move.
    let (ds, o, _) = nodata_case(255.0, Resampling::Average);
    let v = warp_onto(&[&ds], &o, &starting(None)).unwrap().raster.data.to_f64_vec();
    assert_eq!((v[1], v[64]), (254.0, 7.0));
    assert_eq!(v.iter().filter(|x| **x == 255.0).count(), 0);
}

/// The warning GDAL's warper gives for values moved off the output nodata, in its words, once
/// per kernel run (a chunk), only while recording.
#[test]
fn records_gdals_nodata_warning_once_per_kernel_run() {
    // 77: no other test's nodata value, as the recording is global.
    let (ds, o, chunks) = nodata_case(77.0, Resampling::Average);
    let ours = || take_nodata_warnings().into_iter().filter(|w| w.starts_with("Value 77 ")).collect::<Vec<_>>();
    // A region of a warped VRT is one kernel run: one warning, none when nothing moves.
    let srs = SpatialRef::from_epsg(4326).unwrap();
    let gt = [10.0, 0.25, 0.0, 50.0, 0.0, -0.25];
    let one = RegionWarp::new((6, 4), gt, &srs, &srs, gt, Resampling::Nearest, 0.125, DataType::U8, vec![None], Some(77.0)).unwrap();
    let region = (0, 0, 6, 4);
    let win = one.source_window(region).unwrap();
    let data = RasterData::U8(vec![77; win.2 * win.3]);
    record_nodata_warnings(true);
    warp(&[&ds], &o).unwrap();
    let warnings = ours();
    one.warp(region, win, &data, None, 77.0, false).unwrap();
    one.warp(region, win, &data, None, 77.0, false).unwrap();
    let regions = ours().len();
    one.warp(region, win, &data, None, 0.0, false).unwrap();
    let unmoved = ours().len();
    record_nodata_warnings(false);
    assert_eq!((regions, unmoved), (2, 0));
    assert_eq!(warnings.len(), chunks.len());
    assert_eq!(
        warnings[0],
        "Value 77 in the source dataset has been changed to 76 in the destination dataset to avoid being treated as NoData. \
             To avoid this, select a different NoData value for the destination dataset."
    );
    warp(&[&ds], &o).unwrap();
    assert!(ours().is_empty());
}

/// A region warped to another type than its source's rounds and clamps nearest values: the
/// working type is the output type, so source values do not pass through unconverted.
#[test]
fn region_warp_to_another_type_rounds_nearest_values() {
    let srs = SpatialRef::from_epsg(4326).unwrap();
    let gt = [10.0, 0.25, 0.0, 50.0, 0.0, -0.25];
    let warp = RegionWarp::new((2, 2), gt, &srs, &srs, gt, Resampling::Nearest, 0.125, DataType::U8, vec![None], None).unwrap();
    let region = (0, 0, 2, 2);
    let win = warp.source_window(region).unwrap();
    assert_eq!((win.2, win.3), (2, 2));
    let (out, _) = warp.warp(region, win, &RasterData::F32(vec![2.6, 300.0, -1.0, 7.0]), None, 0.0, false).unwrap();
    assert!(matches!(out, RasterData::U8(v) if v == [3, 255, 0, 7]));
}

/// A region of 64-bit integers keeps rounding nearest values through `warp_round`, which moves
/// odd values from 2^52 to the even value above (gdalwarp 3.8.4 warps 2^52 + 1 and 2^52 + 3 to
/// 2^52 + 2 and 2^52 + 4 too): such values are not stored as they are.
#[test]
fn region_warp_rounds_large_64_bit_nearest_values() {
    let srs = SpatialRef::from_epsg(4326).unwrap();
    let gt = [10.0, 0.25, 0.0, 50.0, 0.0, -0.25];
    let warp = RegionWarp::new((2, 2), gt, &srs, &srs, gt, Resampling::Nearest, 0.125, DataType::I64, vec![None], None).unwrap();
    let region = (0, 0, 2, 2);
    let win = warp.source_window(region).unwrap();
    let big = 1i64 << 52;
    let (out, _) = warp.warp(region, win, &RasterData::I64(vec![big + 1, big + 3, -5, 7]), None, 0.0, false).unwrap();
    assert!(matches!(out, RasterData::I64(v) if v == [big + 2, big + 4, -5, 7]));
}

/// `average`'s running mean taken while visiting the pixels equals, bit for bit,
/// `area_value`'s over the `(value, weight)` pairs collected from the same pixels, as the
/// other area methods collect them: invalid pixels left out, pixels of zero weight counted
/// but not weighted, and no value when no valid pixel has a weight.
#[test]
fn average_in_place_equals_area_value_over_the_collected_pairs() {
    let (width, height) = (7, 6);
    let data: Vec<u16> = (0..width * height).map(|i| (i * 7919 % 65_521) as u16).collect();
    let mut valid: Vec<bool> = (0..width * height).map(|i| i % 5 != 2).collect();
    // The window's column 3 (the source's 4), rows 0-2, all invalid: a cell of only invalid
    // pixels.
    for y in 0..3 {
        valid[y * width + 4] = false;
    }
    let bands = [data.as_slice()];
    let masks = [Some(valid)];
    let src = SrcData { bands: &bands, valid: &masks, density: None, alpha_valid: None, shared_valid: None, width, origin: (0, 0) };
    let win = Chunk { dx: 0, dy: 0, dw: 1, dh: 1, sx: 1, sy: 0, sw: 6, sh: 6, raw_w: 6.0, raw_h: 6.0, frame: None };
    let k = Kernel::new(&src, win, 0.3, 0.3, Resampling::Average);
    // Fractional edge weights as `warp_area_row` gives them, a zero-weight last column and row
    // (a pixel corner on a source edge), and a column of zero weight inside.
    let wy = |y: usize| [0.25, 1.0, 1.0, 0.6, 1.0, 0.0][y];
    let wx = |x: usize, w: f64| w * [0.7, 1.0, 0.0, 1.0, 0.35, 0.0][x];
    let cells = [(0..6, 0..6), (1..4, 0..3), (4..5, 3..4), (3..4, 0..3), (2..3, 0..5), (5..6, 0..6), (0..6, 5..6)];
    let mut weighted = Vec::new();
    for (xs, ys) in cells {
        let mut pairs = Vec::new();
        for y in ys.clone() {
            for x in xs.clone() {
                if k.valid(0, x, y) {
                    pairs.push((k.value(0, x, y), wx(x, wy(y))));
                }
            }
        }
        let collected = area_value(Resampling::Average, &mut pairs, true);
        let in_place = k.average(0, xs.clone(), ys.clone(), wy, wx);
        assert_eq!(in_place.map(f64::to_bits), collected.map(f64::to_bits), "columns {xs:?}, rows {ys:?}");
        weighted.push(in_place.is_some());
    }
    // The last four: only invalid pixels, then only pixels of zero weight.
    assert_eq!(weighted, [true, true, true, false, false, false, false]);
}

/// The general kernel, its column weights computed once (up to 64 columns) or per tap (more),
/// equals bit for bit `GWKResample()`'s per-tap sum as it was computed before, over valid
/// pixels only: 41 and 81 columns of a bilinear kernel stretched to the output's width.
#[test]
fn general_kernel_weights_wide_and_narrow_footprints_alike() {
    let (width, height) = (200, 9);
    let data: Vec<f32> = (0..width * height).map(|i| (i * 7919 % 1009) as f32 * 0.37).collect();
    let valid: Vec<bool> = (0..width * height).map(|i| i % 7 != 3).collect();
    let bands = [data.as_slice()];
    let masks = [Some(valid.clone())];
    let src = SrcData { bands: &bands, valid: &masks, density: None, alpha_valid: None, shared_valid: None, width, origin: (0, 0) };
    let win = Chunk { dx: 0, dy: 0, dw: 1, dh: 1, sx: 0, sy: 0, sw: width, sh: height, raw_w: 200.0, raw_h: 9.0, frame: None };
    let (sx, sy, yscale): (f64, f64, f64) = (100.3, 4.7, 0.5);
    let per_tap = |xscale: f64| {
        let w = |d: f64, s: f64| Resampling::Bilinear.weight(d * s);
        let (xr, yr) = ((1.0 / xscale).ceil() as i64, (1.0 / yscale).ceil() as i64);
        let (ix, iy) = ((sx - 0.5).floor() as i64, (sy - 0.5).floor() as i64);
        let (dx, dy) = (sx - 0.5 - ix as f64, sy - 0.5 - iy as f64);
        let (mut acc, mut wsum) = (0.0, 0.0);
        for j in -yr..=yr {
            let wy = w(j as f64 - dy, yscale);
            let (mut la, mut lw) = (0.0, 0.0);
            for i in -xr..=xr {
                let at = (iy + j) as usize * width + (ix + i) as usize;
                if valid[at] {
                    let wx = w(i as f64 - dx, xscale);
                    la += f64::from(data[at]) * wx;
                    lw += wx;
                }
            }
            acc += la * wy;
            wsum += lw * wy;
        }
        if (0.99999..=1.00001).contains(&wsum) { acc } else { acc / wsum }
    };
    for (xscale, columns) in [(0.05, 41), (0.025, 81)] {
        let k = Kernel::new(&src, win, xscale, yscale, Resampling::Bilinear);
        assert_eq!(2 * k.reach.0 + 1, columns);
        assert_eq!(k.general(0, sx, sy).map(f64::to_bits), Some(per_tap(xscale).to_bits()), "{columns} columns");
    }
}

/// Bilinear downsampling starts at `1 - reach` (matching GDAL 3.12/3.13's `GWKResample()`),
/// so a non-finite pixel at the zero-weight `-reach` row or column does not poison the output.
#[test]
fn bilinear_downsampling_ignores_zero_weight_leading_row_and_column() {
    let (width, height) = (12, 12);
    let mut data = vec![100.0f32; width * height];
    // For sx = sy = 5.5, ix = iy = 5, dx = dy = 0.0. At scale = 0.5 or 0.6, reach = 2,
    // so `-reach` is row/col 3 (weight 0), while `1 - reach` starts at row/col 4.
    for c in 0..width {
        data[3 * width + c] = f32::NAN;
    }
    for r in 0..height {
        data[r * width + 3] = f32::INFINITY;
    }
    let bands = [data.as_slice()];
    let masks = [None];
    let src = SrcData { bands: &bands, valid: &masks, density: None, alpha_valid: None, shared_valid: None, width, origin: (0, 0) };
    let win =
        Chunk { dx: 0, dy: 0, dw: 1, dh: 1, sx: 0, sy: 0, sw: width, sh: height, raw_w: width as f64, raw_h: height as f64, frame: None };
    for scale in [0.5, 0.6, 0.64] {
        let k = Kernel::new(&src, win, scale, scale, Resampling::Bilinear);
        assert_eq!(k.init, (1 - k.reach.0, 1 - k.reach.1));
        for (sx, sy) in [(5.5, 5.5), (5.8, 5.9), (6.2, 5.7)] {
            let v = k.general(0, sx, sy).unwrap();
            assert!(v.is_finite() && (v - 100.0).abs() < 1e-12, "scale={scale} ({sx},{sy}): {v}");
        }
    }
    let k_lanczos = Kernel::new(&src, win, 0.5, 0.5, Resampling::Lanczos);
    assert_eq!(k_lanczos.init, (-k_lanczos.reach.0, -k_lanczos.reach.1));
    // At 1/161, `ceil(1 / sx) * sx` rounds 1 ULP below 1.0, so `-reach` has nonzero weight
    // `2^-53` at `dx = 0` and is retained in both `Kernel::new` and `tap_box`.
    let sx = 1.0 / 161.0;
    let k_161 = Kernel::new(&src, win, sx, 0.5, Resampling::Bilinear);
    assert_eq!(k_161.reach.0, 161);
    assert_eq!(k_161.init.0, -161);
    assert_eq!(k_161.init.1, 1 - k_161.reach.1);
}

/// The unmasked multi-band kernels (bilinear, cubic, cubic spline, Lanczos, both upsampling
/// and downsampling across narrow and wide footprints) match the per-band masked path when
/// every source pixel is valid.
#[test]
fn unmasked_multiband_kernels_match_per_band_kernels() {
    let _planes = KEEP_PLANES_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let srs = SpatialRef::from_epsg(32611).unwrap();
    let (sw, sh, bands) = (48, 48, 4);
    let src_gt = [380_000.0, 1.0, 0.0, 3_770_000.0, 0.0, -1.0];
    let make_u8 = |w: usize, h: usize| -> RasterData {
        let mut v = Vec::with_capacity(bands * w * h);
        for b in 0..bands {
            for y in 0..h {
                for x in 0..w {
                    v.push(((x * 7 + y * 13 + b * 41 + (x ^ y) * 3) % 256) as u8);
                }
            }
        }
        RasterData::U8(v)
    };
    let make_i16 = |w: usize, h: usize| -> RasterData {
        let mut v = Vec::with_capacity(bands * w * h);
        for b in 0..bands {
            for y in 0..h {
                for x in 0..w {
                    v.push((((x * 37 + y * 53 + b * 101) % 2000) as i16) - 1000);
                }
            }
        }
        RasterData::I16(v)
    };
    let make_f32 = |w: usize, h: usize| -> RasterData {
        let mut v = Vec::with_capacity(bands * w * h);
        for b in 0..bands {
            for y in 0..h {
                for x in 0..w {
                    v.push((x as f32 * 0.37 + y as f32 * 0.71 - b as f32 * 11.25).sin() * 100.0);
                }
            }
        }
        RasterData::F32(v)
    };
    let cases = [
        // 1.56x downsampling (3x3 / 4x4 bilinear), 2x, 4x, >8-tap (10x), and upsampling.
        (31, 31, 1.55),
        (24, 24, 2.0),
        (12, 12, 4.0),
        (5, 5, 9.6),
        (60, 60, 0.8),
    ];
    for method in [Resampling::Bilinear, Resampling::Cubic, Resampling::CubicSpline, Resampling::Lanczos] {
        for (dw, dh, px) in cases {
            let dst_gt = [380_000.3, px, 0.0, 3_770_000.0 - 0.2, 0.0, -px];
            for dt in [DataType::U8, DataType::I16, DataType::F32] {
                let rw = RegionWarp::new((sw, sh), src_gt, &srs, &srs, dst_gt, method, 0.125, dt, vec![None; bands], None).unwrap();
                let region = (0, 0, dw, dh);
                let win = rw.source_window(region).unwrap();
                let data = match dt {
                    DataType::U8 => make_u8(win.2, win.3),
                    DataType::I16 => make_i16(win.2, win.3),
                    DataType::F32 => make_f32(win.2, win.3),
                    _ => unreachable!(),
                };
                let all_valid = vec![true; win.2 * win.3];
                let (unmasked, w_unmasked) = rw.warp(region, win, &data, None, 0.0, false).unwrap();
                let (masked, w_masked) = rw.warp(region, win, &data, Some(&all_valid), 0.0, false).unwrap();
                assert_eq!(w_unmasked, w_masked, "{method:?} {dt:?} scale={px}");
                // Without its validity planes, a window valid everywhere is warped as the
                // masked kernels warp it.
                let (kept, _) = keeping_planes(|| rw.warp(region, win, &data, Some(&all_valid), 0.0, false).unwrap());
                let bits = |v: &RasterData| v.to_f64_vec().into_iter().map(f64::to_bits).collect::<Vec<_>>();
                assert_eq!(bits(&masked), bits(&kept), "{method:?} {dt:?} scale={px}: planes kept or dropped");
                let a = unmasked.to_f64_vec();
                let b = masked.to_f64_vec();
                assert_eq!(a.len(), b.len());
                // Compare continuous f64 values first when integer rounding sits on a `.5`
                // boundary where split-accumulator FP reassociation can flip by 1 ULP.
                let rw_f64 =
                    RegionWarp::new((sw, sh), src_gt, &srs, &srs, dst_gt, method, 0.125, DataType::F64, vec![None; bands], None).unwrap();
                let (ref_unmasked, _) = rw_f64.warp(region, win, &data, None, 0.0, false).unwrap();
                let (ref_masked, _) = rw_f64.warp(region, win, &data, Some(&all_valid), 0.0, false).unwrap();
                let ra = ref_unmasked.to_f64_vec();
                let rb = ref_masked.to_f64_vec();
                for (idx, ((&x, &y), (&fx, &fy))) in a.iter().zip(&b).zip(ra.iter().zip(&rb)).enumerate() {
                    assert!(
                        (fx - fy).abs() <= 1e-11 * fx.abs().max(1.0),
                        "{method:?} {dt:?} scale={px} idx={idx}: f64 unmasked={fx}, masked={fy}"
                    );
                    if dt == DataType::F32 {
                        assert!((x - y).abs() <= 1e-4, "{method:?} {dt:?} scale={px} idx={idx}: unmasked={x}, masked={y}");
                    } else if x != y {
                        let near_half = ((fy + 0.5) - (fy + 0.5).round()).abs() < 1e-11;
                        assert!(
                            near_half && (x - y).abs() == 1.0,
                            "{method:?} {dt:?} scale={px} idx={idx}: unmasked={x}, masked={y}, f64=({fx}, {fy})"
                        );
                    }
                }
            }
        }
    }
}

/// The Lanczos weights of GDAL's optimised kernel are the windowed sinc's, tap after tap: at a
/// scale of 1 or more as they are, below 1 times GDAL's `pi^4`, which the weight sum divides
/// out. Offsets across a pixel, taps from -3 on, scales above and below 1.
#[test]
fn lanczos_taps_follow_the_windowed_sinc() {
    let pi4 = std::f64::consts::PI.powi(4);
    for k in 0..=20 {
        let delta = k as f64 / 20.0;
        for scale in [1.0, 1.5, 0.75, 0.5, 0.31, 0.125] {
            let factor = if scale < 1.0 { pi4 } else { 1.0 };
            let first = if scale < 1.0 { -(3.0f64 / scale).ceil() as i64 } else { -3 };
            let n = (2 * -first + 2) as usize;
            let mut got = vec![0.0; n];
            LanczosTaps::fill(first, delta, scale, &mut got);
            for (t, w) in got.iter().enumerate() {
                let d = (first + t as i64) as f64 - delta;
                let x = if scale < 1.0 { d * scale } else { d };
                // Below 1, GDAL steps the tap's position by the scale: one meant to be 0
                // lands a rounding error away, and its weight is that of two such sines.
                if x.abs() > 3.0 || (scale < 1.0 && x.abs() < 1e-6) {
                    continue;
                }
                let want = Resampling::Lanczos.weight(x) * if x == 0.0 { 1.0 } else { factor };
                assert!((w - want).abs() <= 1e-9 * factor, "delta {delta}, scale {scale}, tap {}: {w} against {want}", first + t as i64);
            }
        }
    }
}

/// A Float32 raster reduced 3 times by Lanczos (30 x 30 to 10 x 10, EPSG:4326 to itself, in
/// GDAL's chunk-dependent sampling) has GDAL's values bit for bit. Reference: GDAL 3.12.2's
/// `GDALReprojectImage` (rasterio 1.5.2, one thread, source nodata -9999); its
/// `GWKResampleOptimizedLanczos()` is 3.13.3's. Each output pixel's centre falls on a source
/// pixel's, the tap GDAL's stepped positions miss: the windowed sinc's own weights give other
/// values. Both kernel versions, whose scales agree on this affine grid.
///
/// On row 2 (`j0 = -7`, `dy = 0`, `scale = 1/3`), seven steps of `1/3` leave `x = -1.11e-16`
/// instead of `0`, so the centre tap divides two `O(1e-16)` rotation residuals by `x^2`. A
/// 1-ulp difference in `cos(-7*pi/9)` between glibc (`0xbfe8_836f_a2cf_5036`, correctly
/// rounded) and Apple libm / the MSVC CRT (`0xbfe8_836f_a2cf_5035`, +1 ulp) shifts that tap's
/// weight and row 2's ten pixels to a second deterministic pattern (`ROW2_COS_PLUS_1ULP`, a
/// platform-specific regression snapshot rather than an independent macOS/Windows GDAL run);
/// the other 90 pixels match `GDAL_LANCZOS_10` bit for bit on every platform.
#[test]
fn a_lanczos_reduction_matches_gdal_bit_for_bit() {
    #[rustfmt::skip]
        const GDAL_LANCZOS_10: [u32; 100] = [0x41cafbf4, 0x42f5187e, 0x42ecdfa6, 0x42a6ac18, 0x4311a983, 0x42a3d2ef, 0x431cee5b, 0x42c6dbfa, 0x43181bcd, 0x42e3d9d8, 0x42975910, 0x42ed5032, 0x430f6efc, 0x42e2e7d0, 0x42dfa129, 0x42bf0a1a, 0x430880db, 0x42c6fe59, 0x430392ac, 0x42dab66d, 0x42cb9fcf, 0x4300cc8a, 0x42d9542c, 0x42f06578, 0x4306c333, 0x42c7ad96, 0x432264e1, 0x42d9bb6f, 0x43034ce9, 0x42a5e64c, 0x4329e2f9, 0x4246a2da, 0x43313703, 0x42c0fbaf, 0x43022abd, 0x43233f10, 0x42c38c00, 0x4305076b, 0x42407ccb, 0x4346ff2a, 0x426c1cfc, 0x42411434, 0x432faf0a, 0x4223259b, 0x432bdf0e, 0x42b0a93b, 0x42f43c69, 0x431f8229, 0x42927f5c, 0x4360e149, 0x42ab8a0b, 0x4292893a, 0x4348ab98, 0x4296f8d4, 0x431ec617, 0x4207c4cc, 0x4323cc8f, 0x42a17e95, 0x42e5713a, 0x4325546f, 0x42d46680, 0x42e54cdf, 0x43131c4b, 0x42796c47, 0x434176d6, 0x426b7d34, 0x433cd6f9, 0x42d67971, 0x430b0a06, 0x42ac3210, 0x430526ca, 0x430b8227, 0x4289c829, 0x42d0334a, 0x4309d040, 0x426467b6, 0x433b25a4, 0x424a18a7, 0x4331b164, 0x42dc67bc, 0x41d2791c, 0x4332c75a, 0x42b967e2, 0x43006eb1, 0x4321ba28, 0x42c00638, 0x43030fa5, 0x4242b797, 0x4330902a, 0x4245164d, 0x428540be, 0x43275bfc, 0x421b074c, 0x432aedea, 0x42abbb94, 0x42f238f9, 0x431ceace, 0x4293a1e3, 0x434b0a99, 0x4295698c];
    #[cfg(not(all(target_os = "linux", target_env = "gnu")))]
        #[rustfmt::skip]
        const ROW2_COS_PLUS_1ULP: [u32; 10] = [0x43022a9c, 0x42f3e186, 0x42e9c0eb, 0x42d61e79, 0x42fd7323, 0x42dd973b, 0x4305bc9a, 0x4302e489, 0x42de4bdc, 0x42d1bf13];
    let p3 = std::f64::consts::PI / 3.0 * (-7.0 * (1.0 / 3.0));
    let expected = match p3.cos().to_bits() {
        0xbfe8_836f_a2cf_5036 => GDAL_LANCZOS_10,
        #[cfg(not(all(target_os = "linux", target_env = "gnu")))]
        0xbfe8_836f_a2cf_5035 => {
            let mut e = GDAL_LANCZOS_10;
            e[20..30].copy_from_slice(&ROW2_COS_PLUS_1ULP);
            e
        }
        other => panic!("unexpected cos(-7*pi/9) bits: {other:#018x}"),
    };
    let source =
        raster(30, 30, [2.0, 0.001, 0.0, 45.0, 0.0, -0.001], 4326, |c, r| ((c * 37 + r * 91) % 251) as f64 * 1.25 - 40.0 + c as f64 * 0.13);
    for kernel_version in [KernelVersion::Gdal312, KernelVersion::Gdal313] {
        let options = WarpOptions {
            dst_srs: Some(SpatialRef::from_epsg(4326).unwrap()),
            resampling: Resampling::Lanczos,
            size: Some((10, 10)),
            grid_invariant: false,
            kernel_version,
            ..Default::default()
        };
        let out = warp(&[&source], &options).unwrap().raster;
        assert_eq!((out.x_min, out.cols, out.rows), (2.0, 10, 10));
        assert!((out.cell_size_x - 0.003).abs() < 1e-15 && (out.cell_size_y - 0.003).abs() < 1e-15);
        let RasterData::F32(values) = &out.data else { panic!("expected Float32, got {:?}", out.data.data_type()) };
        let bits: Vec<u32> = values.iter().map(|v| v.to_bits()).collect();
        assert_eq!(bits, expected, "{kernel_version:?}");
    }
}

/// Stable sampling keeps the windowed sinc's Lanczos weights: the same world field stored from
/// 0 and from -180 degrees, warped to Web Mercator, gives the same values. With GDAL's weights,
/// a sample within rounding of a pixel's centre in one layout (an offset of 1 - 3e-14) and on
/// it in the other weighed its centre tap 1.0059: the sum left the band where it is not
/// normalised, and 368 of the 7,200 pixels differed by 4e-6.
#[test]
fn stable_lanczos_values_do_not_follow_the_storage_of_a_world() {
    let radius = 6378137.0f64;
    let height = radius * 50f64.to_radians().tan().ln();
    let outputs: Vec<Vec<f64>> = [0.0f64, -180.0]
        .iter()
        .map(|&west| {
            let source = typed_raster(DataType::F64, 360, 20, [west, 1.0, 0.0, 10.0, 0.0, -1.0], 4326, |c, _| {
                match (west as i64 + c as i64).rem_euclid(360) {
                    359 => 2.0,
                    0 => 4.0,
                    _ => 1.0,
                }
            });
            let options = WarpOptions {
                dst_srs: Some(SpatialRef::from_epsg(3857).unwrap()),
                extent: Some((-std::f64::consts::PI * radius, -height, std::f64::consts::PI * radius, height)),
                size: Some((360, 20)),
                resampling: Resampling::Lanczos,
                output_type: Some(DataType::F64),
                dst_nodata: Nodata::Values(vec![-999.0]),
                grid_invariant: true,
                ..Default::default()
            };
            warp(&[&source], &options).unwrap().raster.data.to_f64_vec()
        })
        .collect();
    assert!(outputs[0].iter().all(|&v| v != -999.0));
    let differ = outputs[0].iter().zip(&outputs[1]).filter(|(a, b)| (*a - *b).abs() > 1e-8).count();
    assert_eq!(differ, 0, "of {} pixels", outputs[0].len());
}

/// `warp_row_with`'s lean loop, which samples a point inside its chunk's window on the first
/// try without the general loop's checks, gives the general loop's values bit for bit: a UTM
/// source warped to longitudes and latitudes in GDAL's chunk-dependent sampling, in chunks
/// small enough that many points fall within a pixel of a window's edge (where the general
/// loop transforms them again exactly), for every point kernel and two output types.
#[test]
fn lean_rows_sample_as_the_general_loop() {
    let _rows = GENERAL_ROWS_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let source = raster(97, 83, [500_000.0, 30.0, 0.0, 4_650_000.0, 0.0, -30.0], 32631, |c, r| {
        ((c * 37 + r * 91) % 251) as f64 * 1.25 - 40.0 + (c as f64 * 0.13).sin()
    });
    let lean_before = LEAN_PIXELS.load(Ordering::Relaxed);
    for resampling in [Resampling::Nearest, Resampling::Bilinear, Resampling::Cubic, Resampling::CubicSpline, Resampling::Lanczos] {
        for output_type in [DataType::F32, DataType::U8] {
            let options = WarpOptions {
                dst_srs: Some(SpatialRef::from_epsg(4326).unwrap()),
                resampling,
                output_type: Some(output_type),
                grid_invariant: false,
                kernel_version: KernelVersion::Gdal313,
                memory_limit: 4096.0,
                ..Default::default()
            };
            let bits = |v: Vec<f64>| v.into_iter().map(f64::to_bits).collect::<Vec<_>>();
            GENERAL_ROWS.store(true, Ordering::Relaxed);
            let general = warp(&[&source], &options).unwrap().raster.data.to_f64_vec();
            GENERAL_ROWS.store(false, Ordering::Relaxed);
            let lean = warp(&[&source], &options).unwrap().raster.data.to_f64_vec();
            assert_eq!(bits(lean), bits(general), "{resampling:?} {output_type:?}");
        }
    }
    assert!(LEAN_PIXELS.load(Ordering::Relaxed) > lean_before, "the lean loop sampled pixels");
}

/// The lean loop samples pixels with kernel scales of their own, those of the stable sampling,
/// as the general loop does, bit for bit: a UTM source warped to longitudes and latitudes,
/// whose footprints span about 1.18 source rows (below GDAL 3.12's four-tap threshold of 0.95
/// in scale), for every point kernel, a Float32 and a UInt16 source and two output types.
#[test]
fn lean_rows_sample_pixels_of_their_own_scales_as_the_general_loop() {
    let _rows = GENERAL_ROWS_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let rescaled_before = LEAN_RESCALED_PIXELS.load(Ordering::Relaxed);
    for data_type in [DataType::F32, DataType::U16] {
        let source = typed_raster(data_type, 97, 83, [500_000.0, 30.0, 0.0, 4_650_000.0, 0.0, -30.0], 32631, |c, r| {
            ((c * 37 + r * 91) % 251) as f64 * 1.25 + 40.0 + (c as f64 * 0.13).sin()
        });
        for resampling in [Resampling::Bilinear, Resampling::Cubic, Resampling::CubicSpline, Resampling::Lanczos] {
            for output_type in [DataType::F32, DataType::U8] {
                let options = WarpOptions {
                    dst_srs: Some(SpatialRef::from_epsg(4326).unwrap()),
                    resampling,
                    output_type: Some(output_type),
                    grid_invariant: true,
                    kernel_version: KernelVersion::Gdal312,
                    memory_limit: 4096.0,
                    ..Default::default()
                };
                let bits = |v: Vec<f64>| v.into_iter().map(f64::to_bits).collect::<Vec<_>>();
                GENERAL_ROWS.store(true, Ordering::Relaxed);
                let general = warp(&[&source], &options).unwrap().raster.data.to_f64_vec();
                GENERAL_ROWS.store(false, Ordering::Relaxed);
                let lean = warp(&[&source], &options).unwrap().raster.data.to_f64_vec();
                assert_eq!(bits(lean), bits(general), "{data_type:?} {resampling:?} {output_type:?}");
            }
        }
    }
    assert!(LEAN_RESCALED_PIXELS.load(Ordering::Relaxed) > rescaled_before, "the lean loop sampled pixels of their own scales");
}

/// Nearest samples a region, which records the pixels it writes, in the lean loop: the same
/// values and written pixels as the general one, over the source's edge and its nodata pixels.
#[test]
fn nearest_region_rows_sample_as_the_general_loop() {
    let _rows = GENERAL_ROWS_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let (src, dst) = (SpatialRef::from_epsg(32630).unwrap(), SpatialRef::from_epsg(32631).unwrap());
    let (src_gt, dst_gt) = ([699_960.0, 10.0, 0.0, 4_800_000.0, 0.0, -10.0], [212_800.0, 10.0, 0.0, 4_803_500.0, 0.0, -10.0]);
    let region = (0, 0, 400, 300);
    for (bands, holes, output_type, grid_invariant) in [1, 2].into_iter().flat_map(|bands| {
        [false, true].into_iter().flat_map(move |holes| {
            [DataType::U16, DataType::F32].into_iter().flat_map(move |t| [true, false].map(|g| (bands, holes, t, g)))
        })
    }) {
        let case = format!("{bands} bands, holes {holes}, {output_type:?}, grid invariant {grid_invariant}");
        let nodata = vec![Some(0.0); bands];
        let rw = RegionWarp::new((300, 250), src_gt, &src, &dst, dst_gt, Resampling::Nearest, 0.125, output_type, nodata, Some(0.0))
            .unwrap()
            .with_grid_invariance(grid_invariant);
        let window = rw.source_window(region).unwrap();
        let n = window.2 * window.3;
        let hole = |i: usize| holes && i % n % window.2 < 90 && !i.is_multiple_of(3);
        let data = RasterData::U16((0..n * bands).map(|i| if hole(i) { 0 } else { (i * 37 % 5003 + 1) as u16 }).collect());
        let run = |general| {
            GENERAL_ROWS.store(general, Ordering::Relaxed);
            let before = LEAN_PIXELS.load(Ordering::Relaxed);
            let (out, written) = rw.warp(region, window, &data, None, 7.0, false).unwrap();
            (out.to_f64_vec(), written, LEAN_PIXELS.load(Ordering::Relaxed) - before)
        };
        let (general, general_written, _) = run(true);
        let (lean, lean_written, pixels) = run(false);
        assert_eq!(lean, general, "{case}");
        assert_eq!(lean_written, general_written, "{case}");
        assert!(lean_written.contains(&true) && lean_written.contains(&false), "{case}: the region crosses the source's edge");
        // Bands with a common mask are moved off the output nodata together, in the general loop.
        if !(holes && bands == 2) {
            assert!(pixels > 10_000, "{case}: {pixels} pixels went through the lean loop");
        }
    }
}

/// A chunk whose source window holds no invalid pixel is warped by the unmasked kernels, which
/// give the masked kernels' values: bit for bit, but for the payload of a NaN. Sources with
/// nodata declared and none present (also NaN), with holes (so that some chunks are valid
/// everywhere and others are not), with holes in one of two bands, unified or not, with a
/// cutline that covers some chunks' windows, and with negative zeros, infinities and NaNs that
/// are not the nodata value, in Float32 and Float64. Every source is warped with every point
/// kernel; the cases of GDAL's chunk-dependent and of the grid-invariant sampling, of both
/// kernel rules, of chunks small enough that many pixels lie near a window's edge and of one
/// chunk, and of the source's resolution and a coarser and a finer one are spread over them.
#[test]
fn windows_without_invalid_pixels_sample_as_masked_ones() {
    let _planes = KEEP_PLANES_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let (w, h) = (61, 53);
    let gt = [500_000.0, 30.0, 0.0, 4_650_000.0, 0.0, -30.0];
    let grid = Grid { width: w, height: h, geo_transform: gt };
    let srs = SpatialRef::from_epsg(32631).unwrap();
    let plain = |c: usize, r: usize| ((c * 37 + r * 91) % 251) as f64 * 1.25 - 40.0 + (c as f64 * 0.13).sin();
    let patch = |c: usize, r: usize, (c0, r0): (usize, usize)| (c0..c0 + 4).contains(&c) && (r0..r0 + 4).contains(&r);
    // Negative zeros, infinities and NaNs, where the nodata value is another one.
    let special = |c: usize, r: usize| {
        if patch(c, r, (40, 3)) {
            -0.0
        } else if patch(c, r, (20, 10)) {
            f64::INFINITY
        } else if patch(c, r, (30, 30)) {
            f64::NEG_INFINITY
        } else if patch(c, r, (10, 40)) {
            f64::NAN
        } else if patch(c, r, (50, 30)) {
            // The smallest negative Float64: its product with a weight under a half is -0.0.
            -5e-324
        } else {
            plain(c, r)
        }
    };
    let f32_of = |f: &dyn Fn(usize, usize) -> f64| raster(w, h, gt, 32631, f);
    let clean = f32_of(&|c, r| if patch(c, r, (40, 3)) { -0.0 } else { plain(c, r) });
    // Holes in the lower left only: the chunks over the top and the right are valid everywhere.
    let holes = f32_of(&|c, r| if c < 25 && r > 30 && (c + r) % 3 == 0 { -9999.0 } else { plain(c, r) });
    let specials = f32_of(&special);
    let nan_absent = f32_of(&plain);
    let nan_holes = f32_of(&|c, r| if c < 25 && r > 30 && (c + r) % 3 == 0 { f64::NAN } else { plain(c, r) });
    let f64_specials = typed_raster(DataType::F64, w, h, gt, 32631, special);
    // Holes in the lower left: in the second band, and in the first where the index is a
    // multiple of 8 (a pixel invalid in every band, which a unified mask rejects).
    let band_pair = |holes: bool| {
        let n = w * h;
        let hole = |i: usize| holes && i % w < 20 && i > n / 2 && i.is_multiple_of(4);
        let mut pixels: Vec<u8> = (0..n).map(|i| if hole(i) && i.is_multiple_of(8) { 0 } else { ((i * 37) % 251 + 1) as u8 }).collect();
        pixels.extend((0..n).map(|i| if hole(i) { 0 } else { ((i * 91) % 251 + 1) as u8 }));
        crate::ops::build_affine_raster_data(grid, RasterData::U8(pixels), 2, None, &srs).unwrap()
    };
    let (pair_clean, pair_hole) = (band_pair(false), band_pair(true));
    let cutline = Cutline {
        polygons: vec![vec![vec![
            (500_200.0, 4_648_700.0),
            (501_500.0, 4_648_700.0),
            (501_500.0, 4_649_700.0),
            (500_200.0, 4_649_700.0),
            (500_200.0, 4_648_700.0),
        ]]],
        srs: None,
    };
    let (one, two, nan) = (|| Nodata::Values(vec![-9999.0]), || Nodata::Values(vec![0.0, 0.0]), || Nodata::Values(vec![f64::NAN]));
    let cases: Vec<(&str, Vec<&RasterDataset>, WarpOptions)> = vec![
        ("none present", vec![&clean], WarpOptions { src_nodata: one(), ..Default::default() }),
        ("holes", vec![&holes], WarpOptions { src_nodata: one(), ..Default::default() }),
        ("two bands, none present", vec![&pair_clean], WarpOptions { src_nodata: two(), ..Default::default() }),
        ("two bands, hole in one", vec![&pair_hole], WarpOptions { src_nodata: two(), ..Default::default() }),
        ("two bands, unified", vec![&pair_hole], WarpOptions { src_nodata: two(), unified_src_nodata: Some(true), ..Default::default() }),
        (
            "two bands, not unified",
            vec![&pair_hole],
            WarpOptions { src_nodata: two(), unified_src_nodata: Some(false), ..Default::default() },
        ),
        ("cutline", vec![&clean], WarpOptions { cutline: Some(cutline), ..Default::default() }),
        ("zeros, infinities, NaNs", vec![&specials], WarpOptions { src_nodata: one(), ..Default::default() }),
        ("NaN nodata, none present", vec![&nan_absent], WarpOptions { src_nodata: nan(), ..Default::default() }),
        ("NaN nodata, holes", vec![&nan_holes], WarpOptions { src_nodata: nan(), ..Default::default() }),
        ("Float64", vec![&f64_specials], WarpOptions { src_nodata: one(), ..Default::default() }),
        // The second source is warped over the first one's output.
        ("a source over another", vec![&holes, &clean], WarpOptions { src_nodata: one(), ..Default::default() }),
    ];
    // Sources whose chunks are of both kinds: some warped without validity planes, some with
    // (those over a patch of negative zeros or of denormals keep them).
    let mixed = [
        "none present",
        "zeros, infinities, NaNs",
        "Float64",
        "holes",
        "two bands, hole in one",
        "two bands, unified",
        "two bands, not unified",
        "cutline",
        "NaN nodata, holes",
        "a source over another",
    ];
    // Every kernel is warped in GDAL's chunk-dependent sampling, in small chunks (a grid-invariant one
    // in memory reads the whole source as a window), and in the grid-invariant one; the kernel rule,
    // the output size and the chunk size rotate.
    let samplings =
        [(false, KernelVersion::Gdal312), (false, KernelVersion::Gdal313), (true, KernelVersion::Gdal312), (true, KernelVersion::Gdal313)];
    let sizes = [(None, 4096.0), (Some((25, 22)), 4096.0), (Some((120, 100)), 4096.0), (None, 64.0 * 1024.0 * 1024.0)];
    // NaNs are equal whatever their payload, everything else by bits.
    let bits = |v: Vec<f64>| v.into_iter().map(|x| if x.is_nan() { f64::NAN.to_bits() } else { x.to_bits() }).collect::<Vec<_>>();
    for (i, (name, sources, base)) in cases.iter().enumerate() {
        let (mut without, mut with) = (0, 0);
        for (j, resampling) in [Resampling::Nearest, Resampling::Bilinear, Resampling::Cubic, Resampling::CubicSpline, Resampling::Lanczos]
            .into_iter()
            .enumerate()
        {
            for turn in [(i + j) % 2, 2 + (i + j) % 2] {
                let (grid_invariant, kernel_version) = samplings[turn];
                let (size, memory_limit) = sizes[(i + j) % if turn < 2 { 3 } else { 4 }];
                let output_type = if *name == "Float64" {
                    [DataType::F64, DataType::F32][(i + j + turn / 2) % 2]
                } else {
                    [DataType::F32, DataType::U8][(i + j + turn / 2) % 2]
                };
                let options = WarpOptions {
                    dst_srs: Some(SpatialRef::from_epsg(4326).unwrap()),
                    resampling,
                    output_type: Some(output_type),
                    grid_invariant,
                    kernel_version,
                    size,
                    memory_limit,
                    ..base.clone()
                };
                let masked = keeping_planes(|| warp(sources, &options).unwrap().raster.data.to_f64_vec());
                let before = CHUNKS_WITHOUT_AND_WITH_PLANES.with(std::cell::Cell::get);
                let bare = warp(sources, &options).unwrap().raster.data.to_f64_vec();
                let after = CHUNKS_WITHOUT_AND_WITH_PLANES.with(std::cell::Cell::get);
                (without, with) = (without + after.0 - before.0, with + after.1 - before.1);
                let case = format!(
                    "{name} {resampling:?} {output_type:?} {kernel_version:?} grid_invariant={grid_invariant} {size:?} {memory_limit}"
                );
                assert_eq!(bits(bare), bits(masked), "{case}");
            }
        }
        assert!(without > 0, "{name}: no chunk was warped without its validity planes");
        assert!(with > 0 || !mixed.contains(name), "{name}: no chunk was warped with its validity planes");
    }
}

/// A warp to a much smaller output keeps the validity planes of a source in memory, and those of
/// a source it reads if it is nearest: looking for an invalid pixel would go through many
/// source pixels that no kernel reads.
#[test]
fn small_outputs_do_not_scan_unread_pixels() {
    let _planes = KEEP_PLANES_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let source = raster(64, 64, [500_000.0, 30.0, 0.0, 4_650_000.0, 0.0, -30.0], 32631, |c, r| (c + r) as f64);
    let mut lazy = crate::LazyRaster::from(source.clone());
    // Whether the warp, of one chunk, dropped the planes.
    let mut warp_drops = |in_memory: bool, options: WarpOptions| {
        let options = WarpOptions { src_nodata: Nodata::Values(vec![-9999.0]), ..options };
        let before = CHUNKS_WITHOUT_AND_WITH_PLANES.with(std::cell::Cell::get);
        if in_memory {
            warp(&[&source], &options).unwrap();
        } else {
            warp_lazy_bands_working(&mut lazy, &[1], &options, None, false, None, None).unwrap();
        }
        let after = CHUNKS_WITHOUT_AND_WITH_PLANES.with(std::cell::Cell::get);
        assert_eq!(after.0 - before.0 + after.1 - before.1, 1);
        after.0 > before.0
    };
    for in_memory in [false, true] {
        // A copy of 8 x 8 pixels, from a window of about as many and from one of many more.
        for (source_extra, few_unread) in [(None, true), (Some(20), false)] {
            let copy = WarpOptions {
                extent: Some((500_840.0, 4_648_920.0, 501_080.0, 4_649_160.0)),
                size: Some((8, 8)),
                resampling: Resampling::Bilinear,
                grid_invariant: false,
                source_extra,
                ..Default::default()
            };
            assert_eq!(warp_drops(in_memory, copy), few_unread, "in_memory={in_memory} {source_extra:?}");
        }
    }
    let mut dropped = |in_memory: bool, resampling, size, grid_invariant| {
        let dst_srs = Some(SpatialRef::from_epsg(4326).unwrap());
        warp_drops(in_memory, WarpOptions { dst_srs, resampling, size: Some((size, size)), grid_invariant, ..Default::default() })
    };
    for grid_invariant in [false, true] {
        for in_memory in [false, true] {
            assert!(!dropped(in_memory, Resampling::Nearest, 8, grid_invariant));
            assert!(dropped(in_memory, Resampling::Nearest, 64, grid_invariant));
            assert_eq!(dropped(in_memory, Resampling::Bilinear, 8, grid_invariant), !in_memory);
            assert!(dropped(in_memory, Resampling::Bilinear, 64, grid_invariant));
        }
    }
}

/// [`short_edges`] holds only for footprints that [`square_scales_above_half`] passes: random
/// quadrilaterals with edges up to 2.1 pixels, squares at 1.98 pixels, rotated and far from
/// the origin, and self-intersecting ones.
#[test]
fn short_edges_imply_scales_above_half() {
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut random = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed >> 11) as f64 / (1u64 << 53) as f64
    };
    let (mut short, mut long) = (0, 0);
    for i in 0..200_000 {
        let (ox, oy) = (random() * 1e5, random() * 1e5);
        let p: [(f64, f64); 4] = if i % 4 == 0 {
            // A square of side 1.98, rotated: the largest area under the bound.
            let (sin, cos) = (random() * std::f64::consts::TAU).sin_cos();
            let side = 1.98 * (1.0 - 1e-12);
            let at = |u: f64, v: f64| (ox + side * (u * cos - v * sin), oy + side * (u * sin + v * cos));
            [at(0.0, 0.0), at(1.0, 0.0), at(0.0, 1.0), at(1.0, 1.0)]
        } else {
            let mut corner = || (ox + random() * 2.1, oy + random() * 2.1);
            [corner(), corner(), corner(), corner()]
        };
        let top = CornerRow { x: vec![p[0].0, p[1].0], y: vec![p[0].1, p[1].1], ok: vec![true; 2] };
        let bottom = CornerRow { x: vec![p[2].0, p[3].0], y: vec![p[2].1, p[3].1], ok: vec![true; 2] };
        if short_edges(&top, &bottom) {
            short += 1;
            assert!(square_scales_above_half(p), "{p:?}");
        } else {
            long += 1;
        }
    }
    assert!(short > 40_000 && long > 40_000, "{short} short, {long} long");
}

/// The 64-bit FNV-1a hash of a file's values, as little-endian bytes.
fn values_hash(path: &str) -> u64 {
    let ds = crate::open_raster(path).unwrap();
    let bytes: Vec<u8> = match &ds.raster.data {
        RasterData::I16(v) => v.iter().flat_map(|v| v.to_le_bytes()).collect(),
        RasterData::F32(v) => v.iter().flat_map(|v| v.to_le_bytes()).collect(),
        RasterData::I64(v) => v.iter().flat_map(|v| v.to_le_bytes()).collect(),
        RasterData::U64(v) => v.iter().flat_map(|v| v.to_le_bytes()).collect(),
        other => panic!("values of type {:?}", other.data_type()),
    };
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, &b| (hash ^ u64::from(b)).wrapping_mul(0x100_0000_01b3))
}

/// The kernel scales of the chunks of a MODIS sinusoidal tile warped to longitudes and latitudes, as
/// GDAL 3.13.4 prints them (`CPL_DEBUG=WARP`, `gdalwarp -r bilinear`, `-wm 20` and `-wm 2000`):
/// chunks of the same size have the same scales wherever they are.
#[test]
fn chunk_scales_do_not_depend_on_where_the_chunk_is() {
    let src_srs = SpatialRef::parse("+proj=sinu +lon_0=0 +x_0=0 +y_0=0 +R=6371007.181 +units=m +no_defs").unwrap();
    let dst_srs = SpatialRef::from_epsg(4326).unwrap();
    let src_gt = [-8895604.157333, 231.65635826374987, 0.0, 4447802.078667, 0.0, -231.65635826395834];
    let dst_gt = [-104.43258313171073, 0.0037763178290107597, 0.0, 39.99999999641088, 0.0, -0.0037763178290107597];
    let bilinear = Resampling::Bilinear;
    let rw = RegionWarp::new((4800, 4800), src_gt, &src_srs, &dst_srs, dst_gt, bilinear, 0.125, DataType::I16, vec![Some(-28672.0)], None)
        .unwrap();
    let mut ctx = rw.context();
    (ctx.kernel_version, ctx.grid_invariant) = (KernelVersion::Gdal313, false);
    for ((dx, dy, dw, dh), expected) in [
        ((0, 0, 3125, 2648), (0.675550, 0.393430)),
        ((3125, 0, 3125, 2648), (0.675550, 0.393430)),
        ((0, 0, 97, 82), (0.718532, 0.359199)),
        ((781, 0, 781, 1324), (0.695957, 0.372406)),
        ((1562, 0, 781, 1324), (0.695957, 0.372406)),
        ((195, 0, 195, 331), (0.713707, 0.361624)),
        ((4687, 993, 195, 331), (0.713707, 0.361624)),
    ] {
        let (x, y) = ctx.scales(&Chunk { dx, dy, dw, dh, sx: 0, sy: 0, sw: 4800, sh: 4800, raw_w: 4800.0, raw_h: 4800.0, frame: None });
        let close = (x - expected.0).abs() < 1e-6 && (y - expected.1).abs() < 1e-6;
        assert!(close, "{:?}: {x}, {y}, not {expected:?}", (dx, dy, dw, dh));
    }
}

/// The chunk-dependent sampling of a sinusoidal tile that is reduced more than twofold along y
/// has GDAL's values, at two memory limits that cut it into 9 and into 3 chunks. Reference: hashes
/// of `gdalwarp -t_srs EPSG:4326 -r bilinear` 3.13.4's output with `-wm 100000` and `-wm 2000`.
#[test]
fn chunks_have_gdals_kernels_at_any_memory_limit() {
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
    let srs = SpatialRef::parse("+proj=sinu +lon_0=0 +x_0=0 +y_0=0 +R=6371007.181 +units=m +no_defs").unwrap();
    let values = (0..300 * 300).map(|i| ((i % 300 * 37 + i / 300 * 91) % 251) as f64 * 100.0).collect();
    let cfg = RasterConfig { cols: 300, rows: 300, bands: 1, nodata: -28672.0, data_type: DataType::I16, ..Default::default() };
    let mut source = RasterDataset::new(Raster::from_data(cfg, values).unwrap(), true);
    source.raster.crs = srs.to_crs_info();
    source.set_geo_transform([-8895604.157333, 231.65635826374987 * 16.0, 0.0, 4447802.078667, 0.0, -231.65635826395834 * 16.0]);
    crate::write_raster_dataset(&source, &path("in.tif"), &Default::default()).unwrap();
    for (memory_limit, expected) in [(1e5, 0x83c0_676d_62bb_966c), (2000.0 * 1048576.0, 0x1d6a_d840_52a1_3911)] {
        let options = WarpOptions {
            dst_srs: Some(SpatialRef::from_epsg(4326).unwrap()),
            resampling: Resampling::Bilinear,
            kernel_version: KernelVersion::Gdal313,
            grid_invariant: false,
            memory_limit,
            ..Default::default()
        };
        warp_to_path(&[path("in.tif")], &options, &path("out.tif"), &Default::default()).unwrap();
        assert_eq!(values_hash(&path("out.tif")), expected, "memory limit {memory_limit}");
    }
}

/// Warping a file to one of the same type, without a detour through `f64`, writes the values
/// terrio did when it took that detour, with and without nodata, at two resolutions: with four-tap
/// kernels and with wider ones, on slanted grids without a projection, whose sines and cosines end in
/// other bits on other processors. The hashes are of the output then.
#[test]
fn a_file_warped_in_its_own_type_has_the_same_values() {
    use DataType::{F32, I16};
    use Resampling::{Bilinear, Cubic, Nearest};
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
    for (data_type, holes, resampling, coarse, expected) in [
        (I16, false, Nearest, false, 0xb43422ddfd2f5cfc),
        (I16, false, Nearest, true, 0xe093517cf90c3322),
        (I16, false, Bilinear, false, 0xc6d3debfe183ded5),
        (I16, false, Bilinear, true, 0xc382ce56ff882977),
        (I16, false, Cubic, false, 0x1e9d6f5a0307bc94),
        (I16, false, Cubic, true, 0xefef3baef6a603de),
        (I16, true, Nearest, false, 0xdae2a65d28254b81),
        (I16, true, Nearest, true, 0x0399bbad528cd86a),
        (I16, true, Bilinear, false, 0x10c19d4fe8859c4f),
        (I16, true, Bilinear, true, 0xf2b366f7c8960474),
        (I16, true, Cubic, false, 0x10c19d4fe8859c4f),
        (I16, true, Cubic, true, 0xc0ac2b1f47c7ae34),
        (F32, false, Nearest, false, 0x6d3e49730269c3df),
        (F32, false, Nearest, true, 0x43d34463c41cdb6d),
        (F32, false, Bilinear, false, 0x19103d94102f5f09),
        (F32, false, Bilinear, true, 0x8cb092cac3d93cc0),
        (F32, false, Cubic, false, 0x4d677365228145e5),
        (F32, false, Cubic, true, 0xec571009b577bdb9),
        (F32, true, Nearest, false, 0x86f72f1fd7d10134),
        (F32, true, Nearest, true, 0x4bc8a14005994d32),
        (F32, true, Bilinear, false, 0x1593bf540ca5077f),
        (F32, true, Bilinear, true, 0xb0d7c701a80acc0e),
        (F32, true, Cubic, false, 0x1593bf540ca5077f),
        (F32, true, Cubic, true, 0x553f57350afc9339),
    ] {
        let (cols, rows) = (240, 200);
        let values = (0..rows * cols).map(|i| {
            let (c, r) = (i % cols, i / cols);
            if holes && (c * 5 + r * 3) % 7 == 0 { -32000.0 } else { ((c * 37 + r * 91) % 251) as f64 * 100.0 - 4000.0 }
        });
        let cfg = RasterConfig {
            cols,
            rows,
            bands: 1,
            nodata: -32000.0,
            data_type,
            crs: crate::raster::CrsInfo::from_epsg(32631),
            ..Default::default()
        };
        let mut source = RasterDataset::new(Raster::from_data(cfg, values.collect()).unwrap(), holes);
        source.set_geo_transform([500_000.0, 30.0, 0.0, 4_650_000.0, 0.0, -30.0]);
        crate::write_raster_dataset(&source, &path("in.tif"), &Default::default()).unwrap();
        let (dst_transform, size) = if coarse {
            ([500_100.5, 88.5, 9.25, 4_649_700.25, 7.5, -91.0], (76, 62))
        } else {
            ([500_100.5, 28.5, 3.25, 4_649_300.25, 2.75, -29.5], (230, 180))
        };
        let options = WarpOptions {
            dst_transform: Some(dst_transform),
            size: Some(size),
            resampling,
            kernel_version: KernelVersion::Gdal313,
            ..Default::default()
        };
        warp_to_path(&[path("in.tif")], &options, &path("out.tif"), &Default::default()).unwrap();
        assert_eq!(values_hash(&path("out.tif")), expected, "{data_type:?} holes: {holes} {resampling:?} coarse: {coarse}");
    }
}

/// The same for 64-bit integers, some past the ones `f64` holds exactly, on a slanted affine grid
/// without a projection so hashes do not depend on platform trig rounding. Their values still pass
/// through `f64` (see `Sink::keeps_source_values`): the hashes hold what it rounds them to.
#[test]
fn a_file_of_64_bit_integers_has_the_same_values() {
    use DataType::{I64, U64};
    use Resampling::{Bilinear, Nearest};
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
    let mut got = Vec::new();
    for data_type in [I64, U64] {
        for holes in [false, true] {
            let (cols, rows) = (240i64, 200);
            let value = |i: i64| {
                let (c, r) = (i % cols, i / cols);
                let below = if data_type == I64 { 125 } else { 0 };
                if holes && (c * 5 + r * 3) % 7 == 0 { 99 } else { ((c * 37 + r * 91) % 251 - below) * (1 << 47) + c * 1001 + r }
            };
            let cells = 0..cols * rows;
            let data = match data_type {
                I64 => RasterData::I64(cells.map(value).collect()),
                _ => RasterData::U64(cells.map(|i| value(i) as u64).collect()),
            };
            let cfg = RasterConfig {
                cols: cols as usize,
                rows: rows as usize,
                bands: 1,
                nodata: 99.0,
                data_type,
                crs: crate::raster::CrsInfo::from_epsg(32631),
                ..Default::default()
            };
            let mut raster = Raster::from_data(cfg, vec![0.0; (cols * rows) as usize]).unwrap();
            raster.data = data;
            let mut source = RasterDataset::new(raster, holes);
            source.set_geo_transform([500_000.0, 30.0, 0.0, 4_650_000.0, 0.0, -30.0]);
            crate::write_raster_dataset(&source, &path("in.tif"), &Default::default()).unwrap();
            for resampling in [Nearest, Bilinear] {
                let options = WarpOptions {
                    dst_transform: Some([500_007.5, 37.5, 3.75, 4_649_992.5, -3.75, -37.5]),
                    size: Some((192, 160)),
                    resampling,
                    kernel_version: KernelVersion::Gdal313,
                    ..Default::default()
                };
                warp_to_path(&[path("in.tif")], &options, &path("out.tif"), &Default::default()).unwrap();
                got.push((data_type, holes, resampling, values_hash(&path("out.tif"))));
            }
        }
    }
    let expected = [
        (I64, false, Nearest, 0x589082de7fd23576),
        (I64, false, Bilinear, 0xe60a281480e3facb),
        (I64, true, Nearest, 0xb296118ed978f03b),
        (I64, true, Bilinear, 0x237309809f75fd52),
        (U64, false, Nearest, 0xe1c2af79fb4c2a3d),
        (U64, false, Bilinear, 0xcf803b774892cd8b),
        (U64, true, Nearest, 0xdcab49fc7693207d),
        (U64, true, Bilinear, 0xeb883eef4e987ef6),
    ];
    assert_eq!(got, expected);
}

/// Regression test: a cubic sample whose sum is on the edge between two integers keeps the order its
/// taps are added in, whichever type the chunk is warped in: in another order it rounds to 89.
#[test]
fn a_file_warped_in_its_own_type_adds_cubic_taps_in_order() {
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
    let cfg = RasterConfig { cols: 4, rows: 4, bands: 1, data_type: DataType::U8, ..Default::default() };
    let values = (0..16).map(|i| f64::from(85 - 2 * (i % 4) + 3 * (i / 4))).collect();
    let mut source = RasterDataset::new(Raster::from_data(cfg, values).unwrap(), false);
    source.set_geo_transform([0.0, 1.0, 0.0, 4.0, 0.0, -1.0]);
    crate::write_raster_dataset(&source, &path("in.tif"), &Default::default()).unwrap();
    let options = WarpOptions {
        dst_transform: Some([1.1, 1.0, 0.0, 2.1, 0.0, -1.0]),
        size: Some((1, 1)),
        resampling: Resampling::Cubic,
        ..Default::default()
    };
    warp_to_path(&[path("in.tif")], &options, &path("out.tif"), &Default::default()).unwrap();
    let RasterData::U8(got) = crate::open_raster(&path("out.tif")).unwrap().raster.data else { panic!("U8") };
    assert_eq!(got, [88]);
}

/// The kernel scales of a row are, bit for bit, those of each of its pixels: footprints that are
/// upright, slanted, empty, near two source pixels, across a turn of longitude and not transformed.
#[test]
fn scales_of_a_row_are_those_of_its_pixels() {
    let srs = SpatialRef::from_epsg(32633).unwrap();
    let gt = [600000.0, 20.0, 0.0, 5000000.0, 0.0, -20.0];
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut random = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed >> 11) as f64 / (1u64 << 53) as f64
    };
    let (mut read, mut unit) = (0, 0);
    for resampling in [Resampling::Bilinear, Resampling::Cubic, Resampling::Lanczos, Resampling::Average] {
        let rw = RegionWarp::new((500, 400), gt, &srs, &srs, gt, resampling, 0.125, DataType::U16, vec![Some(0.0)], Some(0.0)).unwrap();
        let mut ctx = rw.context();
        ctx.kernel_version = KernelVersion::Gdal313;
        for row in 0..400 {
            let width = 1 + (random() * 60.0) as usize;
            // The step from a corner to the next, and to the one below, with some noise.
            let (step, slant, down, noise) = (random() * 3.0, random() - 0.3, random() * 3.0, [0.0, 0.02, 1.0][row % 3]);
            let mut corners = |below: f64| {
                let x = (0..=width).map(|i| i as f64 * step + below * 0.2 + random() * noise).collect();
                let y = (0..=width).map(|i| i as f64 * step * slant * 0.6 + below * down + random() * noise).collect();
                (x, y, (0..=width).map(|_| random() > 0.02).collect())
            };
            let ((x, y, ok), (bx, by, bok)) = (corners(0.0), corners(1.0));
            let (mut top, bottom) = (CornerRow { x, y, ok }, CornerRow { x: bx, y: by, ok: bok });
            if row % 5 == 0 {
                top.x[width / 2] += 360.0;
            }
            for turn in [None, Some(360.0)] {
                let found = ctx.square_scales_between(turn, 3, 5, width, &top, &bottom, None);
                for (i, &scale) in found.iter().enumerate() {
                    let expected = if top.ok[i] && top.ok[i + 1] && bottom.ok[i] && bottom.ok[i + 1] {
                        let p = [(&top, i), (&top, i + 1), (&bottom, i), (&bottom, i + 1)].map(|(row, i)| (row.x[i], row.y[i]));
                        ctx.footprint_scales(turn, p, Some((3.0 + i as f64 + 0.5, 5.5)))
                    } else {
                        (1.0, 1.0)
                    };
                    assert_eq!(scale, expected, "{resampling:?} row {row} pixel {i} {turn:?}");
                    if scale == (1.0, 1.0) { unit += 1 } else { read += 1 }
                }
            }
        }
    }
    assert!(read > 20_000 && unit > 5_000, "{read} scales, {unit} of 1");
}

/// A grid-invariant row whose pixels all take scales (1, 1), or all take the four-tap kernel,
/// samples with one kernel at scales (1, 1), giving bit for bit the values of a kernel for
/// each pixel, for bilinear and cubic under both kernel rules and three output types. The
/// cases: a UTM source warped to longitudes and latitudes (unit scales in GDAL 3.13.3's rule
/// everywhere), also exactly, with nodata holes, with an output alpha band and with a partly
/// transparent source alpha band (sampled with its density); the same at a
/// resolution whose footprints span 2.4 source pixels; Web Mercator from 50 to 72 degrees
/// north, whose footprints cross two source pixels inside the grid; a polar grid whose
/// corner at the pole does not transform; a source in longitudes across the antimeridian;
/// and GCPs; in chunks small enough that many pixels lie near a window's edge, and in one.
/// (`guessed_windows_missing_taps_warp_again_from_exact_ones` checks the shared kernel's taps
/// against guessed windows.)
#[test]
fn unit_scale_rows_sample_as_per_pixel_kernels() {
    let utm = raster(97, 83, [500_000.0, 30.0, 0.0, 4_650_000.0, 0.0, -30.0], 32631, |c, r| {
        ((c * 37 + r * 91) % 251) as f64 * 1.25 - 40.0 + (c as f64 * 0.13).sin()
    });
    let holes = raster(97, 83, [500_000.0, 30.0, 0.0, 4_650_000.0, 0.0, -30.0], 32631, |c, r| {
        if (c * 5 + r * 3) % 7 == 0 { -9999.0 } else { ((c * 37 + r * 91) % 251) as f64 * 1.25 - 40.0 }
    });
    let grey_alpha = {
        let n = 97 * 83;
        let mut pixels: Vec<u8> = (0..n).map(|i| ((i * 37) % 251) as u8).collect();
        pixels.extend((0..n).map(|i| {
            if i % 11 == 0 {
                0
            } else if i % 5 == 0 {
                128
            } else {
                255
            }
        }));
        let grid = Grid { width: 97, height: 83, geo_transform: [500_000.0, 30.0, 0.0, 4_650_000.0, 0.0, -30.0] };
        let mut ds =
            crate::ops::build_affine_raster_data(grid, RasterData::U8(pixels), 2, None, &SpatialRef::from_epsg(32631).unwrap()).unwrap();
        ds.band_metadata =
            ["Gray", "Alpha"].iter().map(|c| crate::BandMetadata { color_interp: Some((*c).into()), ..Default::default() }).collect();
        ds
    };
    // 6.43 to 11.0 million metres north: latitudes 50 to 72, where the scale doubles.
    let mercator = raster(90, 120, [0.0, 20_000.0, 0.0, 11_000_000.0, 0.0, -38_000.0], 3857, |c, r| {
        ((c * 53 + r * 29) % 197) as f64 - 60.0 + (r as f64 * 0.21).cos() * 9.0
    });
    // Latitudes 60 to 85, warped to a polar grid with the pole at the corner of pixel (20, 20).
    let arctic = raster(100, 100, [-10_000_000.0, 200_000.0, 0.0, 19_900_000.0, 0.0, -115_000.0], 3857, |c, r| {
        ((c * 17 + r * 43) % 113) as f64 * 0.5
    });
    let antimeridian = raster(60, 40, [170.0, 0.25, 0.0, 10.0, 0.0, -0.25], 4326, |c, r| ((c * 7 + r * 19) % 89) as f64);
    let gcp = |pixel: f64, line: f64, x: f64, y: f64| crate::Gcp { pixel, line, x, y, ..Default::default() };
    let gcps = vec![
        gcp(0.0, 0.0, 500_000.0, 4_650_000.0),
        gcp(97.0, 0.0, 502_910.0, 4_650_050.0),
        gcp(0.0, 83.0, 499_950.0, 4_647_510.0),
        gcp(97.0, 83.0, 502_890.0, 4_647_480.0),
        gcp(48.0, 40.0, 501_445.0, 4_648_790.0),
    ];
    let geographic = || Some(SpatialRef::from_epsg(4326).unwrap());
    let cases: Vec<(&str, &RasterDataset, WarpOptions)> = vec![
        ("utm", &utm, WarpOptions { dst_srs: geographic(), ..Default::default() }),
        ("utm, exact", &utm, WarpOptions { dst_srs: geographic(), error_threshold: 0.0, ..Default::default() }),
        ("utm, nodata", &holes, WarpOptions { dst_srs: geographic(), src_nodata: Nodata::Values(vec![-9999.0]), ..Default::default() }),
        ("utm, alpha", &utm, WarpOptions { dst_srs: geographic(), dst_alpha: AlphaBand::Last, ..Default::default() }),
        ("utm, source alpha", &grey_alpha, WarpOptions { dst_srs: geographic(), ..Default::default() }),
        ("utm, coarse", &utm, WarpOptions { dst_srs: geographic(), size: Some((40, 34)), ..Default::default() }),
        ("mercator", &mercator, WarpOptions { dst_srs: geographic(), size: Some((57, 77)), ..Default::default() }),
        (
            "polar",
            &arctic,
            WarpOptions {
                dst_srs: Some(SpatialRef::from_epsg(3413).unwrap()),
                dst_transform: Some([-1_000_000.0, 50_000.0, 0.0, 1_000_000.0, 0.0, -50_000.0]),
                size: Some((40, 40)),
                ..Default::default()
            },
        ),
        ("antimeridian", &antimeridian, WarpOptions { dst_srs: Some(SpatialRef::from_epsg(3832).unwrap()), ..Default::default() }),
        ("gcps", &utm, WarpOptions { gcps: gcps.clone(), ..Default::default() }),
    ];
    for (name, source, base) in &cases {
        let unit_rows = UNIT_ROWS.load(Ordering::Relaxed);
        for kernel_version in [KernelVersion::Gdal312, KernelVersion::Gdal313] {
            for resampling in [Resampling::Bilinear, Resampling::Cubic] {
                for output_type in [DataType::F32, DataType::F64, DataType::U8] {
                    for memory_limit in [4096.0, 64.0 * 1024.0 * 1024.0] {
                        let options = WarpOptions {
                            resampling,
                            output_type: Some(output_type),
                            kernel_version,
                            grid_invariant: true,
                            memory_limit,
                            ..base.clone()
                        };
                        let bits = |v: Vec<f64>| v.into_iter().map(f64::to_bits).collect::<Vec<_>>();
                        PER_PIXEL_KERNELS.store(true, Ordering::Relaxed);
                        let per_pixel = warp(&[*source], &options).unwrap().raster.data.to_f64_vec();
                        PER_PIXEL_KERNELS.store(false, Ordering::Relaxed);
                        let rows = warp(&[*source], &options).unwrap().raster.data.to_f64_vec();
                        let case = format!("{name} {kernel_version:?} {resampling:?} {output_type:?} {memory_limit}");
                        assert_eq!(bits(rows), bits(per_pixel), "{case}");
                    }
                }
            }
        }
        if name.starts_with("utm") && !name.ends_with("coarse") {
            assert!(UNIT_ROWS.load(Ordering::Relaxed) > unit_rows, "{name}: rows shared a kernel");
        }
    }
}

/// A point at the stored east edge of a one-turn regional source wide enough that `1e-10` is
/// below half an ulp (2^20 columns) still takes the general loop's longitude shift to column 0,
/// rather than the lean loop's clamp to the last column.
#[test]
fn lean_rows_keep_the_regional_longitude_shift_at_the_east_edge() {
    let _rows = GENERAL_ROWS_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let w = 1 << 20;
    let p = 360.0 / w as f64;
    let source = raster(w, 2, [-180.0, p, 0.0, 1.0, 0.0, -1.0], 4326, |c, _| c as f64);
    let options = WarpOptions {
        dst_srs: Some(SpatialRef::from_epsg(4326).unwrap()),
        dst_transform: Some([180.0 - p / 2.0, p, 0.0, 1.0, 0.0, -1.0]),
        size: Some((2, 2)),
        output_type: Some(DataType::F64),
        resampling: Resampling::Nearest,
        grid_invariant: false,
        periodic_longitude: false,
        ..Default::default()
    };
    GENERAL_ROWS.store(true, Ordering::Relaxed);
    let general = warp(&[&source], &options).unwrap().raster.data.to_f64_vec();
    GENERAL_ROWS.store(false, Ordering::Relaxed);
    let lean = warp(&[&source], &options).unwrap().raster.data.to_f64_vec();
    assert_eq!(lean, general);
}

/// Direct typed `WarpOut::warp_round_from` matches `warp_round(v, dt) as T` across every
/// output type, and `RegionWarp::warp` tracks unwritten pixels and avoids nodata identically
/// when writing directly without `f64` staging.
#[test]
fn region_warp_direct_typed_output_matches_staged_and_tracks_written() {
    let edge_values = [
        f64::NAN,
        f64::NEG_INFINITY,
        f64::INFINITY,
        -1e12,
        -32768.5,
        -128.5,
        -128.0,
        -2.6,
        -2.5,
        -0.5,
        -0.4,
        -0.0,
        0.0,
        0.49999999999999994,
        0.5,
        127.0,
        127.6,
        254.5,
        255.0,
        255.6,
        65535.0,
        65536.0,
        4294967295.0,
        4294967296.0,
        (1u64 << 52) as f64 + 1.0,
    ];
    macro_rules! check_warp_out {
            ($($t:ty => $dt:ident),*) => {$(
                for v in edge_values {
                    let got = crate::pixel::Pixel::to_f64(<$t as WarpOut>::warp_round_from(v));
                    let want = crate::pixel::Pixel::to_f64(warp_round(v, DataType::$dt) as $t);
                    if want.is_nan() {
                        assert!(got.is_nan(), "{} {v}: got {got}, want NaN", stringify!($t));
                    } else {
                        assert_eq!(got.to_bits(), want.to_bits(), "{} {v}: got {got}, want {want}", stringify!($t));
                    }
                }
            )*};
        }
    check_warp_out!(u8 => U8, i8 => I8, u16 => U16, i16 => I16, u32 => U32, i32 => I32, u64 => U64, i64 => I64, f32 => F32, f64 => F64);

    // Partial coverage: destination extends past the source on all sides so both written and
    // unwritten pixels appear, with `init` preserved on unwritten pixels and `avoid_all_nodata`
    // moving written all-nodata pixels off nodata.
    let srs = SpatialRef::from_epsg(32611).unwrap();
    let src_gt = [100.0, 1.0, 0.0, 200.0, 0.0, -1.0];
    let dst_gt = [98.0, 1.5, 0.0, 202.0, 0.0, -1.5];
    let rw =
        RegionWarp::new((8, 8), src_gt, &srs, &srs, dst_gt, Resampling::Bilinear, 0.125, DataType::U8, vec![None; 2], Some(42.0)).unwrap();
    let region = (0, 0, 8, 8);
    let win = rw.source_window(region).unwrap();
    let data = RasterData::U8(vec![42u8; 2 * win.2 * win.3]);
    // Direct same-type path (U8 -> U8) vs staged differing-type path (U16 -> U8), both without
    // a mask (per-band avoidance) and with an all-valid mask (unified `Sink::avoid_all`).
    let data_u16 = RasterData::U16(vec![42u16; 2 * win.2 * win.3]);
    let all_valid = vec![true; win.2 * win.3];
    for mask in [None, Some(all_valid.as_slice())] {
        let (direct_out, direct_written) = rw.warp(region, win, &data, mask, 42.0, false).unwrap();
        let (staged_out, staged_written) = rw.warp(region, win, &data_u16, mask, 42.0, false).unwrap();
        assert_eq!(direct_written, staged_written);
        assert!(direct_written.iter().any(|&w| w) && direct_written.iter().any(|&w| !w));
        assert_eq!(direct_out.to_f64_vec(), staged_out.to_f64_vec());
        // Written pixels moved off dst_nodata 42 -> 41 in both bands; unwritten pixels kept 42.
        let vals = direct_out.to_f64_vec();
        let n = region.2 * region.3;
        for b in 0..2 {
            for (i, &w) in direct_written.iter().enumerate() {
                assert_eq!(vals[b * n + i], if w { 41.0 } else { 42.0 }, "mask={} band {b} pixel {i}", mask.is_some());
            }
        }
    }
    // Under unified avoidance (`Sink::avoid_all`), a written pixel with only band 0 at nodata
    // (band 1 = 10) must keep 42 in band 0.
    let mut mixed = vec![42u8; 2 * win.2 * win.3];
    mixed[win.2 * win.3..].fill(10);
    let (mixed_out, mixed_written) = rw.warp(region, win, &RasterData::U8(mixed), Some(&all_valid), 42.0, false).unwrap();
    let mvals = mixed_out.to_f64_vec();
    let n = region.2 * region.3;
    for (i, &w) in mixed_written.iter().enumerate() {
        assert_eq!(mvals[i], 42.0, "band 0 pixel {i}");
        assert_eq!(mvals[n + i], if w { 10.0 } else { 42.0 }, "band 1 pixel {i}");
    }
}

/// Periodic-longitude branches of `bilinear_unmasked`, `cubic_unmasked`, and `general_unmasked`
/// match their per-band masked counterparts across the ±180° meridian.
#[test]
fn periodic_unmasked_multiband_kernels_match_per_band_kernels() {
    let (sw, sh, bands) = (36, 18, 3);
    let src_gt = [-180.0, 10.0, 0.0, 90.0, 0.0, -10.0];
    let srs = SpatialRef::from_epsg(4326).unwrap();
    let mut pixels = Vec::with_capacity(bands * sw * sh);
    for b in 0..bands {
        for y in 0..sh {
            for x in 0..sw {
                pixels.push(((x * 11 + y * 17 + b * 53) % 250 + 3) as u8);
            }
        }
    }
    let data = RasterData::U8(pixels);
    let all_valid = vec![true; sw * sh];
    // Destination straddling the 180° seam: 165° E to 195° E (wrapping into -180°..=-165°).
    for (px, dw, dh) in [(6.0, 5, 10), (16.0, 4, 8)] {
        let dst_gt = [165.0, px, 0.0, 45.0, 0.0, -px];
        for method in [Resampling::Bilinear, Resampling::Cubic, Resampling::CubicSpline, Resampling::Lanczos] {
            let rw = RegionWarp::new((sw, sh), src_gt, &srs, &srs, dst_gt, method, 0.125, DataType::U8, vec![None; bands], None).unwrap();
            let region = (0, 0, dw, dh);
            let win = rw.source_window(region).unwrap();
            assert_eq!((win.0, win.2), (0, sw), "expected full-longitude periodic window");
            let src_slice = {
                let RasterData::U8(ref v) = data else { unreachable!() };
                let mut out = Vec::with_capacity(bands * win.2 * win.3);
                for b in 0..bands {
                    for r in win.1..win.1 + win.3 {
                        out.extend_from_slice(&v[b * sw * sh + r * sw..b * sw * sh + (r + 1) * sw]);
                    }
                }
                RasterData::U8(out)
            };
            let mask_slice = &all_valid[..win.2 * win.3];
            let (u_out, u_w) = rw.warp(region, win, &src_slice, None, 0.0, false).unwrap();
            let (m_out, m_w) = rw.warp(region, win, &src_slice, Some(mask_slice), 0.0, false).unwrap();
            assert_eq!(u_w, m_w, "{method:?} px={px}");
            assert_eq!(u_out.to_f64_vec(), m_out.to_f64_vec(), "{method:?} px={px}");
        }
    }
}

/// The unmasked bilinear kernel gives the per-band kernel's values bit for bit at every point
/// of a window, in its interior (all four taps inside) and along its edges: a window offset in
/// its source data, sampled every 0.1 pixel.
#[test]
fn unmasked_bilinear_matches_the_per_band_kernel_everywhere() {
    let (width, height) = (9usize, 7usize);
    let data: Vec<f64> = (0..width * height).map(|i| 1.0 + ((i * 37) % 23) as f64 * 0.731 + (i as f64 * 0.17).sin()).collect();
    let bands = [data.as_slice()];
    let masks = [None];
    let src = SrcData { bands: &bands, valid: &masks, density: None, alpha_valid: None, shared_valid: None, width, origin: (3, 2) };
    let win = Chunk { dx: 0, dy: 0, dw: 1, dh: 1, sx: 4, sy: 3, sw: 6, sh: 5, raw_w: 6.0, raw_h: 5.0, frame: None };
    let k = Kernel::new(&src, win, 1.0, 1.0, Resampling::Bilinear);
    let sink = Storage {
        work_type: DataType::F64,
        out_type: DataType::F64,
        dst_nodata: vec![None],
        resampling: Resampling::Bilinear,
        bands: 1,
        src_masked: false,
        avoid_nodata: Some(false),
        avoid_all_nodata: false,
    }
    .sink(false);
    for j in 0..=50 {
        for i in 0..=60 {
            let (sx, sy) = (i as f64 * 0.1, j as f64 * 0.1);
            let mut out_band = [f64::NAN; 1];
            let mut out_slices: [&mut [f64]; 1] = [&mut out_band];
            let found = k.bilinear_unmasked(sx, sy, &sink, &mut out_slices, 0);
            let want = k.bilinear(0, sx, sy);
            assert_eq!(found, want.is_some(), "({sx}, {sy})");
            if let Some(want) = want {
                assert_eq!(out_band[0].to_bits(), want.to_bits(), "({sx}, {sy}): {} against {want}", out_band[0]);
            }
        }
    }
}

/// Unmasked bilinear and f64 general kernels keep sequential accumulation order: large
/// cancelling `I64` terms keep the four-tap result, and alternating `±1.6e308` `F64` taps match
/// the periodic sequential fallback without overflowing.
#[test]
fn unmasked_kernels_preserve_cancellation_and_avoid_f64_overflow() {
    // 4-tap bilinear cancellation: `[2^60, 0; -2^60, 32]` at center (weights 0.25 each) -> 8.
    let big = 1i64 << 60;
    let i64_data = [big, 0, -big, 32];
    let bands = [i64_data.as_slice()];
    let masks = [None];
    let src = SrcData { bands: &bands, valid: &masks, density: None, alpha_valid: None, shared_valid: None, width: 2, origin: (0, 0) };
    let win = Chunk { dx: 0, dy: 0, dw: 1, dh: 1, sx: 0, sy: 0, sw: 2, sh: 2, raw_w: 2.0, raw_h: 2.0, frame: None };
    let k = Kernel::new(&src, win, 1.0, 1.0, Resampling::Bilinear);
    let sink = Storage {
        work_type: DataType::I64,
        out_type: DataType::I64,
        dst_nodata: vec![None],
        resampling: Resampling::Bilinear,
        bands: 1,
        src_masked: false,
        avoid_nodata: Some(false),
        avoid_all_nodata: false,
    }
    .sink(false);
    let mut out_band = [0i64; 1];
    let mut out_slices: [&mut [i64]; 1] = [&mut out_band];
    assert!(k.bilinear_unmasked(1.0, 1.0, &sink, &mut out_slices, 0));
    assert_eq!(out_band[0], 8);
    assert_eq!(k.bilinear(0, 1.0, 1.0), Some(8.0));

    // 3x horizontal bilinear downsample on alternating ±1.6e308 F64 taps: sequential order
    // matches `Kernel::general` (periodic fallback) and stays finite.
    let a = 1.6e308f64;
    let mut f64_data = vec![0.0f64; 12 * 4];
    let row = [0.0, 0.0, a, -a, a, -a];
    f64_data[3..9].copy_from_slice(&row);
    let fbands = [f64_data.as_slice()];
    let fsrc = SrcData { bands: &fbands, valid: &masks, density: None, alpha_valid: None, shared_valid: None, width: 12, origin: (0, 0) };
    let fwin = Chunk { dx: 0, dy: 0, dw: 1, dh: 1, sx: 0, sy: 0, sw: 12, sh: 4, raw_w: 12.0, raw_h: 4.0, frame: None };
    let fk = Kernel::new(&fsrc, fwin, 1.0 / 3.0, 1.0, Resampling::Bilinear);
    let fsink = Storage {
        work_type: DataType::F64,
        out_type: DataType::F64,
        dst_nodata: vec![None],
        resampling: Resampling::Bilinear,
        bands: 1,
        src_masked: false,
        avoid_nodata: Some(false),
        avoid_all_nodata: false,
    }
    .sink(false);
    let mut fout = [0.0f64; 1];
    let mut fout_slices: [&mut [f64]; 1] = [&mut fout];
    assert!(fk.general_unmasked_with(6.0, 1.0, &fsink, &mut fout_slices, 0, |x| Resampling::Bilinear.weight(x)));
    let seq = fk.general(0, 6.0, 1.0).unwrap();
    assert!(fout[0].is_finite(), "expected finite f64, got {}", fout[0]);
    assert_eq!(fout[0].to_bits(), seq.to_bits());
}

/// `printf("%g")`, as GDAL formats the values of its nodata warning (expected values from C).
#[test]
fn printf_g_formats_as_c() {
    let cases: [(f64, &str); 21] = [
        (255.0, "255"),
        (9999.000000000002, "9999"),
        (-1.0, "-1"),
        (0.0, "0"),
        (-0.0, "-0"),
        (1e20, "1e+20"),
        (123456.0, "123456"),
        (1234567.0, "1.23457e+06"),
        (0.0001, "0.0001"),
        (0.00001, "1e-05"),
        (1.5e-5, "1.5e-05"),
        (f32::MAX as f64, "3.40282e+38"),
        (999999.5, "1e+06"),
        (9.9999999e-05, "0.0001"),
        (-32768.0, "-32768"),
        (4294967295.0, "4.29497e+09"),
        (5e-324, "4.94066e-324"),
        (0.1, "0.1"),
        (100000.0, "100000"),
        (f64::INFINITY, "inf"),
        (f64::NAN, "nan"),
    ];
    for (v, expected) in cases {
        assert_eq!(printf_g(v), expected, "{v:e}");
    }
}

/// The kernel run's sink moves values off the output nodata unless GDAL runs a kernel without
/// masks there: no source mask, and no output validity mask (one band whose part of the
/// output starts without a nodata value), for a type and method that have one.
#[test]
fn sinks_avoid_the_nodata_unless_gdal_runs_a_kernel_without_masks() {
    use DataType::{F32, F64, U8};
    use Resampling::{Bilinear, Cubic, Lanczos};
    let avoids = |out_type, resampling, dst_nodata, bands, src_masked, holds_nodata| {
        let dst_nodata = vec![dst_nodata];
        Storage { work_type: out_type, out_type, dst_nodata, resampling, bands, src_masked, avoid_nodata: None, avoid_all_nodata: false }
            .sink(holds_nodata)
            .avoid_nodata
    };
    assert!(!avoids(U8, Bilinear, Some(255.0), 1, false, false));
    assert!(avoids(U8, Bilinear, Some(255.0), 1, false, true));
    assert!(avoids(U8, Bilinear, Some(255.0), 2, false, false));
    assert!(avoids(F32, Cubic, Some(-1.0), 1, true, false));
    assert!(avoids(F64, Cubic, Some(-1.0), 1, false, false));
    assert!(avoids(F32, Lanczos, Some(-1.0), 1, false, false));
    assert!(!avoids(F32, Cubic, None, 1, true, true));
}

/// `GDALWarpResolveWorkingDataType()`: the union of the output's and the source's types and of
/// the types holding the nodata values (expected types from GDAL 3.12's rules); source nodata
/// values no source value can equal are dropped first.
#[test]
fn working_type_is_gdals() {
    use DataType::{F32, F64, I16, I32, U8, U16, U32};
    let w = |out, src, src_nd: Option<f64>, dst_nd| working_type(KernelVersion::Gdal312, out, src, &[src_nd, src_nd], &[dst_nd, dst_nd]);
    assert_eq!(w(F32, F64, Some(9999.0), Some(9999.0)), F64);
    assert_eq!(w(F64, F32, None, None), F64);
    assert_eq!(w(U8, F32, None, Some(255.0)), F32);
    assert_eq!(w(F32, U16, None, None), F32);
    assert_eq!(w(U16, I16, None, None), I32);
    assert_eq!(w(I16, U16, None, None), I32);
    assert_eq!(w(I16, U8, None, None), I16);
    assert_eq!(w(U8, U16, None, Some(200.0)), U16);
    assert_eq!(w(F32, I32, None, None), F64);
    assert_eq!(w(U8, U8, None, Some(-9999.0)), I16);
    assert_eq!(w(U8, U8, None, Some(-1.0)), I16);
    assert_eq!(w(U8, U8, None, Some(0.5)), F32);
    assert_eq!(w(U8, U8, None, Some(0.1)), F64);
    assert_eq!(w(U8, U8, None, Some(f64::NAN)), F64);
    assert_eq!(w(F32, F32, Some(f64::NAN), Some(f64::NAN)), F32);
    assert_eq!(w(U16, U16, None, Some(70000.0)), U32);
    // A Byte source's nodata of -1 can match no pixel: GDAL drops it, and the type with it.
    assert_eq!(usable_src_nodata(vec![Some(-1.0); 2], U8), vec![None, None]);
    assert_eq!(usable_src_nodata(vec![Some(0.0), Some(-1.0)], U8), vec![Some(0.0), Some(-1.0)]);
    assert_eq!(usable_src_nodata(vec![Some(0.5)], F32), vec![Some(0.5)]);
}

/// The types of warped VRTs created without one, as rasterio 1.5.0 (GDAL 3.12.1) reports
/// them for a one-band source given `nodata=` (`dst`), `src_nodata=` (`both`: the output's
/// defaults to it) or `src_nodata=` with `nodata=None` (`src`): the source's type widened to
/// hold the nodata values, and source nodata values the source's type cannot hold dropped.
#[test]
fn warped_vrt_types_are_gdals() {
    use DataType::{F32, F64, I8, I16, I32, I64, U8, U16, U32, U64};
    let v312 = KernelVersion::Gdal312;
    let dst = |t, v: f64| warped_vrt_type(v312, t, vec![None], &[Some(v)]);
    let both = |t, v: f64| warped_vrt_type(v312, t, vec![Some(v)], &[Some(v)]);
    let src = |t, v: f64| warped_vrt_type(v312, t, vec![Some(v)], &[None]);
    let nan = f64::NAN;
    let measured = [
        (U8, 7.0, U8, U8, U8),
        (U8, 300.0, U16, U16, U8),
        (U8, -1.0, I16, I16, U8),
        (U8, -2.5, F32, F32, U8),
        (U8, 0.1, F64, F64, U8),
        (U8, nan, F64, F64, U8),
        (I8, -7.0, I16, I16, I16),
        (I8, 200.0, I16, I16, I16),
        (I8, -200.0, I16, I16, I16),
        (I8, -2.5, F32, F32, I16),
        (U16, 70000.0, U32, U32, U16),
        (U16, -1.0, I32, I32, U16),
        (U16, -2.5, F32, F32, U16),
        (I16, 40000.0, I32, I32, I16),
        (I16, -40000.0, I32, I32, I16),
        (I16, -2.5, F32, F32, I16),
        (U32, 5e9, U64, U64, U32),
        (U32, -1.0, I64, I64, U32),
        (U32, -2.5, F64, F64, U32),
        (I32, 3e9, I64, I64, I32),
        (I32, -3e9, I64, I64, I32),
        (I32, -2.5, F64, F64, I32),
        (I32, nan, F64, F64, I32),
        (F32, -7.0, F32, F32, F32),
        (F32, 1e40, F64, F64, F32),
        (F32, -2.5, F32, F32, F32),
        (F32, 0.1, F64, F64, F32),
        (F32, nan, F32, F32, F32),
    ];
    for (t, v, d, b, s) in measured {
        assert_eq!((dst(t, v).0, both(t, v).0, src(t, v).0), (d, b, s), "{t:?} with {v}");
    }
    assert_eq!(warped_vrt_type(v312, I8, vec![None], &[None]).0, I16);
    assert_eq!(warped_vrt_type(v312, U8, vec![None], &[None]).0, U8);
    // GDAL 3.13 starts the union at the source's type: an Int8 source stays Int8 unless a
    // nodata value needs more.
    let v313 = KernelVersion::Gdal313;
    assert_eq!(warped_vrt_type(v313, I8, vec![None], &[None]).0, I8);
    assert_eq!(warped_vrt_type(v313, I8, vec![Some(-7.0)], &[Some(-7.0)]).0, I8);
    assert_eq!(warped_vrt_type(v313, I8, vec![None], &[Some(200.0)]).0, I16);
    assert_eq!(warped_vrt_type(v313, U8, vec![None], &[Some(-1.0)]).0, I16);
    assert_eq!(working_type(v313, F32, I8, &[], &[]), U8);
    // The warp keeps a source nodata value its type holds (NaN in a float), not others.
    assert_eq!(src(U8, -1.0).1, vec![None]);
    assert_eq!(src(U8, 7.0).1, vec![Some(7.0)]);
    assert!(src(F32, nan).1[0].is_some_and(f64::is_nan));
    assert_eq!(src(F32, 1e40).1, vec![None]);
}

/// `GDALCopyWords()`: working-type values converted to the output type.
#[test]
fn copy_word_is_gdals() {
    use DataType::{F32, F64, I16, I32, U8, U16};
    assert_eq!(copy_word(f64::from_bits(9999.0f64.to_bits() + 1), F64, F32), 9999.0);
    assert_eq!(copy_word(f64::from(f32::from_bits(255.0f32.to_bits() + 1)), F32, U8), 255.0);
    assert_eq!(copy_word(254.5, F32, U8), 255.0);
    assert_eq!(copy_word(-0.7, F64, U8), 0.0);
    assert_eq!(copy_word(-2.5, F64, I16), -3.0);
    assert_eq!(copy_word(-2.5, F32, I16), -3.0);
    assert_eq!(copy_word(2.5, F64, I16), 3.0);
    assert_eq!(copy_word(-2.4, F64, I16), -2.0);
    assert_eq!(copy_word(65535.6, F64, U16), 65535.0);
    assert_eq!(copy_word(f64::NAN, F32, I16), 0.0);
    assert_eq!(copy_word(-5.0, I32, U16), 0.0);
    assert_eq!(copy_word(40000.0, I32, I16), 32767.0);
    assert_eq!(copy_word(0.1, F64, F32), f64::from(0.1f32));
}

/// A value equal to the nodata value is moved off it in the working type, then converted to
/// the output type, which can bring it back (Float64 to Float32), and the kernel GDAL picks
/// is the working type's (Float64 has none without masks).
#[test]
fn sinks_move_values_in_the_working_type() {
    use DataType::{F32, F64, U8};
    let storage = |work_type, out_type| Storage {
        work_type,
        out_type,
        dst_nodata: vec![Some(9999.0)],
        resampling: Resampling::Bilinear,
        bands: 1,
        src_masked: false,
        avoid_nodata: None,
        avoid_all_nodata: false,
    };
    let sink = storage(F64, F32).sink(true);
    assert_eq!(sink.value(9999.0, 0), 9999.0);
    assert!(sink.nudged.load(Ordering::Relaxed));
    assert_eq!(storage(F32, F32).sink(true).value(9999.0, 0), f64::from(f32::from_bits(9999.0f32.to_bits() + 1)));
    assert!(storage(F64, F32).sink(false).avoid_nodata);
    assert!(!storage(F32, F32).sink(false).avoid_nodata);
    let byte = Storage { dst_nodata: vec![Some(200.0)], ..storage(F32, U8) }.sink(true);
    assert_eq!((byte.value(200.0, 0), byte.value(199.6, 0), byte.value(199.4, 0)), (200.0, 200.0, 199.0));
}

/// A child forked while a warp's kernel run on another thread records a nodata warning
/// records its own: the nodata warnings' lock is held by the forking thread across the fork,
/// never left held in the child by a thread it does not have. In a process of its own
/// (`par::alone`), so that no other test delays the fork until the lock is free anyway.
#[test]
#[cfg(unix)]
fn a_child_forked_while_a_nodata_warning_is_recorded_records_its_own() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;
    crate::par::alone(60, || {
        let (holding, released) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
        let (h, r) = (holding.clone(), released.clone());
        let holder = std::thread::spawn(move || {
            let warnings = nodata_warnings();
            h.store(true, Ordering::Release);
            std::thread::sleep(Duration::from_millis(300));
            r.store(true, Ordering::Release);
            drop(warnings);
        });
        while !holding.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(1));
        }
        let exit = crate::par::in_child(10, move || {
            record_nodata_warnings(true);
            nodata_warning("77", "76");
            released.load(Ordering::Acquire) && take_nodata_warnings().iter().any(|w| w.starts_with("Value 77 "))
        });
        holder.join().is_ok() && exit == Some(0)
    });
}

/// An affine warp's source window from the corners of a region inside the source is the one
/// found by bounding every pixel's taps, at any scale, rotation and point kernel.
#[test]
fn affine_source_window_from_corners() {
    let utm = SpatialRef::from_epsg(32633).unwrap();
    let src_gt = [600000.0, 20.0, 0.0, 5000000.0, 0.0, -20.0];
    let grids = [
        [600110.0, 10.0, 0.0, 4999890.0, 0.0, -10.0],
        [600333.3, 7.3, 0.0, 4999701.7, 0.0, -7.3],
        [600040.0, 45.0, 0.0, 4999960.0, 0.0, -45.0],
        [601500.0, 9.0, 3.0, 4998500.0, 2.5, -9.5],
    ];
    let kernels = [Resampling::Nearest, Resampling::Bilinear, Resampling::Cubic, Resampling::CubicSpline, Resampling::Lanczos];
    for (dst_gt, resampling) in grids.iter().flat_map(|g| kernels.iter().map(move |r| (*g, *r))) {
        let rw =
            RegionWarp::new((500, 400), src_gt, &utm, &utm, dst_gt, resampling, 0.125, DataType::U16, vec![Some(0.0)], Some(0.0)).unwrap();
        let ctx = rw.context();
        let nearest = resampling == Resampling::Nearest;
        for (dx, dy, dw, dh) in [(0, 0, 30, 20), (3, 5, 64, 48), (10, 2, 1, 1), (7, 9, 40, 1)] {
            let fast = ctx.affine_corner_taps(dx, dy, dw, dh, nearest).expect("the region is inside the source");
            let scale = (!nearest).then(|| ctx.pixel_scales_row(dx, dy, 1)[0]);
            let mut all = (f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY);
            for (i, j) in (0..dw).flat_map(|i| (0..dh).map(move |j| (i, j))) {
                let (px, py) = ((dx + i) as f64 + 0.5, (dy + j) as f64 + 0.5);
                let (mut x, mut y, mut ok) = ([px], [py], [false]);
                ctx.t.transform(true, &mut x, &mut y, &mut ok);
                let p = ctx.source_point(ctx.source_wrap(), ok[0].then_some((x[0], y[0])), px, py, (0, 0, 500, 400)).unwrap();
                let b = ctx.tap_box(p.0, p.1, scale);
                all = (all.0.min(b.0), all.1.min(b.1), all.2.max(b.2), all.3.max(b.3));
            }
            assert_eq!(fast, all, "{resampling:?} {dst_gt:?} region {:?}", (dx, dy, dw, dh));
        }
        // A region over the source's edge is bounded pixel by pixel.
        assert!(ctx.affine_corner_taps(0, 0, 4000, 10, nearest).is_none());
    }
}

/// `WarpOptions::progress` gets the fraction done, never decreasing, ending at 1; returning
/// false cancels with `Error::Cancelled`. Reference: GDAL 3.13.3's progress callback.
#[test]
fn warp_reports_progress_and_cancels() {
    use std::sync::{Arc, Mutex};
    let src = raster(64, 64, [10.0, 0.01, 0.0, 50.0, 0.0, -0.01], 4326, |c, r| (c + 64 * r) as f64);
    let o = WarpOptions {
        dst_srs: Some(SpatialRef::parse("EPSG:3857").unwrap()),
        size: Some((48, 48)),
        error_threshold: 0.0,
        ..Default::default()
    };

    // The in-memory warp reports per source, then 1.
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink = seen.clone();
    let mut o_mem = o.clone();
    o_mem.progress = Some(ProgressCallback::from(move |f| {
        sink.lock().unwrap().push(f);
        true
    }));
    let out = warp(&[&src], &o_mem).unwrap();
    assert_eq!(out.raster.cols, 48);
    let seen = seen.lock().unwrap();
    assert_eq!(seen.first(), Some(&0.0), "{seen:?}");
    assert_eq!(seen.last(), Some(&1.0), "{seen:?}");
    assert!(seen.windows(2).all(|w| w[0] <= w[1]), "never decreases: {seen:?}");
    assert!(seen.iter().all(|f| (0.0..=1.0).contains(f)), "{seen:?}");
    drop(seen);

    // The windowed (lazy) warp reports the output pixels warped per chunk.
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.tif");
    crate::write_raster_dataset(&src, input.to_str().unwrap(), &Default::default()).unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink = seen.clone();
    let mut o_lazy = o.clone();
    o_lazy.progress = Some(ProgressCallback::from(move |f| {
        sink.lock().unwrap().push(f);
        true
    }));
    let out = warp_paths(&[input.to_str().unwrap().to_string()], &o_lazy).unwrap();
    assert_eq!(out.raster.cols, 48);
    let seen = seen.lock().unwrap();
    assert_eq!(seen.first(), Some(&0.0), "{seen:?}");
    assert_eq!(seen.last(), Some(&1.0), "{seen:?}");
    assert!(seen.windows(2).all(|w| w[0] <= w[1]), "never decreases: {seen:?}");
    assert!(seen.len() > 2, "per chunk, not just the ends: {seen:?}");
    drop(seen);

    // Returning false cancels: the error is Error::Cancelled, on all paths, and a cancelled
    // warp_to_path leaves no output file (the StripWriter's drop removes the partial file).
    let mut o_cancel = o.clone();
    o_cancel.progress = Some(ProgressCallback::from(|_| false));
    assert!(matches!(warp(&[&src], &o_cancel), Err(Error::Cancelled)));
    let mut o_cancel_lazy = o.clone();
    o_cancel_lazy.progress = Some(ProgressCallback::from(|_| false));
    assert!(matches!(warp_paths(&[input.to_str().unwrap().to_string()], &o_cancel_lazy), Err(Error::Cancelled)));
    let cancelled_out = dir.path().join("cancelled.tif");
    let mut o_cancel_path = o.clone();
    o_cancel_path.progress = Some(ProgressCallback::from(|_| false));
    assert!(matches!(
        warp_to_path(&[input.to_str().unwrap().to_string()], &o_cancel_path, cancelled_out.to_str().unwrap(), &Default::default()),
        Err(Error::Cancelled)
    ));
    assert!(!cancelled_out.exists(), "a cancelled warp_to_path leaves no output file");
    // Cancelling at the first report (0) happens before the output file is created, so a file
    // already at the output path is left alone.
    let pre_existing = dir.path().join("pre.tif");
    std::fs::write(&pre_existing, b"keep me").unwrap();
    assert!(matches!(
        warp_to_path(&[input.to_str().unwrap().to_string()], &o_cancel_path, pre_existing.to_str().unwrap(), &Default::default()),
        Err(Error::Cancelled)
    ));
    assert_eq!(std::fs::read(&pre_existing).unwrap(), b"keep me", "a pre-existing output survives a cancel at 0");

    // warp_to_path reports too (the streamed single-source path).
    let output = dir.path().join("out.tif");
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink = seen.clone();
    let mut o_path = o.clone();
    o_path.progress = Some(ProgressCallback::from(move |f| {
        sink.lock().unwrap().push(f);
        true
    }));
    warp_to_path(&[input.to_str().unwrap().to_string()], &o_path, output.to_str().unwrap(), &Default::default()).unwrap();
    let seen = seen.lock().unwrap();
    assert_eq!(seen.first(), Some(&0.0), "{seen:?}");
    assert_eq!(seen.last(), Some(&1.0), "{seen:?}");
    assert!(seen.windows(2).all(|w| w[0] <= w[1]), "never decreases: {seen:?}");
}

#[test]
fn wide_warps_report_partial_work_and_remove_cancelled_outputs() {
    use std::sync::{Arc, Mutex};
    let src = raster(256, 16, [10.0, 0.01, 0.0, 50.0, 0.0, -0.01], 4326, |c, r| (c + 256 * r) as f64);
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("wide.tif");
    crate::write_raster_dataset(&src, input.to_str().unwrap(), &Default::default()).unwrap();
    let paths = vec![input.to_str().unwrap().to_string()];
    let options = WarpOptions { size: Some((256, 16)), memory_limit: 2000.0, error_threshold: 0.0, ..Default::default() };
    for streamed in [false, true] {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = seen.clone();
        let mut options = options.clone();
        options.progress = Some(ProgressCallback::from(move |fraction| {
            sink.lock().unwrap().push(fraction);
            true
        }));
        if streamed {
            warp_to_path(&paths, &options, dir.path().join("complete.tif").to_str().unwrap(), &Default::default()).unwrap();
        } else {
            warp_paths(&paths, &options).unwrap();
        }
        let seen = seen.lock().unwrap();
        assert!(seen.iter().find(|fraction| **fraction > 0.0).unwrap() < &1.0, "{seen:?}");
        assert!(seen.windows(2).all(|pair| pair[0] <= pair[1]), "{seen:?}");
        assert_eq!(seen.last(), Some(&1.0));
    }
    for stop in [0.5, 1.0] {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = seen.clone();
        let mut options = options.clone();
        let output = dir.path().join(format!("cancelled-{stop}.tif"));
        let partial = output.clone();
        options.progress = Some(ProgressCallback::from(move |fraction| {
            sink.lock().unwrap().push(fraction);
            if fraction >= stop {
                assert!(partial.is_file(), "the streamed output must exist when cancelled, before cleanup");
                return false;
            }
            true
        }));
        let result = warp_to_path(&paths, &options, output.to_str().unwrap(), &Default::default());
        assert!(matches!(result, Err(Error::Cancelled)), "{result:?}");
        assert!(seen.lock().unwrap().iter().any(|fraction| *fraction >= stop));
        assert!(!output.exists(), "late cancellation must remove the partial output");
    }
}

/// The thread that sums a strip while the next is read takes the caller's thread limit, a limit of
/// 1 included; without one it has none.
#[test]
fn the_summing_thread_takes_the_callers_thread_limit() {
    let background_limit = || {
        let seen = std::sync::Mutex::new(None);
        let ran = alongside(|| *seen.lock().unwrap() = Some(crate::par::scoped_thread_limit()), || Ok(()));
        assert!(ran.is_ok());
        seen.into_inner().unwrap()
    };
    assert_eq!(crate::par::with_thread_limit(1, background_limit), Some(Some(1)));
    assert_eq!(crate::par::with_thread_limit(2, background_limit), Some(Some(2)));
    assert_eq!(background_limit(), Some(None));
}

#[test]
fn planned_output_bytes_matches_warped_buffer_size() {
    let src = raster(12, 10, [-10.0, 0.1, 0.0, 50.0, 0.0, -0.1], 4326, |c, r| (c + r) as f64);
    let opts = WarpOptions {
        dst_srs: Some(SpatialRef::from_epsg(3857).unwrap()),
        size: Some((8, 6)),
        output_type: Some(DataType::F32),
        dst_alpha: AlphaBand::Last,
        ..Default::default()
    };
    let planned = planned_output_bytes(&src, &opts).unwrap();
    let out = warp(&[&src], &opts).unwrap();
    let actual =
        (out.raster.cols as u128) * (out.raster.rows as u128) * (out.raster.bands as u128) * (out.raster.data_type.size_bytes() as u128);
    assert_eq!(planned, actual);
    assert_eq!(planned, 8 * 6 * 2 * 4);
}

#[test]
fn warp_lazy_bands_working_handles_complex_band_selection() {
    let dir = tempfile::tempdir().unwrap();
    let grid = Grid { width: 4, height: 4, geo_transform: [0.0, 1.0, 0.0, 4.0, 0.0, -1.0] };
    let plane = |offset: f32| -> Vec<f32> { (0..16).map(|i| offset + i as f32).collect() };

    let mut data_1 = plane(10.0);
    data_1.extend(plane(20.0));
    let mut ds_1 =
        crate::ops::build_affine_raster_data(grid, RasterData::F32(data_1), 2, None, &SpatialRef::from_epsg(3857).unwrap()).unwrap();
    ds_1.complex = true;
    ds_1.band_metadata = vec![crate::BandMetadata {
        description: Some("phase_a".into()),
        unit: Some("rad".into()),
        scale: Some(2.0),
        offset: Some(3.0),
        ..Default::default()
    }];
    let p1 = dir.path().join("complex1.tif");
    crate::write_raster_dataset(&ds_1, p1.to_str().unwrap(), &Default::default()).unwrap();

    let scales = |ds: &RasterDataset| -> Vec<(Option<f64>, Option<f64>)> {
        assert!(ds.band_metadata.iter().skip(ds.band_count()).all(|m| m.scale.is_none() && m.offset.is_none()));
        (0..ds.band_count()).map(|b| ds.band_metadata.get(b).map_or((None, None), |m| (m.scale, m.offset))).collect()
    };

    let opts = WarpOptions { size: Some((4, 4)), ..Default::default() };
    let mut l1 = crate::open_raster_lazy(p1.to_str().unwrap()).unwrap();
    let full = warp_lazy_bands_working(&mut l1, &[1, 2], &opts, None, false, None, None).unwrap();
    assert!(full.complex);
    assert_eq!(full.band_count(), 1);
    assert_eq!(full.raster.bands, 2);
    assert_eq!(full.band_metadata[0].description.as_deref(), Some("phase_a"));
    assert_eq!(scales(&full), vec![(Some(2.0), Some(3.0))]);

    let single = warp_lazy_bands_working(&mut l1, &[1], &opts, None, false, None, None).unwrap();
    assert!(!single.complex);
    assert_eq!(single.band_count(), 1);
    assert_eq!(single.raster.bands, 1);
    assert!(single.band_metadata.is_empty() || single.band_metadata[0].description.is_none());
    assert_eq!(scales(&single), vec![(None, None)]);

    let retyped = warp_lazy_bands_working(&mut l1, &[1, 2], &opts, Some(DataType::U8), false, None, None).unwrap();
    assert!(!retyped.complex);
    assert_eq!(retyped.band_count(), 2);
    assert!(retyped.band_metadata.is_empty() || retyped.band_metadata[0].description.is_none());
    assert_eq!(scales(&retyped), vec![(None, None); 2]);

    let out_u8_opts = WarpOptions { size: Some((4, 4)), output_type: Some(DataType::U8), ..Default::default() };
    let out_retyped = warp_lazy_bands_working(&mut l1, &[1, 2], &out_u8_opts, Some(DataType::F32), false, None, None).unwrap();
    assert!(!out_retyped.complex);
    assert_eq!(out_retyped.band_count(), 2);
    assert!(out_retyped.band_metadata.is_empty() || out_retyped.band_metadata[0].description.is_none());
    assert_eq!(scales(&out_retyped), vec![(None, None); 2]);

    let whole_retyped = warp_lazy(&mut l1, &out_u8_opts).unwrap();
    assert!(!whole_retyped.complex);
    assert_eq!(whole_retyped.band_count(), 2);
    assert!(whole_retyped.band_metadata.is_empty() || whole_retyped.band_metadata[0].description.is_none());
    assert_eq!(scales(&whole_retyped), vec![(None, None); 2]);

    let mut data_2 = plane(10.0);
    data_2.extend(plane(20.0));
    data_2.extend(plane(30.0));
    data_2.extend(plane(40.0));
    let mut ds_2 =
        crate::ops::build_affine_raster_data(grid, RasterData::F32(data_2), 4, None, &SpatialRef::from_epsg(3857).unwrap()).unwrap();
    ds_2.complex = true;
    ds_2.band_metadata = vec![
        crate::BandMetadata {
            description: Some("phase_a".into()),
            unit: Some("rad".into()),
            scale: Some(2.0),
            offset: Some(3.0),
            ..Default::default()
        },
        crate::BandMetadata {
            description: Some("phase_b".into()),
            unit: Some("rad".into()),
            scale: Some(4.0),
            offset: Some(5.0),
            ..Default::default()
        },
    ];
    let p2 = dir.path().join("complex2.tif");
    crate::write_raster_dataset(&ds_2, p2.to_str().unwrap(), &Default::default()).unwrap();

    let mut l2 = crate::open_raster_lazy(p2.to_str().unwrap()).unwrap();
    let whole_2 = warp_lazy(&mut l2, &opts).unwrap();
    assert!(whole_2.complex);
    assert_eq!(whole_2.band_count(), 2);
    assert_eq!(scales(&whole_2), vec![(Some(2.0), Some(3.0)), (Some(4.0), Some(5.0))]);

    let second = warp_lazy_bands_working(&mut l2, &[3, 4], &opts, None, false, None, None).unwrap();
    assert!(second.complex);
    assert_eq!(second.band_count(), 1);
    assert_eq!(second.band_metadata.len(), 1);
    assert_eq!(scales(&second), vec![(Some(4.0), Some(5.0))]);

    let duplicated = warp_lazy_bands_working(&mut l2, &[1, 2, 1, 2], &opts, None, false, None, None).unwrap();
    assert!(duplicated.complex);
    assert_eq!(duplicated.band_count(), 2);
    assert_eq!(scales(&duplicated), vec![(Some(2.0), Some(3.0)), (Some(2.0), Some(3.0))]);

    let swapped = warp_lazy_bands_working(&mut l2, &[3, 4, 1, 2], &opts, None, false, None, None).unwrap();
    assert!(swapped.complex);
    assert_eq!(swapped.band_count(), 2);
    assert_eq!(swapped.band_metadata.len(), 2);
    // Equal-count selections inherit band descriptions by output index (GDAL 3.13.3 `-srcband`),
    // while scale and offset follow the selected complex band.
    assert_eq!(swapped.band_metadata[0].description.as_deref(), Some("phase_a"));
    assert_eq!(swapped.band_metadata[1].description.as_deref(), Some("phase_b"));
    assert_eq!(scales(&swapped), vec![(Some(4.0), Some(5.0)), (Some(2.0), Some(3.0))]);
    let split = warp_lazy_bands_working(&mut l2, &[1, 3], &opts, None, false, None, None).unwrap();
    assert!(!split.complex);
    assert_eq!(split.band_count(), 2);
    assert!(split.band_metadata.is_empty() || split.band_metadata[0].description.is_none());
    assert_eq!(scales(&split), vec![(None, None); 2]);
}

#[test]
fn transformer_options_nothing_reads_are_refused() {
    let check = |name: &str| super::check_transformer_options([name], &["METHOD"]);
    for name in ["ONLY_BEST", "allow_ballpark", "PROMOTE_TO_3D", "RPC_HEIGHT", "rpc_dem", "METHOD"] {
        assert!(check(name).is_ok(), "{name}");
    }
    for name in super::COORDINATE_OPERATION_OPTIONS {
        assert!(crate::crs::TransformOptions::from_strict_options(&[(name, "YES")]).is_ok(), "{name}");
    }
    for name in ["COORDINATE_OPERATION", "ONLYBEST", "RPC_HIEGHT", ""] {
        let error = check(name).unwrap_err().to_string();
        assert!(error.contains(&format!("unsupported transformer option '{name}' (supported: METHOD, ALLOW_BALLPARK")), "{error}");
    }
    assert!(super::check_transformer_options(["METHOD"], &[]).is_err());
    assert!(super::check_transformer_options([], &[]).is_ok());
}

/// `METHOD=GEOTRANSFORM` on a source with geolocation arrays too, which a warp uses first: one
/// source's geotransform must not place the others.
#[test]
fn a_geotransform_is_forced_only_on_a_source_warped_alone() {
    let mut ds = raster(4, 4, [10.0, 1.0, 0.0, 45.0, 0.0, -1.0], 4326, |c, r| (c + r) as f64);
    assert_eq!(forced_geotransform(&ds, "a", false).unwrap(), None);
    ds.geolocation = Some(crate::dataset::Geolocation {
        srs: String::new(),
        x_dataset: "x".into(),
        x_band: 1,
        y_dataset: "y".into(),
        y_band: 1,
        pixel_offset: 0.0,
        pixel_step: 1.0,
        line_offset: 0.0,
        line_step: 1.0,
        pixel_center: true,
    });
    assert_eq!(forced_geotransform(&ds, "a", true).unwrap(), Some(ds.geo_transform()));
    let error = forced_geotransform(&ds, "a", false).unwrap_err().to_string();
    assert!(error.contains("a has geolocation arrays"), "{error}");
}
