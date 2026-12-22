//! Turns `benches/cases.txt` into the benchmark function of `benches/commands.rs`, `cli`: gungraun
//! names a case at compile time, by an attribute, so each line becomes one `#[bench::<name>(...)]`.

use std::fmt::Write;
use std::path::Path;

fn main() {
    println!("cargo::rerun-if-changed=benches/cases.txt");
    // Packaged crates may leave the benchmarks out: then there is nothing to build them from.
    let Ok(text) = std::fs::read_to_string("benches/cases.txt") else { return };
    let mut cases = String::from("#[library_benchmark]\n");
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
        let (name, command) = line.split_once(char::is_whitespace).unwrap_or_else(|| panic!("cases.txt: no command after '{line}'"));
        // An input made by a command (see commands.rs), not a case.
        if name == "input" {
            continue;
        }
        assert!(
            name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'),
            "cases.txt: '{name}' is not a case name (lowercase letters, digits and _)"
        );
        // Leading `KEY=VALUE` words are environment variables of the case's process.
        let mut words = command.split_whitespace().peekable();
        let mut config = String::new();
        while let Some((key, value)) = words.peek().and_then(|w| w.split_once('=')).filter(|(k, _)| is_env_name(k)) {
            write!(config, ".env({key:?}, {value:?})").unwrap();
            words.next();
        }
        let command = words.collect::<Vec<_>>().join(" ");
        assert!(!command.is_empty(), "cases.txt: no command after '{line}'");
        let config = if config.is_empty() { String::new() } else { format!(", config = LibraryBenchmarkConfig::default(){config}") };
        writeln!(cases, "#[bench::{name}(args = ({command:?}), setup = prepare{config})]").unwrap();
    }
    cases.push_str("fn cli(case: Case) -> tempfile::TempDir {\n    run(case)\n}\n");
    std::fs::write(Path::new(&std::env::var("OUT_DIR").unwrap()).join("cases.rs"), cases).unwrap();
}

/// An environment variable's name as terrio's options are named: `TERRIO_WARP_GRID`.
fn is_env_name(key: &str) -> bool {
    key.starts_with(|c: char| c.is_ascii_uppercase()) && key.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}
