//! An output that is a hard link of a source is refused by the commands that would write it
//! over the source, as the same path is; the commands that read the source whole first, or write
//! by a temporary file and rename it, keep taking it.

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

/// The commands over every kind of source and link, each with the name the source is given, the
/// name of the hard link and the arguments that write the link; `refused` is what the same path
/// gets.
#[test]
fn hard_link_outputs_are_refused_where_they_would_destroy_the_source() {
    // (command, source, link, arguments, refused)
    #[rustfmt::skip]
    let cases: &[(&str, &str, &str, &[&str], bool)] = &[
        ("mosaic -f VRT", "a.tif", "l.tif", &["mosaic", "-f", "VRT", "a.tif", "b.tif", "l.tif"], true),
        ("mosaic .vrt", "a.tif", "l.vrt", &["mosaic", "a.tif", "b.tif", "l.vrt"], true),
        ("enhance --config", "a.tif", "l.txt", &["enhance", "a.tif", "--equalize", "--config", "l.txt"], true),
        ("pixel-info raster", "a.tif", "l.csv", &["pixel-info", "a.tif", "1", "1", "-o", "l.csv"], true),
        ("pixel-info dataset", "p.geojson", "l.geojson", &["pixel-info", "a.tif", "--position-dataset", "p.geojson", "-o", "l.geojson"], true),
        ("export-schema", "p.geojson", "l.json", &["export-schema", "p.geojson", "-o", "l.json", "--overwrite"], true),
        // Kept: read whole first, or written by a temporary file and renamed.
        ("mosaic GeoTIFF", "a.tif", "l.tif", &["mosaic", "a.tif", "b.tif", "l.tif"], false),
        ("xyz", "a.tif", "l.xyz", &["xyz", "a.tif", "l.xyz"], false),
        ("neighbors", "a.tif", "l.tif", &["neighbors", "a.tif", "l.tif", "--kernel", "equal"], false),
        ("dem", "a.tif", "l.tif", &["dem", "slope", "a.tif", "l.tif"], false),
        ("enhance raster", "a.tif", "l.tif", &["enhance", "a.tif", "--equalize", "l.tif"], false),
        ("clean-collar", "a.tif", "l.tif", &["clean-collar", "a.tif", "l.tif"], false),
    ];
    let mut wrong = Vec::new();
    for (name, source, link, args, refused) in cases {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        raster(&d.join("a.tif"), 0.);
        raster(&d.join("b.tif"), 60.);
        std::fs::write(d.join("p.geojson"), r#"{"type":"FeatureCollection","features":[{"type":"Feature","properties":{"a":1},"geometry":{"type":"Point","coordinates":[1,2]}}]}"#).unwrap();
        // The link carries the extension the command takes its output format from.
        std::fs::hard_link(d.join(source), d.join(link)).unwrap();
        let before = std::fs::read(d.join(source)).unwrap();
        let (ok, stderr) = run(args, d);
        if *refused {
            if ok {
                wrong.push(format!("{name}: the hard link was taken"));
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
