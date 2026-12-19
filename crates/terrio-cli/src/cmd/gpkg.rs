// Written to match the behavior of:
//   GDAL v3.13.3:
//     doc/source/programs/gdal_driver_gpkg_validate.rst
//     doc/source/programs/gdal_driver_gpkg_repack.rst
// No code is translated from these sources.

//! GeoPackage commands (maintenance, validation, stored tables, INTERLIS import), shared with the
//! MCP surface.
#[derive(clap::Args)]
pub struct RepackArgs {
    /// Native GeoPackage or an in-memory /vsimem/ file to compact in place.
    input: String,
    /// Emit before/after physical storage sizes as JSON.
    #[arg(long)]
    json: bool,
}
pub fn repack(args: RepackArgs) -> terrio::Result<()> {
    let report = super::quiet(|| terrio::gpkg_maintenance::repack(&args.input))?;
    if args.json {
        println!("{}", serde_json::to_string_pretty(&report).map_err(|error| terrio::Error::InvalidData(error.to_string()))?);
    } else {
        println!("{} -> {} bytes ({} -> {} pages)", report.bytes_before, report.bytes_after, report.pages_before, report.pages_after);
    }
    Ok(())
}

/// Read-only GeoPackage validation, also exposed as an MCP tool.
#[derive(clap::Args)]
pub struct ValidateArgs {
    /// Closed/checkpointed native GeoPackage or /vsimem/ image. Retains the complete
    /// image in memory and makes multiple record passes.
    input: std::path::PathBuf,
    /// Add advisory attribute range, length, date and storage-class checks.
    #[arg(long)]
    full_check: bool,
    /// Treat warnings as validation failures.
    #[arg(long)]
    strict: bool,
    /// Unicode case functions for files created with ICU-enabled SQLite.
    #[arg(long)]
    unicode_case: bool,
    /// Print validity, completeness, version and structured diagnostics as JSON.
    #[arg(long)]
    json: bool,
}
pub fn validate(args: ValidateArgs) -> terrio::Result<()> {
    let options = terrio::GpkgValidationOptions { full_check: args.full_check, strict: args.strict, unicode_case: args.unicode_case };
    let report = super::quiet(|| terrio::validate_gpkg(&args.input, &options))?;
    if args.json {
        println!("{}", serde_json::to_string_pretty(&report).map_err(|e| terrio::Error::InvalidData(e.to_string()))?);
    } else {
        for error in &report.errors {
            println!("Error {}: {}", error.requirement, error.message);
        }
        for warning in &report.warnings {
            println!("Warning: {warning}");
        }
        for why in &report.unsupported_checks {
            println!("Incomplete check: {why}");
        }
        println!(
            "{}: {}",
            args.input.display(),
            if report.is_valid {
                "valid GeoPackage"
            } else if !report.is_complete && !report.errors.is_empty() {
                "invalid GeoPackage (validation incomplete)"
            } else if !report.is_complete {
                "validation incomplete"
            } else {
                "invalid GeoPackage"
            }
        );
    }
    super::set_exit_code(if !report.is_complete {
        2
    } else if report.is_valid {
        0
    } else {
        1
    });
    Ok(())
}

/// The stored tables of a GeoPackage or any SQLite database, and their rows with their storage
/// classes, also exposed as an MCP tool.
#[derive(clap::Args)]
pub struct TablesArgs {
    /// GeoPackage or SQLite database: a local, /vsimem/ or remote file (read by range requests).
    input: String,
    /// The table whose rows to print, in rowid order. Without it, the tables are listed.
    #[arg(long)]
    table: Option<String>,
    /// Print at most this many rows, then stop without an error.
    #[arg(long, value_name = "N")]
    limit: Option<u64>,
    /// The most rows a table may have: one past it is an error.
    #[arg(long, value_name = "N", default_value_t = terrio::gpkg_tables::StoredTableLimits::default().max_rows)]
    max_rows: u64,
    /// The most bytes one stored row may take, checked before its overflow pages are read.
    #[arg(long, value_name = "BYTES", default_value_t = terrio::gpkg_tables::StoredTableLimits::default().max_record_bytes)]
    max_record_bytes: usize,
    /// The most bytes a decoded row may allocate.
    #[arg(long, value_name = "BYTES", default_value_t = terrio::gpkg_tables::StoredTableLimits::default().max_row_bytes)]
    max_row_bytes: usize,
    /// The most stored bytes read for the rows of the table.
    #[arg(long, value_name = "BYTES", default_value_t = terrio::gpkg_tables::StoredTableLimits::default().max_total_bytes)]
    max_total_bytes: u64,
    /// The most bytes of schema records read when the database is opened.
    #[arg(long, value_name = "BYTES", default_value_t = terrio::gpkg_tables::StoredTableLimits::default().max_schema_bytes)]
    max_schema_bytes: usize,
    /// Print JSON: the tables, or the table's columns and rows. Integers are JSON integers, reals
    /// JSON numbers with a fraction or an exponent (an infinity is {"real": "inf"}), text strings
    /// and blobs {"blob": "<hex>"}.
    #[arg(long)]
    json: bool,
}

pub fn tables(args: TablesArgs) -> terrio::Result<()> {
    use std::io::Write;
    use terrio::gpkg_tables::{GpkgTables, StoredTableLimits};
    let limits = StoredTableLimits {
        max_schema_bytes: args.max_schema_bytes,
        max_record_bytes: args.max_record_bytes,
        max_row_bytes: args.max_row_bytes,
        max_rows: args.max_rows,
        max_total_bytes: args.max_total_bytes,
    };
    let db = super::quiet(|| GpkgTables::open(&args.input, limits))?;
    let json_error = |e: serde_json::Error| terrio::Error::InvalidData(e.to_string());
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    let Some(name) = &args.table else {
        if args.json {
            let tables: Vec<_> = db
                .tables()
                .iter()
                .map(|t| {
                    serde_json::json!({
                        "name": t.name,
                        "kind": t.kind.name(),
                        "columns": t.columns.iter().map(|c| serde_json::json!({"name": c.name, "type": c.declared_type})).collect::<Vec<_>>(),
                        "rowid_column": t.rowid_column.map(|c| &t.columns[c].name),
                        "sql": t.sql,
                    })
                })
                .collect();
            let listing = serde_json::json!({"encoding": db.encoding().name(), "tables": tables});
            writeln!(out, "{}", serde_json::to_string_pretty(&listing).map_err(json_error)?)?;
        } else {
            writeln!(out, "Encoding: {}", db.encoding().name())?;
            for t in db.tables() {
                let columns: Vec<String> = t
                    .columns
                    .iter()
                    .map(|c| {
                        if c.declared_type.is_empty() {
                            printable(&c.name)
                        } else {
                            format!("{} {}", printable(&c.name), printable(&c.declared_type))
                        }
                    })
                    .collect();
                writeln!(out, "{} ({}): {}", printable(&t.name), t.kind.name(), columns.join(", "))?;
            }
        }
        out.flush()?;
        return Ok(());
    };
    let rows = db.rows(name)?;
    let table = db.table(name).ok_or_else(|| terrio::Error::InvalidArgument(format!("no table '{name}'")))?;
    let columns: Vec<&str> = table.columns.iter().map(|c| c.name.as_str()).collect();
    if args.json {
        write!(
            out,
            "{{\"table\": {}, \"columns\": {}, \"rows\": [",
            serde_json::to_string(&table.name).map_err(json_error)?,
            serde_json::to_string(&columns).map_err(json_error)?
        )?;
    } else {
        writeln!(out, "rowid\t{}", columns.iter().map(|c| printable(c)).collect::<Vec<_>>().join("\t"))?;
    }
    for (i, row) in rows.take(args.limit.map_or(usize::MAX, |n| usize::try_from(n).unwrap_or(usize::MAX))).enumerate() {
        let row = match row {
            Ok(row) => row,
            // The JSON written so far is closed, naming the error, so that it parses.
            Err(error) if args.json => {
                writeln!(out, "\n], \"error\": {}}}", serde_json::to_string(&error.to_string()).map_err(json_error)?)?;
                out.flush()?;
                return Err(error);
            }
            Err(error) => return Err(error),
        };
        if args.json {
            let values: Vec<serde_json::Value> = row.values.iter().map(json_value).collect();
            let row = serde_json::json!({"rowid": row.rowid, "values": values});
            write!(out, "{}\n  {}", if i == 0 { "" } else { "," }, serde_json::to_string(&row).map_err(json_error)?)?;
        } else {
            let values: Vec<String> = row.values.iter().map(text_cell).collect();
            writeln!(out, "{}\t{}", row.rowid, values.join("\t"))?;
        }
    }
    if args.json {
        writeln!(out, "\n]}}")?;
    }
    out.flush()?;
    Ok(())
}

/// A stored value as `gpkg-tables` prints it in text: its SQL literal, with each unsafe character
/// ([`unsafe_char`]) of a text value written as `char(N)` concatenated to the rest (`'a'||char(10)||'b'`), so that
/// a row stays on one line and database content sends no terminal escapes.
fn text_cell(value: &terrio::gpkg_tables::StoredValue) -> String {
    let terrio::gpkg_tables::StoredValue::Text(text) = value else { return value.to_string() };
    if !text.chars().any(unsafe_char) {
        return value.to_string();
    }
    use std::fmt::Write;
    // One buffer: a text of many unsafe characters makes no allocation for each.
    let mut out = String::with_capacity(text.len() + 2);
    let mut quoted = false;
    for c in text.chars() {
        if unsafe_char(c) {
            if quoted {
                out.push('\'');
                quoted = false;
            }
            if !out.is_empty() {
                out.push_str("||");
            }
            let _ = write!(out, "char({})", u32::from(c));
        } else {
            if !quoted {
                if !out.is_empty() {
                    out.push_str("||");
                }
                out.push('\'');
                quoted = true;
            }
            if c == '\'' {
                out.push('\'');
            }
            out.push(c);
        }
    }
    if quoted {
        out.push('\'');
    }
    out
}

/// Whether a character would move the cursor, start a terminal escape or reorder the text around
/// it: a control character, a line or paragraph separator, or a bidirectional override or
/// isolate.
fn unsafe_char(c: char) -> bool {
    c.is_control() || matches!(c, '\u{2028}' | '\u{2029}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// A table, column or type name as text output prints it, each unsafe character as `\u{N}`.
fn printable(name: &str) -> String {
    name.chars().map(|c| if unsafe_char(c) { format!("\\u{{{:x}}}", u32::from(c)) } else { c.to_string() }).collect()
}

/// A stored value as `gpkg-tables --json` prints it.
fn json_value(value: &terrio::gpkg_tables::StoredValue) -> serde_json::Value {
    use terrio::gpkg_tables::StoredValue;
    match value {
        StoredValue::Null => serde_json::Value::Null,
        StoredValue::Integer(v) => (*v).into(),
        StoredValue::Real(v) if v.is_finite() => (*v).into(),
        StoredValue::Real(v) => serde_json::json!({"real": if *v > 0.0 { "inf" } else { "-inf" }}),
        StoredValue::Text(v) => v.as_str().into(),
        StoredValue::Blob(v) => serde_json::json!({"blob": v.iter().map(|b| format!("{b:02x}")).collect::<String>()}),
    }
}

/// Import an INTERLIS 2.3 transfer file as a GeoPackage with its relations.
#[derive(clap::Args)]
pub struct InterlisImportArgs {
    /// The XTF file.
    input: String,
    /// The GeoPackage to write; an existing file is replaced.
    output: String,
    /// The EPSG code of the geometries, which the file does not declare (not reprojected).
    #[arg(long)]
    epsg: Option<u32>,
    /// An INTERLIS model (`.ili` file) or a directory of them; repeat it for several. With the
    /// models the columns have the types of the model and the classes without objects get empty
    /// tables.
    #[arg(long = "models", value_name = "PATH")]
    models: Vec<String>,
    /// Write the layout of ili2gpkg from the models: its system tables and the empty tables of
    /// classes with text, numeric, boolean, date, time and enumeration attributes, from a file without
    /// objects; anything else is an error.
    #[arg(long)]
    ili2db: bool,
    /// Print what was written as JSON.
    #[arg(long)]
    json: bool,
}
/// Refuses `--models` in a restricted MCP tool call: a model path is read as given, outside the
/// driver allow-list.
fn check_mcp_models(models: &[String], restricted: bool) -> terrio::Result<()> {
    if restricted && !models.is_empty() {
        return Err(terrio::Error::InvalidArgument("--models is not accepted in MCP tool calls".into()));
    }
    Ok(())
}

pub fn interlis_import(args: InterlisImportArgs) -> terrio::Result<()> {
    check_mcp_models(&args.models, super::is_mcp_restricted())?;
    let import = if args.ili2db { terrio::import_interlis_ili2db } else { terrio::import_interlis_gpkg };
    let report = super::quiet(|| import(&args.input, &args.output, args.epsg, &args.models))?;
    if args.json {
        println!("{}", serde_json::to_string_pretty(&report).map_err(|e| terrio::Error::InvalidData(e.to_string()))?);
        return Ok(());
    }
    println!("{}: {} tables, {} relations", args.output, report.tables, report.relations);
    for (count, what) in [
        (report.split, "Reference fields or associations that point to several classes, one relation for each"),
        (report.dangling, "References that resolve to no object (missing TID, or not in the basket named)"),
        (report.unpaired, "Association objects that lack one or both references"),
        (report.nested, "References inside structures, not related"),
    ] {
        if count > 0 {
            println!("{what}: {count}");
        }
    }
    if !report.unrelated.is_empty() {
        println!("Not related, as the file does not say what they join: {}", report.unrelated.join(", "));
    }
    if !report.missing_models.is_empty() {
        println!(
            "Models not given, so their classes are imported untyped and what depends on them is text: {}",
            report.missing_models.iter().map(|m| format!("{m:?}")).collect::<Vec<_>>().join(", ")
        );
    }
    if !report.unknown_classes.is_empty() {
        println!("Classes no model given types, written as without the model: {}", report.unknown_classes.join(", "));
    }
    if !args.models.is_empty() {
        for (count, what) in [
            (report.empty_tables, "Empty tables for classes without objects"),
            (report.unknown_fields.len(), "Fields the model does not have, kept as the file has them"),
            (report.text_columns.len(), "Columns that are not of the type of the model because a value does not fit it"),
            (report.missing_mandatory, "Values of MANDATORY attributes the file does not have"),
        ] {
            if count > 0 {
                println!("{what}: {count}");
            }
        }
        for field in &report.unknown_fields {
            println!("  not in the model: {field}");
        }
        for c in &report.text_columns {
            println!("  {}", text_column(c));
        }
    }
    Ok(())
}

/// What a column is written with and what the model says.
fn text_column(c: &terrio::TextColumn) -> String {
    format!("{}, not {}: {}.{} (for example {:?})", c.written.name(), c.expected.name(), c.table, c.column, c.example)
}

#[cfg(test)]
mod text_column_tests {
    use super::text_column;

    #[test]
    fn a_column_is_called_what_it_is_written_with() {
        use terrio::ColumnType::{Integer, Structure, Text};
        let column =
            |expected, written| terrio::TextColumn { table: "T".into(), column: "c".into(), expected, written, example: "x".into() };
        assert_eq!(text_column(&column(Integer, Text)), "text, not integer: T.c (for example \"x\")");
        assert_eq!(text_column(&column(Text, Structure)), "structure, not text: T.c (for example \"x\")");
        assert_eq!(text_column(&column(Integer, Structure)), "structure, not integer: T.c (for example \"x\")");
    }
}

#[cfg(test)]
mod mcp_models_tests {
    use super::check_mcp_models;

    #[test]
    fn models_are_refused_only_in_a_restricted_mcp_call() {
        let models = vec!["m.ili".to_string()];
        assert!(check_mcp_models(&models, true).is_err());
        assert!(check_mcp_models(&models, false).is_ok());
        assert!(check_mcp_models(&[], true).is_ok());
    }
}

#[cfg(test)]
mod tests {
    use terrio::gpkg_tables::StoredValue;

    #[test]
    fn text_output_escapes_what_would_reach_the_terminal() {
        assert_eq!(super::text_cell(&StoredValue::Text("it's".into())), "'it''s'");
        assert_eq!(super::text_cell(&StoredValue::Text("\x1b[2Ja\nb\u{202e}".into())), "char(27)||'[2Ja'||char(10)||'b'||char(8238)");
        assert_eq!(super::text_cell(&StoredValue::Text("\0\0a'".into())), "char(0)||char(0)||'a'''");
        assert_eq!(super::text_cell(&StoredValue::Text("\0".repeat(100_000))).len(), 100_000 * 9 - 2);
        assert_eq!(super::printable("na\x1bme\u{2028}"), "na\\u{1b}me\\u{2028}");
    }
}
