//! A vector conversion that fails after it starts writing leaves the output file that was already
//! there as it was: a truncated FlatGeobuf is read midway, over an existing output.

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
fn a_damaged_source_leaves_the_existing_output() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let features: Vec<String> = (0..300)
        .map(|k| {
            let x = f64::from(k) / 10.0;
            format!(
                r#"{{"type":"Feature","properties":{{"name":"zone {k}","area":{k}.5}},"geometry":{{"type":"Polygon","coordinates":[[[{x},0],[{},0],[{},1],[{x},1],[{x},0]]]}}}}"#,
                x + 0.1,
                x + 0.1
            )
        })
        .collect();
    std::fs::write(dir.join("zones.geojson"), format!(r#"{{"type":"FeatureCollection","features":[{}]}}"#, features.join(","))).unwrap();
    let made = terrio(dir, &["convert", "zones.geojson", "good.fgb"]);
    assert!(made.status.success(), "{}", String::from_utf8_lossy(&made.stderr));
    let good = std::fs::read(dir.join("good.fgb")).unwrap();
    std::fs::write(dir.join("damaged.fgb"), &good[..good.len() * 6 / 10]).unwrap();
    for out in ["out.geojson", "out.geojsonl", "out.gpkg", "out.parquet", "out.csv", "out.shp", "out.fgb"] {
        let made = terrio(dir, &["convert", "good.fgb", out]);
        assert!(made.status.success(), "{out}: {}", String::from_utf8_lossy(&made.stderr));
        let (kept, before) = (std::fs::read(dir.join(out)).unwrap(), names(dir));
        for args in [&["convert", "damaged.fgb", out][..], &["convert", "damaged.fgb", out, "--overwrite"]] {
            let result = terrio(dir, args);
            assert!(!result.status.success(), "{args:?} read a damaged source");
            let stderr = String::from_utf8_lossy(&result.stderr);
            assert_eq!(std::fs::read(dir.join(out)).ok().as_ref(), Some(&kept), "{args:?}: the output was lost: {stderr}");
            assert_eq!(names(dir), before, "{args:?}");
        }
        // With no output there before, nothing is left.
        for name in before.iter().filter(|n| n.starts_with("out.")) {
            std::fs::remove_file(dir.join(name)).unwrap_or_else(|e| panic!("{out}: {name}: {e}"));
        }
        let before = names(dir);
        assert!(!terrio(dir, &["convert", "damaged.fgb", out]).status.success(), "{out}");
        assert_eq!(names(dir), before, "{out}");
    }
}
