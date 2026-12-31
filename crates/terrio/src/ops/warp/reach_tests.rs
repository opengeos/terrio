use super::*;

/// A source that records the windows read from it.
struct Watched {
    raster: crate::LazyRaster,
    read: Vec<crate::Window>,
}

impl WarpSource for Watched {
    fn has_mask(&mut self) -> Result<bool> {
        Ok(false)
    }
    fn info(&mut self) -> Result<WarpSourceInfo> {
        self.raster.info()
    }
    fn read_window(&mut self, window: crate::Window, options: &crate::WindowOptions) -> Result<RasterDataset> {
        self.read.push(window);
        self.raster.read_window(window, options)
    }
}

fn watched(ds: &RasterDataset) -> Watched {
    Watched { raster: ds.clone().into(), read: Vec::new() }
}

/// `f(sheet, row, col)` over a sheet of `size` pixels at `gt`, in `crs`.
fn sheet(dt: DataType, size: (usize, usize), gt: [f64; 6], crs: &SpatialRef, f: impl Fn(usize, usize) -> f64) -> RasterDataset {
    let values = (0..size.0 * size.1).map(|i| f(i / size.0, i % size.0)).collect();
    let grid = Grid { width: size.0, height: size.1, geo_transform: gt };
    super::super::build_raster(grid, vec![values], dt, None, crs, super::super::convert_value).unwrap()
}

/// `(columns, rows)` of adjacent sheets of `size` pixels in `crs`, the first at `(x, y)`, with
/// pixels of `res`.
fn sheets((n, rows): (usize, usize), size: usize, (x, y): (f64, f64), res: f64, crs: &SpatialRef) -> Vec<RasterDataset> {
    let side = size as f64 * res;
    (0..n * rows)
        .map(|k| {
            let gt = [x + (k % n) as f64 * side, res, 0.0, y - (k / n) as f64 * side, 0.0, -res];
            sheet(DataType::F32, (size, size), gt, crs, |r, c| (((r * 7 + c * 13 + k * 31) % 101) as f64).sin() * 50.0 + k as f64)
        })
        .collect()
}

fn whole_output<R>(warp: impl FnOnce() -> R) -> R {
    WHOLE_OUTPUT.with(|w| w.set(true));
    let result = warp();
    WHOLE_OUTPUT.with(|w| w.set(false));
    result
}

fn bits(ds: &RasterDataset) -> Vec<u64> {
    (0..ds.raster.bands).flat_map(|b| super::super::band_f64(&ds.raster, b)).map(f64::to_bits).collect()
}

const METHODS: [Resampling; 9] = [
    Resampling::Nearest,
    Resampling::Bilinear,
    Resampling::Cubic,
    Resampling::CubicSpline,
    Resampling::Lanczos,
    Resampling::Average,
    Resampling::Mode,
    Resampling::Q1,
    Resampling::Sum,
];

/// Warps `sources` where each lies and over the whole output, from memory and read by window: the
/// same bits. Returns how many output pixels are not NaN.
fn same_as_over_the_whole_output(sources: &[RasterDataset], o: &WarpOptions, what: &str) -> usize {
    let refs: Vec<&RasterDataset> = sources.iter().collect();
    let expected = whole_output(|| warp(&refs, o)).unwrap_or_else(|e| panic!("{what}: {e}"));
    let expected = bits(&expected);
    assert!(bits(&warp(&refs, o).unwrap()) == expected, "{what}: from memory");
    let mut readers: Vec<Watched> = sources.iter().map(watched).collect();
    let mut readers: Vec<&mut dyn WarpSource> = readers.iter_mut().map(|r| r as &mut dyn WarpSource).collect();
    let read = bits(&warp_sources(&mut readers, o).unwrap());
    assert_eq!(read.len(), expected.len(), "{what}");
    // An area's sums start from another column of a window: they can differ by a rounding.
    let near = |a: f64, b: f64| (a.is_nan() && b.is_nan()) || (a - b).abs() <= 1e-9 * a.abs().max(1.0);
    let same = if o.resampling.is_area_based() {
        read.iter().zip(&expected).all(|(a, b)| near(f64::from_bits(*a), f64::from_bits(*b)))
    } else {
        read == expected
    };
    assert!(same, "{what}: read by window");
    expected.iter().filter(|v| !f64::from_bits(**v).is_nan()).count()
}

#[test]
fn a_mosaic_warped_where_each_sheet_lies_is_the_one_warped_over_the_whole_output() {
    let (epsg, proj) = (|c| SpatialRef::from_epsg(c).unwrap(), |s| SpatialRef::from_proj4(s).unwrap());
    let (geographic, utm, mercator) = (epsg(4326), epsg(32632), epsg(3857));
    let polar = proj("+proj=stere +lat_0=90 +lat_ts=70 +lon_0=-45 +datum=WGS84");
    // Sheets in degrees, in metres, over the whole Earth, across 180 degrees and around a pole.
    let cases = [
        ("degrees to metres", sheets((3, 3), 25, (7.0, 48.0), 0.01, &geographic), utm.clone()),
        ("metres to degrees", sheets((3, 3), 25, (400_000.0, 5_300_000.0), 1000.0, &utm), geographic.clone()),
        ("the same CRS", sheets((3, 3), 25, (400_000.0, 5_300_000.0), 1000.0, &utm), utm.clone()),
        ("degrees, the same CRS", sheets((3, 3), 25, (7.0, 48.0), 0.01, &geographic), geographic.clone()),
        ("the Earth to Mercator", sheets((4, 2), 30, (-180.0, 90.0), 3.0, &geographic), mercator.clone()),
        ("Mercator to degrees", sheets((3, 3), 25, (-20037508.34, 20037508.34), 534333.55, &mercator), geographic.clone()),
        ("beyond 180 degrees", sheets((3, 3), 30, (170.0, 10.0), 0.25, &geographic), mercator.clone()),
        ("degrees around the pole", sheets((4, 1), 30, (-180.0, 90.0), 3.0, &geographic), polar.clone()),
        ("the pole to degrees", sheets((3, 3), 25, (-3_000_000.0, 3_000_000.0), 80_000.0, &polar), geographic.clone()),
    ];
    for (name, sources, crs) in &cases {
        for resampling in METHODS {
            for (kernel_version, resolution) in
                [(KernelVersion::Gdal312, 1.0), (KernelVersion::Gdal313, 1.3), (KernelVersion::Gdal313, 4.0)]
            {
                let o = WarpOptions {
                    dst_srs: Some(crs.clone()),
                    dst_nodata: Nodata::Values(vec![f64::NAN]),
                    output_type: Some(DataType::F64),
                    resampling,
                    kernel_version,
                    ..Default::default()
                };
                let grid = Plan::new(&sources.iter().collect::<Vec<_>>(), &o).unwrap().grid;
                let size = |n: usize| (n as f64 / resolution).ceil().min(150.0) as usize;
                let o = WarpOptions { size: Some((size(grid.width), size(grid.height))), ..o };
                let what = format!("{name}, {resampling:?}, {kernel_version:?}, resolution / {resolution}");
                assert!(same_as_over_the_whole_output(sources, &o, &what) > 0, "{what}: empty");
            }
        }
    }
}

#[test]
fn cut_out_windows_of_a_mosaic_are_those_of_the_whole_output() {
    let utm = SpatialRef::from_epsg(32632).unwrap();
    let sources = sheets((2, 2), 100, (400_000.0, 5_300_000.0), 10.0, &utm);
    // Where two sheets meet, inside one, at a corner, across the edge, a slanted grid, and beside all.
    let extents = [
        (400_950.0, 5_299_300.0, 401_050.0, 5_299_400.0),
        (400_203.0, 5_299_303.0, 400_307.0, 5_299_404.0),
        (400_990.0, 5_298_990.0, 401_010.0, 5_299_010.0),
        (399_900.0, 5_299_900.0, 400_100.0, 5_300_100.0),
        (300_000.0, 5_299_900.0, 300_100.0, 5_300_100.0),
    ];
    for resampling in METHODS {
        for extent in extents {
            for resolution in [10.0, 3.7, 26.0] {
                let o = WarpOptions {
                    extent: Some(extent),
                    resolution: Some((resolution, resolution)),
                    dst_nodata: Nodata::Values(vec![f64::NAN]),
                    output_type: Some(DataType::F64),
                    resampling,
                    ..Default::default()
                };
                let valid = same_as_over_the_whole_output(&sources, &o, &format!("{resampling:?} {extent:?} {resolution}"));
                assert_eq!(valid == 0, extent.0 == 300_000.0);
            }
        }
        let slanted = [400_700.0, 6.0, 5.0, 5_299_300.0, 5.0, -6.0];
        let o = WarpOptions {
            dst_transform: Some(slanted),
            size: Some((90, 70)),
            dst_nodata: Nodata::Values(vec![f64::NAN]),
            output_type: Some(DataType::F64),
            resampling,
            ..Default::default()
        };
        assert!(same_as_over_the_whole_output(&sources, &o, &format!("{resampling:?}, slanted")) > 0);
    }
}

/// An area is the box around two opposite corners of a pixel in the source: it can meet a sheet that
/// the slanted pixel lies beside.
#[test]
fn areas_of_large_slanted_pixels_reach_the_sheets_beside_them() {
    let utm = SpatialRef::from_epsg(32633).unwrap();
    let sources = sheets((2, 1), 64, (556_800.0, 1_256_300.0), 1600.0, &utm);
    for size in [(60, 6), (14, 300), (587, 8)] {
        for resampling in METHODS {
            let o = WarpOptions {
                dst_srs: Some(SpatialRef::parse("+proj=laea +lat_0=10 +lon_0=170 +datum=WGS84").unwrap()),
                size: Some(size),
                dst_nodata: Nodata::Values(vec![f64::NAN]),
                output_type: Some(DataType::F64),
                resampling,
                ..Default::default()
            };
            assert!(same_as_over_the_whole_output(&sources, &o, &format!("{resampling:?}, {size:?}")) > 0);
        }
    }
}

#[test]
fn a_mosaic_reads_of_each_sheet_what_the_output_takes() {
    let utm = SpatialRef::from_epsg(32632).unwrap();
    let sources = sheets((2, 2), 200, (400_000.0, 5_300_000.0), 10.0, &utm);
    // 20 by 20 pixels, half of them in each of the two upper sheets.
    let extent = Some((401_900.0, 5_299_000.0, 402_100.0, 5_299_200.0));
    for (resampling, most) in [(Resampling::Nearest, 40 * 40), (Resampling::Lanczos, 50 * 50), (Resampling::Average, 40 * 40)] {
        let mut readers: Vec<Watched> = sources.iter().map(watched).collect();
        let o = WarpOptions { extent, resolution: Some((10.0, 10.0)), resampling, ..Default::default() };
        warp_sources(&mut readers.iter_mut().map(|r| r as &mut dyn WarpSource).collect::<Vec<_>>(), &o).unwrap();
        for (k, r) in readers.iter().enumerate() {
            let pixels: usize = r.read.iter().map(|w| w.width * w.height).sum();
            assert!(if k < 2 { pixels > 0 && pixels <= most } else { r.read.is_empty() }, "{resampling:?}, sheet {k}: {:?}", r.read);
        }
    }
}

/// Small sheets on both sides of the antimeridian, each as wide as the world in the output and less
/// than a pixel high, take the resolution of the others. The expected grid is GDAL 3.13.3's
/// (`gdalwarp -t_srs EPSG:3857` of the nine sheets).
#[test]
fn small_sheets_across_the_antimeridian_take_the_resolution_of_the_others() {
    let sources = sheets((3, 3), 15, (170.0, 10.0), 0.5, &SpatialRef::from_epsg(4326).unwrap());
    let o = WarpOptions { dst_srs: Some(SpatialRef::from_epsg(3857).unwrap()), ..Default::default() };
    let refs: Vec<&RasterDataset> = sources.iter().collect();
    let size = |ds: &RasterDataset| (ds.raster.cols, ds.raster.rows);
    let whole = warp(&refs, &o).unwrap();
    assert_eq!(size(&whole), (715, 45));
    let expected = [-20037508.130464166, 55686.29012964919, 0.0, 1118889.9748579594, 0.0, -55686.29012964919];
    assert!(whole.geo_transform().iter().zip(expected).all(|(a, b)| (a - b).abs() < 1e-6), "{:?}", whole.geo_transform());
    // Alone, such a sheet gives no resolution (GDAL cannot create a 22 x 0 dataset). Two of them with
    // a resolution take their extent.
    assert!(warp(&refs[1..2], &o).is_err());
    let two = warp(&[refs[1], refs[4]], &WarpOptions { resolution: Some((50000.0, 50000.0)), ..o.clone() }).unwrap();
    assert_eq!(size(&two), (802, 34));
    let gt = two.geo_transform();
    // EPSG:3857 easting at the eastern sheets' start (177.5 degrees).
    let east = ((19_755_609.615805123 - gt[0]) / gt[1]).ceil() as usize;
    let samples = bits(&two);
    let (rows, _) = samples.as_chunks::<802>();
    assert!(rows.iter().any(|row| row[..10].iter().any(|&v| v != 0)));
    assert!(rows.iter().any(|row| row[east..].iter().any(|&v| v != 0)));
}

#[test]
fn a_thin_sheet_keeps_its_finite_resolution_in_a_mosaic() {
    let crs = SpatialRef::from_epsg(4326).unwrap();
    let ordinary = sheet(DataType::F32, (15, 15), [170.0, 0.5, 0.0, 10.0, 0.0, -0.5], &crs, |_, _| 1.0);
    let thin = sheet(DataType::F32, (15, 2), [168.0, 0.5, 0.0, 15.0, 0.0, -0.000005], &crs, |_, _| 2.0);
    let options = WarpOptions { dst_srs: Some(SpatialRef::from_epsg(3857).unwrap()), ..Default::default() };
    // GDAL 3.13.3 uses the thin sheet's resolution even though its natural grid has zero rows.
    let mosaic = warp(&[&ordinary, &thin], &options).unwrap();
    assert_eq!((mosaic.raster.cols, mosaic.raster.rows), (19, 26));
    let expected = [18_701_674.453269962, 55_171.492582090665, 0.0, 1_689_200.1396078935, 0.0, -55_171.492582090665];
    assert!(mosaic.geo_transform().iter().zip(expected).all(|(a, b)| (a - b).abs() < 1e-6), "{:?}", mosaic.geo_transform());
}

#[test]
fn automatic_overviews_keep_a_thin_rotated_sheet_across_the_antimeridian() {
    let crs = SpatialRef::from_epsg(4326).unwrap();
    let size = (15, 15);
    let western = sheet(DataType::F32, size, [170.0, 0.5, 0.0, 10.0, 0.0, -0.5], &crs, |y, x| (1 + x + y) as f64);
    let mut crossing = sheet(DataType::F32, size, [177.5, 0.5, 0.0, 0.45, 0.0, -0.05], &crs, |y, x| (31 + x + y) as f64);
    crossing.set_geo_transform([177.5, 0.5, 0.001, 0.45, 0.0, -0.05]);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("crossing.tif");
    let mut mask = vec![255; size.0 * size.1];
    mask[0] = 0;
    let write = crate::RasterWriteOptions { overviews: vec![2], mask: Some(mask), ..Default::default() };
    crate::write_raster_dataset(&crossing, path.to_str().unwrap(), &write).unwrap();
    let mut western = crate::LazyRaster::from(western);
    let mut crossing = crate::open_raster_lazy(path.to_str().unwrap()).unwrap();
    assert_eq!(crossing.overviews(), [(8, 8)]);
    assert!(crossing.has_mask());
    let options = WarpOptions { dst_srs: Some(SpatialRef::from_epsg(3857).unwrap()), ..Default::default() };
    let no_overviews = WarpOptions { overview: OverviewSelection::None, ..options.clone() };
    let expected = warp_lazy_many(&mut [&mut western, &mut crossing], &no_overviews).unwrap();
    let actual = warp_lazy_many(&mut [&mut western, &mut crossing], &options).unwrap();
    assert_eq!(actual.geo_transform(), expected.geo_transform());
    assert_eq!(bits(&actual), bits(&expected));
}

#[test]
fn each_sheet_of_a_mosaic_is_warped_where_it_lies() {
    let utm = SpatialRef::from_epsg(32632).unwrap();
    let sources = sheets((8, 8), 100, (400_000.0, 5_300_000.0), 10.0, &utm);
    let refs: Vec<_> = sources.iter().collect();
    for crs in [utm, SpatialRef::from_epsg(4326).unwrap()] {
        for nodata in [Nodata::Values(vec![f64::NAN]), Nodata::None] {
            let o = WarpOptions { dst_srs: Some(crs.clone()), dst_nodata: nodata, ..Default::default() };
            let p = Plan::new(&refs, &o).unwrap();
            let mut lattices = Vec::new();
            let mut pixels = 0;
            for k in 0..refs.len() {
                let t = p.transformer(k).unwrap();
                let (_, chunks, _) = p.context(k, &t, &o, Held::Whole { read: false }, &mut lattices);
                pixels += chunks.iter().map(|c| c.dw * c.dh).sum::<usize>();
            }
            assert_eq!(lattices.len(), 1, "the sheets share a CRS");
            // Over the whole output, it would be 64 times its pixels.
            assert!(pixels < 2 * p.grid.width * p.grid.height, "{pixels} pixels of {:?}", p.grid);
        }
    }
}

#[test]
fn one_small_source_is_not_warped_over_a_large_output() {
    let utm = SpatialRef::from_epsg(32632).unwrap();
    let sources = sheets((1, 1), 50, (400_000.0, 5_300_000.0), 10.0, &utm);
    for resampling in [Resampling::Nearest, Resampling::Cubic, Resampling::Average] {
        let o = WarpOptions {
            extent: Some((395_000.0, 5_290_000.0, 407_000.0, 5_302_000.0)),
            resolution: Some((10.0, 10.0)),
            dst_nodata: Nodata::Values(vec![f64::NAN]),
            resampling,
            ..Default::default()
        };
        assert_eq!(same_as_over_the_whole_output(&sources, &o, &format!("{resampling:?}")), 2500);
        let p = Plan::new(&[&sources[0]], &o).unwrap();
        let t = p.transformer(0).unwrap();
        for held in [Held::Whole { read: false }, Held::Window(4)] {
            let (_, chunks, _) = p.context(0, &t, &o, held, &mut Vec::new());
            let pixels: usize = chunks.iter().map(|c| c.dw * c.dh).sum();
            assert!((2500..20_000).contains(&pixels), "{resampling:?}: {pixels} pixels");
        }
    }
}

/// GDAL's kernels without masks leave a warped value on the nodata value, those with masks move it
/// off: which one runs depends on the pixels that the whole chunk finds in the output, not on those
/// that the source reaches.
#[test]
fn values_are_moved_off_the_nodata_value_as_over_the_whole_output() {
    let utm = SpatialRef::from_epsg(32632).unwrap();
    let gt = |x: f64| [x, 10.0, 0.0, 5_300_000.0, 0.0, -10.0];
    let zero = |x: f64, n: usize| sheet(DataType::U8, (n, 60), gt(x), &utm, |r, c| ((r + c) % 3) as f64);
    let full = |x: f64, n: usize| sheet(DataType::U8, (n, 60), gt(x), &utm, |_, _| 7.0);
    let wide = 400_000.0;
    for sources in [
        // The output holds nodata beside what the last source reaches, not under it.
        vec![full(wide, 30), zero(wide, 30), full(wide + 600.0, 40)],
        // It holds none anywhere when the last source is drawn.
        vec![full(wide, 100), zero(wide + 200.0, 30)],
    ] {
        for resampling in [Resampling::Nearest, Resampling::Bilinear, Resampling::Cubic] {
            for value in [0.0, 1.0] {
                let o = WarpOptions { dst_nodata: Nodata::Values(vec![value]), resampling, ..Default::default() };
                same_as_over_the_whole_output(&sources, &o, &format!("{resampling:?}, nodata {value}"));
            }
        }
    }
}

#[test]
fn cutlines_alpha_and_nodata_hold_where_each_sheet_lies() {
    let utm = SpatialRef::from_epsg(32632).unwrap();
    let mut sources = sheets((2, 2), 60, (400_000.0, 5_300_000.0), 10.0, &utm);
    for ds in &mut sources {
        ds.raster.nodata = 1.0;
        ds.has_nodata = true;
        ds.band_nodata = vec![Some(1.0)];
    }
    let ring = vec![(400_100.0, 5_299_900.0), (401_100.0, 5_299_800.0), (400_700.0, 5_299_000.0), (400_100.0, 5_299_900.0)];
    let cutline = Cutline { polygons: vec![vec![ring]], srs: Some(utm.clone()) };
    for resampling in [Resampling::Nearest, Resampling::Bilinear, Resampling::Average] {
        for crs in [utm.clone(), SpatialRef::from_epsg(4326).unwrap()] {
            for (cutline, dst_alpha) in
                [(Some(cutline.clone()), AlphaBand::None), (None, AlphaBand::Last), (Some(cutline.clone()), AlphaBand::Last)]
            {
                let o = WarpOptions { dst_srs: Some(crs.clone()), cutline, dst_alpha, resampling, ..Default::default() };
                same_as_over_the_whole_output(&sources, &o, &format!("{resampling:?}, alpha {dst_alpha:?}"));
            }
        }
    }
}

/// The columns of a coarse output can be whole turns of longitude apart: their nodes then have the
/// same coordinates, but the pixels between them reach the sheets.
#[test]
fn an_output_over_many_turns_reaches_the_sheets_of_each() {
    let geographic = SpatialRef::from_epsg(4326).unwrap();
    let gt = [80.0, 1.0, 0.0, 10.0, 0.0, -1.0];
    let sources = [0, 1].map(|k| sheet(DataType::F32, (40, 10), gt, &geographic, |r, c| (r * 40 + c + 1000 * k) as f64));
    let mercator = SpatialRef::from_epsg(3857).unwrap();
    let turn = 2.0 * 20_037_508.342_789_244;
    for resampling in METHODS {
        for turns in [1.0, 3.0, 4.0, 5.0, 7.0, 8.0, 9.0, 16.0, 24.0] {
            for (crs, extent) in [
                (&geographic, (0.0, 0.0, 360.0 * turns, 10.0)),
                (&geographic, (-180.0 * turns, 0.0, 180.0 * turns, 10.0)),
                (&mercator, (0.0, 0.0, turn * turns, 1.1e6)),
            ] {
                let o = WarpOptions {
                    dst_srs: Some(crs.clone()),
                    extent: Some(extent),
                    size: Some((10 * turns as usize, 10)),
                    dst_nodata: Nodata::Values(vec![f64::NAN]),
                    output_type: Some(DataType::F64),
                    resampling,
                    ..Default::default()
                };
                let valid = same_as_over_the_whole_output(&sources, &o, &format!("{resampling:?}, {turns} turns, {extent:?}"));
                assert!(valid > 0 || resampling != Resampling::Nearest, "{turns} turns, {extent:?}: empty");
            }
        }
    }
}

#[test]
fn longitude_cells_spanning_one_turn_keep_regional_pixels() {
    let crs = SpatialRef::from_epsg(4326).unwrap();
    let source = sheet(DataType::F64, (40, 10), [80.0, 1.0, 0.0, 10.0, 0.0, -1.0], &crs, |_, _| 7.0);
    let sources = vec![source.clone(), source];
    let o = WarpOptions {
        extent: Some((0.0, 0.0, 2880.0, 10.0)),
        size: Some((80, 10)),
        dst_nodata: Nodata::Values(vec![f64::NAN]),
        output_type: Some(DataType::F64),
        resampling: Resampling::Nearest,
        ..Default::default()
    };
    assert_eq!(same_as_over_the_whole_output(&sources, &o, "one turn per cell"), 80);
}

#[test]
fn mosaic_lattices_keep_explicit_datum_shifts_separate() {
    let base = SpatialRef::from_epsg(27700).unwrap();
    let crs_wkt = r#"PROJCS["OSGB36 / British National Grid",GEOGCS["OSGB36",DATUM["Ordnance_Survey_of_Great_Britain_1936",SPHEROID["Airy 1830",6377563.396,299.3249646],TOWGS84[10000,-10000,12000,0,0,0,0],AUTHORITY["EPSG","6277"]],PRIMEM["Greenwich",0],UNIT["degree",0.0174532925199433],AUTHORITY["EPSG","4277"]],PROJECTION["Transverse_Mercator"],PARAMETER["latitude_of_origin",49],PARAMETER["central_meridian",-2],PARAMETER["scale_factor",0.9996012717],PARAMETER["false_easting",400000],PARAMETER["false_northing",-100000],UNIT["metre",1],AXIS["Easting",EAST],AXIS["Northing",NORTH],AUTHORITY["EPSG","27700"]]"#;
    let shifted = SpatialRef::from_wkt(crs_wkt);
    assert!(base.same_as(&shifted));
    let mut sources = [
        sheet(DataType::F64, (24, 24), [400_000.0, 1.0, 0.0, 300_024.0, 0.0, -1.0], &base, |_, _| 7.0),
        sheet(DataType::F64, (24, 24), [400_000.0, 1.0, 0.0, 300_024.0, 0.0, -1.0], &shifted, |_, _| 11.0),
    ];
    sources[1].raster.crs = crate::raster::CrsInfo { epsg: Some(27700), wkt: Some(crs_wkt.into()), proj4: None };
    let target = SpatialRef::from_epsg(4326).unwrap();
    let (x, y) = crate::crs::Transformer::new(&shifted, &target).unwrap().transform(400_012.0, 300_012.0).unwrap();
    let o = WarpOptions {
        dst_srs: Some(target),
        extent: Some((x - 0.002, y - 0.002, x + 0.002, y + 0.002)),
        size: Some((256, 256)),
        dst_nodata: Nodata::Values(vec![f64::NAN]),
        output_type: Some(DataType::F64),
        resampling: Resampling::Nearest,
        error_threshold: 0.0,
        ..Default::default()
    };
    assert!(same_as_over_the_whole_output(&sources, &o, "same authority with an explicit datum shift") > 0);
}

#[test]
fn mosaic_reach_keeps_the_suggested_window_of_the_first_source() {
    let crs = SpatialRef::from_epsg(4326).unwrap();
    let sources = [
        sheet(DataType::F64, (40, 10), [80.0, 1.0, 0.0, 10.0, 0.0, -1.0], &crs, |_, _| 7.0),
        sheet(DataType::F64, (40, 10), [-120.0, 1.0, 0.0, 10.0, 0.0, -1.0], &crs, |_, _| 11.0),
    ];
    let o = WarpOptions {
        extent: Some((0.0, 0.0, 2880.0, 10.0)),
        size: Some((80, 10)),
        output_type: Some(DataType::F64),
        resampling: Resampling::Nearest,
        rpc_output_window: true,
        ..Default::default()
    };
    same_as_over_the_whole_output(&sources, &o, "suggested first source window");
}

/// [`datum_grid`] over a part of a degree.
fn narrow_datum_grid() -> Vec<u8> {
    datum_grid((0.38, 0.42, 0.47, 0.46), [(0.0, -180.0); 4])
}

/// An NTv2 grid of four nodes at the corners of `(west, south, east, north)`, with their shifts in
/// arcseconds, north and west, from the south-eastern one westward, then northward.
fn datum_grid((west, south, east, north): (f64, f64, f64, f64), shifts: [(f32, f32); 4]) -> Vec<u8> {
    fn record(bytes: &mut Vec<u8>, name: &str, value: &[u8]) {
        bytes.extend_from_slice(name.as_bytes());
        bytes.resize(bytes.len() + 8 - name.len(), b' ');
        bytes.extend_from_slice(value);
        bytes.resize(bytes.len() + 8 - value.len(), b' ');
    }

    let mut bytes = Vec::new();
    for (name, value) in [("NUM_OREC", 11_i64), ("NUM_SREC", 11), ("NUM_FILE", 1)] {
        record(&mut bytes, name, &value.to_le_bytes());
    }
    for (name, value) in [("GS_TYPE", "SECONDS"), ("VERSION", "NTv2.0"), ("SYSTEM_F", "TEST"), ("SYSTEM_T", "WGS84")] {
        record(&mut bytes, name, value.as_bytes());
    }
    for name in ["MAJOR_F", "MINOR_F", "MAJOR_T", "MINOR_T"] {
        record(&mut bytes, name, &6378137.0_f64.to_le_bytes());
    }
    for (name, value) in [("SUB_NAME", "TEST"), ("PARENT", "NONE"), ("CREATED", ""), ("UPDATED", "")] {
        record(&mut bytes, name, value.as_bytes());
    }
    for (name, degrees) in
        [("S_LAT", south), ("N_LAT", north), ("E_LONG", -east), ("W_LONG", -west), ("LAT_INC", north - south), ("LONG_INC", east - west)]
    {
        record(&mut bytes, name, &(degrees * 3600.0_f64).to_le_bytes());
    }
    record(&mut bytes, "GS_COUNT", &4_i64.to_le_bytes());
    for (northward, westward) in shifts {
        for value in [northward, westward, 0.0, 0.0] {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
    }
    bytes
}

#[test]
fn narrow_grid_shifts_away_from_every_lattice_node() {
    let grid = "terrio_test_mosaic_narrow.gsb";
    crate::crs::register_grid(grid, narrow_datum_grid());
    let src_proj = format!("+proj=longlat +ellps=WGS84 +nadgrids={grid},null");
    let shifted = SpatialRef::from_proj4(&src_proj).unwrap();
    let wgs = SpatialRef::from_epsg(4326).unwrap();
    let probe = crate::crs::Transformer::new(&wgs, &shifted).unwrap().transform(0.44140625, 0.44140625).unwrap();
    assert!((probe.0 - 0.39140625).abs() < 1e-6, "grid did not apply: {probe:?}");
    let mut sources = [
        sheet(DataType::F64, (4, 4), [0.388, 0.003, 0.0, 0.448, 0.0, -0.003], &shifted, |_, _| 7.0),
        sheet(DataType::F64, (4, 4), [0.8, 0.01, 0.0, 0.8, 0.0, -0.01], &wgs, |_, _| 11.0),
    ];
    sources[0].raster.crs = crate::raster::CrsInfo { epsg: None, wkt: None, proj4: Some(src_proj) };
    let o = WarpOptions {
        extent: Some((0.0, 0.0, 1.0, 1.0)),
        size: Some((128, 128)),
        dst_srs: Some(wgs),
        output_type: Some(DataType::F64),
        dst_nodata: Nodata::Values(vec![f64::NAN]),
        resampling: Resampling::Nearest,
        error_threshold: 0.0,
        ..Default::default()
    };
    same_as_over_the_whole_output(&sources, &o, "grid narrower than the lattice");

    // A crop still reads only the part needed from a lazy source using the grid.
    let mut larger =
        sheet(DataType::F64, (200, 200), [0.2, 0.003, 0.0, 0.7, 0.0, -0.003], &shifted, |y, x| ((x + 200 * y) % 250 + 1) as f64);
    larger.raster.crs = sources[0].raster.crs.clone();
    let crop = WarpOptions {
        extent: Some((0.438, 0.438, 0.450, 0.450)),
        size: Some((16, 16)),
        output_type: Some(DataType::U8),
        dst_nodata: Nodata::Values(vec![0.0]),
        memory_limit: 256.0,
        ..o
    };
    let expected = whole_output(|| warp(&[&larger, &sources[1]], &crop)).unwrap();
    let mut readers = [watched(&larger), watched(&sources[1])];
    let actual = warp_sources(&mut readers.iter_mut().map(|r| r as &mut dyn WarpSource).collect::<Vec<_>>(), &crop).unwrap();
    assert_eq!(bits(&actual), bits(&expected));
    assert_eq!(readers[0].read.len(), 1);
    let window = readers[0].read[0];
    assert!(window.width * window.height < 100, "{window:?}");
    assert!(readers[1].read.is_empty());
}

/// Sheets whose datum shift comes from a grid that covers a part of them are warped where they lie,
/// from points found once for all of them.
#[test]
fn sheets_shifted_by_a_grid_share_the_points_that_bound_them() {
    let grid = "terrio_test_mosaic_shared.gsb";
    crate::crs::register_grid(grid, narrow_datum_grid());
    let src_proj = format!("+proj=longlat +ellps=WGS84 +nadgrids={grid},null");
    let shifted = SpatialRef::from_proj4(&src_proj).unwrap();
    let (geographic, mercator) = (SpatialRef::from_epsg(4326).unwrap(), SpatialRef::from_epsg(3857).unwrap());
    let mut sources = sheets((4, 4), 40, (0.2, 0.6), 0.002, &shifted);
    for s in &mut sources {
        s.raster.crs = crate::raster::CrsInfo { epsg: None, wkt: None, proj4: Some(src_proj.clone()) };
    }
    for (crs, step) in [(&geographic, 0.002), (&mercator, 222.0)] {
        for resampling in METHODS {
            let o = WarpOptions {
                dst_srs: Some(crs.clone()),
                resolution: Some((step, step)),
                dst_nodata: Nodata::Values(vec![f64::NAN]),
                output_type: Some(DataType::F64),
                resampling,
                ..Default::default()
            };
            assert!(same_as_over_the_whole_output(&sources, &o, &format!("{resampling:?} to {crs:?}")) > 0);
        }
    }
    let o = WarpOptions { dst_srs: Some(geographic.clone()), resolution: Some((0.0005, 0.0005)), ..Default::default() };
    let plan = Plan::new(&sources.iter().collect::<Vec<_>>(), &o).unwrap();
    let pixels = plan.grid.width * plan.grid.height;
    let mut lattices = Vec::new();
    for k in 0..sources.len() {
        let t = plan.transformer(k).unwrap();
        assert!(t.position_dependent());
        let (_, chunks, _) = plan.context(k, &t, &o, Held::Whole { read: false }, &mut lattices);
        let warped: usize = chunks.iter().map(|c| c.dw * c.dh).sum();
        assert!(warped > 0 && warped < pixels / 2, "sheet {k}: {warped} of {pixels} pixels");
    }
    assert_eq!(lattices.len(), 1);
}

/// Sheets that are read by window give only the part that the output takes, whatever the output's
/// size and nodata, where a grid gives their datum shift.
#[test]
fn sheets_shifted_by_a_grid_are_read_where_the_output_takes_them() {
    let grid = "terrio_test_mosaic_read.gsb";
    crate::crs::register_grid(grid, narrow_datum_grid());
    let src_proj = format!("+proj=longlat +ellps=WGS84 +nadgrids={grid},null");
    let shifted = SpatialRef::from_proj4(&src_proj).unwrap();
    let mut sources = sheets((2, 2), 200, (0.25, 0.63), 0.001, &shifted);
    for s in &mut sources {
        s.raster.crs = crate::raster::CrsInfo { epsg: None, wkt: None, proj4: Some(src_proj.clone()) };
    }
    let refs: Vec<_> = sources.iter().collect();
    // Around the corner that the four sheets share, across the edges of the grid.
    let extent = Some((0.43, 0.41, 0.48, 0.45));
    for size in [(25, 20), (250, 200)] {
        for (nodata, only_best) in [(Nodata::Auto, false), (Nodata::Values(vec![0.0]), false), (Nodata::Auto, true)] {
            for resampling in [Resampling::Nearest, Resampling::Bilinear, Resampling::Average] {
                let o = WarpOptions {
                    dst_srs: Some(SpatialRef::from_epsg(4326).unwrap()),
                    extent,
                    size: Some(size),
                    dst_nodata: nodata.clone(),
                    transform_options: crate::crs::TransformOptions { only_best, ..Default::default() },
                    resampling,
                    ..Default::default()
                };
                let what = format!("{size:?} {nodata:?} {only_best} {resampling:?}");
                let expected = whole_output(|| warp(&refs, &o)).unwrap();
                let mut readers: Vec<_> = sources.iter().map(watched).collect();
                let actual = warp_sources(&mut readers.iter_mut().map(|r| r as &mut dyn WarpSource).collect::<Vec<_>>(), &o).unwrap();
                assert_eq!(bits(&actual), bits(&expected), "{what}");
                let read: Vec<usize> = readers.iter().map(|r| r.read.iter().map(|w| w.width * w.height).sum()).collect();
                assert!(read.iter().sum::<usize>() > 0 && read.iter().all(|n| *n < 200 * 200 / 5), "{what}: {read:?}");
            }
        }
    }
}

#[test]
fn sparse_grid_shifted_warp_reads_narrow_windows() {
    let grid = "terrio_test_mosaic_sparse_read.gsb";
    crate::crs::register_grid(grid, narrow_datum_grid());
    let src_proj = format!("+proj=longlat +ellps=WGS84 +nadgrids={grid},null");
    let crs = SpatialRef::from_proj4(&src_proj).unwrap();
    let size = 256;
    let step = 0.012 / size as f64;
    let sources = [(0.388, 0.448), (0.8, 0.8)].map(|(x, y)| {
        let mut s = sheet(DataType::U16, (size, size), [x, step, 0.0, y, 0.0, -step], &crs, |r, c| (1 + r + c) as f64);
        s.raster.crs = crate::raster::CrsInfo { epsg: None, wkt: None, proj4: Some(src_proj.clone()) };
        s
    });
    let options = WarpOptions {
        dst_srs: Some(SpatialRef::from_epsg(4326).unwrap()),
        extent: Some((0.0, 0.0, 1.0, 1.0)),
        size: Some((128, 128)),
        resampling: Resampling::Nearest,
        error_threshold: 0.0,
        ..Default::default()
    };
    let expected = whole_output(|| warp(&[&sources[0], &sources[1]], &options)).unwrap();
    let [mut west, mut east] = sources.each_ref().map(watched);
    let actual = warp_sources(&mut [&mut west, &mut east], &options).unwrap();
    let actual = bits(&actual);
    assert_eq!(actual, bits(&expected));
    assert_eq!(actual.into_iter().filter(|&v| v != 0).count(), 4);
    for reader in [west, east] {
        let read: usize = reader.read.iter().map(|w| w.width * w.height).sum();
        assert!(read > 0 && read < size * size / 2, "read {read} pixels in {:?}", reader.read);
    }
}

/// The window of a sheet that a dense output takes whole is known from the output's first and last
/// rows of it: the others are not transformed for it.
#[test]
fn a_sheet_taken_whole_has_its_window_from_its_first_and_last_rows() {
    let grid = "terrio_test_mosaic_dense.gsb";
    crate::crs::register_grid(grid, narrow_datum_grid());
    let src_proj = format!("+proj=longlat +ellps=WGS84 +nadgrids={grid},null");
    let mut sources = sheets((2, 1), 400, (0.05, 0.63), 0.001, &SpatialRef::from_proj4(&src_proj).unwrap());
    for s in &mut sources {
        s.raster.crs = crate::raster::CrsInfo { epsg: None, wkt: None, proj4: Some(src_proj.clone()) };
    }
    // The output's rows of the second sheet: all of them, or a part in its middle.
    for (extent, whole) in [((0.0, 0.2, 0.9, 0.7), true), ((0.0, 0.3, 0.9, 0.6), false)] {
        let rows = ((extent.3 - extent.1) / 0.0005_f64).round() as usize;
        let o = WarpOptions {
            dst_srs: Some(SpatialRef::from_epsg(4326).unwrap()),
            extent: Some(extent),
            size: Some((1800, rows)),
            resampling: Resampling::Bilinear,
            ..Default::default()
        };
        let expected = whole_output(|| warp(&sources.iter().collect::<Vec<_>>(), &o)).unwrap();
        let mut readers: Vec<_> = sources.iter().map(watched).collect();
        WINDOW_COMPUTATIONS.with(|n| n.set(0));
        let actual = crate::par::with_thread_limit(1, || {
            warp_sources(&mut readers.iter_mut().map(|r| r as &mut dyn WarpSource).collect::<Vec<_>>(), &o).unwrap()
        });
        let computed = WINDOW_COMPUTATIONS.with(std::cell::Cell::get);
        assert_eq!(bits(&actual), bits(&expected));
        assert_eq!(readers.iter().all(|r| r.read[0].width * r.read[0].height == 400 * 400), whole);
        // 32 rows at a time: four times a sheet, or all of its rows.
        assert_eq!(computed <= 8, whole, "{computed} windows");
    }
}

/// Around a pole, the footprints have vertices on the meridians of their sides' middles, which a
/// grid can shift alone.
#[test]
fn a_grid_beside_a_pole_keeps_the_sheet_that_a_footprint_takes_there() {
    let grid = "terrio_test_mosaic_pole.gsb";
    crate::crs::register_grid(grid, datum_grid((-45.05, 89.994, -44.9, 89.997), [(0.0, -180.0); 4]));
    let src_proj = format!("+proj=longlat +ellps=WGS84 +nadgrids={grid},null");
    let shifted = SpatialRef::from_proj4(&src_proj).unwrap();
    let mut sources = [
        sheet(DataType::F64, (21, 50), [-45.049, 0.002, 0.0, 90.0, 0.0, -0.002], &shifted, |_, _| 23.0),
        sheet(DataType::F64, (4, 4), [100.0, 0.01, 0.0, 10.0, 0.0, -0.01], &shifted, |_, _| 11.0),
    ];
    for s in &mut sources {
        s.raster.crs = crate::raster::CrsInfo { epsg: None, wkt: None, proj4: Some(src_proj.clone()) };
    }
    for resampling in [Resampling::Average, Resampling::Mode] {
        let o = WarpOptions {
            dst_srs: Some(SpatialRef::from_epsg(3413).unwrap()),
            extent: Some((0.0, -256_000.0, 256_000.0, 0.0)),
            size: Some((256, 256)),
            output_type: Some(DataType::F64),
            dst_nodata: Nodata::Values(vec![f64::NAN]),
            resampling,
            ..Default::default()
        };
        assert!(same_as_over_the_whole_output(&sources, &o, &format!("{resampling:?} at a pole")) > 0);
    }
}

/// Beside a sheet's edge, a pixel is sampled at its exact position, which can lie on the sheet when
/// its approximation across a grid's edge is far from it.
#[test]
fn a_pixel_sampled_exactly_beside_an_edge_keeps_the_sheet_it_lies_on() {
    let grid = "terrio_test_mosaic_edge.gsb";
    crate::crs::register_grid(grid, datum_grid((0.38, 0.42, 0.47, 0.46), [(17.0, -110.0), (21.0, -170.0), (-13.0, -185.0), (9.0, -155.0)]));
    let src_proj = format!("+proj=longlat +ellps=WGS84 +nadgrids={grid},null");
    let shifted = SpatialRef::from_proj4(&src_proj).unwrap();
    let sources: Vec<_> = [(0.28, 0.56, 11.0), (0.40, 0.56, 17.0), (0.28, 0.44, 23.0), (0.40, 0.44, 29.0)]
        .into_iter()
        .map(|(x, y, value)| {
            let mut s = sheet(DataType::F64, (60, 60), [x, 0.002, 0.0, y, 0.0, -0.002], &shifted, |_, _| value);
            s.raster.crs = crate::raster::CrsInfo { epsg: None, wkt: None, proj4: Some(src_proj.clone()) };
            s
        })
        .collect();
    for resampling in [Resampling::Nearest, Resampling::Bilinear, Resampling::Cubic, Resampling::CubicSpline, Resampling::Lanczos] {
        let o = WarpOptions {
            dst_srs: Some(SpatialRef::from_epsg(4326).unwrap()),
            extent: Some((0.24, 0.29, 0.57, 0.58)),
            size: Some((105, 91)),
            output_type: Some(DataType::F64),
            dst_nodata: Nodata::Values(vec![f64::NAN]),
            resampling,
            error_threshold: 0.125,
            ..Default::default()
        };
        assert!(same_as_over_the_whole_output(&sources, &o, &format!("{resampling:?} beside an edge")) > 0);
    }
}
