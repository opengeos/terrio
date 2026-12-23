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

/// `terrio` run with a cap on the size of any file it writes (`ulimit -f`, in blocks of 512 bytes or
/// 1 KiB by the shell), as a full disk: a write past it fails with "File too large".
#[cfg(unix)]
fn terrio_on_a_small_disk(dir: &Path, args: &[&str]) -> Output {
    Command::new("sh")
        .current_dir(dir)
        .args(["-c", "ulimit -f 100; trap '' XFSZ; exec \"$0\" \"$@\"", env!("CARGO_BIN_EXE_terrio")])
        .args(args)
        .output()
        .unwrap()
}

/// A GeoTIFF or COG written over an existing file, whole (`calc --projwin` gathers its output) or a
/// strip at a time (`calc`), is staged beside it: a write that fails (the disk full) leaves that
/// file, its `.aux.xml` and `.msk` as they were, and one that succeeds replaces them, through a
/// symlink too.
#[cfg(unix)]
#[test]
fn a_write_over_an_existing_file_that_fails_leaves_it() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let made = terrio(dir, &["create-raster", "old.tif", "--size", "40,40", "--burn", "7"]);
    assert!(made.status.success(), "{}", String::from_utf8_lossy(&made.stderr));
    // 1.4 MB of Float32, past the cap of the small disk; the old file is under it.
    let made = terrio(dir, &["create-raster", "src.tif", "--size", "600,600", "--ot", "Float32", "--burn", "3", "--compress", "NONE"]);
    assert!(made.status.success(), "{}", String::from_utf8_lossy(&made.stderr));
    let old = std::fs::read(dir.join("old.tif")).unwrap();
    let aux = "<PAMDataset><Metadata><MDI key=\"note\">kept</MDI></Metadata></PAMDataset>";
    let calc = |out: &str, format: &str, whole: bool| -> Vec<String> {
        let mut args =
            ["calc", "-A", "src.tif", "--calc", "A+1", "--type", "Float32", "--compress", "NONE", "--overwrite", "-f", format, out]
                .map(String::from)
                .to_vec();
        if whole {
            args.extend(["--projwin", "0", "0", "600", "-600"].map(String::from));
        }
        args
    };
    for (format, whole) in [("GTiff", false), ("GTiff", true), ("COG", false), ("COG", true)] {
        // What a write to a new file gives, to compare with.
        let fresh = terrio(dir, &calc("fresh.tif", format, whole).iter().map(String::as_str).collect::<Vec<_>>());
        assert!(fresh.status.success(), "{format}: {}", String::from_utf8_lossy(&fresh.stderr));
        let fresh_bytes = std::fs::read(dir.join("fresh.tif")).unwrap();
        for symlink in [false, true] {
            let prepare = || {
                for name in ["out.tif", "real.tif"] {
                    let _ = std::fs::remove_file(dir.join(name));
                }
                let real = if symlink { "real.tif" } else { "out.tif" };
                std::fs::write(dir.join(real), &old).unwrap();
                if symlink {
                    std::os::unix::fs::symlink("real.tif", dir.join("out.tif")).unwrap();
                }
                std::fs::write(dir.join("out.tif.aux.xml"), aux).unwrap();
                std::fs::write(dir.join("out.tif.msk"), b"stale").unwrap();
                real
            };
            let case = format!("{format}, whole {whole}, symlink {symlink}");
            let args = calc("out.tif", format, whole);
            let args: Vec<&str> = args.iter().map(String::as_str).collect();

            let real = prepare();
            let before = names(dir);
            let failed = terrio_on_a_small_disk(dir, &args);
            assert!(!failed.status.success(), "{case}: the write fitted the small disk");
            assert!(std::fs::read(dir.join(real)).unwrap() == old, "{case}: {}", String::from_utf8_lossy(&failed.stderr));
            assert_eq!(std::fs::read_to_string(dir.join("out.tif.aux.xml")).unwrap(), aux, "{case}");
            assert_eq!(std::fs::read(dir.join("out.tif.msk")).unwrap(), b"stale", "{case}");
            assert_eq!(names(dir), before, "{case}: a temporary file is left");

            let real = prepare();
            let done = terrio(dir, &args);
            assert!(done.status.success(), "{case}: {}", String::from_utf8_lossy(&done.stderr));
            assert!(std::fs::read(dir.join(real)).unwrap() == fresh_bytes, "{case}: not what a new file gets");
            assert_eq!(std::fs::symlink_metadata(dir.join("out.tif")).unwrap().file_type().is_symlink(), symlink, "{case}");
            assert!(!dir.join("out.tif.aux.xml").exists() && !dir.join("out.tif.msk").exists(), "{case}: stale sidecars kept");
            assert!(terrio::open_raster(dir.join("out.tif").to_str().unwrap()).is_ok(), "{case}");
        }
    }
}

/// `terrio calc` writing to `/dev/stdout` (or `/proc/self/fd/1` on Linux) redirected to a file
/// writes the GeoTIFF rather than discarding it through `quiet`'s stdout gag.
#[cfg(unix)]
#[test]
fn calc_writes_to_redirected_stdout() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let made = terrio(dir, &["create-raster", "src.tif", "--size", "16,16", "--burn", "4"]);
    assert!(made.status.success(), "{}", String::from_utf8_lossy(&made.stderr));
    let mut targets = vec!["/dev/stdout"];
    if Path::new("/proc/self/fd/1").exists() {
        targets.push("/proc/self/fd/1");
    }
    for (i, target) in targets.iter().enumerate() {
        let out_path = dir.join(format!("stdout_{i}.tif"));
        let file = std::fs::File::create(&out_path).unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_terrio"))
            .current_dir(dir)
            .args(["calc", "-A", "src.tif", "--calc", "A+1", "-f", "GTiff", target])
            .stdout(std::process::Stdio::from(file))
            .output()
            .unwrap();
        assert!(output.status.success(), "{target}: {}", String::from_utf8_lossy(&output.stderr));
        let ds = terrio::open_raster(out_path.to_str().unwrap()).unwrap();
        assert_eq!((ds.raster.cols, ds.raster.rows), (16, 16), "{target}");
        assert_eq!(ds.raster.get(0, 0, 0), 5.0, "{target}");
    }
}

/// The other commands write to a redirected standard output what they write to a file.
#[cfg(unix)]
#[test]
fn commands_write_to_standard_output() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let made = terrio(dir, &["create-raster", "src.tif", "--size", "16,16", "--burn", "4", "--bbox", "0,0,16,16", "--crs", "EPSG:32631"]);
    assert!(made.status.success(), "{}", String::from_utf8_lossy(&made.stderr));
    std::fs::write(dir.join("colors.txt"), "0 0 0 0\n10 200 100 50\n").unwrap();
    std::fs::write(
        dir.join("a.geojson"),
        r#"{"type":"FeatureCollection","features":[{"type":"Feature","properties":{},"geometry":{"type":"Point","coordinates":[1,2]}}]}"#,
    )
    .unwrap();
    let commands: [(&str, &[&str]); 10] = [
        ("GTiff", &["translate", "src.tif", "OUT"]),
        ("GTiff", &["warp", "src.tif", "OUT"]),
        ("GTiff", &["mosaic", "src.tif", "src.tif", "OUT"]),
        ("GTiff", &["dem", "hillshade", "src.tif", "OUT"]),
        ("GTiff", &["dem", "color-relief", "src.tif", "colors.txt", "OUT"]),
        ("GTiff", &["neighbors", "src.tif", "OUT", "--method", "mean", "--kernel", "equal"]),
        ("GTiff", &["enhance", "src.tif", "OUT", "--src-scale", "0", "10"]),
        ("GTiff", &["clean-collar", "src.tif", "OUT"]),
        ("GTiff", &["create-raster", "OUT", "--size", "4,4", "--overwrite"]),
        ("GeoJSON", &["edit", "a.geojson", "OUT", "--crs", "EPSG:4326", "--overwrite"]),
    ];
    for (format, command) in commands {
        let to = |output: &'static str| -> Vec<&str> {
            command.iter().map(|a| if *a == "OUT" { output } else { a }).chain(["-f", format]).collect()
        };
        let file = terrio(dir, &to("out"));
        assert!(file.status.success(), "{command:?}: {}", String::from_utf8_lossy(&file.stderr));
        let redirected = Command::new(env!("CARGO_BIN_EXE_terrio"))
            .current_dir(dir)
            .args(to("/dev/stdout"))
            .stdout(std::fs::File::create(dir.join("redirected")).unwrap())
            .output()
            .unwrap();
        assert!(redirected.status.success(), "{command:?}: {}", String::from_utf8_lossy(&redirected.stderr));
        let [file, redirected] = ["out", "redirected"].map(|f| std::fs::read(dir.join(f)).unwrap());
        assert!(!file.is_empty() && file == redirected, "{command:?}: {} bytes, not {}", redirected.len(), file.len());
        std::fs::remove_file(dir.join("out")).unwrap();
    }
}

/// Appended to a file that has content, a dataset would replace it.
#[cfg(unix)]
#[test]
fn standard_output_appended_to_a_file_keeps_its_content() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let made = terrio(dir, &["create-raster", "src.tif", "--size", "16,16", "--burn", "4"]);
    assert!(made.status.success(), "{}", String::from_utf8_lossy(&made.stderr));
    std::fs::write(dir.join("a.geojson"), r#"{"type":"FeatureCollection","features":[]}"#).unwrap();
    std::os::unix::fs::symlink("/dev/stdout", dir.join("alias")).unwrap();
    let commands: [&[&str]; 5] = [
        &["translate", "src.tif", "/dev/stdout", "-f", "GTiff"],
        &["translate", "src.tif", "alias", "-f", "PNG"],
        &["calc", "-A", "src.tif", "--calc", "A+1", "-f", "GTiff", "/dev/stdout"],
        &["calc", "-A", "src.tif", "--calc", "A+1", "-f", "GTiff", "--outfile=/dev/stdout"],
        &["convert", "a.geojson", "/dev/stdout", "-f", "GeoJSON"],
    ];
    for command in commands {
        std::fs::write(dir.join("log"), "kept").unwrap();
        let log = std::fs::OpenOptions::new().append(true).open(dir.join("log")).unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_terrio")).current_dir(dir).args(command).stdout(log).output().unwrap();
        assert!(!output.status.success(), "{command:?}");
        assert!(String::from_utf8_lossy(&output.stderr).contains("has content"), "{command:?}");
        assert_eq!(std::fs::read(dir.join("log")).unwrap(), b"kept", "{command:?}");
    }
}
