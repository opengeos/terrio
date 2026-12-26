//! Commands that refuse an existing output see a Shapefile whatever name it is given, and by any of
//! the files that writing it replaces.
use std::process::Command;

#[test]
fn an_existing_shapefile_is_refused_by_any_of_its_files() {
    let dir = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| Command::new(env!("CARGO_BIN_EXE_terrio")).current_dir(&dir).args(args).output().unwrap();
    let ok = |args: &[&str]| {
        let out = run(args);
        assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
    };
    std::fs::write(dir.path().join("in.csv"), "n,WKT\n1,POINT (1 2)\n").unwrap();
    let commands: [&[&str]; 4] = [
        &["edit", "in.csv", "OUT", "--format", "Shapefile"],
        &["rename-layer", "in.csv", "OUT", "--format", "Shapefile", "--output-layer", "b"],
        &["pipeline", "read", "in.csv", "!", "write", "OUT", "--format", "Shapefile"],
        &["create", "OUT", "--format", "Shapefile", "--output-layer", "a", "--geometry-type", "Point", "--field", "n:INTEGER"],
    ];
    for command in commands {
        for name in ["out", "out.shp"] {
            let args: Vec<&str> = command.iter().map(|a| if *a == "OUT" { name } else { a }).collect();
            ok(&["convert", "in.csv", "out.shp"]);
            let table = std::fs::read(dir.path().join("out.dbf")).unwrap();
            for whole in [true, false] {
                if !whole {
                    std::fs::remove_file(dir.path().join("out.shp")).unwrap();
                }
                let out = run(&args);
                let error = String::from_utf8_lossy(&out.stderr).into_owned();
                assert!(!out.status.success() && error.contains("exists"), "{args:?}: {error}");
                assert_eq!(std::fs::read(dir.path().join("out.dbf")).unwrap(), table, "{args:?}");
            }
            let clear = || {
                for ext in ["shp", "shx", "dbf", "cpg", "prj"] {
                    let _ = std::fs::remove_file(dir.path().join("out").with_extension(ext));
                }
            };
            ok(&[&args[..], &["--overwrite"]].concat());
            assert!(dir.path().join("out.shp").exists(), "{args:?}");
            clear();
            ok(&args);
            assert!(dir.path().join("out.shp").exists(), "{args:?}");
            clear();
        }
    }
}

#[test]
fn only_what_is_written_is_looked_for() {
    let dir = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| Command::new(env!("CARGO_BIN_EXE_terrio")).current_dir(&dir).args(args).output().unwrap().status.success();
    std::fs::write(dir.path().join("in.csv"), "n,WKT\n1,POINT (1 2)\n").unwrap();
    // JSON is written to the one path given, whatever its extension.
    let commands: [&[&str]; 2] =
        [&["export-schema", "in.csv", "-o", "out.shp"], &["pipeline", "read", "in.csv", "!", "write", "out.shp", "--format", "GDALG"]];
    for command in commands {
        std::fs::write(dir.path().join("out.dbf"), "mine").unwrap();
        assert!(run(command), "{command:?}");
        assert!(!run(command), "{command:?}");
        assert_eq!(std::fs::read(dir.path().join("out.dbf")).unwrap(), b"mine");
        std::fs::remove_file(dir.path().join("out.shp")).unwrap();
    }
    // A file whose name reads as a member of an archive.
    std::fs::write(dir.path().join("a.zip!b.gpkg"), "mine").unwrap();
    assert!(!run(&["create", "a.zip!b.gpkg", "--output-layer", "a", "--geometry-type", "Point", "--fid", "id"]));
    assert_eq!(std::fs::read(dir.path().join("a.zip!b.gpkg")).unwrap(), b"mine");
}
