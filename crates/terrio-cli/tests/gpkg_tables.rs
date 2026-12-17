//! `gpkg-tables`: the tables of a database, a table's rows with their storage classes, the limits,
//! and the read-only MCP tool.
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

const DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../terrio/tests/data/gpkg_tables");

fn run(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_terrio")).arg("gpkg-tables").args(args).output().unwrap()
}

#[test]
fn tables_and_rows_keep_their_storage_classes() {
    let storage = format!("{DIR}/storage.gpkg");
    let output = run(&[&storage, "--json"]);
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let listing: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(listing["encoding"], "UTF-8");
    let kinds: Vec<(&str, &str)> =
        listing["tables"].as_array().unwrap().iter().map(|t| (t["name"].as_str().unwrap(), t["kind"].as_str().unwrap())).collect();
    assert!(kinds.contains(&("wr", "without rowid")) && kinds.contains(&("rt", "virtual")) && kinds.contains(&("rt_node", "rowid")));
    assert!(!kinds.iter().any(|(name, _)| *name == "a_view"));

    let output = run(&[&storage, "--table", "mixed values", "--json"]);
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let text = String::from_utf8(output.stdout).unwrap();
    let rows: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(rows["columns"], json!(["id", "a", "r", "n", "t", "b"]));
    let rows = rows["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 13);
    assert_eq!(rows[0], json!({"rowid": -5, "values": [-5, null, 1.0, 12, "123", {"blob": ""}]}));
    assert_eq!(rows[4]["values"][2], json!({"real": "inf"}));
    assert_eq!(rows[9]["values"][1], json!(i64::MIN));
    // A real keeps its fraction in the JSON text, so that it reads back as a real.
    assert!(text.contains(r#"{"rowid":-5,"values":[-5,null,1.0,12,"123",{"blob":""}]}"#), "{text}");

    let output = run(&[&storage, "--table", "implicit", "--limit", "2"]);
    assert_eq!(String::from_utf8(output.stdout).unwrap(), "rowid\tx\n1\t'row 0000'\n2\t'row 0001'\n");
    // A control character in text is written as char(N): each row stays on one line.
    let output = run(&[&storage, "--table", "mixed values"]);
    let text = String::from_utf8(output.stdout).unwrap();
    assert_eq!(text.lines().count(), 14, "header and 13 rows");
    assert!(text.contains("6\t6\t140737488355328\t5e-324\t'0x10'\t'a'||char(0)||'b'\tNULL\n"));
    let output = run(&[&storage, "--table", "implicit", "--max-rows", "2"]);
    let json = run(&[&storage, "--table", "implicit", "--max-rows", "2", "--json"]);
    assert!(!json.status.success());
    let parsed: serde_json::Value = serde_json::from_slice(&json.stdout).expect("JSON closed after an error");
    assert_eq!(parsed["rows"].as_array().unwrap().len(), 2);
    assert!(parsed["error"].as_str().unwrap().contains("max_rows (2)"));
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("max_rows (2)"));
    let output = run(&[&storage, "--table", "wr"]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("WITHOUT ROWID"));
}

#[test]
fn the_mcp_tool_is_read_only() {
    let path = format!("{DIR}/tables.gpkg");
    let mut child = Command::new(env!("CARGO_BIN_EXE_terrio")).arg("mcp").stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    let mut input = child.stdin.take().unwrap();
    for message in [
        json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"gpkg-tables","arguments":{"args":[path,"--table","extension_metadata","--json"]}}}),
    ] {
        writeln!(input, "{message}").unwrap();
    }
    let replies = BufReader::new(child.stdout.take().unwrap())
        .lines()
        .take(2)
        .map(|line| serde_json::from_str::<Value>(&line.unwrap()).unwrap())
        .collect::<Vec<_>>();
    drop(input);
    assert!(child.wait().unwrap().success());
    let tools = replies.iter().find(|r| r["id"] == 1).unwrap()["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.iter().find(|t| t["name"] == "gpkg-tables").unwrap()["annotations"]["readOnlyHint"], true);
    let result = &replies.iter().find(|r| r["id"] == 2).unwrap()["result"];
    assert_eq!(result["isError"], false);
    let rows: Value = serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(rows["rows"], json!([{"rowid": 1, "values": [{"blob": "00ff"}]}]));
}
