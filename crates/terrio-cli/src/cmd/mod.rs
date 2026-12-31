// Written to match the behavior of:
//   GDAL v3.13.3:
//     doc/source/programs/index.rst
// No code is translated from these sources.

//! The subcommands.

pub mod calc;
pub mod catalog;
pub mod clean_collar;
pub mod compare;
pub mod convert;
pub mod create;
pub mod crs;
pub mod dataset_files;
pub mod dem;
pub mod edit;
pub mod enhance;
pub mod fill_nodata;
pub mod filter;
pub mod formats;
pub mod grid;
pub mod hyperspectral;
pub mod info;
pub mod inspection;
pub mod lineref;
pub mod mosaic;
pub mod multidim;
pub mod neighbors;
pub mod overviews;
pub mod parquet_metadata;

pub mod palette;
pub mod pansharpen;
pub mod pixel;
pub mod pixel_info;
pub mod points;
pub mod polygonize;
pub mod preview;
pub mod processing;
pub mod proximity;
pub mod raster_clip;
pub mod raster_retile;
pub mod raster_tile;
pub mod rasterize;
pub mod rasterout;
pub mod sieve;
pub mod spatial_join;
pub mod stac;
pub mod stac_validate;
pub mod tile_index;
pub mod translate;
pub mod update;
pub mod validate_cog;
pub mod vector_clip;
pub mod vector_dataset;
pub mod vector_geom;
pub mod vector_grid;
pub mod vector_opts;
pub mod viewshed;
pub mod vpc;
pub mod vsi;
pub mod warp;
pub mod xyz;

thread_local! {
    /// The exit status of a command that succeeded, when it is not 0 (`terrio compare`'s
    /// difference count, `terrio pixel-info`'s locations off the raster).
    static EXIT_CODE: std::cell::Cell<i32> = const { std::cell::Cell::new(0) };
}

/// Arity of a global CLI flag (excluding `--flag=value` inline forms, which consume 0 extra
/// tokens). Kept in one place so subcommand argument rewriters stay in sync with `Cli`.
pub(crate) fn global_flag_arity(s: &str) -> Option<usize> {
    match s {
        "--json-usage" => Some(0),
        "--threads" => Some(1),
        _ if s.starts_with("--threads=") => Some(0),
        _ => None,
    }
}

/// Returns `(index, word)` pairs for UTF-8 arguments after the program name, skipping global CLI
/// options (such as `--json-usage` and `--threads`).
pub(crate) fn command_words(args: &[std::ffi::OsString]) -> Vec<(usize, &str)> {
    let mut words = Vec::new();
    let mut i = 1;
    while i < args.len() {
        if let Some(s) = args[i].to_str() {
            if let Some(arity) = global_flag_arity(s) {
                i += 1 + arity;
                continue;
            }
            words.push((i, s));
        }
        i += 1;
    }
    words
}

/// Parses an optional CRS argument.
pub fn srs(s: &Option<String>) -> terrio::Result<Option<terrio::crs::SpatialRef>> {
    s.as_deref().map(terrio::crs::SpatialRef::parse).transpose()
}

/// Sets the exit status of the command running on this thread, should it succeed.
pub fn set_exit_code(code: i32) {
    EXIT_CODE.with(|c| c.set(code));
}

/// Takes the exit status set by [`set_exit_code`], resetting it to 0.
pub fn take_exit_code() -> i32 {
    EXIT_CODE.with(|c| c.replace(0))
}

/// Runs `f` with standard output discarded, so that drivers' diagnostic prints do not mix with the
/// command's output. WASI (the browser build) has no descriptors to redirect, so there `f` prints.
pub fn quiet<T>(f: impl FnOnce() -> T) -> T {
    #[cfg(not(target_os = "wasi"))]
    let _gag = gag::Gag::stdout().ok();
    f()
}

/// [`quiet`] for an `f` that writes the dataset `output`, which may be standard output itself: then
/// nothing is discarded.
pub fn quiet_write<T>(output: &str, f: impl FnOnce() -> T) -> T {
    if writes_stdout(output) { f() } else { quiet(f) }
}

/// Refuses an argument naming standard output (see [`writes_stdout`]) when that is a file with
/// content (`>> file`): the writers start an output from its beginning, so the content would be lost.
pub fn check_stdout_is_new(args: &[std::ffi::OsString]) -> terrio::Result<()> {
    let has_content = |path: &&str| std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() > 0);
    // As an argument, or as the value of an option (`--outfile=/dev/stdout`).
    let values = |a| std::iter::once(a).chain(str::split_once(a, '=').map(|(_, value)| value));
    match args.iter().filter_map(|a| a.to_str()).flat_map(values).find(|a| writes_stdout(a) && has_content(a)) {
        Some(path) => Err(terrio::Error::InvalidArgument(format!(
            "'{path}' is a file that has content, which would be replaced: redirect to a new file, or append with `| cat >>`"
        ))),
        None => Ok(()),
    }
}

/// Whether `path` names standard output (fd 1, such as `/dev/stdout`, `/dev/fd/1`,
/// `/proc/self/fd/1`, or a symlink to them), so `super::quiet` must not redirect fd 1 to
/// `/dev/null` during the write.
fn writes_stdout(path: &str) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if matches!(path, "/dev/stdout" | "/dev/fd/1" | "/proc/self/fd/1" | "/proc/thread-self/fd/1") {
            return true;
        }
        let Ok(out) = std::fs::metadata(path) else { return false };
        ["/dev/stdout", "/dev/fd/1", "/proc/self/fd/1"]
            .iter()
            .any(|p| std::fs::metadata(p).is_ok_and(|s| (s.dev(), s.ino()) == (out.dev(), out.ino())))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        false
    }
}

/// The largest file list [`expand_file_lists`] reads: about a million paths.
pub const MAX_FILE_LIST: u64 = 64 << 20;

/// The largest auxiliary text file (color maps, LUT configs, OGR schemas) read by CLI flags.
pub const MAX_AUX_FILE: u64 = 16 << 20;

/// The largest single KMZ resource file bundled via `--kmz-resource`.
pub const MAX_KMZ_RESOURCE: u64 = 64 << 20;

/// Whether this command is running as a restricted MCP tool call (`TERRIO_MCP_TOOL` set without
/// `TERRIO_UI_TOOL`), where indirect file-list flags (`@FILE`, `--inputs`, `--mapping @file`) are
/// refused so errors cannot disclose arbitrary local file contents.
pub fn is_mcp_restricted() -> bool {
    std::env::var_os("TERRIO_MCP_TOOL").is_some() && std::env::var_os("TERRIO_UI_TOOL").is_none()
}

/// Refuses an open option that reads a further file or URL (GML's `XSD`) in a restricted MCP
/// tool call: a host forwarding a model's options would otherwise let it read any schema file or
/// fetch any URL, outside the driver allow-list. The browser UI's runs accept it.
///
/// Args:
///     key: The open option's name, as given to `--oo`.
///
/// Returns:
///     An `InvalidArgument` error for such an option in a restricted MCP call, else `Ok(())`.
pub fn check_mcp_open_option(key: &str) -> terrio::Result<()> {
    check_mcp_open_option_if(key, is_mcp_restricted())
}

fn check_mcp_open_option_if(key: &str, restricted: bool) -> terrio::Result<()> {
    if restricted && key.trim().eq_ignore_ascii_case("XSD") {
        return Err(terrio::Error::InvalidArgument(format!("the open option {key} is not accepted in MCP tool calls")));
    }
    Ok(())
}

/// Strips parse diagnostics when running under a restricted MCP tool call so arbitrary local
/// file contents (color names, percentages, XML/QML text, or other echoed tokens) cannot be
/// disclosed through error messages.
pub fn redact_color_parse_error(err: terrio::Error) -> terrio::Error {
    redact_color_parse_error_if(err, is_mcp_restricted())
}

fn redact_color_parse_error_if(err: terrio::Error, restricted: bool) -> terrio::Error {
    if !restricted {
        return err;
    }
    match err {
        terrio::Error::Io(_) | terrio::Error::ResourceLimit(_) | terrio::Error::DecodedLimitExceeded { .. } | terrio::Error::Cancelled => {
            err
        }
        terrio::Error::InvalidArgument(msg) if msg.starts_with("unknown color: ") => {
            terrio::Error::InvalidArgument("unknown color in color file".into())
        }
        terrio::Error::InvalidArgument(msg) if msg.starts_with("wrong value for a percentage: ") => {
            terrio::Error::InvalidArgument("wrong value for a percentage in color file".into())
        }
        terrio::Error::InvalidData(_) => terrio::Error::InvalidData("invalid color file".into()),
        _ => terrio::Error::InvalidArgument("invalid color file".into()),
    }
}

/// Reads a regular file up to `max_bytes` bytes without blocking on FIFOs or pipes (`O_NONBLOCK`
/// on Unix), verifying regular-file metadata both before and after opening.
pub fn read_regular_file_bytes(path: impl AsRef<std::path::Path>, max_bytes: u64, what: &str) -> terrio::Result<Vec<u8>> {
    use std::io::Read;
    let path = path.as_ref();
    let shown = path.display();
    let too_large = || {
        let mib = max_bytes >> 20;
        let limit = if mib > 0 && (mib << 20) == max_bytes { format!("{mib} MiB") } else { format!("{max_bytes} bytes") };
        terrio::Error::InvalidArgument(format!("cannot read {what} {shown}: larger than {limit}"))
    };
    let meta = std::fs::metadata(path).map_err(|e| terrio::Error::InvalidArgument(format!("cannot read {what} {shown}: {e}")))?;
    if !meta.is_file() {
        return Err(terrio::Error::InvalidArgument(format!("cannot read {what} {shown}: not a regular file")));
    }
    if meta.len() > max_bytes {
        return Err(too_large());
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // A path swapped for a FIFO after the metadata check must not block the open.
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(path).map_err(|e| terrio::Error::InvalidArgument(format!("cannot read {what} {shown}: {e}")))?;
    let opened_meta = file.metadata().map_err(|e| terrio::Error::InvalidArgument(format!("cannot read {what} {shown}: {e}")))?;
    if !opened_meta.is_file() {
        return Err(terrio::Error::InvalidArgument(format!("cannot read {what} {shown}: not a regular file")));
    }
    if opened_meta.len() > max_bytes {
        return Err(too_large());
    }
    // The size is checked again on the bytes read: the file may have grown since `metadata`,
    // and a pseudo-file reports a size of 0 while it yields data without end.
    let mut bytes = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|e| terrio::Error::InvalidArgument(format!("cannot read {what} {shown}: {e}")))?;
    if bytes.len() as u64 > max_bytes {
        return Err(too_large());
    }
    Ok(bytes)
}

/// Reads a regular UTF-8 text file up to `max_bytes` bytes without blocking on FIFOs or pipes.
pub fn read_regular_file_string(path: impl AsRef<std::path::Path>, max_bytes: u64, what: &str) -> terrio::Result<String> {
    let path = path.as_ref();
    let bytes = read_regular_file_bytes(path, max_bytes, what)?;
    String::from_utf8(bytes)
        .map_err(|_| terrio::Error::InvalidArgument(format!("cannot read {what} {}: not UTF-8 text (save it as UTF-8)", path.display())))
}

/// The inputs with each `@FILE` replaced by the paths listed in `FILE`, one per line, as GDAL's
/// commands read `--input @filelist.txt`. Lines are trimmed and blank lines skipped; listed paths
/// are taken as written (relative ones from the working directory), not expanded again. A list
/// must be a regular file of at most [`MAX_FILE_LIST`] bytes, so that `@/dev/zero` or a huge file
/// is refused instead of read without end.
///
/// MCP tool calls (`TERRIO_MCP_TOOL` set) refuse lists before touching the file: errors name the
/// inputs that fail to open, so a client could otherwise read any text file back line by line.
/// They pass their inputs as an array instead. The browser UI's runs (`TERRIO_UI_TOOL` also set)
/// read lists: its user is the local user, holding the session token.
///
/// An input given directly whose file name holds `*` or `?` is replaced by the files of its
/// folder that match, in name order (see [`expand_wildcards`]), for the terrio UI, MCP clients and
/// Windows shells, which do not expand wildcards themselves. MCP callers may enumerate matching
/// file names this way, as through the other local filesystem tools; file contents are not read
/// as argument lists.
pub fn expand_file_lists(inputs: &[String]) -> terrio::Result<Vec<String>> {
    let mut out = Vec::with_capacity(inputs.len());
    for input in inputs {
        let Some(list) = input.strip_prefix('@') else {
            match expand_wildcards(input)? {
                Some(matches) => out.extend(matches),
                None => out.push(input.clone()),
            }
            continue;
        };
        let text = read_list_text(list, "@FILE lists")?;
        let before = out.len();
        out.extend(text.lines().map(str::trim).filter(|l| !l.is_empty()).map(String::from));
        if out.len() == before {
            return Err(terrio::Error::InvalidArgument(format!("the file list {list} names no inputs")));
        }
    }
    Ok(out)
}

/// The text of a list file named on the command line (`@FILE`, `--inputs FILE`): a regular UTF-8
/// file of at most [`MAX_FILE_LIST`] bytes, without a byte-order mark. MCP tool calls refuse
/// `what` before touching the file, since errors would echo its lines; the browser UI's runs
/// (`TERRIO_UI_TOOL` set) read them.
pub fn read_list_text(list: &str, what: &str) -> terrio::Result<String> {
    if is_mcp_restricted() {
        let hint = if what.starts_with("--inputs") {
            "pass each raster as a --raster argument"
        } else {
            "pass each input as an argument (name a file beginning with @ as ./@name)"
        };
        return Err(terrio::Error::InvalidArgument(format!("{what} are not read in MCP tool calls: {hint}")));
    }
    let text = read_regular_file_string(list, MAX_FILE_LIST, "the file list")?;
    Ok(text.strip_prefix('\u{feff}').map(String::from).unwrap_or(text))
}

/// The local files matching `input` when its file name (the part after the last separator) holds
/// the wildcards `*` (any run of characters) or `?` (one character); `None` for any other input.
///
/// Only regular files match (symbolic links are followed), not folders: a folder dataset such as a
/// Zarr store is named directly. As in a POSIX shell, names beginning with `.` match only a pattern
/// that does too, and the matches are sorted by name. A matching name that is not valid Unicode is
/// an error rather than left out, as is a failure while listing the folder, so that a pattern never
/// stands for part of its matches. Wildcards in folder names are not expanded. Matching ignores case on
/// Windows, as its file systems do. An input that exists as written, URLs (`://`) and `/vsi` paths
/// are taken literally, so that `?` in a query string or a file name is left alone. A pattern that
/// matches nothing is an error, rather than being passed on to fail to open.
pub fn expand_wildcards(input: &str) -> terrio::Result<Option<Vec<String>>> {
    let separator = if cfg!(windows) { &['/', '\\'][..] } else { &['/'][..] };
    let split = input.rfind(separator).map_or(0, |i| i + 1);
    let (folder, pattern) = input.split_at(split);
    if !pattern.contains(['*', '?']) || terrio::vfs::is_gdal_name(input) || std::path::Path::new(input).exists() {
        return Ok(None);
    }
    let dir = std::path::Path::new(if folder.is_empty() { "." } else { folder });
    let entries =
        std::fs::read_dir(dir).map_err(|e| terrio::Error::InvalidArgument(format!("cannot list {} for {input}: {e}", dir.display())))?;
    let fold = |s: &str| if cfg!(windows) { s.to_lowercase() } else { s.to_string() };
    let pattern_chars: Vec<char> = fold(pattern).chars().collect();
    let listing_error = |e: std::io::Error| terrio::Error::InvalidArgument(format!("cannot list {} for {input}: {e}", dir.display()));
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry.map_err(listing_error)?;
        let os_name = entry.file_name();
        let lossy = os_name.to_string_lossy();
        if (lossy.starts_with('.') && !pattern.starts_with('.'))
            || !wildcard_match(&pattern_chars, &fold(&lossy).chars().collect::<Vec<_>>())
            || !std::fs::metadata(entry.path()).is_ok_and(|m| m.is_file())
        {
            continue;
        }
        match os_name.into_string() {
            Ok(name) => names.push(name),
            Err(name) => {
                return Err(terrio::Error::InvalidArgument(format!(
                    "{} matches {input} but its name is not valid Unicode: name it on its own",
                    dir.join(name).display()
                )));
            }
        }
    }
    if names.is_empty() {
        return Err(terrio::Error::InvalidArgument(format!("no files match {input}")));
    }
    names.sort();
    Ok(Some(names.into_iter().map(|name| format!("{folder}{name}")).collect()))
}

/// Whether `name` matches `pattern`, where `*` stands for any run of characters and `?` for one.
fn wildcard_match(pattern: &[char], name: &[char]) -> bool {
    // Greedy matching that backtracks to the last `*` only: linear in practice, and quadratic at
    // worst, never exponential.
    let (mut p, mut n) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while n < name.len() {
        match pattern.get(p) {
            Some('*') => {
                star = Some((p, n));
                p += 1;
            }
            Some(&c) if c == '?' || c == name[n] => {
                p += 1;
                n += 1;
            }
            _ => match star {
                Some((sp, sn)) => {
                    p = sp + 1;
                    n = sn + 1;
                    star = Some((sp, sn + 1));
                }
                None => return false,
            },
        }
    }
    pattern[p..].iter().all(|&c| c == '*')
}

/// The input path to open with `driver`: `gdal` (any case) forces the GDAL backend, which needs
/// a build with the `gdal` feature; other names leave the path to terrio's format detection.
pub fn with_driver(input: &str, driver: Option<&str>) -> terrio::Result<String> {
    match driver {
        Some(d) if d.eq_ignore_ascii_case("gdal") => {
            if cfg!(feature = "gdal") {
                Ok(format!("GDAL:{input}"))
            } else {
                Err(terrio::Error::Unsupported("this terrio was built without the GDAL backend (the `gdal` feature)".into()))
            }
        }
        _ => Ok(input.to_string()),
    }
}

pub mod gpkg;
pub mod interpolate_na;

pub mod pipeline;

pub mod rpftoc;

#[cfg(test)]
mod tests {
    use super::wildcard_match;

    #[test]
    fn mcp_calls_refuse_the_xsd_open_option() {
        assert!(super::check_mcp_open_option_if(" xsd ", true).is_err());
        assert!(super::check_mcp_open_option_if("XSD", false).is_ok());
        assert!(super::check_mcp_open_option_if("SWAP_COORDINATES", true).is_ok());
    }

    fn matches(pattern: &str, name: &str) -> bool {
        wildcard_match(&pattern.chars().collect::<Vec<_>>(), &name.chars().collect::<Vec<_>>())
    }

    #[test]
    fn driver_names_with_wildcards_remain_literal() {
        for name in [r#"NETCDF:"file?.nc":var"#, "PG:dbname=a?b", "ODBC:table*", "gdal:input?.tif"] {
            assert_eq!(super::expand_file_lists(&[name.into()]).unwrap(), [name]);
        }
        assert!(!terrio::vfs::is_gdal_name("C:*.tif"));
        assert!(!terrio::vfs::is_gdal_name(r"\\?\C:\tiles\*.tif"));
    }

    #[test]
    fn wildcards_match_runs_and_single_characters() {
        assert!(matches("*.tif", "a.tif"));
        assert!(matches("*.tif", ".tif"));
        assert!(!matches("*.tif", "a.tiff"));
        assert!(matches("*.tif*", "a.tiff"));
        assert!(matches("tile_??.tif", "tile_01.tif"));
        assert!(!matches("tile_??.tif", "tile_1.tif"));
        assert!(matches("*_*_b4.tif", "lc08_2024_b4.tif"));
        assert!(!matches("*_*_b4.tif", "lc08_b4.tif"));
        assert!(matches("*", ""));
        assert!(matches("a*b*c", "aXbYbZc"));
        // Non-ASCII names match by character, not by byte.
        assert!(matches("??.tif", "éè.tif"));
        // Backtracking stays quadratic at worst.
        let long = "a".repeat(5000);
        assert!(!matches("*a*a*a*a*a*b", &long));
    }

    #[test]
    fn global_flag_arity_matches_cli_global_options() {
        std::thread::Builder::new()
            .stack_size(crate::STACK_SIZE)
            .spawn(|| {
                let command = <crate::Cli as clap::CommandFactory>::command();
                for arg in command.get_arguments().filter(|a| a.is_global_set()) {
                    let arity = if arg.get_action().takes_values() { arg.get_num_args().map_or(1, |r| r.max_values()) } else { 0 };
                    for long in arg.get_long().into_iter().chain(arg.get_all_aliases().unwrap_or_default()) {
                        assert_eq!(super::global_flag_arity(&format!("--{long}")), Some(arity), "--{long}");
                        if arity > 0 {
                            assert_eq!(super::global_flag_arity(&format!("--{long}=1")), Some(0), "--{long}=1");
                        }
                    }
                }
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn command_words_skips_global_flags_and_preserves_indices() {
        let args: Vec<std::ffi::OsString> =
            ["terrio", "--json-usage", "--threads", "2", "raster", "--threads=4", "translate", "in.tif"].iter().map(Into::into).collect();
        assert_eq!(super::command_words(&args), vec![(4, "raster"), (6, "translate"), (7, "in.tif")]);
    }

    #[test]
    fn regular_file_reader_refuses_directories_and_oversized_files() {
        let dir = tempfile::tempdir().unwrap();
        let err = super::read_regular_file_string(dir.path(), 1024, "test file").unwrap_err();
        assert!(err.to_string().contains("not a regular file"), "{err}");

        let path = dir.path().join("big.txt");
        std::fs::write(&path, "abcdefghij").unwrap();
        assert_eq!(super::read_regular_file_string(&path, 10, "test file").unwrap(), "abcdefghij");
        let err = super::read_regular_file_string(&path, 9, "test file").unwrap_err();
        assert!(err.to_string().contains("larger than"), "{err}");
    }

    #[test]
    #[cfg(unix)]
    fn regular_file_reader_refuses_fifo_without_blocking() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("pipe");
        let c_path = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: `c_path` is a valid NUL-terminated path for `mkfifo`.
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
        let err = super::read_regular_file_bytes(&fifo, 1024, "test file").unwrap_err();
        assert!(err.to_string().contains("not a regular file"), "{err}");
    }

    #[test]
    fn redact_color_parse_error_strips_echoed_tokens_only_when_restricted() {
        let color_err = || terrio::Error::InvalidArgument("unknown color: SECRET_LINE".into());
        let pct_err = || terrio::Error::InvalidArgument("wrong value for a percentage: 999%".into());
        let xml_err = || terrio::Error::InvalidData("XML: unresolved entity reference &SECRET_ENTITY;".into());
        let other_parse = || terrio::Error::InvalidArgument("unexpected token 'SECRET_TOKEN' on line 1".into());
        let io_err = || terrio::Error::Io(std::io::Error::new(std::io::ErrorKind::NotFound, "missing"));
        assert_eq!(super::redact_color_parse_error_if(color_err(), false).to_string(), "unknown color: SECRET_LINE");
        assert_eq!(super::redact_color_parse_error_if(color_err(), true).to_string(), "unknown color in color file");
        assert_eq!(super::redact_color_parse_error_if(pct_err(), false).to_string(), "wrong value for a percentage: 999%");
        assert_eq!(super::redact_color_parse_error_if(pct_err(), true).to_string(), "wrong value for a percentage in color file");
        assert_eq!(super::redact_color_parse_error_if(xml_err(), false).to_string(), "XML: unresolved entity reference &SECRET_ENTITY;");
        assert_eq!(super::redact_color_parse_error_if(xml_err(), true).to_string(), "invalid color file");
        assert_eq!(super::redact_color_parse_error_if(other_parse(), true).to_string(), "invalid color file");
        assert_eq!(super::redact_color_parse_error_if(io_err(), true).to_string(), "missing");
    }
}
