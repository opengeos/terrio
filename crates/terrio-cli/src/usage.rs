//! Versioned, metadata-only command catalog built from the same clap tree as MCP.

use clap::{Arg, ArgAction, Command, CommandFactory};
use serde_json::{Value, json};
use std::any::TypeId;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::path::PathBuf;

/// Whether a command writes output files or datasets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WritesOutput {
    Never,
    Optional,
    Always,
}

impl WritesOutput {
    /// Returns the catalog string representation for this classification.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Never => "never",
            Self::Optional => "optional",
            Self::Always => "always",
        }
    }
}

/// Leaf commands (relative to root `terrio`) that never write output files or datasets.
const NEVER_WRITES_OUTPUT: &[&[&str]] = &[
    &["check"],
    &["compare"],
    &["crs"],
    &["dataset-files"],
    &["formats"],
    &["gpkg-tables"],
    &["gpkg-validate"],
    &["hsextract"],
    &["hsinfo"],
    &["identify"],
    &["info"],
    &["list-crs"],
    &["mdinfo"],
    &["mdread"],
    &["validate-cog"],
    &["vsi", "list"],
    &["vsi", "sozip", "list"],
    &["vsi", "sozip", "validate"],
    &["lineref", "get-coord"],
    &["lineref", "get-pos"],
    &["stac", "validate"],
];

/// Leaf commands (relative to root `terrio`) that optionally write output files or datasets.
const OPTIONAL_WRITES_OUTPUT: &[&[&str]] = &[
    &["enhance"],
    &["export-schema"],
    &["pipeline"],
    &["pixel-info"],
    &["preview"],
    &["stac", "pointcloud"],
    &["stac", "raster"],
    &["xyz"],
];

/// Returns the exposed child subcommands of `command` in sorted order by name.
fn exposed_children(command: &Command) -> Vec<Command> {
    let mut children: Vec<_> = command.get_subcommands().filter(|c| exposed(c)).cloned().collect();
    children.sort_by(|a, b| a.get_name().cmp(b.get_name()));
    children
}

/// Classifies a leaf command at `path`.
fn leaf_writes_output(path: &[String]) -> WritesOutput {
    let leaf: Vec<&str> = path.get(1..).unwrap_or_default().iter().map(String::as_str).collect();
    if NEVER_WRITES_OUTPUT.contains(&leaf.as_slice()) {
        WritesOutput::Never
    } else if OPTIONAL_WRITES_OUTPUT.contains(&leaf.as_slice()) {
        WritesOutput::Optional
    } else {
        WritesOutput::Always
    }
}

/// Aggregates child `WritesOutput` classifications for a non-empty parent command.
fn aggregate_writes_output(children: impl IntoIterator<Item = WritesOutput>) -> WritesOutput {
    let mut all_never = true;
    let mut all_always = true;
    for writes in children {
        match writes {
            WritesOutput::Never => all_always = false,
            WritesOutput::Always => all_never = false,
            WritesOutput::Optional => {
                all_never = false;
                all_always = false;
            }
        }
    }
    if all_never {
        WritesOutput::Never
    } else if all_always {
        WritesOutput::Always
    } else {
        WritesOutput::Optional
    }
}

/// Classifies whether `command` at `path` writes output files or datasets.
fn writes_output(command: &Command, path: &[String]) -> WritesOutput {
    let children = exposed_children(command);
    if children.is_empty() {
        leaf_writes_output(path)
    } else {
        aggregate_writes_output(children.iter().map(|child| {
            let mut child_path = path.to_vec();
            child_path.push(child.get_name().to_string());
            writes_output(child, &child_path)
        }))
    }
}

/// Classifies whether a top-level `command` writes output files or datasets.
pub(crate) fn command_writes_output(command: &Command) -> WritesOutput {
    writes_output(command, &["terrio".into(), command.get_name().into()])
}

/// Builds the root clap command with parser tables ready for inspection.
fn root() -> Command {
    let mut command = crate::Cli::command();
    command.build();
    command
}

/// Returns whether `command` is part of the exposed public command tree.
fn exposed(command: &Command) -> bool {
    !matches!(command.get_name(), "mcp" | "ui" | "view" | "help")
}

/// The top-level commands served by both the JSON catalog and MCP tools/list.
pub(crate) fn commands() -> impl Iterator<Item = Command> {
    root().get_subcommands().filter(|c| exposed(c)).cloned().collect::<Vec<_>>().into_iter()
}

/// Returns a fresh clone of the built `preview` subcommand, including inherited global CLI options.
pub(crate) fn preview_command() -> Command {
    static PREVIEW: std::sync::OnceLock<Command> = std::sync::OnceLock::new();
    PREVIEW
        .get_or_init(|| {
            let build = || root().find_subcommand("preview").cloned().expect("preview subcommand").no_binary_name(true);
            std::thread::Builder::new().stack_size(crate::STACK_SIZE).spawn(build).ok().and_then(|t| t.join().ok()).unwrap_or_else(build)
        })
        .clone()
}

/// Detect the flag with clap itself, preserving option-value, variadic and `--` semantics.
/// Ignoring parse errors here permits missing required operands; normal execution still uses
/// the original strict parser when the flag was not parsed as a flag.
pub(crate) fn requested(args: &[OsString]) -> Option<Value> {
    if !args.iter().any(|a| a == OsStr::new("--json-usage")) {
        return None;
    }
    // Set the parser setting before build: otherwise clap has already propagated the
    // original settings to nested commands, and a missing nested operand loses matches.
    let mut root = crate::Cli::command();
    let matches = match root.clone().try_get_matches_from(args) {
        Ok(matches) => matches,
        Err(error)
            if matches!(error.kind(), clap::error::ErrorKind::MissingRequiredArgument | clap::error::ErrorKind::MissingSubcommand) =>
        {
            root.clone().ignore_errors(true).try_get_matches_from(args).ok()?
        }
        Err(_) => return None,
    };
    root.build();
    let mut requested = matches.get_flag("json_usage");
    let (mut command, mut matches) = (&root, &matches);
    let mut path = vec!["terrio".to_string()];
    while let Some((name, child_matches)) = matches.subcommand() {
        command = command.find_subcommand(name)?;
        if !exposed(command) {
            return None;
        }
        path.push(command.get_name().to_string());
        requested |= child_matches.get_flag("json_usage");
        matches = child_matches;
    }
    if !requested {
        return None;
    }
    Some(json!({
        "schema_version": "0.1.69",
        "unstable": true,
        "program": "terrio",
        "version": env!("CARGO_PKG_VERSION"),
        "command": describe(command, &path).0,
    }))
}

/// Recursively describes `command` and its subcommands as a JSON catalog object,
/// returning both the JSON node and its aggregated `WritesOutput` classification.
fn describe(command: &Command, path: &[String]) -> (Value, WritesOutput) {
    let mut children = Vec::new();
    let mut child_writes = Vec::new();
    for child in exposed_children(command) {
        let mut child_path = path.to_vec();
        child_path.push(child.get_name().to_string());
        let (child_json, writes) = describe(&child, &child_path);
        children.push(child_json);
        child_writes.push(writes);
    }
    let writes = if child_writes.is_empty() { leaf_writes_output(path) } else { aggregate_writes_output(child_writes) };
    let arg_conflicts = conflicts(command);
    // A subcommand gets the global options before its own arguments, and `--help` after: list them last.
    let mut arguments: Vec<&Arg> = command.get_arguments().collect();
    arguments.sort_by_key(|arg| (is_help_or_version(arg), arg.is_global_set()));
    let arguments: Vec<_> = arguments.into_iter().map(|arg| argument(arg, path, &arg_conflicts)).collect();
    let node = json!({
        "name": command.get_name(),
        "path": path,
        "description": command.get_long_about().or_else(|| command.get_about()).map(ToString::to_string).unwrap_or_default(),
        "aliases": command.get_all_aliases().collect::<Vec<_>>(),
        "writes_output": writes.as_str(),
        "arguments": arguments,
        "subcommands": children,
    });
    (node, writes)
}

/// Whether `arg` is a flag that clap answers, as `--help`.
fn is_help_or_version(arg: &Arg) -> bool {
    matches!(arg.get_action(), ArgAction::Help | ArgAction::HelpShort | ArgAction::HelpLong | ArgAction::Version)
}

/// Determines the schema type string for `arg` within the given command `path`.
fn value_type(arg: &Arg, path: &[String]) -> &'static str {
    let id = arg.get_value_parser().type_id();
    if id == TypeId::of::<bool>() || is_help_or_version(arg) {
        return "boolean";
    }
    if id == TypeId::of::<PathBuf>()
        || matches!(arg.get_value_hint(), clap::ValueHint::AnyPath | clap::ValueHint::FilePath | clap::ValueHint::DirPath)
    {
        return "path";
    }
    if id == TypeId::of::<String>() || id == TypeId::of::<OsString>() {
        // These String operands are dataset locations (local paths, URLs or VSI names).
        // CRS definitions, expressions, field names and NAME=PATH pairs remain strings.
        let location = matches!(
            arg.get_id().as_str(),
            "input"
                | "output"
                | "outfile"
                | "path"
                | "paths"
                | "source"
                | "destination"
                | "cutline"
                | "like"
                | "background"
                | "mask"
                | "reference"
                | "template"
                | "rasters"
                | "raster"
                | "datasource"
                | "density"
                | "index"
                | "overlay"
                | "color_file"
                | "color_map"
                | "config"
                | "weights"
                | "position_dataset"
                | "observer_points"
                | "tile_index"
                | "csv"
                | "base_file"
                | "pan"
                | "spectral"
        ) || (arg.get_id() == "inputs" && !path.get(1).is_some_and(|p| p == "calc"))
            || (path.get(1).is_some_and(|p| p == "layer-algebra") && arg.get_id() == "method")
            || (path.get(1).is_some_and(|p| p == "spatial-join") && arg.get_id() == "right")
            || (path.get(1).is_some_and(|p| p == "attach-palette") && arg.get_id() == "palette")
            || (path.get(1).is_some_and(|p| p == "lineref") && matches!(arg.get_id().as_str(), "lines" | "points" | "parts"));
        return if location { "path" } else { "string" };
    }
    macro_rules! any_type {
        ($($ty:ty),*) => { $(id == TypeId::of::<$ty>())||* };
    }
    if any_type!(u8, u16, u32, u64, u128, usize, i8, i16, i32, i64, i128, isize) {
        "integer"
    } else if any_type!(f32, f64) {
        "number"
    } else if any_type!(char, (String, String), [f64; 2], [f64; 4])
        || (arg.get_action().takes_values() && arg.get_value_parser().possible_values().is_some_and(|mut v| v.next().is_some()))
    {
        "string"
    } else {
        "unknown"
    }
}

/// Conflicts of each argument of `command`, keyed and listed by the catalog `name` (the clap id).
/// clap records a conflict on one argument only, and exclusive argument groups do not report
/// member-to-member conflicts through `get_arg_conflicts_with`. Both directions and exclusive
/// group pairs are recorded here. Only arguments of this command are listed.
fn conflicts(command: &Command) -> BTreeMap<String, BTreeSet<String>> {
    let own: Vec<&Arg> = command.get_arguments().collect();
    let ids: BTreeSet<&str> = own.iter().map(|arg| arg.get_id().as_str()).collect();
    let mut map: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for arg in &own {
        for other in command.get_arg_conflicts_with(arg) {
            if other.get_id() == arg.get_id() || !ids.contains(other.get_id().as_str()) {
                continue;
            }
            map.entry(arg.get_id().as_str().to_string()).or_default().insert(other.get_id().as_str().to_string());
            map.entry(other.get_id().as_str().to_string()).or_default().insert(arg.get_id().as_str().to_string());
        }
    }
    for group in command.get_groups() {
        if group.clone().is_multiple() {
            continue;
        }
        let members: Vec<&str> = group.get_args().filter(|id| ids.contains(id.as_str())).map(|id| id.as_str()).collect();
        for (i, &a) in members.iter().enumerate() {
            for &b in &members[i + 1..] {
                if a != b {
                    map.entry(a.to_string()).or_default().insert(b.to_string());
                    map.entry(b.to_string()).or_default().insert(a.to_string());
                }
            }
        }
    }
    map
}

/// Builds the catalog argument JSON representation for `arg`.
fn argument(arg: &Arg, path: &[String], conflicts: &BTreeMap<String, BTreeSet<String>>) -> Value {
    let range = arg.get_num_args().unwrap_or_else(|| if arg.get_action().takes_values() { 1.into() } else { 0.into() });
    let max = range.max_values();
    let choices: Vec<_> = if arg.get_action().takes_values() {
        arg.get_value_parser().possible_values().into_iter().flatten().map(|v| v.get_name().to_string()).collect()
    } else {
        Vec::new()
    };
    let action = match arg.get_action() {
        ArgAction::Set => "set",
        ArgAction::Append => "append",
        ArgAction::SetTrue => "set_true",
        ArgAction::SetFalse => "set_false",
        ArgAction::Count => "count",
        ArgAction::Help => "help",
        ArgAction::HelpShort => "help_short",
        ArgAction::HelpLong => "help_long",
        ArgAction::Version => "version",
        _ => "unknown",
    };
    // clap accepts Append and Count again; a second Set, SetTrue or SetFalse is an
    // ArgumentConflict unless args_override_self or overrides_with applies (terrio sets neither).
    let repeatable = matches!(arg.get_action(), ArgAction::Append | ArgAction::Count);
    json!({
        "name": arg.get_id().as_str(),
        "short": arg.get_short().map(|c| c.to_string()),
        "long": arg.get_long(),
        "short_aliases": arg.get_all_short_aliases().unwrap_or_default().into_iter().map(|c| c.to_string()).collect::<Vec<_>>(),
        "long_aliases": arg.get_all_aliases().unwrap_or_default(),
        "position": arg.get_index(),
        "description": arg.get_long_help().or_else(|| arg.get_help()).map(ToString::to_string).unwrap_or_default(),
        "type": value_type(arg, path),
        "default": arg.get_default_values().iter().map(|v| v.to_string_lossy().into_owned()).collect::<Vec<_>>(),
        "choices": choices,
        "required": arg.is_required_set(),
        "num_args": {"min": range.min_values(), "max": (max != usize::MAX).then_some(max)},
        "action": action,
        "repeatable": repeatable,
        "global": arg.is_global_set(),
        "hidden": arg.is_hide_set(),
        "value_names": arg.get_value_names().unwrap_or_default().iter().map(ToString::to_string).collect::<Vec<_>>(),
        "value_delimiter": arg.get_value_delimiter().map(|c| c.to_string()),
        "allow_hyphen_values": arg.is_allow_hyphen_values_set(),
        "conflicts_with": conflicts.get(arg.get_id().as_str()).map(|names| names.iter().cloned().collect::<Vec<_>>()).unwrap_or_default(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs `terrio` with `args` on a dedicated thread with the CLI's standard stack size.
    fn usage(args: &[&str]) -> Option<Value> {
        std::thread::scope(|scope| {
            std::thread::Builder::new()
                .stack_size(crate::STACK_SIZE)
                .spawn_scoped(scope, || requested(&args.iter().map(OsString::from).collect::<Vec<_>>()))
                .unwrap()
                .join()
                .unwrap()
        })
    }

    /// The catalog entry for the argument named `name` in a command's `arguments` array.
    fn catalog_argument<'a>(args: &'a [Value], name: &str) -> &'a Value {
        args.iter().find(|a| a["name"] == name).unwrap()
    }

    #[test]
    fn missing_required_arguments_do_not_prevent_catalogs() {
        for path in [
            vec![],
            vec!["warp"],
            vec!["mosaic"],
            vec!["vsi", "sync"],
            vec!["vsi", "sozip", "create"],
            vec!["filter", "smrf"],
            vec!["lineref", "create"],
        ] {
            let mut args = vec!["terrio"];
            args.extend(path.iter());
            args.push("--json-usage");
            let result = usage(&args).unwrap_or_else(|| panic!("{args:?}"));
            assert_eq!(result["command"]["path"], json!([vec!["terrio"], path].concat()));
        }
    }

    #[test]
    fn literal_values_are_not_metadata_requests() {
        for args in [
            vec!["terrio", "info", "--", "--json-usage"],
            vec!["terrio", "warp", "--srcnodata", "--json-usage"],
            vec!["terrio", "info", "--layer=--json-usage", "file.gpkg"],
        ] {
            assert!(usage(&args).is_none(), "{args:?}");
        }
    }

    #[test]
    fn unknown_selectors_are_not_silently_replaced_by_parent_catalogs() {
        for args in [
            vec!["terrio", "--json-usage", "not-a-command"],
            vec!["terrio", "--json-usage", "vsi", "not-a-command"],
            vec!["terrio", "warp", "--json-usage", "--unknown-option"],
        ] {
            assert!(usage(&args).is_none(), "{args:?}");
        }
    }

    #[test]
    fn catalog_uses_mcp_commands_and_every_leaf_has_arguments() {
        let result = usage(&["terrio", "--json-usage"]).unwrap();
        let top = result["command"]["subcommands"].as_array().unwrap();
        let mut expected: Vec<_> = std::thread::Builder::new()
            .stack_size(crate::STACK_SIZE)
            .spawn(|| commands().map(|c| c.get_name().to_string()).collect::<Vec<_>>())
            .unwrap()
            .join()
            .unwrap();
        expected.sort();
        assert_eq!(top.iter().map(|c| c["name"].as_str().unwrap()).collect::<Vec<_>>(), expected);
        fn check(command: &Value) {
            assert!(!matches!(command["name"].as_str().unwrap(), "help" | "mcp"));
            assert!(command["path"].is_array());
            assert!(command["description"].is_string());
            assert!(!command["arguments"].as_array().unwrap().is_empty());
            for child in command["subcommands"].as_array().unwrap() {
                check(child);
            }
        }
        for command in top {
            check(command);
        }
    }

    #[test]
    fn every_catalog_path_can_be_requested_without_operands() {
        let catalog = usage(&["terrio", "--json-usage"]).unwrap();
        fn paths(command: &Value, out: &mut Vec<Vec<String>>) {
            out.push(command["path"].as_array().unwrap().iter().map(|p| p.as_str().unwrap().to_string()).collect());
            for child in command["subcommands"].as_array().unwrap() {
                paths(child, out);
            }
        }
        let mut all = Vec::new();
        paths(&catalog["command"], &mut all);
        for mut path in all {
            let expected = path.clone();
            path.push("--json-usage".into());
            let argv: Vec<_> = path.iter().map(String::as_str).collect();
            assert_eq!(usage(&argv).unwrap_or_else(|| panic!("{argv:?}"))["command"]["path"], json!(expected));
        }
    }

    #[test]
    fn types_defaults_choices_and_arities_follow_clap() {
        let result = usage(&["terrio", "warp", "--json-usage"]).unwrap();
        let args = result["command"]["arguments"].as_array().unwrap();
        assert_eq!(catalog_argument(args, "paths")["type"], "path");
        assert_eq!(catalog_argument(args, "paths")["num_args"], json!({"min":2,"max":null}));
        assert_eq!(catalog_argument(args, "paths")["required"], true);
        assert_eq!(catalog_argument(args, "tr")["type"], "number");
        assert_eq!(catalog_argument(args, "tr")["num_args"], json!({"min":2,"max":2}));
        assert_eq!(catalog_argument(args, "ts")["type"], "integer");
        assert_eq!(catalog_argument(args, "tap")["type"], "boolean");
        assert_eq!(catalog_argument(args, "tap")["default"], json!(["false"]));
        assert_eq!(catalog_argument(args, "tap")["choices"], json!([]));
        assert_eq!(catalog_argument(args, "resampling")["default"], json!(["near"]));
        let result = usage(&["terrio", "validate-cog", "--json-usage"]).unwrap();
        let profile = result["command"]["arguments"].as_array().unwrap().iter().find(|a| a["name"] == "profile").unwrap();
        assert_eq!(profile["choices"], json!(["rio-cogeo", "gdal"]));
    }

    /// Verifies that repeatable status accurately tracks clap Append and Count actions.
    #[test]
    fn repeatable_follows_clap_occurrence_rules() {
        let result = usage(&["terrio", "warp", "--json-usage"]).unwrap();
        let args = result["command"]["arguments"].as_array().unwrap();
        // `--tr` takes two values in one occurrence (Set), so it is not repeatable.
        assert_eq!(catalog_argument(args, "tr")["action"], "set");
        assert_eq!(catalog_argument(args, "tr")["num_args"], json!({"min":2,"max":2}));
        assert_eq!(catalog_argument(args, "tr")["repeatable"], false);
        // `--wo KEY=VALUE` is a genuinely repeatable Append option.
        assert_eq!(catalog_argument(args, "warp_options")["action"], "append");
        assert_eq!(catalog_argument(args, "warp_options")["repeatable"], true);
        // Positional `paths` (Vec<String>) also uses Append action in clap, indicating
        // that multiple trailing positional operands are accepted into the collection.
        assert_eq!(catalog_argument(args, "paths")["action"], "append");
        assert_eq!(catalog_argument(args, "paths")["repeatable"], true);
        // A second Set or SetTrue occurrence is an ArgumentConflict in clap.
        assert_eq!(catalog_argument(args, "srcnodata")["action"], "set");
        assert_eq!(catalog_argument(args, "srcnodata")["repeatable"], false);
        assert_eq!(catalog_argument(args, "tap")["action"], "set_true");
        assert_eq!(catalog_argument(args, "tap")["repeatable"], false);

        // Verify that clap's parser rejects repeated Set/SetTrue options with an ArgumentConflict.
        let parse_err = parse(&["terrio", "warp", "a.tif", "b.tif", "--srcnodata", "0", "--srcnodata", "1"]).unwrap_err();
        assert_eq!(parse_err.kind(), clap::error::ErrorKind::ArgumentConflict);
        let appended = parse(&["terrio", "warp", "a.tif", "b.tif", "--wo", "A=1", "--wo", "B=2"]).unwrap();
        let values: Vec<_> = appended.subcommand_matches("warp").unwrap().get_many::<String>("warp_options").unwrap().cloned().collect();
        assert_eq!(values, ["A=1", "B=2"]);
    }

    /// Parses `args` with the root command on a thread with the CLI's standard stack size.
    fn parse(args: &'static [&'static str]) -> Result<clap::ArgMatches, clap::Error> {
        std::thread::Builder::new().stack_size(crate::STACK_SIZE).spawn(move || root().try_get_matches_from(args)).unwrap().join().unwrap()
    }

    /// A repeated single-occurrence multi-value option is rejected instead of concatenating
    /// its occurrences into one longer list that the command then misreads (#1314).
    #[test]
    fn repeated_multi_value_options_are_rejected() {
        let cases: [&'static [&'static str]; 7] = [
            &["terrio", "vector-clip", "a.gpkg", "b.gpkg", "--bbox", "0,0,1,1", "--bbox", "2,2,3,3"],
            &["terrio", "convert", "a.tif", "b.tif", "--srcwin", "0", "0", "2", "2", "--srcwin", "1", "1", "2", "2"],
            &["terrio", "translate", "a.tif", "b.tif", "--scale", "0", "100", "--scale", "0", "200"],
            &["terrio", "warp", "a.tif", "b.tif", "--tr", "1", "1", "--tr", "2", "2"],
            &["terrio", "warp", "a.tif", "b.tif", "--te", "0", "0", "1", "1", "--te", "0", "0", "2", "2"],
            &["terrio", "mosaic", "a.tif", "b.tif", "c.tif", "--tr", "1", "1", "--tr", "2", "2"],
            &["terrio", "rasterize", "a.gpkg", "b.tif", "--burn", "1", "--ts", "4", "4", "--ts", "8", "8"],
        ];
        for args in cases {
            let err = parse(args).unwrap_err();
            assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict, "{args:?}");
            assert!(err.to_string().contains("cannot be used multiple times"), "{args:?}: {err}");
        }
        let single = parse(&["terrio", "convert", "a.tif", "b.tif", "--srcwin", "0", "0", "2", "2"]).unwrap();
        let srcwin: Vec<_> = single.subcommand_matches("convert").unwrap().get_many::<usize>("srcwin").unwrap().copied().collect();
        assert_eq!(srcwin, [0, 0, 2, 2]);
    }

    /// Every option whose `num_args` allows more than one value per occurrence is a
    /// single-occurrence Set, so repeating it fails instead of appending (#1314). Options that
    /// take one value per occurrence (`--co`, `--band`) stay repeatable Append options.
    /// Delimiter-only lists (`value_delimiter` without `num_args`, such as `xyz --srcnodata`)
    /// are not checked here: most are open-ended lists where repeating the flag extends the
    /// list, but `vector-clip --bbox` is a fixed 4-tuple and is `Set` (see its own test case).
    #[test]
    fn multi_value_options_take_one_occurrence() {
        /// Collects the options of `command` and its subcommands that take several values per
        /// occurrence but are not `ArgAction::Set`.
        fn visit(command: &Command, path: &str, offenders: &mut Vec<String>) {
            for arg in command.get_arguments() {
                if arg.is_positional() || !arg.get_action().takes_values() {
                    continue;
                }
                let max = arg.get_num_args().map_or(1, |range| range.max_values());
                if max > 1 && !matches!(arg.get_action(), ArgAction::Set) {
                    offenders.push(format!("{path} {}", arg.get_id()));
                }
            }
            for sub in command.get_subcommands() {
                visit(sub, &format!("{path} {}", sub.get_name()), offenders);
            }
        }
        let offenders = std::thread::Builder::new()
            .stack_size(crate::STACK_SIZE)
            .spawn(|| {
                let mut offenders = Vec::new();
                visit(&root(), "terrio", &mut offenders);
                offenders
            })
            .unwrap()
            .join()
            .unwrap();
        assert!(offenders.is_empty(), "multi-value options without ArgAction::Set: {offenders:?}");
    }

    /// Verifies that both sides of declared argument conflicts and exclusive group members are listed.
    #[test]
    fn conflicts_with_lists_both_sides_of_a_declared_pair() {
        // `ts` declares `conflicts_with = "tr"` in clap; `like` declares `conflicts_with_all`
        // over tr, ts and te; `background` also conflicts with each grid/initialization override.
        // The catalog lists both sides of each declared pair.
        let result = usage(&["terrio", "rasterize", "--json-usage"]).unwrap();
        let args = result["command"]["arguments"].as_array().unwrap();
        assert_eq!(catalog_argument(args, "background")["type"], "path");
        assert_eq!(catalog_argument(args, "ts")["conflicts_with"], json!(["background", "like", "tr"]));
        assert_eq!(catalog_argument(args, "tr")["conflicts_with"], json!(["background", "like", "ts"]));
        assert_eq!(catalog_argument(args, "te")["conflicts_with"], json!(["background", "like"]));
        // `tap` requires `tr` (requires is deferred) and conflicts with `background`.
        assert_eq!(catalog_argument(args, "tap")["conflicts_with"], json!(["background"]));
        assert_eq!(
            catalog_argument(args, "background")["conflicts_with"],
            json!(["a_nodata", "a_srs", "init", "like", "ot", "tap", "te", "tr", "ts"])
        );

        // `vector-clip` groups `bbox`, `geometry` and `like` into an exclusive ArgGroup:
        // members mutually conflict pairwise even though no direct `conflicts_with` is declared on each Arg.
        let result = usage(&["terrio", "vector-clip", "--json-usage"]).unwrap();
        let args = result["command"]["arguments"].as_array().unwrap();
        assert_eq!(catalog_argument(args, "bbox")["conflicts_with"], json!(["geometry", "like"]));
        assert_eq!(catalog_argument(args, "geometry")["conflicts_with"], json!(["bbox", "like"]));
        assert_eq!(catalog_argument(args, "like")["conflicts_with"], json!(["bbox", "geometry"]));
    }

    /// Verifies that `conflicts_with` is symmetric and refers only to arguments defined on the command.
    #[test]
    fn conflicts_with_is_symmetric_and_names_existing_arguments() {
        /// Recursively verifies conflict symmetry for all arguments in `command` and its subcommands.
        fn check(command: &Value) {
            let args = command["arguments"].as_array().unwrap();
            let identifier = |a: &Value| a["name"].as_str().unwrap().to_string();
            for a in args {
                for other in a["conflicts_with"].as_array().unwrap() {
                    let other = other.as_str().unwrap();
                    let target = args
                        .iter()
                        .find(|b| identifier(b) == other)
                        .unwrap_or_else(|| panic!("{} conflicts with unknown {other}", command["path"]));
                    let back: Vec<_> = target["conflicts_with"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
                    assert!(back.contains(&identifier(a).as_str()), "{other} does not list {} back", identifier(a));
                }
            }
            for child in command["subcommands"].as_array().unwrap() {
                check(child);
            }
        }
        let result = usage(&["terrio", "--json-usage"]).unwrap();
        check(&result["command"]);
    }

    /// The catalog entry for the command at `path` relative to `command`.
    fn find_command<'a>(command: &'a Value, path: &[&str]) -> &'a Value {
        let mut current = command;
        for segment in path {
            current = current["subcommands"]
                .as_array()
                .unwrap()
                .iter()
                .find(|child| child["name"] == *segment)
                .unwrap_or_else(|| panic!("missing subcommand {segment} in {path:?}"));
        }
        current
    }

    #[test]
    fn no_argument_has_unknown_type() {
        fn collect_unknown(command: &Value, offenders: &mut Vec<String>) {
            for arg in command["arguments"].as_array().unwrap() {
                if arg["type"] == "unknown" {
                    offenders.push(format!("{} {}", command["path"], arg["name"]));
                }
            }
            for child in command["subcommands"].as_array().unwrap() {
                collect_unknown(child, offenders);
            }
        }

        let catalog = usage(&["terrio", "--json-usage"]).unwrap();
        let mut offenders = Vec::new();
        collect_unknown(&catalog["command"], &mut offenders);
        assert!(offenders.is_empty(), "arguments with type == \"unknown\": {offenders:?}");

        for (cmd_path, arg_name) in
            [(&["layer-algebra"][..], "operation"), (&["clean-coverage"][..], "merge_strategy"), (&["pipeline"][..], "input_kind")]
        {
            let cmd = find_command(&catalog["command"], cmd_path);
            let arg = catalog_argument(cmd["arguments"].as_array().unwrap(), arg_name);
            assert!(!arg["choices"].as_array().unwrap().is_empty(), "{cmd_path:?} {arg_name} has empty choices");
        }
    }

    #[test]
    fn writes_output_matches_leaf_classification_and_aggregates_parents() {
        let catalog = usage(&["terrio", "--json-usage"]).unwrap();
        let root_cmd = &catalog["command"];

        for (cmd_path, expected) in [
            (&["info"][..], "never"),
            (&["vsi", "list"][..], "never"),
            (&["lineref", "get-pos"][..], "never"),
            (&["enhance"][..], "optional"),
            (&["export-schema"][..], "optional"),
            (&["pixel-info"][..], "optional"),
            (&["warp"][..], "always"),
            (&["vsi", "copy"][..], "always"),
            (&[][..], "optional"),
            (&["vsi"][..], "optional"),
            (&["vsi", "sozip"][..], "optional"),
            (&["lineref"][..], "optional"),
            (&["stac", "raster"][..], "optional"),
            (&["stac", "validate"][..], "never"),
            (&["stac"][..], "optional"),
            (&["filter"][..], "always"),
            (&["vpc"][..], "always"),
        ] {
            let cmd = find_command(root_cmd, cmd_path);
            assert_eq!(cmd["writes_output"], expected, "unexpected writes_output for {cmd_path:?}");
        }

        for (table, expected) in [(NEVER_WRITES_OUTPUT, "never"), (OPTIONAL_WRITES_OUTPUT, "optional")] {
            for path in table {
                let cmd = find_command(root_cmd, path);
                assert!(cmd["subcommands"].as_array().unwrap().is_empty(), "{path:?} is not a leaf command");
                assert_eq!(cmd["writes_output"], expected, "unexpected writes_output for {path:?}");
            }
        }
    }
}
