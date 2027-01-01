//! `terrio stac validate`.

use terrio::stac_validate::{StacIssue, StacValidation, StacValidationOptions, shown_location, validate_stac};
use terrio::{Error, Result};

#[derive(clap::Args)]
pub struct Args {
    /// The STAC items, collections, catalogs or lists of them (such as API search results, NDJSON
    /// and STAC GeoParquet) to validate: paths, URLs or cloud objects. A local file name can have the
    /// wildcards * and ?, and @FILE reads the inputs from a text file, one per line.
    #[arg(required = true)]
    inputs: Vec<String>,
    /// Also check that the assets and links exist, reading one byte of each remote file.
    #[arg(long)]
    check_links: bool,
    /// Print the results as a JSON array: for each input its validity, type, errors, warnings and
    /// schemas.
    #[arg(long)]
    json: bool,
}

pub fn run(a: Args) -> Result<()> {
    let options = StacValidationOptions { check_links: a.check_links };
    let inputs = super::expand_file_lists(&a.inputs)?;
    let mut reports = Vec::new();
    let mut valid = 0;
    for input in &inputs {
        let shown = shown_location(input);
        // One input that cannot be read does not keep the others from being validated.
        let result = super::quiet(|| validate_stac(input, &options));
        valid += usize::from(result.as_ref().is_ok_and(|r| r.valid));
        if a.json {
            let mut report = match &result {
                Ok(report) => serde_json::to_value(report).map_err(|e| Error::InvalidData(e.to_string()))?,
                Err(e) => serde_json::json!({ "valid": false, "error": e.to_string() }),
            };
            report["input"] = shown.into();
            reports.push(report);
        } else {
            match &result {
                Ok(report) => print(&shown, report),
                Err(e) => println!("{shown} could not be validated: {e}"),
            }
        }
    }
    if a.json {
        println!("{}", serde_json::to_string_pretty(&reports).map_err(|e| Error::InvalidData(e.to_string()))?);
    } else if inputs.len() > 1 {
        println!("{valid} of {} valid", inputs.len());
    }
    super::set_exit_code(if valid == inputs.len() { 0 } else { 1 });
    Ok(())
}

fn print(input: &str, report: &StacValidation) {
    let several = report.count != 1;
    let what = if several { format!("{} of {}", report.kind, report.count) } else { report.kind.to_string() };
    let links = report.links_checked.map(|n| format!(", {n} links exist")).unwrap_or_default();
    println!("{input} is {} ({what}{links})", if report.valid { "valid STAC" } else { "NOT valid STAC" });
    let line = |label: &str, issue: &StacIssue| {
        let at = if issue.path.is_empty() { String::new() } else { format!("{}: ", issue.path) };
        let id = issue.id.as_ref().filter(|_| several).map(|id| format!(" [{id}]")).unwrap_or_default();
        let schema = issue.schema.as_ref().map(|s| format!(" ({s})")).unwrap_or_default();
        println!(" - {label}{at}{}{id}{schema}", issue.message);
    };
    report.errors.iter().for_each(|e| line("", e));
    report.warnings.iter().for_each(|w| line("warning: ", w));
}
