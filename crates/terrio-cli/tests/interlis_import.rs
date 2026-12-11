//! The `interlis-import` command: its summary, JSON report and failures.
use serde_json::Value;
use std::process::Command;

#[test]
fn interlis_import_reports_what_it_wrote_and_fails_without_an_output() {
    let directory = tempfile::tempdir().unwrap();
    let path = |name: &str| directory.path().join(name).to_str().unwrap().to_string();
    let (xtf, gpkg) = (path("a.xtf"), path("a.gpkg"));
    let text = r#"<TRANSFER xmlns="http://www.interlis.ch/INTERLIS2.3"><DATASECTION><M.T BID="b1"><M.T.A TID="a1"><r REF="gone"/></M.T.A></M.T></DATASECTION></TRANSFER>"#;
    std::fs::write(&xtf, text).unwrap();
    let run = |args: &[&str]| Command::new(env!("CARGO_BIN_EXE_terrio")).arg("interlis-import").args(args).output().unwrap();

    let output = run(&[&xtf, &gpkg]);
    assert!(output.status.success());
    let summary = String::from_utf8(output.stdout).unwrap();
    assert!(
        summary.contains("1 tables, 0 relations")
            && summary.contains("References that resolve to no object (missing TID, or not in the basket named): 1"),
        "{summary}"
    );

    let output = run(&[&xtf, &gpkg, "--json"]);
    assert!(output.status.success());
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!((&report["tables"], &report["dangling"], &report["unpaired"]), (&1.into(), &1.into(), &0.into()));

    let missing = path("none.gpkg");
    assert!(!run(&[&path("none.xtf"), &missing]).status.success());
    assert!(!std::path::Path::new(&missing).exists());
}
