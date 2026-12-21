//! A raster command that fails after it starts writing leaves the output file that was already
//! there, and its `.aux.xml`, as they were: a damaged source is read midway, over an existing output.

use std::path::Path;
use std::process::{Command, Output};

fn terrio(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_terrio")).current_dir(dir).args(args).output().unwrap()
}

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<_> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    names.sort();
    names
}

#[test]
fn a_damaged_source_leaves_the_existing_output_and_its_sidecar() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let zones = r#"{"type":"FeatureCollection","features":[{"type":"Feature","properties":{"v":1},"geometry":{"type":"Polygon","coordinates":[[[0,0],[20,0],[20,10],[0,10],[0,0]]]}}]}"#;
    std::fs::write(dir.join("zones.geojson"), zones).unwrap();
    let made = terrio(dir, &["rasterize", "zones.geojson", "good.tif", "-a", "v", "--tr", "0.1", "0.1", "--ot", "Int16"]);
    assert!(made.status.success(), "{}", String::from_utf8_lossy(&made.stderr));
    let good = std::fs::read(dir.join("good.tif")).unwrap();
    std::fs::write(dir.join("damaged.tif"), &good[..good.len() / 2]).unwrap();
    let aux = "<PAMDataset><Metadata><MDI key=\"note\">kept</MDI></Metadata></PAMDataset>";
    let commands: [&[&str]; 5] = [
        &["convert", "damaged.tif", "out.tif"],
        &["convert", "damaged.tif", "out.tif", "-f", "COG"],
        &["warp", "damaged.tif", "out.tif", "--t-srs", "EPSG:3857"],
        &["dem", "slope", "damaged.tif", "out.tif"],
        &["mosaic", "damaged.tif", "out.tif"],
    ];
    for args in commands {
        std::fs::write(dir.join("out.tif"), &good).unwrap();
        std::fs::write(dir.join("out.tif.aux.xml"), aux).unwrap();
        let before = names(dir);
        let result = terrio(dir, args);
        assert!(!result.status.success(), "{args:?} read a damaged source");
        assert_eq!(std::fs::read(dir.join("out.tif")).unwrap(), good, "{args:?}: {}", String::from_utf8_lossy(&result.stderr));
        assert_eq!(std::fs::read_to_string(dir.join("out.tif.aux.xml")).unwrap(), aux, "{args:?}");
        assert_eq!(names(dir), before, "{args:?}");
    }
    // With no output there before, nothing is left.
    for args in commands {
        let _ = std::fs::remove_file(dir.join("out.tif"));
        let _ = std::fs::remove_file(dir.join("out.tif.aux.xml"));
        let result = terrio(dir, args);
        assert!(!result.status.success(), "{args:?} read a damaged source");
        assert_eq!(names(dir), ["damaged.tif", "good.tif", "zones.geojson"], "{args:?}");
    }
}

/// A virtual mosaic written over one of its sources would replace its pixels with XML naming
/// itself: refused, the source left as it was.
#[test]
fn a_virtual_mosaic_over_one_of_its_sources_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let zones = r#"{"type":"FeatureCollection","features":[{"type":"Feature","properties":{"v":1},"geometry":{"type":"Polygon","coordinates":[[[0,0],[2,0],[2,1],[0,1],[0,0]]]}}]}"#;
    std::fs::write(dir.join("zones.geojson"), zones).unwrap();
    let made = terrio(dir, &["rasterize", "zones.geojson", "a.tif", "-a", "v", "--tr", "0.1", "0.1"]);
    assert!(made.status.success(), "{}", String::from_utf8_lossy(&made.stderr));
    let made = terrio(dir, &["mosaic", "a.tif", "m.vrt"]);
    assert!(made.status.success(), "{}", String::from_utf8_lossy(&made.stderr));
    let commands: [&[&str]; 3] =
        [&["mosaic", "a.tif", "a.tif", "-f", "VRT"], &["mosaic", "m.vrt", "m.vrt"], &["mosaic", "a.tif", "./a.tif", "-f", "vrt"]];
    for args in commands {
        let source = if args[1] == "m.vrt" { "m.vrt" } else { "a.tif" };
        let before = std::fs::read(dir.join(source)).unwrap();
        let result = terrio(dir, args);
        assert!(!result.status.success(), "{args:?} wrote over its source");
        assert!(String::from_utf8_lossy(&result.stderr).contains("source"), "{args:?}: {}", String::from_utf8_lossy(&result.stderr));
        assert_eq!(std::fs::read(dir.join(source)).unwrap(), before, "{args:?}");
    }
}
