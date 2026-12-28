// Written to match the behavior of:
//   GDAL v3.13.3:
//     port/cpl_vsil_*.cpp
// No code is translated from these sources.

//! Locating datasets: local paths, HTTP(S) URLs, cloud object storage and zip archives.
//!
//! Accepted forms:
//!
//! - local paths;
//! - `http://` and `https://` URLs;
//! - `s3://bucket/key`: signed with AWS credentials when they are configured, unsigned otherwise
//!   or with `AWS_NO_SIGN_REQUEST=YES` (see [`crate::s3`]);
//! - `gs://bucket/key` (public buckets);
//! - `az://container/blob` (public containers, or with a SAS token in `AZURE_STORAGE_SAS_TOKEN`),
//!   in the storage account named by `AZURE_STORAGE_ACCOUNT`; without it, `az://account/container/blob`;
//! - zip archives, either the archive alone (its main dataset is opened) or `archive.zip!inner/path`;
//! - GDAL's virtual file system prefixes `/vsicurl/`, `/vsis3/`, `/vsigs/`, `/vsiaz/`, `/vsizip/`
//!   and `/vsisubfile/OFFSET_LENGTH,PATH` (or `/vsisubfile/OFFSET,PATH`).
//!
//! [`resolve`] copies remote files and archive members to a temporary directory that lives as long
//! as the returned [`LocalPath`]. GeoTIFFs can instead be read in place, fetching only the parts
//! read: see [`crate::LazyRaster`].

use crate::{Error, Result};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// Whether a name carries a URL scheme, GDAL subdataset prefix or `/vsi` prefix rather
/// than naming a plain local file. Windows drive letters are part of local paths, including
/// drive-relative names (`C:file`) and verbatim paths (`\\?\C:\dir`). No scheme or GDAL
/// subdataset prefix is a single letter. This classification is independent of the host OS.
#[doc(hidden)]
pub fn is_gdal_name(name: &str) -> bool {
    if name.starts_with("/vsi") {
        return true;
    }
    let name = name.strip_prefix(r"\\?\").unwrap_or(name);
    let bytes = name.as_bytes();
    let rest = if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' { &name[2..] } else { name };
    rest.contains(':')
}

/// Extensions of the files that make up a shapefile besides the `.shp` itself.
#[cfg(remote)]
const SHAPEFILE_SIDECARS: &[&str] = &["shx", "dbf", "prj", "cpg"];

/// Extensions tried, in order, to find the main dataset inside an archive.
pub(crate) const MAIN_DATASET_EXTENSIONS: &[&str] = &[
    "shp",
    "gpkg",
    "geojson",
    "json",
    "fgb",
    "parquet",
    "geoparquet",
    "kml",
    "gml",
    "gpx",
    "topojson",
    "mif",
    "tab",
    "osm",
    "csv",
    "tif",
    "tiff",
    "jp2",
    "img",
    "asc",
    "hgt",
    "hdr",
    "zarr",
    "las",
    "laz",
    "ply",
    "e57",
];

/// Whether `input` is the URL of an `az://` blob marked for bearer-token requests (a relative link
/// resolved against one, for instance). Only this process's marker counts, which holds random bits
/// no dataset name from outside can carry (see `http::azure_bearer_prefix`): a public
/// `azure+https://...` is no URL.
fn is_azure_bearer_url(input: &str) -> bool {
    #[cfg(remote)]
    {
        input
            .strip_prefix(crate::http::azure_bearer_prefix())
            .is_some_and(|rest| rest.starts_with("https://") || rest.starts_with("http://"))
    }
    #[cfg(not(remote))]
    {
        let _ = input;
        false
    }
}

/// Whether `account` is an Azure Storage account name: 3 to 24 lowercase letters and digits.
pub(crate) fn valid_azure_account(account: &str) -> bool {
    (3..=24).contains(&account.len()) && account.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

/// `name` without the `/vsicurl/` prefixes that [`Location::parse`] drops.
pub(crate) fn without_vsicurl(mut name: &str) -> &str {
    while let Some(rest) = name.strip_prefix("/vsicurl/") {
        name = rest;
    }
    name
}

/// Why a `gs://` or `az://` name (or its `/vsigs/` or `/vsiaz/` form) names no object: a
/// `user:password@` before its bucket, container or account.
pub(crate) fn invalid_store_location(name: &str) -> Option<String> {
    let bare = without_vsicurl(name);
    let (path, store, part) = if let Some(path) = bare.strip_prefix("gs://").or_else(|| bare.strip_prefix("/vsigs/")) {
        (path, "Google Cloud Storage", "bucket")
    } else {
        (bare.strip_prefix("az://").or_else(|| bare.strip_prefix("/vsiaz/"))?, "Azure", "container or account")
    };
    use crate::vsi::listing::{names_a_container, names_a_store};
    let valid = if store != "Azure" {
        names_a_store(path)
    } else if crate::config::get("AZURE_STORAGE_ACCOUNT").is_some() {
        names_a_container(path)
    } else {
        // The account comes from the path, before the container.
        names_a_store(path) && names_a_container(path.split_once('/').map_or("", |(_, rest)| rest))
    };
    if valid {
        return None;
    }
    let name = crate::vsi::redact_diagnostic_location(name);
    Some(format!("'{name}' is not a valid {store} location: the name of its {part} holds a colon, an at sign or a percent sign"))
}

/// Why a name that looks like an Azure location is not one, for names [`Location::parse`] leaves
/// local because they would otherwise reach a host other than an Azure Blob Storage endpoint.
fn invalid_azure_location(name: &str) -> Option<String> {
    if name.starts_with("az://") || name.starts_with("/vsiaz/") {
        let name = crate::vsi::redact_diagnostic_location(name);
        return Some(format!(
            "'{name}' is not a valid Azure location: the storage account (AZURE_STORAGE_ACCOUNT, else the first part of \
             the path) must be 3 to 24 lowercase letters and digits, and the blob must be on its endpoint"
        ));
    }
    name.starts_with("azure+").then(|| format!("'{}...' is not a dataset name: `azure+` marks terrio's own URLs", &name[..6]))
}

fn has_url_scheme(path: &str) -> bool {
    let bytes = path.as_bytes();
    if !bytes.first().is_some_and(u8::is_ascii_alphabetic) {
        return false;
    }
    let mut i = 1;
    while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'+' | b'-' | b'.')) {
        i += 1;
    }
    i > 1 && bytes.get(i..i + 3) == Some(b"://")
}

pub(crate) fn has_vsi_prefix(path: &str) -> bool {
    let Some(rest) = path.strip_prefix("/vsi") else {
        return false;
    };
    let bytes = rest.as_bytes();
    let mut i = 0;
    while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
        i += 1;
    }
    i > 0 && bytes.get(i) == Some(&b'/')
}

/// Whether `path` names a local file directly or through local `/vsizip/`, `/vsisubfile/`, or
/// `ept:///` wrappers (as opposed to a remote URL or other `/vsi` location). Exhausting `depth`
/// conservatively returns `false` so deeply nested adversarial inputs still go through redaction.
fn is_local_name(path: &str, depth: usize) -> bool {
    if depth == 0 {
        return false;
    }
    if let Some(rest) = path.strip_prefix("ept://") {
        return rest.starts_with('/') && is_local_name(rest, depth - 1);
    }
    if let Some(rest) = path.strip_prefix("/vsizip/") {
        if let Some(after_open) = rest.strip_prefix('{') {
            return after_open.split_once('}').is_some_and(|(archive, _)| is_local_name(archive, depth - 1));
        }
        return find_archive_end(rest).is_some_and(|end| is_local_name(&rest[..end], depth - 1));
    }
    if let Some(rest) = path.strip_prefix("/vsisubfile/") {
        return parse_subfile_spec(rest).is_ok_and(|(_, _, target)| is_local_name(target, depth - 1));
    }
    !has_url_scheme(path) && !has_vsi_prefix(path)
}

/// How an error names `path`, which [`Location::parse`] reads as a local path: as given, unless it
/// is written as a location, a URL (`ftp://...`, whose scheme has two characters or more, unlike a
/// drive letter), a `/vsi<name>/` virtual file system prefix (`/vsis3_streaming/...`), or a
/// subdataset name whose file is (`NETCDF:"gcs://...":var`, `wraps_location`). Such a name is
/// shown as [`crate::vsi::redact_diagnostic_location`] shows locations, without the userinfo,
/// query or fragment that may hold its credentials. Local archive and subfile wrappers
/// (`/vsizip/{/tmp/a.zip}/member?q`, `/vsisubfile/...`, `ept:///...`) keep literal local archive
/// and member names while remote archive locations are redacted whole.
pub fn shown_local_path(path: &str) -> std::borrow::Cow<'_, str> {
    if is_local_name(path, MAX_SUBFILE_DEPTH) && !wraps_location(path) { path.into() } else { crate::vsi::redact_diagnostic_location(path) }
}

/// [`shown_local_path`] for a [`Path`].
pub(crate) fn shown_path(path: &Path) -> std::borrow::Cow<'_, str> {
    match path.to_str() {
        Some(s) => shown_local_path(s),
        None => std::borrow::Cow::Owned(shown_local_path(&path.to_string_lossy()).into_owned()),
    }
}

/// How `path` is shown when it is written as a location (a URL, a `/vsi<name>/` prefix, or a
/// subdataset name wrapping one), and `None` when it is an ordinary local path.
#[cfg(fs)]
pub(crate) fn shown_location_path(path: &Path) -> Option<String> {
    let text = path.to_string_lossy();
    if is_local_name(&text, MAX_SUBFILE_DEPTH) && !wraps_location(&text) {
        None
    } else {
        Some(crate::vsi::redact_diagnostic_location(&text).into_owned())
    }
}

/// Whether `name` is a subdataset name whose file is written as a location: `PREFIX:` parts of
/// letters, digits and `_` (the first of two characters or more, unlike a drive letter), then,
/// after an optional `"`, a non-local name (`NETCDF:"gcs://...":var`, `HDF5:"ftp://...":/path`,
/// `ZARR:"/vsis3_streaming/..."`, `GTIFF_DIR:1:ftp://...`).
pub(crate) fn wraps_location(name: &str) -> bool {
    let mut rest = name;
    let mut shortest = 2;
    while let Some((prefix, after)) = rest.split_once(':') {
        if prefix.len() < shortest || !prefix.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            return false;
        }
        let target = after.strip_prefix('"').map_or(after, |q| q.split_once('"').map_or(q, |(inner, _)| inner));
        if !is_local_name(target, MAX_SUBFILE_DEPTH) {
            return true;
        }
        (rest, shortest) = (after, 1);
    }
    false
}

/// Maximum nesting depth for `/vsisubfile/` layers, preventing stack overflow on adversarial
/// deeply nested paths.
pub(crate) const MAX_SUBFILE_DEPTH: usize = 16;

/// Why a name that looks like a `/vsisubfile/` location is not one, for names [`Location::parse`]
/// leaves local so callers report an invalid argument instead of a missing file.
fn invalid_subfile_location(name: &str) -> Option<String> {
    let mut cur = name;
    let mut depth = 0usize;
    loop {
        if let Some(rest) = cur.strip_prefix("/vsisubfile/") {
            depth += 1;
            if depth > MAX_SUBFILE_DEPTH {
                let shown = crate::vsi::redact_diagnostic_location(name);
                return Some(format!(
                    "'{shown}' is not a valid /vsisubfile/ location: nesting depth exceeds maximum ({MAX_SUBFILE_DEPTH})"
                ));
            }
            match parse_subfile_spec(rest) {
                Ok((_, _, target)) => cur = target,
                Err(reason) => {
                    let shown = crate::vsi::redact_diagnostic_location(name);
                    return Some(format!("'{shown}' is not a valid /vsisubfile/ location: {reason}"));
                }
            }
        } else if depth > 0
            && let Some(rest) = cur.strip_prefix("/vsicurl/")
        {
            cur = rest;
        } else {
            return None;
        }
    }
}

/// Checks that a local path is not a malformed `/vsiaz/`, `az://`, `azure+`, or `/vsisubfile/`
/// virtual path left as `Location::Local` by [`Location::parse`].
pub(crate) fn check_local_not_invalid_vsi(path: &Path) -> Result<()> {
    let name = path.to_string_lossy();
    if let Some(reason) =
        invalid_store_location(&name).or_else(|| invalid_azure_location(&name)).or_else(|| invalid_subfile_location(&name))
    {
        return Err(Error::InvalidArgument(reason));
    }
    Ok(())
}

/// Parses the remainder of `/vsisubfile/<offset>[_<length>],<target>` after `/vsisubfile/`.
/// Matches GDAL 3.13.3 (`port/cpl_vsil_subfile.cpp`) while strictly validating decimal digits and
/// rejecting overflow or empty targets. A length of `0` extends to EOF, as in GDAL.
pub(crate) fn parse_subfile_spec(rest: &str) -> std::result::Result<(u64, Option<u64>, &str), String> {
    let Some((range_spec, target)) = rest.split_once(',') else {
        return Err("expected '/vsisubfile/OFFSET[_LENGTH],PATH'".into());
    };
    if target.is_empty() {
        return Err("missing target path after ','".into());
    }
    let parse_u64 = |s: &str, label: &str| -> std::result::Result<u64, String> {
        if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
            return Err(format!("{label} must contain only decimal digits"));
        }
        s.parse::<u64>().map_err(|_| format!("{label} overflows u64"))
    };
    if let Some((off_s, len_s)) = range_spec.split_once('_') {
        let offset = parse_u64(off_s, "offset")?;
        let len = parse_u64(len_s, "length")?;
        if offset.checked_add(len).is_none() {
            return Err(format!("offset {offset} + length {len} overflows u64"));
        }
        Ok((offset, (len > 0).then_some(len), target))
    } else {
        let offset = parse_u64(range_spec, "offset")?;
        Ok((offset, None, target))
    }
}

/// Parses one or more nested `/vsisubfile/<spec>,<target>` layers iteratively, enforcing
/// [`MAX_SUBFILE_DEPTH`]. Explicit `/vsizip/` targets are parsed as archives, while everything
/// else stays unarchived so a byte slice of a `.zip` file addresses the raw bytes of the archive
/// rather than extracting its main dataset.
fn parse_subfile_layers(input: &str, depth: usize) -> Location {
    let mut layers = Vec::new();
    let mut cur = input;
    while let Some(rest) = cur.strip_prefix("/vsisubfile/") {
        if depth + layers.len() >= MAX_SUBFILE_DEPTH {
            return Location::Local(PathBuf::from(input));
        }
        let Ok((offset, length, target)) = parse_subfile_spec(rest) else {
            return Location::Local(PathBuf::from(input));
        };
        layers.push((offset, length));
        cur = target;
    }
    let next_depth = depth + layers.len();
    let mut loc = if cur.starts_with("/vsizip/") {
        Location::parse_with_depth(cur, next_depth)
    } else {
        Location::parse_unarchived_with_depth(cur, next_depth)
    };
    for (offset, length) in layers.into_iter().rev() {
        loc = Location::Subfile { source: Box::new(loc), offset, length };
    }
    loc
}

/// Composes nested `(offset, length)` subfile layers from outermost to innermost into a single
/// `(offset, length)` pair, validating bounds against outer explicit lengths and rejecting `u64`
/// overflow. Preserves `Some(0)` as an empty range rather than "to EOF". Shared by
/// [`Location::flatten_subfile`] and [`crate::vsi`].
pub(crate) fn compose_subfile_ranges(layers: &[(u64, Option<u64>)]) -> Result<(u64, Option<u64>)> {
    let mut acc_offset = 0u64;
    let mut acc_len: Option<u64> = None;
    for &(offset, length) in layers.iter().rev() {
        if let Some(outer_len) = acc_len {
            if offset > outer_len {
                return Err(Error::InvalidArgument(format!(
                    "subfile offset {offset} is past the end of the outer subfile ({outer_len} bytes)"
                )));
            }
            let avail = outer_len - offset;
            acc_len = Some(match length {
                Some(len) => len.min(avail),
                None => avail,
            });
        } else {
            acc_len = length;
        }
        acc_offset = acc_offset.checked_add(offset).ok_or_else(|| Error::InvalidArgument("nested subfile offset overflows u64".into()))?;
        if let Some(len) = acc_len
            && acc_offset.checked_add(len).is_none()
        {
            return Err(Error::InvalidArgument("nested subfile range overflows u64".into()));
        }
    }
    Ok((acc_offset, acc_len))
}

/// A dataset location resolved to the local file system.
#[derive(Debug)]
pub struct LocalPath {
    path: PathBuf,
    #[cfg(not(target_family = "wasm"))]
    _temp: Option<tempfile::TempDir>,
}

impl LocalPath {
    /// The local path of the dataset.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The local path as a string.
    pub fn as_str(&self) -> &str {
        self.path.to_str().unwrap_or_default()
    }

    /// The private directory containing a downloaded or extracted dataset and sidecars.
    pub(crate) fn temporary_directory(&self) -> Option<&Path> {
        #[cfg(not(target_family = "wasm"))]
        return self._temp.as_ref().map(|directory| directory.path());
        #[cfg(target_family = "wasm")]
        None
    }

    fn local(path: PathBuf) -> Self {
        Self {
            path,
            #[cfg(not(target_family = "wasm"))]
            _temp: None,
        }
    }
}

/// A parsed dataset location.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Location {
    /// A local file or directory.
    Local(PathBuf),
    /// An HTTP(S) URL.
    Url(String),
    /// An object in Amazon S3, or the S3-compatible service in `AWS_S3_ENDPOINT`.
    S3 {
        /// The bucket.
        bucket: String,
        /// The object key.
        key: String,
    },
    /// A member of a zip archive (or the archive's main dataset when `inner` is `None`).
    Zip {
        /// The archive.
        archive: Box<Location>,
        /// The member's path within the archive.
        inner: Option<String>,
    },
    /// A byte range `[offset, offset + length)` (or `[offset, EOF)` when `length` is `None`) of
    /// another location, as GDAL's `/vsisubfile/OFFSET[_LENGTH],PATH` names it.
    Subfile {
        /// The underlying file, URL, object or archive member.
        source: Box<Location>,
        /// Starting byte offset in `source`.
        offset: u64,
        /// Byte length, or `None` to extend to the end of `source`.
        length: Option<u64>,
    },
}

impl Location {
    /// Parses a dataset location.
    pub fn parse(input: &str) -> Self {
        Self::parse_with_depth(input, 0)
    }

    fn parse_with_depth(input: &str, depth: usize) -> Self {
        if input.starts_with("/vsisubfile/") {
            return parse_subfile_layers(input, depth);
        }
        if let Some(rest) = input.strip_prefix("/vsizip/") {
            // GDAL's `/vsizip/{archive}/member`: the braces delimit the archive, whatever its name.
            if let Some((archive, inner)) = rest.strip_prefix('{').and_then(|r| r.split_once('}')) {
                let inner = inner.trim_start_matches('/');
                return Location::Zip {
                    archive: Box::new(Location::parse_unarchived_with_depth(archive, depth)),
                    inner: (!inner.is_empty()).then(|| inner.to_string()),
                };
            }
            let rest = rest.to_string();
            return match find_archive_end(&rest) {
                Some(end) => {
                    let inner = rest[end..].trim_start_matches('/');
                    Location::Zip {
                        archive: Box::new(Location::parse_unarchived_with_depth(&rest[..end], depth)),
                        inner: (!inner.is_empty()).then(|| inner.to_string()),
                    }
                }
                None => Location::Zip { archive: Box::new(Location::parse_unarchived_with_depth(&rest, depth)), inner: None },
            };
        }
        if let Some(rest) = input.strip_prefix("/vsicurl/") {
            return Location::parse_with_depth(rest, depth);
        }
        if let Some(rest) = input.strip_prefix("/vsis3/") {
            return Location::parse_with_depth(&format!("s3://{rest}"), depth);
        }
        if let Some(rest) = input.strip_prefix("/vsigs/") {
            return Location::parse_with_depth(&format!("gs://{rest}"), depth);
        }
        if let Some(rest) = input.strip_prefix("/vsiaz/") {
            return Location::parse_with_depth(&format!("az://{rest}"), depth);
        }
        if let Some((archive, inner)) = input.split_once(".zip!") {
            return Location::Zip {
                archive: Box::new(Location::parse_unarchived_with_depth(&format!("{archive}.zip"), depth)),
                inner: Some(inner.trim_start_matches('/').to_string()),
            };
        }
        let base = Location::parse_unarchived_with_depth(input, depth);
        if extension_of(&base.file_name()).as_deref() == Some("zip") {
            return Location::Zip { archive: Box::new(base), inner: None };
        }
        base
    }

    /// Parses a location that is not looked into even when it is an archive.
    pub(crate) fn parse_unarchived(input: &str) -> Self {
        Self::parse_unarchived_with_depth(input, 0)
    }

    fn parse_unarchived_with_depth(input: &str, depth: usize) -> Self {
        if input.starts_with("/vsisubfile/") {
            return parse_subfile_layers(input, depth);
        }
        if let Some(rest) = input.strip_prefix("/vsicurl/") {
            return Location::parse_unarchived_with_depth(rest, depth);
        }
        if let Some(rest) = input.strip_prefix("/vsis3/") {
            return Location::parse_unarchived_with_depth(&format!("s3://{rest}"), depth);
        }
        if let Some(rest) = input.strip_prefix("/vsigs/") {
            return Location::parse_unarchived_with_depth(&format!("gs://{rest}"), depth);
        }
        if let Some(rest) = input.strip_prefix("/vsiaz/") {
            return Location::parse_unarchived_with_depth(&format!("az://{rest}"), depth);
        }
        if let Some(rest) = input.strip_prefix("s3://") {
            let (bucket, key) = rest.split_once('/').unwrap_or((rest, ""));
            if !valid_s3_bucket(bucket) {
                return Location::Local(PathBuf::from(input));
            }
            Location::S3 { bucket: bucket.to_string(), key: key.to_string() }
        } else if invalid_store_location(input).is_some() {
            Location::Local(PathBuf::from(input))
        } else if let Some(rest) = input.strip_prefix("gs://") {
            Location::Url(format!("https://storage.googleapis.com/{rest}"))
        } else if let Some(rest) = input.strip_prefix("az://") {
            let configured = crate::config::get("AZURE_STORAGE_ACCOUNT").map(|a| a.trim().to_string());
            let (account, path) = match &configured {
                Some(account) => (account.clone(), rest),
                None => {
                    let (account, path) = rest.split_once('/').unwrap_or((rest, ""));
                    (account.to_string(), path)
                }
            };
            let custom = custom_azure_endpoint();
            // GDAL takes the account from its configuration; one taken from the path must be an
            // account name, so that it cannot name another host (`az://attacker.example?x=/c/b`
            // would reach attacker.example). The URL built must stay on the endpoint.
            if custom.is_none() && !valid_azure_account(&account) {
                return Location::Local(PathBuf::from(input));
            }
            let endpoint = azure_endpoint(&account);
            let sas = crate::config::get("AZURE_STORAGE_SAS_TOKEN").unwrap_or_default();
            let sas = sas.trim_start_matches('?');
            let query = if sas.is_empty() { String::new() } else { format!("?{sas}") };
            let url = format!("{endpoint}/{path}{query}");
            if url_origin(&url).is_none() || url_origin(&url) != url_origin(&endpoint) {
                return Location::Local(PathBuf::from(input));
            }
            // With a bearer token configured (and no SAS), mark the blob so that its requests, and
            // only those of `az://` blobs, carry the token (see `http::azure_bearer_prefix`): only
            // when the account or the endpoint comes from the configuration, as GDAL's `/vsiaz/`
            // takes it, never from the path alone.
            #[cfg(remote)]
            let marker = if sas.is_empty() && crate::http::azure_token_configured() && (configured.is_some() || custom.is_some()) {
                crate::http::azure_bearer_prefix()
            } else {
                ""
            };
            #[cfg(not(remote))]
            let marker = "";
            Location::Url(format!("{marker}{url}"))
        } else if input.starts_with("http://") || input.starts_with("https://") || is_azure_bearer_url(input) {
            Location::Url(input.to_string())
        } else {
            Location::Local(PathBuf::from(input))
        }
    }

    /// Whether the dataset is on the local file system (not remote, not in an archive or subfile).
    pub fn is_local(&self) -> bool {
        matches!(self, Location::Local(_))
    }

    /// Whether the location is backed by a local file, directly or through `/vsizip/` or `/vsisubfile/`.
    pub(crate) fn is_local_backed(&self) -> bool {
        match self {
            Location::Local(_) => true,
            Location::Zip { archive, .. } => archive.is_local_backed(),
            Location::Subfile { source, .. } => source.is_local_backed(),
            Location::Url(_) | Location::S3 { .. } => false,
        }
    }

    /// The underlying non-container location (unwrapping `/vsizip/` and `/vsisubfile/`).
    pub(crate) fn backing(&self) -> &Location {
        match self {
            Location::Zip { archive, .. } => archive.backing(),
            Location::Subfile { source, .. } => source.backing(),
            other => other,
        }
    }

    /// Unwraps one or more nested [`Location::Subfile`] layers into `(base, offset, length)`,
    /// checking bounds against outer explicit lengths and rejecting `u64` overflow.
    #[doc(hidden)]
    pub fn flatten_subfile(&self) -> Result<(&Location, u64, Option<u64>)> {
        let mut layers = Vec::new();
        let mut cur = self;
        while let Location::Subfile { source, offset, length } = cur {
            layers.push((*offset, *length));
            cur = source;
        }
        let (offset, length) = compose_subfile_ranges(&layers)?;
        Ok((cur, offset, length))
    }

    /// Opens a `Read + Seek` handle over a `/vsisubfile/` location in place when backed by a local
    /// file, remote object or seekable ZIP member, falling back to [`resolve`] otherwise. Returns
    /// `Ok(None)` when backed by a local path that is not an existing regular file.
    #[doc(hidden)]
    #[cfg(not(target_family = "wasm"))]
    pub fn open_subfile_reader(&self, path: &str) -> Result<Option<SubfileReader>> {
        let (base, offset, length) = self.flatten_subfile()?;
        match base {
            #[cfg(remote)]
            Location::Url(_) | Location::S3 { .. } => {
                let remote = base.remote().ok_or_else(|| Error::InvalidArgument(format!("'{path}' is not remote")))?;
                let reader = crate::http::RangeReader::open_subfile(&remote, offset, length, crate::http::HttpOptions::from_env())?;
                Ok(Some(SubfileReader { inner: SubfileReaderInner::Remote(reader), _temp: None }))
            }
            #[cfg(not(remote))]
            Location::Url(_) | Location::S3 { .. } => Err(Error::disabled("remote")),
            Location::Local(p) => {
                check_local_not_invalid_vsi(p)?;
                if !p.is_file() {
                    return Ok(None);
                }
                let cursor = crate::geotiff::FileCursor::new_subfile(std::fs::File::open(p)?, offset, length)?;
                Ok(Some(SubfileReader { inner: SubfileReaderInner::Local(NearSeek::new(cursor)), _temp: None }))
            }
            Location::Zip { archive, inner: Some(inner) } => {
                if let Some(mut member) = crate::vsi::sozip::open_member(archive, inner.trim_start_matches('/'))? {
                    let total = member.seek(SeekFrom::End(0))?;
                    let len = bounded_subfile_len(total, offset, length)?;
                    member.seek(SeekFrom::Start(offset))?;
                    return Ok(Some(SubfileReader {
                        inner: SubfileReaderInner::Zip { reader: Box::new(member), base: offset, len, pos: 0 },
                        _temp: None,
                    }));
                }
                let local = resolve(path)?;
                let cursor = crate::geotiff::FileCursor::new(std::fs::File::open(local.path())?);
                Ok(Some(SubfileReader { inner: SubfileReaderInner::Local(NearSeek::new(cursor)), _temp: Some(local) }))
            }
            _ => {
                let local = resolve(path)?;
                let cursor = crate::geotiff::FileCursor::new(std::fs::File::open(local.path())?);
                Ok(Some(SubfileReader { inner: SubfileReaderInner::Local(NearSeek::new(cursor)), _temp: Some(local) }))
            }
        }
    }

    /// The location's file name.
    pub fn file_name(&self) -> String {
        match self {
            Location::Local(p) => p.file_name().and_then(|s| s.to_str()).unwrap_or_default().to_string(),
            Location::Url(u) => url_file_name(u),
            Location::S3 { key, .. } => key.rsplit('/').next().unwrap_or_default().to_string(),
            Location::Zip { archive, inner: Some(inner) } => {
                let _ = archive;
                inner.rsplit('/').next().unwrap_or(inner).to_string()
            }
            Location::Zip { archive, inner: None } => archive.file_name(),
            Location::Subfile { source, .. } => source.file_name(),
        }
    }

    /// The file name of the dataset at this location: for an archive named without a member,
    /// that of its main dataset, found in a local archive's listing (else the archive's name
    /// without `.zip`, as `tile.las` for `tile.las.zip`).
    pub fn dataset_name(&self) -> String {
        let Location::Zip { archive, inner: None } = self else {
            return self.file_name();
        };
        #[cfg(not(target_family = "wasm"))]
        if let Location::Local(p) = archive.as_ref()
            && let Some(name) = archive_main_member(p)
        {
            return name.rsplit('/').next().unwrap_or(&name).to_string();
        }
        let name = archive.file_name();
        match name.len().checked_sub(4).filter(|&i| name.is_char_boundary(i) && name[i..].eq_ignore_ascii_case(".zip")) {
            Some(i) => name[..i].to_string(),
            None => name,
        }
    }
}

/// Bucket names are interpolated into S3 URL authorities or paths: reject empty names,
/// dot-traversal, and URL delimiters (`?`, `#`, `@`, `:`, `/`, `\`, whitespace).
pub(crate) fn valid_s3_bucket(bucket: &str) -> bool {
    !bucket.is_empty()
        && bucket.len() <= 255
        && !bucket.starts_with('.')
        && !bucket.ends_with('.')
        && !bucket.contains("..")
        && bucket.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
}

/// The main dataset of a local zip archive, from its listing: the first member (by name) with
/// the highest-priority extension.
#[cfg(not(target_family = "wasm"))]
fn archive_main_member(path: &Path) -> Option<String> {
    let mut file = std::io::BufReader::new(std::fs::File::open(path).ok()?);
    let directory = check_directory(&mut file, &ZipLimits::from_config()).ok()?;
    let zip = open_archive(file, &directory).ok()?;
    main_member(&entry_names(&zip))
}

/// The main dataset among an archive's entry names: the first (by name) with the
/// highest-priority extension. A Zarr store is its directory, whose files are not candidates.
#[cfg(not(target_family = "wasm"))]
fn main_member(names: &[String]) -> Option<String> {
    let mut candidates: Vec<String> = names
        .iter()
        .filter(|n| !n.ends_with('/'))
        .map(|name| match name.split('/').position(|part| extension_of(part).as_deref() == Some("zarr")) {
            Some(i) => name.split('/').take(i + 1).collect::<Vec<_>>().join("/"),
            None => name.clone(),
        })
        .collect();
    candidates.sort_unstable();
    candidates.dedup();
    MAIN_DATASET_EXTENSIONS.iter().find_map(|ext| candidates.iter().find(|n| extension_of(n).as_deref() == Some(*ext))).cloned()
}

/// The byte offset just past the `.zip` archive name in a `/vsizip/` path.
fn find_archive_end(s: &str) -> Option<usize> {
    let lower = s.to_ascii_lowercase();
    let mut from = 0;
    while let Some(i) = lower[from..].find(".zip") {
        let end = from + i + 4;
        if end == s.len() || s[end..].starts_with('/') {
            return Some(end);
        }
        from = end;
    }
    None
}

fn url_file_name(url: &str) -> String {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    path.rsplit('/').next().unwrap_or_default().to_string()
}

fn extension_of(name: &str) -> Option<String> {
    Path::new(name).extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase())
}

/// Percent-decodes a URL query component (`+` is a space).
pub(crate) fn decode_query_component(s: &str) -> std::borrow::Cow<'_, str> {
    if !s.bytes().any(|b| matches!(b, b'%' | b'+')) {
        return std::borrow::Cow::Borrowed(s);
    }
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = b
            .get(i + 1..i + 3)
            .filter(|hex| hex.iter().all(u8::is_ascii_hexdigit))
            .and_then(|h| std::str::from_utf8(h).ok())
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        match (b[i], hex) {
            (b'+', _) => out.push(b' '),
            (b'%', Some(v)) => {
                out.push(v);
                i += 2;
            }
            (c, _) => out.push(c),
        }
        i += 1;
    }
    std::borrow::Cow::Owned(String::from_utf8_lossy(&out).into_owned())
}

/// The scheme and host (with its port) of a URL, lowercased: what decides whether two URLs are
/// of the same origin. `None` when `url` has no scheme.
pub(crate) fn url_origin(url: &str) -> Option<(String, String)> {
    let (scheme, rest) = url.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    // Without user information, and without the scheme's default port.
    let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h).to_ascii_lowercase();
    let host = match (scheme.as_str(), host.rsplit_once(':')) {
        ("https", Some((h, "443"))) | ("http", Some((h, "80"))) => h.to_string(),
        _ => host,
    };
    Some((scheme, host))
}

/// Resolves a dataset location to a local path, downloading or extracting it when needed.
pub fn resolve(input: &str) -> Result<LocalPath> {
    resolve_location(&Location::parse(input))
}

fn resolve_location(loc: &Location) -> Result<LocalPath> {
    match loc {
        Location::Local(p) => {
            check_local_not_invalid_vsi(p)?;
            Ok(LocalPath::local(p.clone()))
        }
        #[cfg(remote)]
        Location::Url(_) | Location::S3 { .. } => download(loc),
        #[cfg(all(not(remote), not(target_family = "wasm")))]
        Location::Url(_) | Location::S3 { .. } => Err(Error::disabled("remote")),
        #[cfg(not(target_family = "wasm"))]
        Location::Zip { archive, inner } => extract(archive, inner.as_deref()),
        #[cfg(not(target_family = "wasm"))]
        Location::Subfile { .. } => extract_subfile(loc),
        #[cfg(target_family = "wasm")]
        _ => Err(Error::Unsupported("remote files, archives and subfiles are not supported in WebAssembly builds".into())),
    }
}

impl Location {
    /// Whether this location reads over HTTP/S3 rather than the local filesystem.
    #[cfg(remote)]
    pub(crate) fn is_remote(&self) -> bool {
        match self {
            Location::Url(_) | Location::S3 { .. } => true,
            Location::Local(_) => false,
            Location::Zip { archive, .. } => archive.is_remote(),
            Location::Subfile { source, .. } => source.is_remote(),
        }
    }

    /// How a refusal names a remote location: its URL without the query (which may hold a
    /// signature) and without the marker of an `az://` blob's token requests, or `s3://bucket/key`.
    #[cfg(remote)]
    pub(crate) fn shown(&self) -> String {
        match self {
            Location::Url(u) => {
                let u = crate::vsi::listing::redact_url(u);
                u.split(['?', '#']).next().unwrap_or(&u).to_string()
            }
            Location::S3 { bucket, key } => format!("s3://{bucket}/{key}"),
            Location::Subfile { source, offset, length } => match length {
                Some(len) => format!("/vsisubfile/{offset}_{len},{}", source.shown()),
                None => format!("/vsisubfile/{offset},{}", source.shown()),
            },
            other => other.file_name(),
        }
    }

    /// The remote file at this location, when it is one.
    #[cfg(remote)]
    #[cfg_attr(docsrs, doc(cfg(feature = "remote")))]
    pub fn remote(&self) -> Option<crate::http::Remote> {
        match self {
            Location::Url(u) => Some(crate::http::Remote::Url(u.clone())),
            Location::S3 { bucket, key } => Some(crate::http::Remote::S3(crate::s3::S3Object { bucket: bucket.clone(), key: key.clone() })),
            _ => None,
        }
    }

    /// The same location with another extension (for sidecar files).
    #[cfg(remote)]
    pub(crate) fn with_extension(&self, ext: &str) -> Option<Location> {
        let swap = |s: &str| {
            let (path, query) = s.split_once('?').map_or((s, None), |(p, q)| (p, Some(q)));
            let dot = path.rfind('.').filter(|&i| !path[i..].contains('/'))?;
            Some(format!("{}.{ext}{}", &path[..dot], query.map(|q| format!("?{q}")).unwrap_or_default()))
        };
        match self {
            Location::Url(u) => swap(u).map(Location::Url),
            Location::S3 { bucket, key } => swap(key).map(|key| Location::S3 { bucket: bucket.clone(), key }),
            _ => None,
        }
    }
}

#[cfg(not(target_family = "wasm"))]
pub(crate) fn download_file_name(name: &str) -> String {
    // URI paths and object keys use '/', but their last component may still contain
    // Windows roots, drive-relative paths, separators, devices, or alternate streams.
    let name = name.rsplit(['/', '\\']).next().unwrap_or_default();
    let name = name.rsplit(':').next().unwrap_or_default().trim_end_matches(['.', ' ']);
    let name: String = name.chars().map(|c| if c.is_ascii_control() || "<>\"|?*".contains(c) { '_' } else { c }).collect();
    if name.is_empty() {
        return "download".into();
    }
    let stem = name.split('.').next().unwrap_or_default().trim_end_matches(' ').to_ascii_uppercase();
    let numbered_device = ["COM", "LPT"].iter().any(|prefix| {
        stem.strip_prefix(prefix).is_some_and(|n| matches!(n, "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"))
    });
    if matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$") || numbered_device {
        format!("download-{name}")
    } else {
        name
    }
}

#[cfg(remote)]
fn download(loc: &Location) -> Result<LocalPath> {
    download_without(loc, None, |_| Ok(0..0))
}

/// [`download`], leaving out of the copy the bytes `skip` names: see
/// [`crate::http::download_checked_without`]. A copy of a file that is not named for `extension` is
/// named with it appended, so that the readers that choose a driver by name take it as they take a
/// file named so.
#[cfg(remote)]
pub(crate) fn download_without(
    loc: &Location,
    extension: Option<&str>,
    skip: impl FnOnce(&mut crate::http::RangeReader) -> Result<std::ops::Range<u64>>,
) -> Result<LocalPath> {
    let remote = loc.remote().ok_or_else(|| Error::InvalidArgument("not a remote location".into()))?;
    let temp = crate::config::temp_folder("terrio-")?;
    let mut name = download_file_name(&loc.file_name());
    if let Some(extension) = extension.filter(|e| extension_of(&name).as_deref() != Some(e)) {
        name = Path::new(&name).with_extension(extension).to_string_lossy().into_owned();
    }
    let path = temp.path().join(&name);
    // By range, and refused after its first bytes when they, or its size, are not what its name
    // says (see `formats::check_remote_head`).
    let check = |head: &[u8], len| crate::formats::check_remote_head(&name, &loc.shown(), head, len);
    crate::http::download_checked_without(&remote, &path, &check, skip)?;
    if extension_of(&name).as_deref() == Some("shp") {
        let stem = Path::new(&name).file_stem().and_then(|s| s.to_str()).unwrap_or_default().to_string();
        for ext in SHAPEFILE_SIDECARS {
            // Sidecars are optional; the reader reports any that are required and missing.
            if let Some(sidecar) = loc.with_extension(ext).and_then(|l| l.remote()) {
                let _ = crate::http::download(&sidecar, &temp.path().join(format!("{stem}.{ext}")));
            }
        }
    }
    Ok(LocalPath { path, _temp: Some(temp) })
}

/// Limits on what reading a member of a zip archive may cost, for archives from untrusted
/// sources. GDAL's `/vsizip/` decompresses members as they are read; terrio copies the member
/// asked for, and the files that go with it, to a temporary directory, never the whole archive.
/// The file functions of [`crate::vsi`] keep the same limits on the zip and tar archives they
/// list and read. Set with these options (see [`crate::config`]):
///
/// - `TERRIO_ZIP_MAX_ENTRIES`: the most entries an archive may list (default 100,000);
/// - `TERRIO_ZIP_MAX_SIZE`: the most bytes extracted for one dataset, its files together
///   (default 4 GiB);
/// - `TERRIO_ZIP_MAX_RATIO`: the highest ratio of a member's size to its compressed size
///   (default 1,032, the most deflate reaches; GDAL refuses members above it too).
///
/// Members that are symbolic links are refused, whatever the limits, and a member copied to the
/// temporary directory must hold the bytes it declares, no more and no fewer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ZipLimits {
    /// The most entries an archive may list.
    pub max_entries: u64,
    /// The most bytes extracted for one dataset.
    pub max_size: u64,
    /// The highest ratio of a member's size to its compressed size.
    pub max_ratio: u64,
}

impl Default for ZipLimits {
    fn default() -> Self {
        Self { max_entries: 100_000, max_size: 4 << 30, max_ratio: 1032 }
    }
}

impl ZipLimits {
    /// The limits the options set, the defaults for those unset or invalid.
    pub fn from_config() -> Self {
        let d = Self::default();
        let get = |key: &str, default: u64| crate::config::get(key).and_then(|v| v.trim().parse().ok()).unwrap_or(default);
        Self {
            max_entries: get("TERRIO_ZIP_MAX_ENTRIES", d.max_entries),
            max_size: get("TERRIO_ZIP_MAX_SIZE", d.max_size),
            max_ratio: get("TERRIO_ZIP_MAX_RATIO", d.max_ratio),
        }
    }

    /// Refuses an archive (`kind`: `zip`, `tar`) that lists `entries` entries, more than allowed.
    pub(crate) fn check_entries(&self, kind: &str, entries: u64) -> Result<()> {
        if entries > self.max_entries {
            return Err(Error::ResourceLimit(format!(
                "{kind}: the archive lists {entries} entries, more than the {} allowed (TERRIO_ZIP_MAX_ENTRIES)",
                self.max_entries
            )));
        }
        Ok(())
    }

    /// Refuses a member `name` declaring `size` bytes compressed to `packed`, a ratio above the one
    /// allowed.
    pub(crate) fn check_ratio(&self, kind: &str, name: &str, size: u64, packed: u64) -> Result<()> {
        if packed == 0 && size > 0 || packed > 0 && size / packed > self.max_ratio {
            return Err(Error::ResourceLimit(format!(
                "{kind}: '{name}' declares {size} bytes compressed to {packed}, a ratio above the {} allowed (TERRIO_ZIP_MAX_RATIO)",
                self.max_ratio
            )));
        }
        Ok(())
    }

    /// Refuses `total` bytes extracted for `member` and its files, more than allowed.
    pub(crate) fn check_size(&self, kind: &str, member: &str, total: u64) -> Result<()> {
        if total > self.max_size {
            return Err(Error::ResourceLimit(format!(
                "{kind}: '{member}' and its files hold more than the {} bytes allowed (TERRIO_ZIP_MAX_SIZE)",
                self.max_size
            )));
        }
        Ok(())
    }
}

/// The largest central directory read: far more than the entries allowed by default take.
pub(crate) const MAX_DIRECTORY_BYTES: u64 = 64 << 20;

/// The bytes at the end of an archive that hold its end of central directory record: the record
/// and a comment of up to 65,535 bytes.
const TAIL_BYTES: u64 = 22 + 0xFFFF;

fn zip_error(message: impl std::fmt::Display) -> Error {
    Error::InvalidData(format!("zip: {message}"))
}

/// Where an archive's central directory is, from its end record.
struct Directory {
    /// The directory's position in the file.
    start: u64,
    size: u64,
    /// The position in the file of the archive's start (non-zero with data prepended): passed to
    /// the zip crate, which otherwise scans the archive from its first byte to find it.
    archive_offset: u64,
}

/// Checks what an archive's end of central directory record (zip64's, when there is one)
/// declares, before the directory itself is read: its entry count against the limits, its size
/// against the archive's.
fn check_directory<R: Read + Seek>(r: &mut R, limits: &ZipLimits) -> Result<Directory> {
    let len = r.seek(SeekFrom::End(0))?;
    let tail_len = len.min(TAIL_BYTES);
    if tail_len < 22 {
        return Err(zip_error("not a zip archive"));
    }
    let mut tail = vec![0u8; tail_len as usize];
    r.seek(SeekFrom::Start(len - tail_len))?;
    r.read_exact(&mut tail)?;
    let at = (0..=tail.len() - 22).rev().find(|&i| tail[i..].starts_with(b"PK\x05\x06")).ok_or_else(|| zip_error("not a zip archive"))?;
    let u16_at = |b: &[u8], i: usize| u64::from(u16::from_le_bytes([b[i], b[i + 1]]));
    let u32_at = |b: &[u8], i: usize| u64::from(u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]));
    let u64_at = |b: &[u8], i: usize| u64::from_le_bytes(b[i..i + 8].try_into().unwrap_or_default());
    let (mut entries, mut size, mut offset) = (u16_at(&tail, at + 10), u32_at(&tail, at + 12), u32_at(&tail, at + 16));
    // The directory ends where the end record starts, unless a zip64 record follows it.
    let mut archive_offset = (len - tail_len + at as u64).saturating_sub(size).saturating_sub(offset);
    // Zip64: a locator just before the record points to the zip64 record, which holds the counts.
    if (entries == 0xFFFF || size == 0xFFFF_FFFF || offset == 0xFFFF_FFFF) && at >= 20 && tail[at - 20..].starts_with(b"PK\x06\x07") {
        archive_offset = 0;
        let record = u64_at(&tail, at - 20 + 8);
        if record.checked_add(56).is_some_and(|end| end <= len) {
            let mut b = [0u8; 56];
            r.seek(SeekFrom::Start(record))?;
            r.read_exact(&mut b)?;
            if b.starts_with(b"PK\x06\x06") {
                (entries, size, offset) = (u64_at(&b, 32), u64_at(&b, 40), u64_at(&b, 48));
            }
        }
    }
    limits.check_entries("zip", entries)?;
    if size > len {
        return Err(zip_error(format!("a central directory of {size} bytes in an archive of {len}")));
    }
    if size > MAX_DIRECTORY_BYTES {
        return Err(Error::ResourceLimit(format!("zip: a central directory of {size} bytes exceeds the {MAX_DIRECTORY_BYTES} byte limit")));
    }
    Ok(Directory { start: offset.saturating_add(archive_offset), size, archive_offset })
}

/// Opens an archive whose end record [`check_directory`] read.
fn open_archive<R: Read + Seek>(reader: R, directory: &Directory) -> Result<zip::ZipArchive<R>> {
    let config = zip::read::Config { archive_offset: zip::read::ArchiveOffset::Known(directory.archive_offset) };
    let zip = zip::ZipArchive::with_config(config, reader)?;
    check_unique_zip_names(&zip)?;
    Ok(zip)
}

/// A duplicate-entry refusal is terminal, including for the optional GDAL backend.
pub(crate) const AMBIGUOUS_ZIP: &str = "zip: the archive holds several entries with the same name, so its contents are ambiguous";

/// Refuses ambiguous member names before reading or extracting any archive member.
pub(crate) fn check_unique_zip_names<R: Read + Seek>(zip: &zip::ZipArchive<R>) -> Result<()> {
    if zip.has_duplicate_names() {
        return Err(Error::InvalidData(AMBIGUOUS_ZIP.into()));
    }
    Ok(())
}

/// A zip archive whose members are read into memory within the [`ZipLimits`], as `/vsizip/`
/// extracts them: the archive's entry count is checked before its directory is read, each
/// member's ratio before it is read, and the bytes of the members read together against
/// `TERRIO_ZIP_MAX_SIZE` while they are decompressed, since a member's declared size can be wrong.
///
/// An archive opened while a member of another is being read (a zip inside a zip) shares what is
/// left of the outer archive's `TERRIO_ZIP_MAX_SIZE` (see [`LimitedZip::nested`]).
pub(crate) struct LimitedZip<R> {
    zip: zip::ZipArchive<R>,
    limits: ZipLimits,
    /// The bytes read from the archive's members so far, and from archives nested in them.
    total: u64,
    /// The bytes its members may take: `TERRIO_ZIP_MAX_SIZE`, or what is left of the outer
    /// archive's when it is nested.
    budget: u64,
    /// Whether this archive was opened inside another's member, whose budget its reads also take
    /// from (see [`LimitedZip::nested`]).
    nested: bool,
}

/// How deep archives may nest in one another's members (a zip in a zip in a zip ...).
const MAX_NESTED_ZIPS: u32 = 8;

thread_local! {
    /// What is left of an outer archive's `TERRIO_ZIP_MAX_SIZE` while an archive in one of its
    /// members is read (see [`LimitedZip::nested`]).
    static NESTED_ZIP_BUDGET: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
    /// How many archives are being read, each in a member of the one before.
    static NESTED_ZIP_DEPTH: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

impl<R: Read + Seek> LimitedZip<R> {
    /// Opens an archive within the limits the options set.
    ///
    /// Args:
    ///     reader: The archive's bytes.
    ///
    /// Returns:
    ///     The archive, or `Error::ResourceLimit` when it lists more entries than allowed.
    pub(crate) fn open(reader: R) -> Result<Self> {
        if NESTED_ZIP_DEPTH.with(std::cell::Cell::get) >= MAX_NESTED_ZIPS {
            return Err(Error::ResourceLimit(format!("zip: archives nest more than {MAX_NESTED_ZIPS} deep")));
        }
        let mut zip = Self::with_limits(reader, ZipLimits::from_config())?;
        if let Some(left) = NESTED_ZIP_BUDGET.with(std::cell::Cell::get) {
            zip.budget = zip.budget.min(left);
            zip.nested = true;
        }
        Ok(zip)
    }

    /// Runs `f`, which may open archives held in this one's members, with what is left of this
    /// archive's `TERRIO_ZIP_MAX_SIZE` as their budget, so nesting cannot multiply it.
    ///
    /// Args:
    ///     f: The work that opens the nested archives.
    ///
    /// Returns:
    ///     What `f` returns.
    pub(crate) fn nested<T>(&mut self, f: impl FnOnce() -> T) -> T {
        /// Puts back the outer budget and depth, even when `f` panics.
        struct Restore(Option<u64>, u32);
        impl Drop for Restore {
            fn drop(&mut self) {
                NESTED_ZIP_BUDGET.with(|b| b.set(self.0));
                NESTED_ZIP_DEPTH.with(|d| d.set(self.1));
            }
        }
        let left = self.budget.saturating_sub(self.total);
        let depth = NESTED_ZIP_DEPTH.with(|d| d.replace(d.get() + 1));
        let restore = Restore(NESTED_ZIP_BUDGET.with(|b| b.replace(Some(left))), depth);
        let out = f();
        // What the nested archives read, which they took from `left`, counts toward this one too.
        let used = left.saturating_sub(NESTED_ZIP_BUDGET.with(std::cell::Cell::get).unwrap_or(left));
        drop(restore);
        self.charge(used);
        out
    }

    /// Counts `n` bytes read toward this archive's total and, when it is nested, toward the outer
    /// archive's budget.
    fn charge(&mut self, n: u64) {
        self.total = self.total.saturating_add(n);
        if self.nested {
            NESTED_ZIP_BUDGET.with(|b| b.set(b.get().map(|left| left.saturating_sub(n))));
        }
    }

    /// Opens an archive within `limits`.
    ///
    /// Args:
    ///     reader: The archive's bytes.
    ///     limits: The limits its members are read within.
    ///
    /// Returns:
    ///     The archive, or `Error::ResourceLimit` when it lists more entries than allowed.
    pub(crate) fn with_limits(mut reader: R, limits: ZipLimits) -> Result<Self> {
        let directory = check_directory(&mut reader, &limits)?;
        let zip = open_archive(reader, &directory)?;
        limits.check_entries("zip", zip.len() as u64)?;
        Ok(Self { zip, budget: limits.max_size, limits, total: 0, nested: false })
    }

    /// The archive itself, for its entries' names. It is shared, so members can only be read
    /// through [`Self::read_index`], within the limits.
    pub(crate) fn archive(&self) -> &zip::ZipArchive<R> {
        &self.zip
    }

    /// The member at `index`: its name, the size it declares, and whether it is a file.
    pub(crate) fn entry(&mut self, index: usize) -> Result<(String, u64, bool)> {
        let e = self.zip.by_index_raw(index)?;
        Ok((e.name()?.to_string(), e.size(), e.is_file()))
    }

    /// Reads the member at `index`, decompressing at most `cap + 1` bytes: a caller with its own
    /// budget tells a member that does not fit it from one that just does by the length.
    ///
    /// Args:
    ///     index: The member's index in the archive.
    ///     cap: The most bytes the caller wants; `u64::MAX` for the whole member.
    ///
    /// Returns:
    ///     The member's bytes, at most `cap + 1` of them. `Error::ResourceLimit` when the member's
    ///     ratio is above the one allowed, when the members read hold more than
    ///     `TERRIO_ZIP_MAX_SIZE`, or when the member inflates past the size it declares, which the
    ///     limits were checked against.
    pub(crate) fn read_index(&mut self, index: usize, cap: u64) -> Result<Vec<u8>> {
        let member = self.zip.by_index(index)?;
        let name = member.name().unwrap_or_default().to_string();
        let (declared, packed) = (member.size(), member.compressed_size());
        self.limits.check_ratio("zip", &name, declared, packed)?;
        // A member declaring more than is left is refused before it is read.
        Self::check_total(&self.limits, self.budget, self.nested, &name, self.total.saturating_add(declared.min(cap.saturating_add(1))))?;
        let remaining = self.budget.saturating_sub(self.total);
        // One byte past the smallest bound tells a member exceeding it from one that just fits.
        // The zip crate fails a read past the declared size itself (`InvalidData`, "larger than its
        // declared uncompressed size"); either way it is the same refusal.
        let past_declared = || Error::ResourceLimit(format!("zip: '{name}' holds more than the {declared} bytes it declares"));
        let mut bytes = Vec::new();
        let result = member.take(cap.min(remaining).min(declared).saturating_add(1)).read_to_end(&mut bytes);
        if let Err(e) = result {
            // What was decompressed before the error counts, so failing reads cannot add up past
            // the limit.
            let refusal = if is_past_declared(&e) { past_declared() } else { e.into() };
            self.charge(bytes.len() as u64);
            return Err(refusal);
        }
        let read = bytes.len() as u64;
        if read > declared {
            return Err(past_declared());
        }
        Self::check_total(&self.limits, self.budget, self.nested, &name, self.total.saturating_add(read))?;
        self.charge(read);
        Ok(bytes)
    }

    /// Refuses `total` bytes read with `name`, past `budget`. The message names the configured
    /// `TERRIO_ZIP_MAX_SIZE`, which a nested archive shares with the one it is in.
    fn check_total(limits: &ZipLimits, budget: u64, nested: bool, name: &str, total: u64) -> Result<()> {
        if total <= budget {
            return Ok(());
        }
        let shared = if nested { ", shared with the archives it is in" } else { "" };
        Err(Error::ResourceLimit(format!(
            "zip: '{name}' and its files hold more than the {} bytes allowed (TERRIO_ZIP_MAX_SIZE){shared}",
            limits.max_size
        )))
    }

    /// [`Self::read_index`] for the member named `name`.
    pub(crate) fn read_name(&mut self, name: &str, cap: u64) -> Result<Vec<u8>> {
        let index = self.zip.index_for_name(name).ok_or_else(|| zip_error(format!("'{name}' is not in the archive")))?;
        self.read_index(index, cap)
    }
}

/// Whether a read error is the zip crate's refusal of a member inflating past the size it declares.
/// zip 9 has no typed error for it: it is an `InvalidData` error, the kind a CRC failure at the
/// same position has too, so only its message tells them apart. Tests pin the message.
fn is_past_declared(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::InvalidData && e.to_string().contains("declared uncompressed size")
}

/// The names of an archive's entries, with `/` separators.
#[cfg(not(target_family = "wasm"))]
fn entry_names<R: Read + Seek>(zip: &zip::ZipArchive<R>) -> Vec<String> {
    (0..zip.len()).map(|i| zip.name_for_index(i).and_then(|n| n.ok()).map(|n| n.replace('\\', "/")).unwrap_or_default()).collect()
}

/// The entries to extract for the member `inner`: the member and the files beside it that share
/// its stem (a shapefile's `.shx`, `.dbf`, `.prj` and `.cpg`, a raster's world file or
/// `.aux.xml`), which drivers open next to a dataset as GDAL's do inside archives; or, when
/// `inner` names a directory (a Zarr store), the files under it. `None` when it is in neither.
#[cfg(not(target_family = "wasm"))]
fn select_entries(names: &[String], inner: &str) -> Option<Vec<usize>> {
    let split = |name: &str| -> (String, String) {
        match name.rsplit_once('/') {
            Some((dir, file)) => (dir.to_string(), file.to_ascii_lowercase()),
            None => (String::new(), name.to_ascii_lowercase()),
        }
    };
    if let Some(i) = names.iter().position(|n| n == inner) {
        let (dir, file) = split(inner);
        let stem = Path::new(&file).file_stem().and_then(|s| s.to_str()).unwrap_or(&file).to_string();
        let sidecar =
            |(d, f): (String, String)| d == dir && (f == stem || f.starts_with(&format!("{stem}.")) || f == format!("{stem}_rpc.txt"));
        let siblings = names.iter().enumerate().filter(|&(j, n)| j != i && !n.ends_with('/') && sidecar(split(n))).map(|(j, _)| j);
        return Some(std::iter::once(i).chain(siblings).collect());
    }
    let prefix = format!("{inner}/");
    let under: Vec<usize> = names.iter().enumerate().filter(|(_, n)| n.starts_with(&prefix) && !n.ends_with('/')).map(|(i, _)| i).collect();
    (!under.is_empty()).then_some(under)
}

/// Copies the member `inner` of an archive (its main dataset when `None`) and the files that go
/// with it (see [`select_entries`]) to a temporary directory, within the [`ZipLimits`]. Remote
/// archives are read by range: their central directory, then the members' bytes.
#[cfg(not(target_family = "wasm"))]
fn extract(archive: &Location, inner: Option<&str>) -> Result<LocalPath> {
    let limits = ZipLimits::from_config();
    #[cfg(remote)]
    if let Some(remote) = archive.remote() {
        let reader = crate::http::RangeReader::open(&remote)?;
        let options = crate::http::HttpOptions::from_env();
        let window = (options.cache_size / 2).clamp(options.block_size.max(1), 8 << 20);
        let members = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let fetch = reader.clone();
        let source = RemoteArchive { r: reader, members: members.clone(), fetched: (0, 0), window };
        let prefetch = |ranges: &[(u64, u64)]| fetch.prefetch(ranges).map_err(Error::from);
        return extract_from(source, archive, inner, &limits, &prefetch, &|ranges| *members.borrow_mut() = ranges);
    }
    let local = resolve_location(archive)?;
    let file = std::io::BufReader::new(std::fs::File::open(local.path())?);
    extract_from(file, archive, inner, &limits, &|_| Ok(()), &|_| {})
}

/// Validates a selected archive entry's extracted path against symlinks, traversal, and destination
/// collisions, returning its relative path and, when under `member/`, its normalized relative tail
/// while checking that every entry under `member/` shares one extracted store root.
#[cfg(not(target_family = "wasm"))]
fn validated_entry_path(
    is_symlink: bool,
    enclosed: Option<PathBuf>,
    name: &str,
    member: &str,
    destinations: &mut std::collections::HashSet<PathBuf>,
    main_path: &mut Option<PathBuf>,
) -> Result<(PathBuf, Option<String>)> {
    if is_symlink {
        return Err(Error::Unsupported(format!("zip: '{name}' is a symbolic link")));
    }
    let relative = enclosed.ok_or_else(|| zip_error(format!("'{name}' is not a relative path within the archive")))?;
    if relative.is_absolute() || !destinations.insert(relative.clone()) {
        return Err(zip_error("multiple members resolve to the same extracted path, or an extracted path is not relative"));
    }
    let mut normalized_tail = None;
    if name == member {
        *main_path = Some(relative.clone());
    } else if let Some(tail) = name.strip_prefix(&format!("{member}/")) {
        let tail = crate::memfs::relative_name(tail)?;
        let mut root = relative.clone();
        for _ in Path::new(&tail).components() {
            if !root.pop() {
                return Err(zip_error("member is outside the selected store root"));
            }
        }
        if main_path.as_ref().is_some_and(|old| *old != root) {
            return Err(zip_error("members do not share one extracted store root"));
        }
        *main_path = Some(root);
        normalized_tail = Some(tail);
    }
    Ok((relative, normalized_tail))
}

/// [`extract`] from an archive's bytes: `prefetch` fetches byte ranges ahead of reading them,
/// `plan` is told the byte ranges `(start, end)` of the members to be read.
#[cfg(not(target_family = "wasm"))]
fn extract_from<R: Read + Seek>(
    mut reader: R,
    archive: &Location,
    inner: Option<&str>,
    limits: &ZipLimits,
    prefetch: crate::sparse::Prefetch<'_>,
    plan: &dyn Fn(Vec<(u64, u64)>),
) -> Result<LocalPath> {
    let len = reader.seek(SeekFrom::End(0))?;
    prefetch(&[(len - len.min(TAIL_BYTES), len.min(TAIL_BYTES))])?;
    let directory = check_directory(&mut reader, limits)?;
    prefetch(&[(directory.start, directory.size)])?;
    let mut zip = open_archive(reader, &directory)?;
    if zip.len() as u64 > limits.max_entries {
        return Err(Error::ResourceLimit(format!("zip: the archive lists more than the {} entries allowed", limits.max_entries)));
    }
    let names = entry_names(&zip);
    let member = match inner {
        Some(inner) => inner.trim_end_matches('/').to_string(),
        None => main_member(&names).ok_or_else(|| Error::Unsupported(format!("no dataset found in '{}'", archive.file_name())))?,
    };
    let selected = select_entries(&names, &member)
        .ok_or_else(|| Error::Io(std::io::Error::new(std::io::ErrorKind::NotFound, format!("'{member}' is not in the archive"))))?;
    // Every entry is checked before any is read.
    let mut total = 0u64;
    let mut ranges = Vec::with_capacity(selected.len());
    let mut paths = std::collections::HashMap::new();
    let mut destinations = std::collections::HashSet::new();
    let mut main_path = None;
    for &i in &selected {
        let e = zip.by_index_data(i)?;
        let name = &names[i];
        let (relative, _) = validated_entry_path(e.is_symlink(), e.enclosed_name(), name, &member, &mut destinations, &mut main_path)?;
        paths.insert(i, relative);
        let (size, packed) = (e.size(), e.compressed_size());
        limits.check_ratio("zip", name, size, packed)?;
        total = total.saturating_add(size);
        limits.check_size("zip", &member, total)?;
        // The local header (its extra field may be longer than the central one) and the data.
        let start = e.header_start();
        ranges.push((start, start.saturating_add(packed).saturating_add(30 + name.len() as u64 + 1024).min(len)));
    }
    plan(ranges);
    let temp = crate::config::temp_folder("terrio-")?;
    for &i in &selected {
        let mut e = zip.by_index(i)?;
        let path = temp.path().join(&paths[&i]);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let declared = e.size();
        let mut out = std::fs::OpenOptions::new().write(true).create_new(true).open(&path)?;
        // A member is cut at the size it declares, which the limits were checked against.
        let past_declared = || Error::ResourceLimit(format!("zip: '{}' holds more than the {declared} bytes it declares", names[i]));
        // The zip crate fails a read past the declared size itself, as in `LimitedZip::read_index`.
        let copied = std::io::copy(&mut (&mut e).take(declared.saturating_add(1)), &mut out)
            .map_err(|e| if is_past_declared(&e) { past_declared() } else { e.into() })?;
        if copied > declared {
            return Err(past_declared());
        }
        // A member whose bytes end before the size it declares is refused too: the allow-list
        // identifies a member by that size (an SRTM tile by its name and size, `formats::identify`).
        if copied < declared {
            return Err(zip_error(format!("'{}' holds {copied} of the {declared} bytes it declares", names[i])));
        }
    }
    let path = temp.path().join(main_path.ok_or_else(|| zip_error("selected member has no extracted path"))?);
    let path = path.canonicalize()?;
    if !path.starts_with(temp.path().canonicalize()?) {
        return Err(zip_error("extracted dataset is outside its temporary directory"));
    }
    Ok(LocalPath { path, _temp: Some(temp) })
}

/// The Blob Storage endpoint `az://` and `/vsiaz/` paths resolve to, without a trailing slash, as
/// GDAL 3.12.1 builds it (`VSIAzureBlobHandleHelper`, `port/cpl_azure.cpp`): the `BlobEndpoint` of
/// `AZURE_STORAGE_CONNECTION_STRING`, else `CPL_AZURE_ENDPOINT` (Azurite, sovereign clouds), else
/// `https://<account>.blob.core.windows.net`, or `http://` with `CPL_AZURE_USE_HTTPS=NO`.
pub(crate) fn azure_endpoint(account: &str) -> String {
    azure_endpoint_with(account, &crate::config::get)
}

/// [`azure_endpoint`] with the options `get` returns (a request's captured options, say).
pub(crate) fn azure_endpoint_with(account: &str, get: &dyn Fn(&str) -> Option<String>) -> String {
    if let Some(endpoint) = custom_azure_endpoint_with(get) {
        return endpoint;
    }
    let https = get("CPL_AZURE_USE_HTTPS").is_none_or(|v| crate::config::test_bool(v.trim()));
    format!("{}://{account}.blob.core.windows.net", if https { "https" } else { "http" })
}

/// The endpoint `AZURE_STORAGE_CONNECTION_STRING`'s `BlobEndpoint` or `CPL_AZURE_ENDPOINT` sets,
/// without a trailing slash, when one does.
pub(crate) fn custom_azure_endpoint() -> Option<String> {
    custom_azure_endpoint_with(&crate::config::get)
}

/// [`custom_azure_endpoint`] with the options `get` returns.
pub(crate) fn custom_azure_endpoint_with(get: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    let from_connection_string = get("AZURE_STORAGE_CONNECTION_STRING").and_then(|cs| {
        cs.split(';').find_map(|part| {
            let (key, value) = part.split_once('=')?;
            key.trim().eq_ignore_ascii_case("BlobEndpoint").then(|| value.trim().to_string())
        })
    });
    from_connection_string
        .or_else(|| get("CPL_AZURE_ENDPOINT"))
        .map(|e| e.trim().trim_end_matches('/').to_string())
        .filter(|e| !e.is_empty())
}

/// The Blob Storage endpoint an Azure bearer token may be sent to, under the options `get`
/// returns: the custom endpoint when one is set, else that of the configured
/// `AZURE_STORAGE_ACCOUNT`, when it is an account name. `None` when neither is configured: GDAL's
/// `/vsiaz/` takes the account from its configuration, never from the path.
pub(crate) fn azure_token_endpoint(get: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    if let Some(endpoint) = custom_azure_endpoint_with(get) {
        return Some(endpoint);
    }
    let account = get("AZURE_STORAGE_ACCOUNT").map(|a| a.trim().to_string()).filter(|a| valid_azure_account(a))?;
    Some(azure_endpoint_with(&account, get))
}

/// Computes the effective length of `[offset, offset + length)` inside a source of `total` bytes,
/// refusing `offset > total` and clamping `length` at EOF (matching GDAL 3.13.3).
pub(crate) fn bounded_subfile_len(total: u64, offset: u64, length: Option<u64>) -> Result<u64> {
    if offset > total {
        return Err(Error::InvalidArgument(format!("subfile offset {offset} is past the end of the file ({total} bytes)")));
    }
    let avail = total - offset;
    Ok(match length {
        Some(len) => len.min(avail),
        None => avail,
    })
}

/// A `Read + Seek` reader over a `/vsisubfile/` byte range: remote objects by range, local files
/// by positioned cursor, seekable ZIP members in place, or a bounded extracted slice for compressed
/// archive members.
#[doc(hidden)]
#[cfg(not(target_family = "wasm"))]
pub struct SubfileReader {
    inner: SubfileReaderInner,
    _temp: Option<LocalPath>,
}

#[cfg(not(target_family = "wasm"))]
enum SubfileReaderInner {
    #[cfg(remote)]
    Remote(crate::http::RangeReader),
    Local(NearSeek<crate::geotiff::FileCursor>),
    Zip {
        reader: Box<crate::vsi::sozip::MemberReader>,
        base: u64,
        len: u64,
        pos: u64,
    },
}

#[cfg(not(target_family = "wasm"))]
impl SubfileReader {
    /// Effective length of the subfile in bytes.
    pub fn len(&self) -> std::io::Result<u64> {
        match &self.inner {
            #[cfg(remote)]
            SubfileReaderInner::Remote(r) => Ok(r.len()),
            SubfileReaderInner::Local(f) => f.get_ref().len(),
            SubfileReaderInner::Zip { len, .. } => Ok(*len),
        }
    }

    /// Whether the subfile has zero bytes.
    pub fn is_empty(&self) -> std::io::Result<bool> {
        Ok(self.len()? == 0)
    }
}

#[cfg(not(target_family = "wasm"))]
impl Read for SubfileReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match &mut self.inner {
            #[cfg(remote)]
            SubfileReaderInner::Remote(r) => r.read(buf),
            SubfileReaderInner::Local(f) => f.read(buf),
            SubfileReaderInner::Zip { reader, base, len, pos } => {
                if *pos >= *len || buf.is_empty() {
                    return Ok(0);
                }
                let max = (*len - *pos).min(buf.len() as u64) as usize;
                reader.seek(SeekFrom::Start(*base + *pos))?;
                let n = reader.read(&mut buf[..max])?;
                *pos += n as u64;
                Ok(n)
            }
        }
    }
}

#[cfg(not(target_family = "wasm"))]
impl Seek for SubfileReader {
    fn seek(&mut self, from: SeekFrom) -> std::io::Result<u64> {
        match &mut self.inner {
            #[cfg(remote)]
            SubfileReaderInner::Remote(r) => r.seek(from),
            SubfileReaderInner::Local(f) => f.seek(from),
            SubfileReaderInner::Zip { len, pos, .. } => {
                *pos = crate::sparse::seek_position(*pos, *len, from)?;
                Ok(*pos)
            }
        }
    }
}

/// Copies only the `[offset, offset + length)` byte range of a `/vsisubfile/` location to a
/// temporary file. For compressed (non-SOZip) `/vsizip/` members, the decompressor streams from
/// the start of the member up to `offset + length` and stops there without writing bytes outside
/// the slice to disk.
#[cfg(not(target_family = "wasm"))]
fn extract_subfile(loc: &Location) -> Result<LocalPath> {
    let (base, offset, length) = loc.flatten_subfile()?;
    let temp = crate::config::temp_folder("terrio-")?;
    let name = download_file_name(&base.file_name());
    let path = temp.path().join(&name);
    match base {
        #[cfg(remote)]
        Location::Url(_) | Location::S3 { .. } => {
            let remote = base.remote().ok_or_else(|| Error::InvalidArgument("not a remote location".into()))?;
            let single = length.filter(|&len| len > 0 && len <= crate::http::SUBFILE_SINGLE_READ);
            let reader = crate::http::RangeReader::open_subfile_with_first_read(
                &remote,
                offset,
                length,
                crate::http::HttpOptions::from_env(),
                crate::http::Redirects::for_reads(),
                None,
                single,
            )?;
            let mut out = std::fs::File::create(&path)?;
            reader.copy_to(&mut out)?;
        }
        #[cfg(not(remote))]
        Location::Url(_) | Location::S3 { .. } => return Err(Error::disabled("remote")),
        Location::Local(p) => {
            check_local_not_invalid_vsi(p)?;
            if !std::fs::metadata(p)?.is_file() {
                return Err(Error::InvalidArgument(format!("'{}' is not a regular file", p.display())));
            }
            let mut cursor = crate::geotiff::FileCursor::new_subfile(std::fs::File::open(p)?, offset, length)?;
            let mut out = std::fs::File::create(&path)?;
            std::io::copy(&mut cursor, &mut out)?;
        }
        Location::Zip { archive, inner } => {
            let mut out = std::fs::File::create(&path)?;
            if let Some(member_name) = inner.as_deref()
                && let Some(mut member) = crate::vsi::sozip::open_member(archive, member_name.trim_start_matches('/'))?
            {
                let total = member.seek(SeekFrom::End(0))?;
                let len = bounded_subfile_len(total, offset, length)?;
                member.seek(SeekFrom::Start(offset))?;
                std::io::copy(&mut (&mut member).take(len), &mut out)?;
            } else {
                extract_zip_subfile(archive, inner.as_deref(), offset, length, &mut out)?;
            }
        }
        Location::Subfile { .. } => unreachable!("flatten_subfile unwraps nested subfiles"),
    }
    Ok(LocalPath { path, _temp: Some(temp) })
}

/// Streams only `[offset, offset + length)` of a ZIP archive member into `out`, within
/// [`ZipLimits`], stopping decompression as soon as the slice ends.
#[cfg(not(target_family = "wasm"))]
fn extract_zip_subfile(
    archive: &Location,
    inner: Option<&str>,
    offset: u64,
    length: Option<u64>,
    out: &mut dyn std::io::Write,
) -> Result<()> {
    let limits = ZipLimits::from_config();
    #[cfg(remote)]
    if let Some(remote) = archive.remote() {
        let reader = crate::http::RangeReader::open(&remote)?;
        return copy_zip_member_slice(reader, archive, inner, offset, length, &limits, out);
    }
    let local = resolve_location(archive)?;
    let file = std::io::BufReader::new(std::fs::File::open(local.path())?);
    copy_zip_member_slice(file, archive, inner, offset, length, &limits, out)
}

#[cfg(not(target_family = "wasm"))]
fn copy_zip_member_slice<R: Read + Seek>(
    mut reader: R,
    archive: &Location,
    inner: Option<&str>,
    offset: u64,
    length: Option<u64>,
    limits: &ZipLimits,
    out: &mut dyn std::io::Write,
) -> Result<()> {
    let directory = check_directory(&mut reader, limits)?;
    let mut zip = open_archive(reader, &directory)?;
    if zip.len() as u64 > limits.max_entries {
        return Err(Error::ResourceLimit(format!("zip: the archive lists more than the {} entries allowed", limits.max_entries)));
    }
    let names = entry_names(&zip);
    let member = match inner {
        Some(inner) => inner.trim_matches('/').to_string(),
        None => main_member(&names).ok_or_else(|| Error::Unsupported(format!("no dataset found in '{}'", archive.file_name())))?,
    };
    let i = names
        .iter()
        .position(|name| *name == member)
        .ok_or_else(|| Error::Io(std::io::Error::new(std::io::ErrorKind::NotFound, format!("'{member}' is not in the archive"))))?;
    let mut entry = zip.by_index(i)?;
    if entry.is_symlink() {
        return Err(Error::Unsupported(format!("zip: '{member}' is a symbolic link")));
    }
    let (declared, packed) = (entry.size(), entry.compressed_size());
    limits.check_ratio("zip", &member, declared, packed)?;
    let len = bounded_subfile_len(declared, offset, length)?;
    let end = offset.checked_add(len).ok_or_else(|| Error::InvalidArgument("subfile byte range overflows u64".into()))?;
    limits.check_size("zip", &member, end)?;
    let past_declared = || Error::ResourceLimit(format!("zip: '{member}' holds more than the {declared} bytes it declares"));
    let skipped = std::io::copy(&mut (&mut entry).take(offset), &mut std::io::sink())
        .map_err(|e| if is_past_declared(&e) { past_declared() } else { e.into() })?;
    if skipped < offset {
        return Err(Error::InvalidArgument(format!("subfile offset {offset} is past the end of '{member}' ({skipped} bytes)")));
    }
    std::io::copy(&mut (&mut entry).take(len), out).map_err(|e| if is_past_declared(&e) { past_declared() } else { e.into() })?;
    if length.is_none() {
        // Confirm an open-ended slice did not inflate past its declared size.
        let mut extra = [0u8; 1];
        match entry.read(&mut extra) {
            Ok(0) => {}
            Ok(_) => return Err(past_declared()),
            Err(e) if is_past_declared(&e) => return Err(past_declared()),
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

/// The first `n` bytes of a `/vsisubfile/` location and its effective length, read without
/// extracting anything, for format identification before opening.
pub(crate) fn subfile_head_and_len(loc: &Location, n: u64) -> Option<(Vec<u8>, u64)> {
    #[cfg(not(target_family = "wasm"))]
    {
        if !matches!(loc, Location::Subfile { .. }) {
            return None;
        }
        let (base, offset, length) = loc.flatten_subfile().ok()?;
        #[cfg(remote)]
        if let Some(remote) = base.remote() {
            return crate::http::subfile_head_and_len(&remote, offset, length, n).ok();
        }
        match base {
            Location::Local(p) => {
                if !std::fs::metadata(p).ok()?.is_file() {
                    return None;
                }
                let file = std::fs::File::open(p).ok()?;
                let mut cursor = crate::geotiff::FileCursor::new_subfile(file, offset, length).ok()?;
                let subfile_len = cursor.len().ok()?;
                let mut head = Vec::new();
                cursor.by_ref().take(n).read_to_end(&mut head).ok()?;
                Some((head, subfile_len))
            }
            Location::Zip { archive, inner } => {
                if let Some(member_name) = inner.as_deref()
                    && let Ok(Some(mut member)) = crate::vsi::sozip::open_member(archive, member_name.trim_start_matches('/'))
                {
                    let total = member.seek(SeekFrom::End(0)).ok()?;
                    let subfile_len = bounded_subfile_len(total, offset, length).ok()?;
                    member.seek(SeekFrom::Start(offset)).ok()?;
                    let mut head = Vec::new();
                    member.take(n.min(subfile_len)).read_to_end(&mut head).ok()?;
                    return Some((head, subfile_len));
                }
                zip_subfile_head_and_len(archive, inner.as_deref(), offset, length, n).ok()
            }
            _ => None,
        }
    }
    #[cfg(target_family = "wasm")]
    {
        let _ = (loc, n);
        None
    }
}

#[cfg(not(target_family = "wasm"))]
fn zip_subfile_head_and_len(archive: &Location, inner: Option<&str>, offset: u64, length: Option<u64>, n: u64) -> Result<(Vec<u8>, u64)> {
    let limits = ZipLimits::from_config();
    #[cfg(remote)]
    if let Some(remote) = archive.remote() {
        return zip_subfile_head_from(crate::http::RangeReader::open(&remote)?, archive, inner, offset, length, n, &limits);
    }
    let Location::Local(p) = archive else {
        return Err(Error::Unsupported("nested archive subfile head is not supported".into()));
    };
    zip_subfile_head_from(std::io::BufReader::new(std::fs::File::open(p)?), archive, inner, offset, length, n, &limits)
}

#[cfg(not(target_family = "wasm"))]
fn zip_subfile_head_from<R: Read + Seek>(
    mut reader: R,
    archive: &Location,
    inner: Option<&str>,
    offset: u64,
    length: Option<u64>,
    n: u64,
    limits: &ZipLimits,
) -> Result<(Vec<u8>, u64)> {
    let directory = check_directory(&mut reader, limits)?;
    let mut zip = open_archive(reader, &directory)?;
    let names = entry_names(&zip);
    let member = match inner {
        Some(inner) => inner.trim_matches('/').to_string(),
        None => main_member(&names).ok_or_else(|| zip_error(format!("no dataset in '{}'", archive.file_name())))?,
    };
    let i = names.iter().position(|name| *name == member).ok_or_else(|| zip_error(format!("'{member}' is not a file in the archive")))?;
    let mut entry = zip.by_index(i)?;
    let (declared, packed) = (entry.size(), entry.compressed_size());
    limits.check_ratio("zip", &member, declared, packed)?;
    let subfile_len = bounded_subfile_len(declared, offset, length)?;
    let want = n.min(subfile_len);
    let read_end = offset.checked_add(want).ok_or_else(|| Error::InvalidArgument("subfile byte range overflows u64".into()))?;
    limits.check_size("zip", &member, read_end)?;
    let skipped = std::io::copy(&mut (&mut entry).take(offset), &mut std::io::sink())?;
    if skipped < offset {
        return Err(Error::InvalidArgument(format!("subfile offset {offset} is past the end of '{member}'")));
    }
    let mut head = Vec::new();
    entry.take(want).read_to_end(&mut head)?;
    Ok((head, subfile_len))
}

/// An archive's entries and the member `inner` names (its main dataset when it names none),
/// within the [`ZipLimits`].
#[cfg(not(target_family = "wasm"))]
fn archive_member<R: Read + Seek>(mut reader: R, inner: Option<&str>) -> Result<(zip::ZipArchive<R>, Vec<String>, String, ZipLimits)> {
    let limits = ZipLimits::from_config();
    let directory = check_directory(&mut reader, &limits)?;
    let zip = open_archive(reader, &directory)?;
    limits.check_entries("zip", zip.len() as u64)?;
    let names = entry_names(&zip);
    let member = match inner {
        Some(inner) => inner.trim_end_matches('/').to_string(),
        None => main_member(&names).ok_or_else(|| zip_error("no dataset in the archive"))?,
    };
    Ok((zip, names, member, limits))
}

/// What the readers of an archive's member find in the copy they extract ([`select_entries`]),
/// read without extracting the member, for identifying its format before it is opened.
#[cfg_attr(target_family = "wasm", allow(dead_code))]
pub(crate) struct MemberProbe {
    /// The member, when it is a file.
    pub(crate) file: Option<MemberFile>,
    /// A private copy under the names extraction gives, scoped to what current format checks
    /// inspect: for a file member with `.hdr` sidecars beside it, the full `.hdr` bytes (within
    /// [`ZipLimits`]) alongside only the member's first `n` bytes; for a directory member, empty
    /// placeholder files for Zarr root metadata names (existence checks only — callers must not
    /// rely on placeholder contents or member bytes beyond `n`). `None` when there are none.
    pub(crate) copy: Option<LocalPath>,
}

/// An archive's member that is a file: its name, its first bytes and the size it declares, which
/// its extracted copy holds (extraction refuses a member holding more or fewer bytes).
#[cfg_attr(target_family = "wasm", allow(dead_code))]
pub(crate) struct MemberFile {
    pub(crate) name: String,
    pub(crate) head: Vec<u8>,
    pub(crate) len: u64,
}

/// First `n` bytes of the member a zip location names (its main dataset when it names none),
/// without reading sidecars or creating any temporary directory on disk.
#[cfg_attr(not(feature = "gdal"), allow(dead_code))]
pub(crate) fn member_head(loc: &Location, n: u64) -> Option<Vec<u8>> {
    probe_location(loc, n, false).and_then(|probe| probe.file).map(|file| file.head)
}

/// [`MemberProbe`] of the member a zip location names (its main dataset when it names none), with
/// its first `n` bytes. `None` when the location is not in an archive or the archive cannot be read.
pub(crate) fn member_probe(loc: &Location, n: u64) -> Option<MemberProbe> {
    probe_location(loc, n, true)
}

fn probe_location(loc: &Location, n: u64, with_copy: bool) -> Option<MemberProbe> {
    #[cfg(not(target_family = "wasm"))]
    {
        let Location::Zip { archive, inner } = loc else { return None };
        #[cfg(remote)]
        if let Some(remote) = archive.remote() {
            return probe_from(crate::http::RangeReader::open(&remote).ok()?, inner.as_deref(), n, with_copy).ok();
        }
        let Location::Local(p) = archive.as_ref() else { return None };
        probe_from(std::io::BufReader::new(std::fs::File::open(p).ok()?), inner.as_deref(), n, with_copy).ok()
    }
    #[cfg(target_family = "wasm")]
    {
        let _ = (loc, n, with_copy);
        None
    }
}

/// [`member_probe`] from an archive's bytes, within the [`ZipLimits`].
#[cfg(not(target_family = "wasm"))]
fn probe_from<R: Read + Seek>(reader: R, inner: Option<&str>, n: u64, with_copy: bool) -> Result<MemberProbe> {
    let (mut zip, names, member, limits) = archive_member(reader, inner)?;
    let base = member.rsplit('/').next().unwrap_or(&member).to_string();
    let single = |name: &str| Path::new(name).file_name().is_some_and(|f| f == name);
    let mut copied: Vec<(String, Vec<u8>)> = Vec::new();
    let mut file = None;
    let position = names.iter().position(|name| *name == member);
    if let Some(i) = position {
        let entry = zip.by_index(i)?;
        let len = entry.size();
        let mut head = Vec::new();
        entry.take(n).read_to_end(&mut head)?;
        if with_copy && single(&base) {
            // Track the cumulative byte budget starting from the main member's declared size,
            // matching `extract_from`. If a sidecar fails ratio/size limits or cannot be read
            // cleanly, stop copying sidecars while still returning the member's prefix so content
            // sniffing (such as a VRT named `data.tif`) is preserved.
            let mut total = len;
            let mut sidecars = Vec::new();
            let mut sidecars_ok = true;
            for j in select_entries(&names, &member).unwrap_or_default() {
                let name = names[j].rsplit('/').next().unwrap_or_default();
                if j == i || !name.to_ascii_lowercase().ends_with(".hdr") || !single(name) {
                    continue;
                }
                let Ok(entry) = zip.by_index(j) else {
                    sidecars_ok = false;
                    break;
                };
                if entry.is_symlink() {
                    sidecars_ok = false;
                    break;
                }
                let (declared, packed) = (entry.size(), entry.compressed_size());
                let next_total = total.saturating_add(declared);
                if limits.check_ratio("zip", &names[j], declared, packed).is_err() || limits.check_size("zip", &member, next_total).is_err()
                {
                    sidecars_ok = false;
                    break;
                }
                let mut header = Vec::new();
                if entry.take(declared.saturating_add(1)).read_to_end(&mut header).is_err() || header.len() as u64 > declared {
                    sidecars_ok = false;
                    break;
                }
                total = next_total;
                sidecars.push((name.to_string(), header));
            }
            if sidecars_ok && !sidecars.is_empty() {
                copied = sidecars;
                copied.push((base.clone(), head.clone()));
            }
        }
        file = Some(MemberFile { name: base.clone(), head, len });
    }
    if !with_copy {
        return Ok(MemberProbe { file, copy: None });
    }
    // A directory, extracted with the files under it: empty placeholders for Zarr root metadata
    // names, since `drivers::zarr::is_zarr` checks file existence only. Match names after the same
    // safe path normalization and collision/traversal checks that `extract_from` applies.
    #[cfg(feature = "zarr")]
    if position.is_none()
        && single(&base)
        && let Some(selected) = select_entries(&names, &member)
    {
        let mut destinations = std::collections::HashSet::new();
        let mut main_path = None;
        let mut root_files = Vec::new();
        let mut valid = true;
        for i in selected {
            let Ok(e) = zip.by_index_data(i) else {
                valid = false;
                break;
            };
            match validated_entry_path(e.is_symlink(), e.enclosed_name(), &names[i], &member, &mut destinations, &mut main_path) {
                Ok((_, Some(tail))) if crate::drivers::zarr::ROOT_FILES.contains(&tail.as_str()) => {
                    root_files.push(tail);
                }
                Ok(_) => {}
                Err(_) => {
                    valid = false;
                    break;
                }
            }
        }
        if valid {
            copied.extend(root_files.into_iter().map(|f| (format!("{base}/{f}"), Vec::new())));
        }
    }
    if copied.is_empty() || !single(&base) {
        return Ok(MemberProbe { file, copy: None });
    }
    // Without a folder for the copy, the prefix still judges the member.
    let Ok(temp) = crate::config::temp_folder("terrio-") else { return Ok(MemberProbe { file, copy: None }) };
    for (name, bytes) in &copied {
        let path = temp.path().join(name);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, bytes)?;
    }
    Ok(MemberProbe { file, copy: Some(LocalPath { path: temp.path().join(&base), _temp: Some(temp) }) })
}

/// A remote archive read by range: the end of central directory and the directory fetched ahead
/// (see `extract_from`), then each member's bytes in windows as they are read, rather than block
/// after block.
#[cfg(remote)]
struct RemoteArchive {
    r: crate::http::RangeReader,
    /// The byte ranges `(start, end)` of the members to be read.
    members: std::rc::Rc<std::cell::RefCell<Vec<(u64, u64)>>>,
    /// The last window fetched, `(start, end)`.
    fetched: (u64, u64),
    window: u64,
}

#[cfg(remote)]
impl Read for RemoteArchive {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let pos = self.r.stream_position()?;
        if !(self.fetched.0..self.fetched.1).contains(&pos)
            && let Some(&(_, end)) = self.members.borrow().iter().find(|(s, e)| (*s..*e).contains(&pos))
        {
            let n = (end - pos).min(self.window);
            self.r.prefetch(&[(pos, n)])?;
            self.fetched = (pos, pos + n);
        }
        self.r.read(buf)
    }
}

#[cfg(remote)]
impl Seek for RemoteArchive {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        self.r.seek(pos)
    }
}

/// A buffered reader that keeps its buffer when a seek lands inside it.
///
/// `BufReader::seek` discards the buffer, so a reader that seeks before each small read (the
/// `tiff` crate at every tag, a JPEG 2000 header scan at every box) reads a whole buffer from the
/// file each time, the same bytes again and again. The position is remembered too: a file is
/// otherwise asked for it at every seek.
pub struct NearSeek<R> {
    inner: std::io::BufReader<R>,
    /// The position in the stream, once known.
    at: Option<u64>,
}

impl<R: std::io::Read> NearSeek<R> {
    /// A reader over `inner`, with `BufReader`'s default capacity.
    pub fn new(inner: R) -> Self {
        Self { inner: std::io::BufReader::new(inner), at: None }
    }

    /// A reader over `inner` that buffers `capacity` bytes.
    pub fn with_capacity(capacity: usize, inner: R) -> Self {
        Self { inner: std::io::BufReader::with_capacity(capacity, inner), at: None }
    }

    /// The wrapped reader.
    pub fn get_ref(&self) -> &R {
        self.inner.get_ref()
    }
}

impl<R: std::io::Read> std::io::Read for NearSeek<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        // Not known after an error.
        let at = self.at.take();
        let n = std::io::Read::read(&mut self.inner, buf)?;
        self.at = at.and_then(|at| at.checked_add(n as u64));
        Ok(n)
    }
}

impl<R: std::io::Read + std::io::Seek> NearSeek<R> {
    fn position(&mut self) -> std::io::Result<u64> {
        match self.at {
            Some(at) => Ok(at),
            None => std::io::Seek::stream_position(&mut self.inner),
        }
    }
}

impl<R: std::io::Read + std::io::Seek> std::io::Seek for NearSeek<R> {
    fn seek(&mut self, pos: std::io::SeekFrom) -> std::io::Result<u64> {
        let current = match pos {
            std::io::SeekFrom::End(_) => 0,
            _ => self.position()?,
        };
        // Not known after an error.
        self.at = None;
        let at = match pos {
            std::io::SeekFrom::Start(target) => match i64::try_from(i128::from(target) - i128::from(current)) {
                Ok(delta) => {
                    self.inner.seek_relative(delta)?;
                    target
                }
                Err(_) => std::io::Seek::seek(&mut self.inner, pos)?,
            },
            std::io::SeekFrom::Current(delta) => {
                self.inner.seek_relative(delta)?;
                match current.checked_add_signed(delta) {
                    Some(at) => at,
                    None => std::io::Seek::stream_position(&mut self.inner)?,
                }
            }
            std::io::SeekFrom::End(_) => std::io::Seek::seek(&mut self.inner, pos)?,
        };
        self.at = Some(at);
        Ok(at)
    }
}

/// Returns `true` when `loc` (or the backing archive/source inside a `Zip` or `Subfile` wrapper)
/// names a relative local path that would depend on the process's working directory on reopen.
fn has_relative_local(loc: &Location) -> bool {
    match loc {
        Location::Local(p) => p.is_relative(),
        Location::Zip { archive, .. } => has_relative_local(archive),
        Location::Subfile { source, .. } => has_relative_local(source),
        _ => false,
    }
}

/// Splits a `STAC:` / `STACIT:` selector body into `(source, tail)` matching `crate::stac`.
fn split_stac_source(rest: &str, options_have_equals: bool) -> (&str, Option<&str>, bool) {
    if let Some(q) = rest.strip_prefix('"')
        && let Some((src, after)) = q.split_once('"')
    {
        return (src, Some(after), true);
    }
    if let Some((src, tail)) = rest.rsplit_once(':')
        && !tail.contains('/')
        && !tail.is_empty()
        && (!options_have_equals || tail.contains('='))
        && !src.is_empty()
        && !src.ends_with(":/")
        && src.len() > 1
    {
        return (src, Some(tail), false);
    }
    (rest, None, false)
}

/// Where the address starts after the scheme of a URL, plain or in a `/vsi` name.
pub(crate) fn url_scheme_end(rest: &str) -> Option<usize> {
    let mut offset = 0;
    loop {
        let tail = &rest[offset..];
        if has_url_scheme(tail) {
            return tail.find("://").map(|i| offset + i + 3);
        }
        if has_vsi_prefix(tail)
            && let Some(slash) = tail[1..].find('/')
        {
            offset += slash + 2;
            continue;
        }
        return None;
    }
}

pub(crate) fn is_existing_zarr_store(path: &Path) -> bool {
    #[cfg(feature = "zarr")]
    {
        crate::drivers::zarr::is_zarr(path)
    }
    #[cfg(not(feature = "zarr"))]
    {
        path.exists()
    }
}

pub(crate) fn strip_icechunk_prefix(s: &str) -> &str {
    if s.get(..9).is_some_and(|p| p.eq_ignore_ascii_case("ICECHUNK:")) { &s[9..] } else { s }
}

/// Splits the unquoted body after `ZARR:` into `(store, optional_array_path)`,
/// skipping a leading URL scheme (`scheme://` or `/vsi.../scheme://`) or Windows drive prefix
/// (`C:`), and never splitting inside a URL query (`?`) or fragment (`#`).
pub(crate) fn split_unquoted_zarr(rest: &str) -> (&str, Option<&str>) {
    let bytes = rest.as_bytes();
    let (after_prefix, is_url) = if let Some(scheme_end) = url_scheme_end(rest) {
        (scheme_end, true)
    } else if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && (cfg!(windows) || rest[2..].contains(":/")) {
        (2, false)
    } else {
        (0, false)
    };
    let search = if is_url {
        let limit = rest[after_prefix..].find(['?', '#']).map_or(rest.len(), |i| after_prefix + i);
        &rest[after_prefix..limit]
    } else {
        &rest[after_prefix..]
    };
    if let Some(rel) = search.find(":/") {
        let at = after_prefix + rel;
        if at > 0 {
            let array = &rest[at + 1..];
            if !array.starts_with("//") {
                return (&rest[..at], Some(array));
            }
        }
    }
    (rest, None)
}

/// Resolves a local path for a reader that a language binding reopens later (or the local backing
/// path inside a supported lazy raster selector such as `NETCDF:`, `HDF5:`, `HDF4_EOS:`, `ZARR:`, `GPKG:`,
/// `GTI:`, `STACTA:`, `STACIT:`, `STAC:`, or `item.json!asset`, or the archive of a member of a
/// local zip file) to an absolute path so spare readers opened after a working-directory change
/// still target the same dataset; remote URLs and other `/vsi` paths are kept as given.
/// Recognized selectors are checked before an ordinary local file, matching `LazyRaster::open`.
/// Returns `(resolved_path, can_reopen_safely)`: the second element is `false` when a relative
/// local path (including a local archive or subfile backing path) could not be pinned to an
/// unambiguous absolute `Location::Local` path (for example when the working directory contains an
/// archive delimiter such as `.zip!`), in which case path-based spare readers must not be enabled.
#[doc(hidden)]
pub fn absolutize_reader_path(path: &str) -> (String, bool) {
    let is_relative_local = |p: &str| has_relative_local(&Location::parse(p));
    let absolutize_local = |p: &str| -> Option<String> {
        match Location::parse(p) {
            Location::Local(local) if local.is_relative() && local.exists() => std::path::absolute(local)
                .ok()
                .and_then(|a| a.to_str().map(str::to_owned))
                .filter(|abs| matches!(Location::parse(abs), Location::Local(_))),
            _ => None,
        }
    };
    let trimmed = path.trim();
    if let Some(rest) = path.get(..7).filter(|p| p.eq_ignore_ascii_case("NETCDF:")).map(|_| &path[7..]) {
        let parsed = if let Some(quoted) = rest.strip_prefix('"') { quoted.split_once("\":") } else { rest.rsplit_once(':') };
        if let Some((file, var)) = parsed {
            if let Some(abs) = absolutize_local(file) {
                if !abs.contains("\":") {
                    return (format!("{}\"{abs}\":{var}", &path[..7]), true);
                }
                if !abs.starts_with('"') && !var.contains(':') {
                    return (format!("{}{abs}:{var}", &path[..7]), true);
                }
                return (path.to_owned(), false);
            }
            return (path.to_owned(), !is_relative_local(file));
        }
    } else if let Some(rest) = path.get(..5).filter(|p| p.eq_ignore_ascii_case("HDF5:")).map(|_| &path[5..]) {
        let parsed = if let Some(quoted) = rest.strip_prefix('"') {
            quoted.split_once("\":")
        } else {
            rest.find(":/").map(|at| (&rest[..at], &rest[at + 1..]))
        };
        if let Some((file, dataset)) = parsed {
            if let Some(abs) = absolutize_local(file) {
                if !abs.contains("\":") {
                    return (format!("{}\"{abs}\":{dataset}", &path[..5]), true);
                }
                if !abs.starts_with('"') && !abs.contains(":/") && dataset.starts_with('/') {
                    return (format!("{}{abs}:{dataset}", &path[..5]), true);
                }
                return (path.to_owned(), false);
            }
            return (path.to_owned(), !is_relative_local(file));
        }
    } else if let Some((prefix, file, selector)) = crate::drivers::hdf4_name_parts(path) {
        return match absolutize_local(file) {
            Some(abs) if abs.contains('"') => (path.to_owned(), false),
            Some(abs) => (format!("{prefix}\"{abs}\"{selector}"), true),
            None => (path.to_owned(), !is_relative_local(file)),
        };
    } else if let Some(name) = trimmed.get(..9).filter(|p| p.eq_ignore_ascii_case("ICECHUNK:")).map(|_| &trimmed[9..]) {
        let (repository, revision) = name.rfind('?').map_or((name, ""), |at| name.split_at(at));
        return match absolutize_local(repository) {
            Some(abs) => (format!("{}{abs}{revision}", &trimmed[..9]), true),
            None => (path.to_owned(), !is_relative_local(repository)),
        };
    } else if let Some((repository, array)) = trimmed
        .get(..5)
        .filter(|p| p.eq_ignore_ascii_case("ZARR:"))
        .and_then(|_| trimmed[5..].strip_prefix("\"/vsiicechunk/{")?.split_once("}\""))
    {
        let repository = strip_icechunk_prefix(repository);
        let (name, reopens) = absolutize_reader_path(&format!("ICECHUNK:{repository}"));
        return (format!("{}\"/vsiicechunk/{{{}}}\"{array}", &trimmed[..5], &name[9..]), reopens);
    } else if let Some(rest) = trimmed.get(..5).filter(|p| p.eq_ignore_ascii_case("ZARR:")).map(|_| &trimmed[5..])
        && !rest.is_empty()
    {
        let prefix = &trimmed[..5];
        if let Some(quoted) = rest.strip_prefix('"') {
            if let Some((store, after)) = quoted.split_once('"') {
                if let Some(abs) = absolutize_local(store) {
                    if !abs.contains('"') {
                        return (format!("{prefix}\"{abs}\"{after}"), true);
                    }
                    return (path.to_owned(), false);
                }
                return (path.to_owned(), !is_relative_local(store));
            }
        } else {
            let (store, array) = if matches!(Location::parse(rest), Location::Local(p) if is_existing_zarr_store(&p)) {
                (rest, None)
            } else {
                split_unquoted_zarr(rest)
            };
            let suffix = array.map_or(String::new(), |a| format!(":{a}"));
            if let Some(abs) = absolutize_local(store) {
                let unquoted = format!("{abs}{suffix}");
                if !abs.starts_with('"') && split_unquoted_zarr(&unquoted) == (abs.as_str(), array) {
                    return (format!("{prefix}{unquoted}"), true);
                }
                if !abs.contains('"') {
                    return (format!("{prefix}\"{abs}\"{suffix}"), true);
                }
                return (path.to_owned(), false);
            }
            return (path.to_owned(), !is_relative_local(store));
        }
    } else if let Some(rest) = path.get(..5).filter(|p| p.eq_ignore_ascii_case("GPKG:")).map(|_| &path[5..]) {
        let parsed = if let Some(quoted) = rest.strip_prefix('"') { quoted.split_once("\":") } else { rest.rsplit_once(':') };
        if let Some((file, table)) = parsed
            && !file.is_empty()
            && !table.is_empty()
        {
            if let Some(abs) = absolutize_local(file) {
                if table.contains(':') {
                    return if abs.contains('"') { (path.to_owned(), false) } else { (format!("{}\"{abs}\":{table}", &path[..5]), true) };
                }
                return (format!("{}{abs}:{table}", &path[..5]), true);
            }
            return (path.to_owned(), !is_relative_local(file));
        }
    } else if let Some(file) = path.get(..4).filter(|p| p.eq_ignore_ascii_case("GTI:")).map(|_| &path[4..]) {
        if let Some(abs) = absolutize_local(file) {
            return (format!("{}{abs}", &path[..4]), true);
        }
        return (path.to_owned(), !is_relative_local(file));
    } else if let Some(rest) = trimmed.strip_prefix("STACTA:") {
        if let Some(quoted) = rest.strip_prefix('"') {
            if let Some((item, after)) = quoted.split_once('"') {
                if let Some(abs) = absolutize_local(item) {
                    if !abs.contains('"') {
                        return (format!("STACTA:\"{abs}\"{after}"), true);
                    }
                    return (path.to_owned(), false);
                }
                return (path.to_owned(), !is_relative_local(item));
            }
        } else if rest.contains("://") {
            return (path.to_owned(), !is_relative_local(rest));
        } else {
            let (item, tail) = rest.split_once(':').map_or((rest, ""), |(i, t)| (i, t));
            if let Some(abs) = absolutize_local(item) {
                if !abs.contains('"') {
                    return (if tail.is_empty() { format!("STACTA:\"{abs}\"") } else { format!("STACTA:\"{abs}\":{tail}") }, true);
                }
                return (path.to_owned(), false);
            }
            return (path.to_owned(), !is_relative_local(item));
        }
    } else if let Some(rest) = trimmed.strip_prefix("STACIT:").or_else(|| trimmed.strip_prefix("stacit:")) {
        let prefix = &trimmed[..7];
        let (src, tail, quoted) = split_stac_source(rest, true);
        if let Some(abs) = absolutize_local(src) {
            if !abs.contains('"') {
                return (
                    match (quoted, tail) {
                        (true, Some(after)) => format!("{prefix}\"{abs}\"{after}"),
                        (false, Some(t)) => format!("{prefix}\"{abs}\":{t}"),
                        _ => format!("{prefix}\"{abs}\""),
                    },
                    true,
                );
            }
            return (path.to_owned(), false);
        }
        return (path.to_owned(), !is_relative_local(src));
    } else if let Some(rest) = trimmed.strip_prefix("STAC:").or_else(|| trimmed.strip_prefix("stac:")) {
        let prefix = &trimmed[..5];
        let (src, tail, quoted) = split_stac_source(rest, false);
        if let Some(abs) = absolutize_local(src) {
            if !abs.contains('"') {
                return (
                    match (quoted, tail) {
                        (true, Some(after)) => format!("{prefix}\"{abs}\"{after}"),
                        (false, Some(t)) => format!("{prefix}\"{abs}\":{t}"),
                        _ => format!("{prefix}\"{abs}\""),
                    },
                    true,
                );
            }
            return (path.to_owned(), false);
        }
        return (path.to_owned(), !is_relative_local(src));
    } else {
        let lower = trimmed.to_ascii_lowercase();
        for ext in [".json!", ".geojson!"] {
            if let Some(i) = lower.find(ext) {
                let (item, asset) = (&trimmed[..i + ext.len() - 1], &trimmed[i + ext.len()..]);
                if !asset.is_empty() && !asset.contains('/') {
                    if let Some(abs) = absolutize_local(item) {
                        if !abs.contains('!') {
                            return (format!("{abs}!{asset}"), true);
                        }
                        return (path.to_owned(), false);
                    }
                    return (path.to_owned(), !is_relative_local(item));
                }
            }
        }
    }
    if let Some(abs) = absolutize_local(path) {
        return (abs, true);
    }
    // A member of a relative local zip archive (`data.zip!x.tif`, `/vsizip/data.zip/x.tif`): the
    // archive is pinned, the member kept, when the result still names the same member.
    let pin_archive = |archive: &str, rebuild: &dyn Fn(&str) -> String| -> Option<String> {
        let local = Path::new(archive);
        if !local.is_relative() || !local.is_file() {
            return None;
        }
        let abs = std::path::absolute(local).ok()?.to_str()?.to_owned();
        let pinned = rebuild(&abs);
        let same = match (Location::parse(&pinned), Location::parse(path)) {
            (Location::Zip { archive: a, inner: ia }, Location::Zip { inner: ib, .. }) => {
                matches!(*a, Location::Local(ref l) if l.to_str() == Some(abs.as_str())) && ia == ib
            }
            _ => false,
        };
        same.then_some(pinned)
    };
    if let Some(rest) = path.strip_prefix("/vsizip/")
        && !rest.starts_with(['/', '{'])
        && let Some(at) = rest.find(".zip/")
        && let Some(pinned) = pin_archive(&rest[..at + 4], &|abs| format!("/vsizip/{abs}{}", &rest[at + 4..]))
    {
        return (pinned, true);
    }
    if !path.starts_with("/vsi")
        && let Some((archive, member)) = path.split_once(".zip!")
        && let Some(pinned) = pin_archive(&format!("{archive}.zip"), &|abs| format!("{abs}!{member}"))
    {
        return (pinned, true);
    }
    (path.to_owned(), !is_relative_local(path))
}

#[cfg(test)]
mod tests {

    /// Names that do not depend on the working directory are kept as given and may be reopened;
    /// relative local names are covered by the Python spare-reader tests, which change directory.
    #[test]
    fn absolutize_reader_path_keeps_names_independent_of_the_working_directory() {
        // `/data` depends on the current drive on Windows: a name there needs one.
        let root = if cfg!(windows) { "C:/data" } else { "/data" };
        let (netcdf, hdf5) = (format!("NETCDF:\"{root}/cube.nc\":v"), format!("HDF5:\"{root}/a.h5\"://d"));
        for name in ["https://example.com/a.tif", "/vsicurl/https://example.com/a.tif", &netcdf, &hdf5] {
            assert_eq!(absolutize_reader_path(name), (name.to_owned(), true), "{name}");
        }
    }

    /// A member of a relative zip archive is pinned to the archive's absolute path, in both the
    /// `.zip!` and `/vsizip/` forms; a missing archive cannot be pinned.
    #[test]
    fn absolutize_reader_path_pins_the_archive_of_a_relative_zip_member() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("data.zip");
        std::fs::write(&archive, b"PK").unwrap();
        // A temporary directory on another drive than the working directory has no relative name.
        let Some(rel) = pathdiff_relative(&archive) else { return };
        // Made absolute as given: `..` components are kept, which name the same file.
        let abs = std::path::absolute(&rel).unwrap().to_str().unwrap().to_owned();
        let bang = format!("{}!x.tif", rel.to_str().unwrap());
        assert_eq!(absolutize_reader_path(&bang), (format!("{abs}!x.tif"), true));
        let vsi = format!("/vsizip/{}/sub/x.tif", rel.to_str().unwrap());
        assert_eq!(absolutize_reader_path(&vsi), (format!("/vsizip/{abs}/sub/x.tif"), true));
        assert_eq!(absolutize_reader_path("missing-terrio-archive.zip!x.tif"), ("missing-terrio-archive.zip!x.tif".to_owned(), false));
    }

    /// `path` relative to the working directory, through `..` components (the test cannot change
    /// the working directory, which the other tests share).
    fn pathdiff_relative(path: &Path) -> Option<PathBuf> {
        let cwd = std::env::current_dir().unwrap();
        let path = std::path::absolute(path).unwrap();
        let common = cwd.components().zip(path.components()).take_while(|(a, b)| a == b).count();
        if common == 0 || (cfg!(windows) && common == 1) {
            return None;
        }
        let mut rel = PathBuf::new();
        for _ in cwd.components().skip(common) {
            rel.push("..");
        }
        for c in path.components().skip(common) {
            rel.push(c);
        }
        Some(rel)
    }
    #[cfg(remote)]
    #[test]
    fn remote_download_names_are_portable_single_components() {
        for (input, expected) in [
            (r"C:\Users\Public\map.gpkg", "map.gpkg"),
            (r"..\..\map.gpkg", "map.gpkg"),
            (r"\server\share\map.gpkg", "map.gpkg"),
            ("C:map.gpkg", "map.gpkg"),
            ("map:stream.gpkg", "stream.gpkg"),
            ("..", "download"),
            (".", "download"),
            ("", "download"),
            ("NUL.gpkg", "download-NUL.gpkg"),
            ("COM1.tif", "download-COM1.tif"),
            ("COM¹.tif", "download-COM¹.tif"),
            ("CONIN$", "download-CONIN$"),
            ("normal.gpkg", "normal.gpkg"),
        ] {
            let name = download_file_name(input);
            assert_eq!(name, expected, "{input}");
            assert_eq!(Path::new(&name).components().count(), 1);
            assert!(!Path::new(&name).is_absolute());
        }
        for input in [r"https://example.test/..\..\map.gpkg", r"s3://bucket/C:\Users\map.gpkg"] {
            let location = Location::parse(input);
            assert_eq!(download_file_name(&location.file_name()), "map.gpkg");
        }
    }

    #[cfg(remote)]
    #[test]
    fn remote_downloads_stay_in_their_owned_directory() {
        use std::io::{BufRead, BufReader};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let worker = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            loop {
                line.clear();
                if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                    break;
                }
            }
            let data = br#"{"type":"FeatureCollection","features":[]}"#;
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", data.len()).unwrap();
            stream.write_all(data).unwrap();
        });
        let location = Location::Url(format!(r"http://{address}/C:\Users\Public\outside.geojson"));
        let local = download(&location).unwrap();
        let root = local._temp.as_ref().unwrap().path().canonicalize().unwrap();
        assert!(local.path().canonicalize().unwrap().starts_with(root));
        assert_eq!(local.path().file_name().unwrap(), "outside.geojson");
        assert!(std::fs::read(local.path()).unwrap().starts_with(b"{\"type\""));
        worker.join().unwrap();
    }

    #[test]
    fn local_paths_are_not_gdal_names() {
        for name in [
            "",
            "missing.tif",
            "/tmp/missing.tif",
            r"C:\data\missing.tif",
            "C:/data/missing.tif",
            "C:missing.tif",
            r"\\?\C:\data\missing.tif",
            r"\\server\share\missing.tif",
            r"\\?\UNC\server\share\missing.tif",
        ] {
            assert!(!super::is_gdal_name(name), "{name}");
        }
    }

    #[test]
    fn vsi_schemes_and_subdatasets_are_gdal_names() {
        for name in [
            "/vsimem/example.grb",
            "/vsizip/archive.zip/image.tif",
            "/vsis3/bucket:key.tif",
            "gdal:missing.tif",
            "GDAL:C:/data/input.tif",
            "HDF5:\"C:/data/input.h5\"://dataset",
            "https://example.com/input.tif",
            "s3://bucket/missing.tif",
            "é:input.tif",
        ] {
            assert!(super::is_gdal_name(name), "{name}");
        }
    }

    #[test]
    fn query_component_escapes_require_two_hex_digits() {
        assert_eq!(super::decode_query_component("%+1-%G0-%1-%"), "% 1-%G0-%1-%");
        assert_eq!(super::decode_query_component("%2b%20%41"), "+ A");
    }

    use super::*;

    /// The URL an `az://` path resolves to under the options GDAL 3.12.1 reads
    /// (`port/cpl_azure.cpp`), with the token marker, if any test set a token, left out.
    fn azure_url(options: &[(&str, &str)], path: &str) -> String {
        crate::config::push_scope(options.iter().map(|(k, v)| (k.to_string(), Some(v.to_string()))).collect());
        let location = Location::parse(path);
        crate::config::pop_scope();
        match location {
            Location::Url(url) => url.trim_start_matches(crate::http::azure_bearer_prefix()).to_string(),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn azure_endpoint_options_build_gdals_url() {
        let account = [("AZURE_STORAGE_ACCOUNT", "acct")];
        assert_eq!(azure_url(&account, "/vsiaz/c/d/b.tif"), "https://acct.blob.core.windows.net/c/d/b.tif");
        let http = [("AZURE_STORAGE_ACCOUNT", "acct"), ("CPL_AZURE_USE_HTTPS", "NO")];
        assert_eq!(azure_url(&http, "/vsiaz/c/b.tif"), "http://acct.blob.core.windows.net/c/b.tif");
        let azurite = [("AZURE_STORAGE_ACCOUNT", "acct"), ("CPL_AZURE_ENDPOINT", "http://127.0.0.1:10000/devstoreaccount1/")];
        assert_eq!(azure_url(&azurite, "/vsiaz/c/b.tif"), "http://127.0.0.1:10000/devstoreaccount1/c/b.tif");
        let cs = [
            ("AZURE_STORAGE_ACCOUNT", "acct"),
            ("CPL_AZURE_ENDPOINT", "http://ignored.example"),
            ("AZURE_STORAGE_CONNECTION_STRING", "DefaultEndpointsProtocol=http;AccountName=a;BlobEndpoint=http://127.0.0.1:9/a;"),
        ];
        assert_eq!(azure_url(&cs, "/vsiaz/c/b.tif"), "http://127.0.0.1:9/a/c/b.tif", "BlobEndpoint wins");
    }

    /// `CPL_AZURE_USE_HTTPS` turns HTTPS off for GDAL's false words alone, after trimming: an
    /// unknown or blank value keeps it.
    #[test]
    fn azure_uses_https_unless_told_not_to() {
        let scheme = |value: Option<&str>| {
            let url = azure_endpoint_with("acct", &|key| if key == "CPL_AZURE_USE_HTTPS" { value.map(Into::into) } else { None });
            url.split("://").next().unwrap().to_string()
        };
        for value in ["NO", "false", "Off", "0", " no "] {
            assert_eq!(scheme(Some(value)), "http", "{value:?}");
        }
        for value in [None, Some("YES"), Some("1"), Some("n"), Some("never"), Some(""), Some("  ")] {
            assert_eq!(scheme(value), "https", "{value:?}");
        }
    }

    /// Catches a name written as a location that terrio reads as a local path (a URL whose scheme
    /// it does not read, a `/vsi` name, an `az://` location it refuses), bare or in a subdataset
    /// name, shown with its credentials, and a local file name shown other than as given, `?` and
    /// `#` included.
    #[test]
    fn local_paths_are_shown_as_given_and_locations_without_credentials() {
        for (path, shown) in [
            ("gcs://bucket/a.tif?X-Goog-Signature=FAKE", "gcs://bucket/a.tif?<redacted>"),
            ("ftp://user:FAKE@127.0.0.1/a.tif", "ftp://127.0.0.1/a.tif"),
            ("/vsis3_streaming/bucket/a.tif?X-Amz-Signature=FAKE", "/vsis3_streaming/bucket/a.tif?<redacted>"),
            ("/vsicurl_streaming/https://example.com/a.tif?x=FAKE", "/vsicurl_streaming/https://example.com/a.tif?<redacted>"),
            ("/vsicurl/https://user:FAKE@example.com/a.tif", "/vsicurl/https://example.com/a.tif"),
            ("/vsizip/archive.zip?sig=FAKE/a.tif", "/vsizip/archive.zip?<redacted>"),
            ("/vsizip/data/archive.zip/cut?token=literal.tif", "/vsizip/data/archive.zip/cut?token=literal.tif"),
            ("ept:///vsizip/{/tmp/a.zip}/cut?token=literal/ept.json", "ept:///vsizip/{/tmp/a.zip}/cut?token=literal/ept.json"),
            ("ept:///vsizip/{/tmp/a{b.zip}/cut?token=literal/ept.json", "ept:///vsizip/{/tmp/a{b.zip}/cut?token=literal/ept.json"),
            (
                "ept:///vsizip/{https://user:FAKE@example.com/a.zip?sig=FAKE}/cut?token=literal/ept.json",
                "ept:///vsizip/{https://example.com/a.zip?<redacted>",
            ),
            ("/vsizip/https://user:FAKE@example.com/a.zip/member.tif?sig=FAKE", "/vsizip/https://example.com/a.zip/member.tif?<redacted>"),
            ("ept://user:FAKE@example.com/ept.json?sig=FAKE", "ept://example.com/ept.json?<redacted>"),
            ("/vsisubfile/0_10,/tmp/cut?token=literal.tif", "/vsisubfile/0_10,/tmp/cut?token=literal.tif"),
            (
                "/vsisubfile/0_10,/vsicurl/https://example.com/a.tif?sig=FAKE",
                "/vsisubfile/0_10,/vsicurl/https://example.com/a.tif?<redacted>",
            ),
            ("/vsis3/user:FAKE@bucket/a.tif", "/vsis3/bucket/a.tif"),
            ("/vsiaz_streaming/user:FAKE@container/a.tif", "/vsiaz_streaming/container/a.tif"),
            ("NETCDF:\"/vsigs/user:FAKE@bucket/a.nc\":var", "NETCDF:\"/vsigs/bucket/a.nc\":var"),
            ("data/vsis3/a@b/c.tif", "data/vsis3/a@b/c.tif"),
            ("/vsi?token=literal.tif", "/vsi?token=literal.tif"),
            ("/vsi/cut?token=literal.tif", "/vsi/cut?token=literal.tif"),
            ("/vsi-data/cut?token=literal.tif", "/vsi-data/cut?token=literal.tif"),
            ("data/cut?token=literal.tif", "data/cut?token=literal.tif"),
            ("/data/cut#sig=literal.tif", "/data/cut#sig=literal.tif"),
            ("C://data/cut#sig=literal.tif", "C://data/cut#sig=literal.tif"),
            (".a://b?sig=literal.tif", ".a://b?sig=literal.tif"),
            ("data/a://b?sig=literal.tif", "data/a://b?sig=literal.tif"),
            ("NETCDF:\"gcs://bucket/a.nc?X-Goog-Signature=FAKE\":var", "NETCDF:\"gcs://bucket/a.nc?<redacted>"),
            ("HDF5:\"ftp://user:FAKE@127.0.0.1/a.h5\"://var", "HDF5:\"ftp://127.0.0.1/a.h5\"://var"),
            ("ZARR:\"/vsis3_streaming/bucket/a.zarr?X-Amz-Signature=FAKE\"", "ZARR:\"/vsis3_streaming/bucket/a.zarr?<redacted>"),
            ("GTIFF_DIR:1:gcs://bucket/a.tif?X-Goog-Signature=FAKE", "GTIFF_DIR:1:gcs://bucket/a.tif?<redacted>"),
            ("NETCDF:\"data/cut?token=literal.nc\":var", "NETCDF:\"data/cut?token=literal.nc\":var"),
            ("C:/vsis3_streaming/cut?sig=literal.tif", "C:/vsis3_streaming/cut?sig=literal.tif"),
            ("data/cut:gcs://b/cut?sig=literal.tif", "data/cut:gcs://b/cut?sig=literal.tif"),
        ] {
            assert_eq!(shown_local_path(path), shown, "{path}");
        }
        let refused = check_local_not_invalid_vsi(Path::new("az://UPPERCASE/c/a.tif?sv=2024&sig=FAKE")).unwrap_err().to_string();
        assert!(refused.starts_with("'az://UPPERCASE/c/a.tif?<redacted>' is not a valid "), "{refused}");
    }

    #[test]
    fn parses_locations() {
        assert_eq!(Location::parse("a/b.tif"), Location::Local("a/b.tif".into()));
        assert_eq!(Location::parse(" a/b.tif "), Location::Local(" a/b.tif ".into()));
        assert_eq!(Location::parse("/vsicurl/https://x.org/a.tif"), Location::Url("https://x.org/a.tif".into()));
        assert_eq!(Location::parse("gs://bucket/a.tif"), Location::Url("https://storage.googleapis.com/bucket/a.tif".into()));
        assert_eq!(url_origin("https://user@Example.org:443/a?b"), url_origin("https://example.org/c"));
        assert_ne!(url_origin("https://example.org:8443/a"), url_origin("https://example.org/a"));
        assert_ne!(url_origin("http://example.org/a"), url_origin("https://example.org/a"));
        assert_eq!(Location::parse("/vsis3/bucket/dir/a.tif"), Location::S3 { bucket: "bucket".into(), key: "dir/a.tif".into() });
        assert_eq!(Location::parse("s3://bucket/dir/a.tif").file_name(), "a.tif");
        assert_eq!(
            Location::parse("/vsizip/data/a.zip/dir/b.shp"),
            Location::Zip { archive: Box::new(Location::Local("data/a.zip".into())), inner: Some("dir/b.shp".into()) }
        );
        assert_eq!(
            Location::parse("https://x.org/a.zip"),
            Location::Zip { archive: Box::new(Location::Url("https://x.org/a.zip".into())), inner: None }
        );
        assert_eq!(
            Location::parse("data/a.zip!b.shp"),
            Location::Zip { archive: Box::new(Location::Local("data/a.zip".into())), inner: Some("b.shp".into()) }
        );
        assert_eq!(
            Location::parse("/vsizip//vsicurl/https://x.org/a.zip/b.shp"),
            Location::Zip { archive: Box::new(Location::Url("https://x.org/a.zip".into())), inner: Some("b.shp".into()) }
        );
        assert_eq!(
            Location::parse("/vsizip/{/data/x.zip.d/archive.bin}/dir/b.shp"),
            Location::Zip { archive: Box::new(Location::Local("/data/x.zip.d/archive.bin".into())), inner: Some("dir/b.shp".into()) }
        );
    }

    use std::io::Write;
    use zip::write::SimpleFileOptions;

    /// What a decoy member holds: corrupted after writing, so that reading it fails its CRC.
    const DECOY: &[u8] = b"a decoy member that is never to be read";

    /// Writes a zip archive of `(name, bytes, deflated)` members, plus a corrupt decoy, into a
    /// temporary directory.
    fn archive(members: &[(&str, &[u8], bool)]) -> (tempfile::TempDir, String) {
        let mut buf = std::io::Cursor::new(Vec::new());
        let mut zip = zip::ZipWriter::new(&mut buf);
        for (name, bytes, deflated) in members.iter().chain([&("decoy.bin", DECOY, false)]) {
            let method = if *deflated { zip::CompressionMethod::Deflated } else { zip::CompressionMethod::Stored };
            zip.start_file(*name, SimpleFileOptions::default().compression_method(method)).unwrap();
            zip.write_all(bytes).unwrap();
        }
        zip.finish().unwrap();
        let mut bytes = buf.into_inner();
        let at = bytes.windows(DECOY.len()).position(|w| w == DECOY).unwrap();
        bytes[at] ^= 0xFF;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.zip");
        std::fs::write(&path, bytes).unwrap();
        (dir, path.to_str().unwrap().to_string())
    }

    fn with_options<T>(options: &[(&str, &str)], f: impl FnOnce() -> T) -> T {
        crate::config::push_scope(options.iter().map(|(k, v)| (k.to_string(), Some(v.to_string()))).collect());
        let out = f();
        crate::config::pop_scope();
        out
    }

    #[test]
    fn rooted_members_resolve_to_their_extracted_copy() {
        let host = tempfile::tempdir().unwrap();
        let outside = host.path().join("outside.tif");
        std::fs::write(&outside, b"host").unwrap();
        for name in [outside.to_str().unwrap(), r"C:\Users\Public\outside.tif", r"\server\share\outside.tif"] {
            let (_dir, zip) = archive(&[(name, b"archive", false)]);
            let local = resolve(&zip).unwrap();
            assert_eq!(std::fs::read(local.path()).unwrap(), b"archive");
            assert_ne!(local.path(), outside);
            assert_eq!(std::fs::read(&outside).unwrap(), b"host");
        }
    }

    #[test]
    fn extracted_store_members_cannot_alias_one_another() {
        let (_dir, zip) = archive(&[("s.zarr/.zgroup", b"{}", false), ("s.zarr/a", b"first", false), ("s.zarr/./a", b"second", false)]);
        assert!(resolve(&zip).unwrap_err().to_string().contains("same extracted path"));
        let (_dir, zip) = archive(&[("/s.zarr/.zgroup", b"{}", false), ("/s.zarr/a/0", b"chunk", false)]);
        let local = resolve(&zip).unwrap();
        assert_eq!(std::fs::read(local.path().join("a/0")).unwrap(), b"chunk");
    }

    fn files_under(dir: &Path) -> Vec<String> {
        let mut out = Vec::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(&d).unwrap() {
                let p = e.unwrap().path();
                if p.is_dir() {
                    stack.push(p);
                } else {
                    out.push(p.strip_prefix(dir).unwrap().to_str().unwrap().replace('\\', "/"));
                }
            }
        }
        out.sort();
        out
    }

    /// Finding 7: extracting the whole archive would read the decoy and fail its CRC (or fill the
    /// disk with what else the archive holds); only the member and its sidecars are read.
    #[test]
    fn reads_only_the_member_and_its_sidecars() {
        let tif = vec![7u8; 5000];
        let (_d, zip) = archive(&[
            ("dir/a.tif", &tif, true),
            ("dir/A.TFW", b"1\n0\n0\n-1\n0\n0\n", false),
            ("dir/a.tif.aux.xml", b"<PAMDataset/>", true),
            ("dir/ab.tif", b"not a sidecar", false),
            ("other/a.tfw", b"another directory", false),
        ]);
        for path in [format!("/vsizip/{zip}/dir/a.tif"), format!("/vsizip/{{{zip}}}/dir/a.tif"), format!("{zip}!dir/a.tif")] {
            let local = resolve(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
            assert_eq!(std::fs::read(local.path()).unwrap(), tif, "{path}");
            let root = local.path().parent().unwrap().parent().unwrap();
            assert_eq!(files_under(root), ["dir/A.TFW", "dir/a.tif", "dir/a.tif.aux.xml"], "{path}");
        }
        let err = resolve(&format!("/vsizip/{zip}/decoy.bin")).unwrap_err().to_string();
        assert!(err.contains("checksum") || err.contains("CRC"), "the decoy is corrupt: {err}");
        let err = resolve(&format!("/vsizip/{zip}/../a.zip")).unwrap_err();
        assert!(matches!(&err, Error::Io(e) if e.kind() == std::io::ErrorKind::NotFound), "{err}");
    }

    #[test]
    fn reads_a_directory_member_and_the_main_dataset() {
        let (_d, zip) = archive(&[("store.zarr/.zgroup", b"{}", true), ("store.zarr/b/0.0", &[1, 2, 3], false), ("x.json", b"{}", true)]);
        let local = resolve(&format!("/vsizip/{zip}/store.zarr")).unwrap();
        assert_eq!(files_under(local.path()), [".zgroup", "b/0.0"]);
        // The archive alone: its main dataset (a shapefile before a Zarr store or a JSON file).
        let (_d, zip) = archive(&[("b.shp", b"shp", true), ("b.dbf", b"dbf", false), ("b.prj", b"prj", true), ("x.json", b"{}", true)]);
        let local = resolve(&zip).unwrap();
        assert_eq!(local.path().file_name().unwrap(), "b.shp");
        assert_eq!(files_under(local.path().parent().unwrap()), ["b.dbf", "b.prj", "b.shp"]);
        assert_eq!(Location::parse(&zip).dataset_name(), "b.shp");
    }

    /// Catches the private copy `member_probe` makes of a directory member's Zarr metadata, for
    /// identifying it, being written outside its directory when the member's name ends in `..`:
    /// no copy is made then, as one is for a store.
    #[cfg(feature = "zarr")]
    #[test]
    fn a_member_probe_copies_nothing_outside_its_own_directory() {
        let (_d, zip) = archive(&[("x/../.zarray", b"{}", false), ("store/.zarray", b"{}", false)]);
        let probe = member_probe(&Location::parse(&format!("/vsizip/{zip}/x/..")), 16).unwrap();
        assert!(probe.file.is_none() && probe.copy.is_none());
        let probe = member_probe(&Location::parse(&format!("/vsizip/{zip}/store")), 16).unwrap();
        assert!(probe.copy.is_some_and(|copy| crate::drivers::zarr::is_zarr(copy.path())));
    }

    /// Catches `member_head` creating a private copy on disk for sidecars or Zarr directories
    /// when only a member's prefix bytes are needed (for example, in `remote_may_be_vrt`).
    #[test]
    fn member_head_reads_prefix_without_copying_sidecars() {
        let (_d, zip) = archive(&[("data.img", b"<VRTDataset>", false), ("data.hdr", b"ENVI\n", false), ("store/.zarray", b"{}", false)]);
        let file_loc = Location::parse(&format!("/vsizip/{zip}/data.img"));
        let head_probe = probe_location(&file_loc, 4, false).unwrap();
        assert_eq!(head_probe.file.as_ref().map(|f| f.head.as_slice()), Some(b"<VRT".as_slice()));
        assert!(head_probe.copy.is_none());
        assert_eq!(member_head(&file_loc, 4).as_deref(), Some(b"<VRT".as_slice()));

        let dir_loc = Location::parse(&format!("/vsizip/{zip}/store"));
        let dir_probe = probe_location(&dir_loc, 4, false).unwrap();
        assert!(dir_probe.file.is_none() && dir_probe.copy.is_none());
        assert!(member_head(&dir_loc, 4).is_none());
    }

    /// Catches a temporary directory that cannot be made discarding the main member's prefix, so
    /// a VRT named `data.tif` beside a `.hdr` passed `check_drivers(path, ["GTiff"])`.
    #[test]
    fn member_probe_keeps_prefix_when_the_temporary_directory_is_missing() {
        let vrt = b"<VRTDataset rasterXSize=\"1\" rasterYSize=\"1\"></VRTDataset>";
        let (d, zip) = archive(&[("data.tif", vrt, false), ("data.hdr", b"ENVI\n", false)]);
        let path = format!("/vsizip/{zip}/data.tif");
        let missing = d.path().join("missing");
        with_options(&[("TERRIO_TMPDIR", missing.to_str().unwrap())], || {
            let err = crate::formats::check_drivers(&path, &["GTiff".to_string()]).unwrap_err().to_string();
            assert!(err.contains("holds VRT data"), "{err}");
        });
    }

    /// Catches a sidecar failing size, ratio, or cumulative-budget limits discarding the main
    /// member's prefix (letting a VRT named `data.tif` pass `check_drivers(path, ["GTiff"])`),
    /// and verifies the sidecar copy enforces one cumulative `TERRIO_ZIP_MAX_SIZE` budget across
    /// the main member and all copied `.hdr` sidecars.
    #[test]
    fn member_probe_keeps_prefix_when_sidecar_fails_limits_and_enforces_cumulative_budget() {
        let vrt = b"<VRTDataset rasterXSize=\"1\" rasterYSize=\"1\"></VRTDataset>";
        let gtiff = vec!["GTiff".to_string()];

        // 1. Oversized single `.hdr` sidecar exceeds `TERRIO_ZIP_MAX_SIZE`.
        let big_hdr = vec![b' '; 2048];
        let (_d1, zip1) = archive(&[("data.tif", vrt, false), ("data.hdr", &big_hdr, false)]);
        let path1 = format!("/vsizip/{zip1}/data.tif");
        with_options(&[("TERRIO_ZIP_MAX_SIZE", "1000")], || {
            let probe = member_probe(&Location::parse(&path1), 1024).unwrap();
            assert_eq!(probe.file.as_ref().map(|f| f.head.as_slice()), Some(vrt.as_slice()));
            assert!(probe.copy.is_none(), "oversized sidecar is not copied");
            assert_eq!(crate::formats::identify(&path1).by_content.as_deref(), Some("VRT"));
            let err = crate::formats::check_drivers(&path1, &gtiff).unwrap_err().to_string();
            assert!(err.contains("holds VRT data"), "{err}");
        });

        // 2. High-ratio compressed `.hdr` sidecar exceeds `TERRIO_ZIP_MAX_RATIO`.
        let bomb_hdr = vec![0u8; 64 * 1024];
        let (_d2, zip2) = archive(&[("data.tif", vrt, false), ("data.hdr", &bomb_hdr, true)]);
        let path2 = format!("/vsizip/{zip2}/data.tif");
        with_options(&[("TERRIO_ZIP_MAX_RATIO", "10")], || {
            let probe = member_probe(&Location::parse(&path2), 1024).unwrap();
            assert_eq!(probe.file.as_ref().map(|f| f.head.as_slice()), Some(vrt.as_slice()));
            assert!(probe.copy.is_none(), "high-ratio sidecar is not copied");
            let err = crate::formats::check_drivers(&path2, &gtiff).unwrap_err().to_string();
            assert!(err.contains("holds VRT data"), "{err}");
        });

        // 3. Multiple `.hdr` sidecars each under `TERRIO_ZIP_MAX_SIZE`, but cumulatively over it
        //    (including the main member's declared size).
        let hdr1 = vec![b'a'; 400];
        let hdr2 = vec![b'b'; 400];
        let (_d3, zip3) = archive(&[("data.tif", vrt, false), ("data.1.hdr", &hdr1, false), ("data.2.hdr", &hdr2, false)]);
        let path3 = format!("/vsizip/{zip3}/data.tif");
        let total = vrt.len() + hdr1.len() + hdr2.len();
        let just_under = (total - 1).to_string();
        let exact = total.to_string();
        with_options(&[("TERRIO_ZIP_MAX_SIZE", &just_under)], || {
            let probe = member_probe(&Location::parse(&path3), 1024).unwrap();
            assert_eq!(probe.file.as_ref().map(|f| f.head.as_slice()), Some(vrt.as_slice()));
            assert!(probe.copy.is_none(), "cumulative budget stops sidecar copy");
            let err = crate::formats::check_drivers(&path3, &gtiff).unwrap_err().to_string();
            assert!(err.contains("holds VRT data"), "{err}");
        });
        with_options(&[("TERRIO_ZIP_MAX_SIZE", &exact)], || {
            let probe = member_probe(&Location::parse(&path3), 1024).unwrap();
            assert_eq!(probe.file.as_ref().map(|f| f.head.as_slice()), Some(vrt.as_slice()));
            assert!(probe.copy.is_some(), "sidecars copy when cumulative total fits the budget");
        });
    }

    /// Catches Zarr root metadata under normalized paths (`store.tif/./.zarray`) being missed by
    /// `member_probe` and `identify` while `extract_from` normalizes them into a Zarr store, and
    /// verifies traversal and collision refusals match extraction.
    #[cfg(feature = "zarr")]
    #[test]
    fn member_probe_normalizes_zarr_paths_and_preserves_traversal_and_collision_refusals() {
        let (_d, zip) = archive(&[
            ("store.tif/./.zarray", b"{}", false),
            ("dup.tif/.zarray", b"{}", false),
            ("dup.tif/./.zarray", b"{}", false),
            ("esc.tif/sub/../.zarray", b"{}", false),
        ]);
        let store_path = format!("/vsizip/{zip}/store.tif");
        let probe = member_probe(&Location::parse(&store_path), 16).unwrap();
        assert!(probe.copy.is_some_and(|copy| crate::drivers::zarr::is_zarr(copy.path())));
        assert_eq!(crate::formats::identify(&store_path).by_content.as_deref(), Some("ZARR"));
        let err = crate::formats::check_drivers(&store_path, &["GTiff".to_string()]).unwrap_err().to_string();
        assert!(err.contains("holds ZARR data"), "{err}");

        // Destination collision and parent-traversal entries remain refused as in extraction.
        for bad in ["dup.tif", "esc.tif"] {
            let bad_path = format!("/vsizip/{zip}/{bad}");
            assert!(resolve(&bad_path).is_err(), "{bad} must be refused by extraction");
            let probe = member_probe(&Location::parse(&bad_path), 16).unwrap();
            assert!(probe.copy.is_none(), "{bad} must not produce a Zarr probe copy");
        }
    }

    /// Verifies `probe_from` normalizes inner names with `trim_end_matches('/')`, matching
    /// `extract_from` rather than trimming leading slashes.
    #[test]
    fn member_probe_normalizes_inner_name_as_extraction_does() {
        let (_d, zip) = archive(&[("data.img", b"<VRTDataset>", false)]);
        let read_probe = |inner: &str| {
            let file = std::io::BufReader::new(std::fs::File::open(&zip).unwrap());
            probe_from(file, Some(inner), 16, true).unwrap()
        };
        assert!(read_probe("data.img/").file.is_some(), "trailing slash is trimmed");
        assert!(read_probe("/data.img").file.is_none(), "leading slash is not trimmed, matching extract_from");
    }

    /// A member whose compression ratio is above the limit is refused before it is
    /// read; a member declaring more than deflate can reach is refused by default, as by GDAL.
    #[test]
    fn a_zip_bomb_is_refused() {
        let zeros = vec![0u8; 1 << 20];
        let (_d, zip) = archive(&[("bomb.tif", &zeros, true)]);
        let path = format!("/vsizip/{zip}/bomb.tif");
        let err = with_options(&[("TERRIO_ZIP_MAX_RATIO", "100")], || resolve(&path)).unwrap_err().to_string();
        assert!(err.contains("ratio"), "{err}");
        assert_eq!(std::fs::read(resolve(&path).unwrap().path()).unwrap().len(), 1 << 20, "under the default ratio");
        // A central directory claiming 2^31 bytes for the same 1 KiB of deflate.
        let mut bytes = std::fs::read(&zip).unwrap();
        let cd = bytes.windows(4).position(|w| w == b"PK\x01\x02").unwrap();
        bytes[cd + 24..cd + 28].copy_from_slice(&(1u32 << 31).to_le_bytes());
        std::fs::write(&zip, bytes).unwrap();
        let err = resolve(&path).unwrap_err().to_string();
        assert!(err.contains("ratio"), "{err}");
    }

    #[test]
    fn zip_limits_and_symlinks() {
        let (_d, zip) = archive(&[("a.tif", &[1u8; 2000], false), ("b.tif", b"b", false), ("c.tif", b"c", false)]);
        let path = format!("/vsizip/{zip}/a.tif");
        let err = with_options(&[("TERRIO_ZIP_MAX_ENTRIES", "3")], || {
            let result = resolve(&path);
            #[cfg(feature = "gdal")]
            let result = crate::dataset::gdal_fallback(&path, result, |_| panic!("archive entry budget retried through GDAL"));
            result
        })
        .unwrap_err();
        assert!(matches!(&err, Error::ResourceLimit(message) if message.contains("4 entries")), "{err}");
        let err = with_options(&[("TERRIO_ZIP_MAX_SIZE", "1999")], || resolve(&path)).unwrap_err().to_string();
        assert!(err.contains("TERRIO_ZIP_MAX_SIZE"), "{err}");
        assert!(with_options(&[("TERRIO_ZIP_MAX_ENTRIES", "4"), ("TERRIO_ZIP_MAX_SIZE", "2000")], || resolve(&path)).is_ok());

        let mut buf = std::io::Cursor::new(Vec::new());
        let mut w = zip::ZipWriter::new(&mut buf);
        w.add_symlink("link.tif", "/etc/passwd", SimpleFileOptions::default()).unwrap();
        w.finish().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("link.zip");
        std::fs::write(&link, buf.into_inner()).unwrap();
        let err = resolve(&format!("/vsizip/{}/link.tif", link.display())).unwrap_err().to_string();
        assert!(err.contains("symbolic link"), "{err}");
    }

    /// An archive of deflated members, each of `len` bytes of `fill`.
    fn deflated_members(members: &[(&str, usize)]) -> Vec<u8> {
        let mut buf = std::io::Cursor::new(Vec::new());
        let mut zip = zip::ZipWriter::new(&mut buf);
        for (name, len) in members {
            zip.start_file(*name, SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated)).unwrap();
            zip.write_all(&vec![b'x'; *len]).unwrap();
        }
        zip.finish().unwrap();
        buf.into_inner()
    }

    #[test]
    fn duplicate_name_checks_do_not_read_or_seek_again() {
        struct Metered {
            bytes: std::io::Cursor<Vec<u8>>,
            reads: std::rc::Rc<std::cell::Cell<usize>>,
            seeks: std::rc::Rc<std::cell::Cell<usize>>,
        }
        impl Read for Metered {
            fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
                let count = self.bytes.read(buffer)?;
                self.reads.set(self.reads.get() + count);
                Ok(count)
            }
        }
        impl Seek for Metered {
            fn seek(&mut self, position: SeekFrom) -> std::io::Result<u64> {
                self.seeks.set(self.seeks.get() + 1);
                self.bytes.seek(position)
            }
        }
        for (bytes, duplicate) in [
            (deflated_members(&[("a", 600), ("b", 600)]), false),
            (include_bytes!("../tests/data/zip/duplicate_members.zip").to_vec(), true),
        ] {
            let reads = std::rc::Rc::new(std::cell::Cell::new(0));
            let seeks = std::rc::Rc::new(std::cell::Cell::new(0));
            let reader = Metered { bytes: std::io::Cursor::new(bytes), reads: reads.clone(), seeks: seeks.clone() };
            let zip = zip::ZipArchive::new(reader).unwrap();
            let before = (reads.get(), seeks.get());
            assert_eq!(check_unique_zip_names(&zip).is_err(), duplicate);
            assert_eq!((reads.get(), seeks.get()), before, "uniqueness checks use the loaded directory");
        }
    }

    #[test]
    fn limited_zip_reads_members_within_the_size_limit() {
        let bytes = deflated_members(&[("a", 600), ("b", 600)]);
        let limits = ZipLimits { max_size: 1000, ..ZipLimits::default() };
        let mut zip = LimitedZip::with_limits(std::io::Cursor::new(bytes.clone()), limits).unwrap();
        // A cap below the member's size: one byte past it, so the caller can tell.
        assert_eq!(zip.read_name("a", 99).unwrap().len(), 100);
        assert_eq!(zip.read_name("a", u64::MAX).unwrap().len(), 600);
        // The members read count together: 100 + 600 + 600 is past the 1,000 allowed.
        let error = zip.read_name("b", u64::MAX).unwrap_err();
        assert!(matches!(&error, Error::ResourceLimit(m) if m.contains("TERRIO_ZIP_MAX_SIZE")), "{error:?}");
        let error = LimitedZip::with_limits(std::io::Cursor::new(bytes), ZipLimits { max_entries: 1, ..limits }).err().unwrap();
        assert!(matches!(&error, Error::ResourceLimit(m) if m.contains("TERRIO_ZIP_MAX_ENTRIES")), "{error:?}");
    }

    #[test]
    fn limited_zip_refuses_a_member_past_the_size_it_declares() {
        // A member that declares 10 bytes in both headers but inflates to 4,096.
        let mut bytes = deflated_members(&[("a", 4096)]);
        let patch = |bytes: &mut Vec<u8>, signature: &[u8], at: usize| {
            let start = bytes.windows(4).position(|w| w == signature).unwrap();
            bytes[start + at..start + at + 4].copy_from_slice(&10u32.to_le_bytes());
        };
        patch(&mut bytes, b"PK\x03\x04", 22);
        patch(&mut bytes, b"PK\x01\x02", 24);
        let mut zip = LimitedZip::with_limits(std::io::Cursor::new(bytes), ZipLimits::default()).unwrap();
        // A resource refusal, which is not retried with GDAL, unless the cap stops the read first.
        for cap in [u64::MAX, 10] {
            let error = zip.read_name("a", cap);
            assert!(
                matches!(&error, Err(Error::ResourceLimit(m)) if m == "zip: 'a' holds more than the 10 bytes it declares"),
                "{cap}: {error:?}"
            );
        }
        assert_eq!(zip.read_name("a", 5).unwrap(), b"xxxxxx");
        // `/vsizip/` refuses it the same way, as a resource refusal not retried with GDAL.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.zip");
        std::fs::write(&path, zip.archive().clone().into_inner().into_inner()).unwrap();
        let error = resolve(&format!("/vsizip/{}/a", path.display())).err().unwrap();
        assert!(matches!(&error, Error::ResourceLimit(m) if m == "zip: 'a' holds more than the 10 bytes it declares"), "{error:?}");
    }

    /// Catches a member whose bytes end before the size it declares being extracted: the
    /// allow-list identifies an archive's member by that size (an SRTM tile by its name and size),
    /// so the copy its readers open must hold it.
    #[test]
    fn a_member_holding_fewer_bytes_than_it_declares_is_refused() {
        for deflated in [false, true] {
            let (_d, zip) = archive(&[("a", &[b'x'; 4096], deflated)]);
            // 4,098 bytes declared in both headers, with the CRC of the 4,096 held.
            let mut bytes = std::fs::read(&zip).unwrap();
            for (signature, at) in [(b"PK\x03\x04", 22), (b"PK\x01\x02", 24)] {
                let start = bytes.windows(4).position(|w| w == signature).unwrap();
                bytes[start + at..start + at + 4].copy_from_slice(&4098u32.to_le_bytes());
            }
            std::fs::write(&zip, bytes).unwrap();
            let error = resolve(&format!("/vsizip/{zip}/a")).err().unwrap();
            assert!(matches!(&error, Error::InvalidData(m) if m == "zip: 'a' holds 4096 of the 4098 bytes it declares"), "{error:?}");
        }
    }

    /// Seeks inside the buffer read nothing more; `BufReader::seek` reads a buffer at each.
    #[test]
    fn near_seek_keeps_its_buffer_across_seeks_inside_it() {
        use std::io::{Read, Seek, SeekFrom};
        /// Counts the reads of the bytes it wraps, and its seeks.
        struct Counting(std::io::Cursor<Vec<u8>>, usize, usize);
        impl Read for Counting {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                self.1 += 1;
                self.0.read(buf)
            }
        }
        impl Seek for Counting {
            fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
                self.2 += 1;
                self.0.seek(pos)
            }
        }
        let bytes: Vec<u8> = (0..100_000u32).map(|i| (i % 251) as u8).collect();
        let mut r = NearSeek::with_capacity(4096, Counting(std::io::Cursor::new(bytes.clone()), 0, 0));
        let at = |r: &mut NearSeek<Counting>, pos: SeekFrom, expected: u64| {
            assert_eq!(r.seek(pos).unwrap(), expected);
            let mut b = [0u8; 8];
            r.read_exact(&mut b).unwrap();
            assert_eq!(b[..], bytes[expected as usize..expected as usize + 8]);
        };
        // Tags of a header, visited in any order, backwards too.
        for offset in [0, 192, 902, 8, 1594, 386, 4000, 0] {
            at(&mut r, SeekFrom::Start(offset), offset);
        }
        assert_eq!(r.get_ref().1, 1, "one read fills the buffer for every seek inside it");
        at(&mut r, SeekFrom::Current(-8), 0);
        at(&mut r, SeekFrom::Current(92), 100);
        assert_eq!((r.get_ref().1, r.get_ref().2), (1, 1), "asked for its position once");
        // Outside the buffer, and from the end: read again.
        at(&mut r, SeekFrom::Start(50_000), 50_000);
        assert_eq!(r.get_ref().1, 2);
        at(&mut r, SeekFrom::End(-16), 99_984);
        assert_eq!(r.get_ref().1, 3);
        assert_eq!(r.stream_position().unwrap(), 99_992);
        // The end, and past it.
        let mut b = [0u8; 16];
        assert_eq!((r.read(&mut b).unwrap(), r.read(&mut b).unwrap()), (8, 0));
        assert_eq!(r.stream_position().unwrap(), 100_000);
        at(&mut r, SeekFrom::Start(8), 8);
        // Before the start: an error, and the position is still known.
        assert!(r.seek(SeekFrom::Current(-100)).is_err());
        at(&mut r, SeekFrom::Current(0), 16);
    }

    #[test]
    fn parses_subfile_locations_and_flattens_nesting() {
        let loc = Location::parse("/vsisubfile/19444351_130499,/vsicurl/https://x.org/forecast.grib2");
        assert_eq!(
            loc,
            Location::Subfile {
                source: Box::new(Location::Url("https://x.org/forecast.grib2".into())),
                offset: 19_444_351,
                length: Some(130_499),
            }
        );
        assert!(!loc.is_local());
        assert!(!loc.is_local_backed());
        assert_eq!(loc.file_name(), "forecast.grib2");
        assert!(loc.remote().is_none());

        // Omitted length and length 0 both extend to EOF (GDAL 3.13.3).
        assert_eq!(
            Location::parse("/vsisubfile/100,/vsis3/bucket/dir/a.grib2"),
            Location::Subfile {
                source: Box::new(Location::S3 { bucket: "bucket".into(), key: "dir/a.grib2".into() }),
                offset: 100,
                length: None,
            }
        );
        assert_eq!(
            Location::parse("/vsisubfile/100_0,local.grib2"),
            Location::Subfile { source: Box::new(Location::Local("local.grib2".into())), offset: 100, length: None }
        );
        // Splits at the first comma so filenames with commas are kept intact.
        let comma = Location::parse("/vsisubfile/5_4,dir/a,b.bin");
        assert_eq!(comma, Location::Subfile { source: Box::new(Location::Local("dir/a,b.bin".into())), offset: 5, length: Some(4) });
        assert!(comma.is_local_backed());
        // Raw byte slice of a `.zip` file stays unarchived unless `/vsizip/` is explicit.
        assert_eq!(
            Location::parse("/vsisubfile/10_20,archive.zip"),
            Location::Subfile { source: Box::new(Location::Local("archive.zip".into())), offset: 10, length: Some(20) }
        );
        assert_eq!(
            Location::parse("/vsisubfile/10_20,/vsizip/archive.zip/member.bin"),
            Location::Subfile {
                source: Box::new(Location::Zip {
                    archive: Box::new(Location::Local("archive.zip".into())),
                    inner: Some("member.bin".into()),
                }),
                offset: 10,
                length: Some(20),
            }
        );
        // Nested `/vsisubfile/` composition matches GDAL 3.13.3.
        let nested = Location::parse("/vsisubfile/2_8,/vsisubfile/5_12,a.bin");
        let (base, off, len) = nested.flatten_subfile().unwrap();
        assert_eq!((base, off, len), (&Location::Local("a.bin".into()), 7, Some(8)));
        let clamped = Location::parse("/vsisubfile/2_8,/vsisubfile/5_6,a.bin");
        assert_eq!(clamped.flatten_subfile().unwrap(), (&Location::Local("a.bin".into()), 7, Some(4)));
        // Exact boundary nesting produces an empty range `Some(0)`, never "to EOF" (`None`).
        let empty = Location::parse("/vsisubfile/4_2,/vsisubfile/2_4,a.bin");
        assert_eq!(empty.flatten_subfile().unwrap(), (&Location::Local("a.bin".into()), 6, Some(0)));
        let oob = Location::parse("/vsisubfile/10_4,/vsisubfile/5_6,a.bin");
        assert!(matches!(oob.flatten_subfile(), Err(Error::InvalidArgument(_))));
        // Excessive nesting depth is rejected iteratively without stack overflow.
        let deep = format!("{}a.bin", "/vsisubfile/0,".repeat(100));
        let deep_loc = Location::parse(&deep);
        assert!(matches!(deep_loc, Location::Local(_)));
        let err = resolve(&deep).unwrap_err();
        assert!(matches!(err, Error::InvalidArgument(_)), "{err:?}");
        assert!(err.to_string().contains("nesting depth"), "{err}");
    }

    #[test]
    fn rejects_malformed_subfile_locations_and_redacts_urls() {
        for bad in [
            "/vsisubfile/abc,a.bin",
            "/vsisubfile/-1_5,a.bin",
            "/vsisubfile/5_-1,a.bin",
            "/vsisubfile/5_,a.bin",
            "/vsisubfile/,a.bin",
            "/vsisubfile/5_4",
            "/vsisubfile/5_4,",
            "/vsisubfile/18446744073709551615_1,a.bin",
            "/vsisubfile/99999999999999999999999_1,a.bin",
            "/vsisubfile/bad,/vsicurl/https://user:SECRET_PASS@example.test/f.grib2?token=SECRET_TOK",
            "/vsisubfile/https://user:SECRET_PASS@example.test/a?sig=SECRET_TOK,foo.tif",
        ] {
            let err = resolve(bad).unwrap_err();
            assert!(matches!(err, Error::InvalidArgument(_)), "{bad}: {err:?}");
            let msg = err.to_string();
            assert!(!msg.contains("SECRET_PASS") && !msg.contains("SECRET_TOK"), "leaked secret in: {msg}");
        }
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn subfile_over_duplicate_zip_members_is_rejected() {
        let temp = tempfile::tempdir().unwrap();
        let zip_path = temp.path().join("duplicate_members.zip");
        std::fs::write(&zip_path, include_bytes!("../tests/data/zip/duplicate_members.zip")).unwrap();
        let path = format!("/vsisubfile/0_4,/vsizip/{}/data.tif", zip_path.display());
        let loc = Location::parse(&path);
        let err = loc.open_subfile_reader(&path).err().expect("duplicate ZIP names must fail");
        assert!(err.to_string().contains(AMBIGUOUS_ZIP), "{err}");
        let err = resolve(&path).unwrap_err();
        assert!(err.to_string().contains(AMBIGUOUS_ZIP), "{err}");
    }

    #[cfg(remote)]
    #[test]
    fn subfile_shown_redacts_url_userinfo_and_query() {
        let loc = Location::parse("/vsisubfile/0_10,/vsicurl/https://user:SECRET_PASS@example.test/a.tif?token=SECRET_TOK");
        let shown = loc.shown();
        assert_eq!(shown, "/vsisubfile/0_10,https://example.test/a.tif");
        assert!(!shown.contains("SECRET_PASS") && !shown.contains("SECRET_TOK"), "{shown}");
    }

    #[cfg(unix)]
    #[test]
    fn subfile_resolve_and_validate_cog_refuse_fifo() {
        let temp = tempfile::tempdir().unwrap();
        let fifo = temp.path().join("pipe.fifo");
        let status = std::process::Command::new("mkfifo").arg(&fifo).status().unwrap();
        assert!(status.success());
        let path = format!("/vsisubfile/0_4,{}", fifo.display());
        assert!(matches!(resolve(&path), Err(Error::InvalidArgument(_))));
        assert!(crate::validate_cog(&path, false).is_err());
        assert!(subfile_head_and_len(&Location::parse(&path), 16).is_none());
    }

    #[test]
    fn resolves_local_subfile_and_checks_bounds() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a,b.bin");
        std::fs::write(&path, b"0123456789abcdefghij").unwrap();
        let p = path.to_str().unwrap();
        assert_eq!(std::fs::read(resolve(&format!("/vsisubfile/5_4,{p}")).unwrap().path()).unwrap(), b"5678");
        assert_eq!(std::fs::read(resolve(&format!("/vsisubfile/5,{p}")).unwrap().path()).unwrap(), b"56789abcdefghij");
        assert_eq!(std::fs::read(resolve(&format!("/vsisubfile/5_0,{p}")).unwrap().path()).unwrap(), b"56789abcdefghij");
        assert_eq!(std::fs::read(resolve(&format!("/vsisubfile/5_100,{p}")).unwrap().path()).unwrap(), b"56789abcdefghij");
        assert_eq!(std::fs::read(resolve(&format!("/vsisubfile/20_5,{p}")).unwrap().path()).unwrap(), b"");
        assert_eq!(std::fs::read(resolve(&format!("/vsisubfile/2_8,/vsisubfile/5_12,{p}")).unwrap().path()).unwrap(), b"789abcde");
        assert!(matches!(resolve(&format!("/vsisubfile/25_5,{p}")), Err(Error::InvalidArgument(_))));
    }

    #[test]
    fn subfile_over_vsizip_member_sniffs_head_and_extracts_slice() {
        let payload = b"0123456789GRIBabcdefghij";
        for deflated in [false, true] {
            let (_dir, zip_path) = archive(&[("data.bin", payload, deflated)]);
            let spec = format!("/vsisubfile/10_8,/vsizip/{zip_path}/data.bin");
            let loc = Location::parse(&spec);
            assert_eq!(subfile_head_and_len(&loc, 4), Some((b"GRIB".to_vec(), 8)));
            assert_eq!(std::fs::read(resolve(&spec).unwrap().path()).unwrap(), b"GRIBabcd");
        }
    }

    #[test]
    fn shown_local_path_handles_long_colon_chains_without_quadratic_scan() {
        let mut chain = String::from("AA:");
        for _ in 0..50_000 {
            chain.push_str("a:");
        }
        chain.push('x');
        assert_eq!(shown_local_path(&chain), chain);
        assert!(wraps_location("AA:a:b:ftp://user:SECRET@host/file.tif"));
        assert!(!wraps_location("C:\\data\\file.tif"));
    }

    #[test]
    fn split_unquoted_zarr_handles_local_drive_and_url_selectors() {
        assert_eq!(split_unquoted_zarr("rel.zarr:/arr"), ("rel.zarr", Some("/arr")));
        assert_eq!(split_unquoted_zarr("/tmp/store.zarr:/grp/arr"), ("/tmp/store.zarr", Some("/grp/arr")));
        assert_eq!(split_unquoted_zarr("C:/data/store.zarr:/var"), ("C:/data/store.zarr", Some("/var")));
        assert_eq!(split_unquoted_zarr("https://host:8080/a.zarr:/v"), ("https://host:8080/a.zarr", Some("/v")));
        assert_eq!(split_unquoted_zarr("/vsicurl/https://host/a.zarr:/v"), ("/vsicurl/https://host/a.zarr", Some("/v")));
        assert_eq!(split_unquoted_zarr("/vsicurl//vsicurl/https://host/a.zarr:/v"), ("/vsicurl//vsicurl/https://host/a.zarr", Some("/v")));
        assert_eq!(split_unquoted_zarr("https://host/a.zarr"), ("https://host/a.zarr", None));
        assert_eq!(split_unquoted_zarr("https://host/a.zarr?token=a:/b"), ("https://host/a.zarr?token=a:/b", None));
        assert_eq!(split_unquoted_zarr("https://host/a.zarr#frag:/v"), ("https://host/a.zarr#frag:/v", None));
        assert_eq!(split_unquoted_zarr("/vsicurl/https://host/a.zarr?sig=x:/y"), ("/vsicurl/https://host/a.zarr?sig=x:/y", None));
        assert_eq!(
            split_unquoted_zarr("/vsicurl//vsicurl/https://host/a.zarr?sig=x:/y"),
            ("/vsicurl//vsicurl/https://host/a.zarr?sig=x:/y", None)
        );
        #[cfg(not(windows))]
        assert_eq!(split_unquoted_zarr("a:/temp"), ("a", Some("/temp")));

        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("rel.zarr");
        std::fs::create_dir_all(&store).unwrap();
        std::fs::write(store.join(".zgroup"), b"{\"zarr_format\":2}").unwrap();
        let Some(rel) = pathdiff_relative(&store) else { return };
        let abs = std::path::absolute(&rel).unwrap();
        let (resolved, can_reopen) = absolutize_reader_path(&format!("ZARR:{}:/v", rel.display()));
        assert!(can_reopen);
        assert_eq!(resolved, format!("ZARR:{}:/v", abs.display()));

        let ic = dir.path().join("repo.icechunk");
        std::fs::create_dir_all(&ic).unwrap();
        if let Some(rel_ic) = pathdiff_relative(&ic) {
            let abs_ic = std::path::absolute(&rel_ic).unwrap();
            let (resolved_ic, can_reopen_ic) =
                absolutize_reader_path(&format!("ZARR:\"/vsiicechunk/{{icechunk:{}?tag=v1}}\":/dem", rel_ic.display()));
            assert!(can_reopen_ic);
            assert_eq!(resolved_ic, format!("ZARR:\"/vsiicechunk/{{{}?tag=v1}}\":/dem", abs_ic.display()));
        }

        #[cfg(unix)]
        {
            let colon_parent = dir.path().join("run:");
            let colon_store = colon_parent.join("cube.zarr");
            std::fs::create_dir_all(&colon_store).unwrap();
            std::fs::write(colon_store.join(".zgroup"), b"{\"zarr_format\":2}").unwrap();
            if let Some(rel_colon) = pathdiff_relative(&colon_store) {
                let abs_colon = std::path::absolute(&rel_colon).unwrap();
                let (resolved_colon, can_reopen_colon) = absolutize_reader_path(&format!("ZARR:{}", rel_colon.display()));
                assert!(can_reopen_colon);
                assert_eq!(resolved_colon, format!("ZARR:\"{}\"", abs_colon.display()));
            }
            // A non-Zarr directory whose name matches `<store>:/v` must not shadow the selector.
            let decoy_dir = dir.path().join("rel.zarr:/v");
            std::fs::create_dir_all(&decoy_dir).unwrap();
            let (resolved_sel, can_reopen_sel) = absolutize_reader_path(&format!("ZARR:{}:/v", rel.display()));
            assert!(can_reopen_sel);
            assert_eq!(resolved_sel, format!("ZARR:{}:/v", abs.display()));
        }
    }
}
