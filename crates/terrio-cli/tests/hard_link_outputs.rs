//! An output that is a hard link of a source is refused by the commands that would write it
//! over the source, as the same path is; the commands that take the same path too (they read the
//! source whole first), or write a temporary file and rename it, keep taking it.

#![cfg(unix)]

use std::path::Path;
use std::process::Command;

/// Runs `args` in `dir`: whether it succeeded, and its standard error.
fn run(args: &[&str], dir: &Path) -> (bool, String) {
    let r = Command::new(env!("CARGO_BIN_EXE_terrio")).args(args).current_dir(dir).output().unwrap();
    (r.status.success(), String::from_utf8_lossy(&r.stderr).into_owned())
}

/// A georeferenced 6x5 Byte raster of distinct values at `path`.
fn raster(path: &Path, origin: f64) {
    let cfg =
        terrio::RasterConfig { cols: 6, rows: 5, data_type: terrio::DataType::U8, cell_size: 10., x_min: origin, ..Default::default() };
    let values = (0..30).map(|v| (v * 7 % 256) as f64).collect();
    let mut r = terrio::RasterDataset::new(terrio::Raster::from_data(cfg, values).unwrap(), false);
    r.raster.crs.epsg = Some(32611);
    terrio::write_raster_dataset(&r, path.to_str().unwrap(), &Default::default()).unwrap();
}

/// A command, its source, the name of the link, the arguments, and the refusal (none for a command
/// that takes the link).
type Case<'a> = (&'a str, &'a str, &'a str, &'a [&'a str], Option<&'a str>);

/// A subdataset, whose file the commands find in its name.
const NETCDF: &str = r#"NETCDF:"n.nc":Band1"#;

/// The commands over every kind of source and link, each with the name the source is given, the
/// name of the hard link and the arguments that write the link.
#[test]
fn hard_link_outputs_are_refused_where_they_would_destroy_the_source() {
    let (vrt, output) = ("a virtual mosaic cannot overwrite one of its sources", "the output would overwrite the input");
    #[rustfmt::skip]
    let cases: &[Case] = &[
        ("mosaic -f VRT", "a.tif", "l.tif", &["mosaic", "-f", "VRT", "a.tif", "b.tif", "l.tif"], Some(vrt)),
        ("mosaic .vrt", "a.tif", "l.vrt", &["mosaic", "a.tif", "b.tif", "l.vrt"], Some(vrt)),
        ("mosaic of netCDF", "n.nc", "l.vrt", &["mosaic", NETCDF, "l.vrt"], Some(vrt)),
        ("color-relief of netCDF", "n.nc", "l.vrt", &["dem", "color-relief", NETCDF, "c.txt", "l.vrt"], Some("cannot replace the DEM")),
        ("pixel-info of netCDF", "n.nc", "l.csv", &["pixel-info", NETCDF, "1", "1", "-o", "l.csv"], Some(output)),
        ("pixel-info of HDF5", "n.nc", "l.csv", &["pixel-info", "HDF5:n.nc://Band1", "1", "1", "-o", "l.csv"], Some(output)),
        ("enhance of netCDF", "n.nc", "l.tif", &["enhance", NETCDF, "--equalize", "l.tif"], Some("the output must not be the input")),
        ("enhance --config", "a.tif", "l.txt", &["enhance", "a.tif", "--equalize", "--config", "l.txt"], Some("the config output must not be the input")),
        ("enhance raster", "a.tif", "l.tif", &["enhance", "a.tif", "--equalize", "l.tif"], Some("the output must not be the input")),
        ("pixel-info raster", "a.tif", "l.csv", &["pixel-info", "a.tif", "1", "1", "-o", "l.csv"], Some(output)),
        ("pixel-info selector-named link", "a.tif", r#"NETCDF:"other.nc":Band1"#, &["pixel-info", "a.tif", "1", "1", "-o", r#"NETCDF:"other.nc":Band1"#], Some(output)),
        ("pixel-info dataset", "p.geojson", "l.geojson", &["pixel-info", "a.tif", "--position-dataset", "p.geojson", "-o", "l.geojson"], Some(output)),
        ("export-schema", "p.geojson", "l.json", &["export-schema", "p.geojson", "-o", "l.json", "--overwrite"], Some(output)),
        // Kept: read whole first, or written by a temporary file and renamed.
        ("mosaic GeoTIFF", "a.tif", "l.tif", &["mosaic", "a.tif", "b.tif", "l.tif"], None),
        ("xyz", "a.tif", "l.xyz", &["xyz", "a.tif", "l.xyz"], None),
        ("neighbors", "a.tif", "l.tif", &["neighbors", "a.tif", "l.tif", "--kernel", "equal"], None),
        ("dem", "a.tif", "l.tif", &["dem", "slope", "a.tif", "l.tif"], None),
        ("clean-collar", "a.tif", "l.tif", &["clean-collar", "a.tif", "l.tif"], None),
    ];
    let mut wrong = Vec::new();
    for (name, source, link, args, refusal) in cases {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        raster(&d.join("a.tif"), 0.);
        raster(&d.join("b.tif"), 60.);
        assert!(run(&["translate", "a.tif", "n.nc"], d).0);
        std::fs::write(d.join("c.txt"), "0 0 0 0\n255 255 255 255\n").unwrap();
        std::fs::write(d.join("p.geojson"), r#"{"type":"FeatureCollection","features":[{"type":"Feature","properties":{"a":1},"geometry":{"type":"Point","coordinates":[1,2]}}]}"#).unwrap();
        // The link carries the extension the command takes its output format from.
        std::fs::hard_link(d.join(source), d.join(link)).unwrap();
        let before = std::fs::read(d.join(source)).unwrap();
        let (ok, stderr) = run(args, d);
        if let Some(refusal) = refusal {
            if ok || !stderr.contains(refusal) {
                wrong.push(format!("{name}: not refused as the same path is: {stderr}"));
            }
            if std::fs::read(d.join(source)).unwrap() != before {
                wrong.push(format!("{name}: the source was written over"));
            }
        } else if !ok {
            wrong.push(format!("{name}: {stderr}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn hdf4_subdataset_vrt_mosaic_refuses_to_overwrite_its_source() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../terrio/tests/data/hdf4/grids.hdf");
    let hdf = d.join("grids.hdf");
    let link = d.join("link.vrt");
    std::fs::copy(&fixture, &hdf).unwrap();
    std::fs::hard_link(&hdf, &link).unwrap();
    let before = std::fs::read(&hdf).unwrap();
    let subdataset = format!(r#"HDF4_EOS:EOS_GRID:"{}":"MOD Grid":yx"#, hdf.display());
    for args in [vec!["mosaic", "-f", "VRT", &subdataset, "grids.hdf"], vec!["mosaic", &subdataset, "link.vrt"]] {
        let (ok, stderr) = run(&args, d);
        assert!(!ok, "expected refusal for {args:?}");
        assert!(stderr.contains("a virtual mosaic cannot overwrite one of its sources"), "{stderr}");
        assert_eq!(std::fs::read(&hdf).unwrap(), before, "source was overwritten for {args:?}");
    }
}
