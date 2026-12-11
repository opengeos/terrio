// Written to match the behavior of:
//   GDAL v3.13.3:
//     doc/source/programs/gdal_driver_gpkg_validate.rst
//     doc/source/programs/gdal_driver_gpkg_repack.rst
// No code is translated from these sources.

//! GeoPackage commands (maintenance, validation, INTERLIS import), shared with the MCP surface.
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
    /// Print what was written as JSON.
    #[arg(long)]
    json: bool,
}
pub fn interlis_import(args: InterlisImportArgs) -> terrio::Result<()> {
    let report = super::quiet(|| terrio::import_interlis_gpkg(&args.input, &args.output, args.epsg))?;
    if args.json {
        println!("{}", serde_json::to_string_pretty(&report).map_err(|e| terrio::Error::InvalidData(e.to_string()))?);
        return Ok(());
    }
    println!("{}: {} tables, {} relations", args.output, report.tables, report.relations);
    if report.split > 0 {
        println!("{} reference fields or associations point to several classes: one relation for each", report.split);
    }
    if report.dangling > 0 {
        println!("{} references resolve to no object (missing TID, or not in the basket named)", report.dangling);
    }
    if report.unpaired > 0 {
        println!("{} association objects lack one of their two references", report.unpaired);
    }
    if report.nested > 0 {
        println!("{} references inside structures are not related", report.nested);
    }
    if !report.unrelated.is_empty() {
        println!("Not related, as the file does not say what they join: {}", report.unrelated.join(", "));
    }
    Ok(())
}
