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

#[test]
fn interlis_import_types_the_columns_with_models_and_names_what_does_not_fit() {
    let directory = tempfile::tempdir().unwrap();
    let path = |name: &str| directory.path().join(name).to_str().unwrap().to_string();
    let model = "INTERLIS 2.3;\nMODEL M (en) AT \"u\" VERSION \"1\" =\n TOPIC T = CLASS A = N : 0 .. 99; END A; CLASS E = X : TEXT; END E; END T;\nEND M.\n";
    let xtf = r#"<TRANSFER xmlns="http://www.interlis.ch/INTERLIS2.3"><HEADERSECTION VERSION="2.3"><MODELS><MODEL NAME="M" VERSION="1" URI="u"/></MODELS></HEADERSECTION><DATASECTION><M.T BID="b"><M.T.A TID="1"><N>7</N></M.T.A><M.T.A TID="2"><N>x</N></M.T.A></M.T></DATASECTION></TRANSFER>"#;
    std::fs::write(path("a.xtf"), xtf).unwrap();
    std::fs::write(path("m.ili"), model).unwrap();
    let run = |args: &[&str]| Command::new(env!("CARGO_BIN_EXE_terrio")).arg("interlis-import").args(args).output().unwrap();

    let output = run(&[&path("a.xtf"), &path("a.gpkg"), "--models", &path("m.ili"), "--json"]);
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["empty_tables"], 1);
    assert_eq!(report["text_columns"][0]["column"], "N");
    assert_eq!(report["text_columns"][0]["example"], "x");

    // A model that is not valid stops the import and leaves no output.
    std::fs::write(path("bad.ili"), "INTERLIS 2.3; MODEL").unwrap();
    let output = run(&[&path("a.xtf"), &path("b.gpkg"), "--models", &path("bad.ili")]);
    assert!(!output.status.success() && !std::path::Path::new(&path("b.gpkg")).exists());
    assert!(String::from_utf8_lossy(&output.stderr).contains("line 1"));
}

#[test]
fn interlis_import_writes_the_ili2gpkg_layout_and_refuses_an_epsg_code_it_does_not_hold() {
    let directory = tempfile::tempdir().unwrap();
    let path = |name: &str| directory.path().join(name).to_str().unwrap().to_string();
    let model = "INTERLIS 2.3;\nMODEL M (en) AT \"u\" VERSION \"1\" =\n TOPIC T =\n /** Las cajas */\n !!@ ili2db.dispName=\"Caja\"\n CLASS C = Nota : TEXT*20; Calc (TRANSIENT) : TEXT := Nota; UNIQUE Nota; END C; END T;\nEND M.\n";
    let xtf = r#"<TRANSFER xmlns="http://www.interlis.ch/INTERLIS2.3"><HEADERSECTION VERSION="2.3"><MODELS><MODEL NAME="M" VERSION="1" URI="u"/></MODELS></HEADERSECTION><DATASECTION><M.T BID="b"/></DATASECTION></TRANSFER>"#;
    std::fs::write(path("a.xtf"), xtf).unwrap();
    std::fs::write(path("m.ili"), model).unwrap();
    let run = |args: &[&str]| Command::new(env!("CARGO_BIN_EXE_terrio")).arg("interlis-import").args(args).output().unwrap();

    let output = run(&[&path("a.xtf"), &path("a.gpkg"), "--ili2db", "--models", &path("m.ili"), "--json"]);
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!((&report["tables"], &report["empty_tables"]), (&1.into(), &1.into()));

    // The system tables that describe the mapping.
    let table = |name: &str| {
        let csv = path(&format!("{name}.csv"));
        let args = ["convert", &path("a.gpkg"), &csv, "--layer", name];
        assert!(Command::new(env!("CARGO_BIN_EXE_terrio")).args(args).status().unwrap().success(), "{name}");
        std::fs::read_to_string(csv).unwrap().replace('\r', "")
    };
    assert_eq!(table("T_ILI2DB_CLASSNAME"), "IliName,SqlName\nM.T.C,t_c\n");
    assert!(table("T_ILI2DB_ATTRNAME").contains("M.T.C.Nota,nota,t_c,"));
    assert!(table("T_ILI2DB_TABLE_PROP").contains("t_c,ch.ehi.ili2db.dispName,Caja"));
    // The comment is in the text of the model and, as the description of the table, in `gpkg_contents`.
    let bytes = std::fs::read(path("a.gpkg")).unwrap();
    assert_eq!(bytes.windows(9).filter(|w| w == b"Las cajas").count(), 2);

    // A model file with two models has no single text to keep for each.
    std::fs::write(path("two.ili"), format!("{model}MODEL N (en) AT \"u\" VERSION \"1\" = END N.\n")).unwrap();
    let output = run(&[&path("a.xtf"), &path("c.gpkg"), "--ili2db", "--models", &path("two.ili")]);
    assert!(!output.status.success() && !std::path::Path::new(&path("c.gpkg")).exists());
    assert!(String::from_utf8_lossy(&output.stderr).contains("several models"));

    let output = run(&[&path("a.xtf"), &path("b.gpkg"), "--ili2db", "--epsg", "25832", "--models", &path("m.ili")]);
    assert!(!output.status.success() && !std::path::Path::new(&path("b.gpkg")).exists());
    assert!(String::from_utf8_lossy(&output.stderr).contains("EPSG/25832"));
}
