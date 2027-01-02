// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! Validation of STAC Items, Collections, Catalogs and lists of them against the JSON Schemas of
//! their STAC version and of each extension they declare ([`validate_stac`]), and with
//! [`StacValidationOptions::check_links`] of the files they link.
//!
//! The schemas of STAC 1.0.0 and 1.1.0, and of the extensions that [`crate::stac_item`] writes, are
//! part of terrio; others are downloaded from the URLs that a document declares only with
//! [`StacValidationOptions::download_schemas`].

use crate::vsi::listing::redact_url;
use crate::{Error, Result};
use jsonschema::error::ValidationErrorKind;
use jsonschema::{ValidationError, Validator};
use serde::Serialize;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// The schemas that are part of terrio, by URL without `https://`.
macro_rules! schemas {
    ($($name:literal,)*) => { &[$(($name, include_str!(concat!("../data/stac/", $name)))),*] };
}
static SCHEMAS: &[(&str, &str)] = schemas![
    "geojson.org/schema/Feature.json",
    "geojson.org/schema/Geometry.json",
    "proj.org/schemas/v0.7/projjson.schema.json",
    "schemas.stacspec.org/v1.0.0/catalog-spec/json-schema/catalog.json",
    "schemas.stacspec.org/v1.0.0/collection-spec/json-schema/collection.json",
    "schemas.stacspec.org/v1.0.0/item-spec/json-schema/basics.json",
    "schemas.stacspec.org/v1.0.0/item-spec/json-schema/datetime.json",
    "schemas.stacspec.org/v1.0.0/item-spec/json-schema/instrument.json",
    "schemas.stacspec.org/v1.0.0/item-spec/json-schema/item.json",
    "schemas.stacspec.org/v1.0.0/item-spec/json-schema/licensing.json",
    "schemas.stacspec.org/v1.0.0/item-spec/json-schema/provider.json",
    "schemas.stacspec.org/v1.1.0/catalog-spec/json-schema/catalog.json",
    "schemas.stacspec.org/v1.1.0/collection-spec/json-schema/collection.json",
    "schemas.stacspec.org/v1.1.0/item-spec/json-schema/bands.json",
    "schemas.stacspec.org/v1.1.0/item-spec/json-schema/basics.json",
    "schemas.stacspec.org/v1.1.0/item-spec/json-schema/common.json",
    "schemas.stacspec.org/v1.1.0/item-spec/json-schema/data-values.json",
    "schemas.stacspec.org/v1.1.0/item-spec/json-schema/datetime.json",
    "schemas.stacspec.org/v1.1.0/item-spec/json-schema/instrument.json",
    "schemas.stacspec.org/v1.1.0/item-spec/json-schema/item.json",
    "schemas.stacspec.org/v1.1.0/item-spec/json-schema/licensing.json",
    "schemas.stacspec.org/v1.1.0/item-spec/json-schema/provider.json",
    "stac-extensions.github.io/classification/v2.0.0/schema.json",
    "stac-extensions.github.io/eo/v2.0.0/schema.json",
    "stac-extensions.github.io/pointcloud/v2.0.0/schema.json",
    "stac-extensions.github.io/projection/v2.0.0/schema.json",
    "stac-extensions.github.io/raster/v2.0.0/schema.json",
];

/// The longest text of a document that a message quotes.
const MAX_QUOTED: usize = 200;

/// The parameters of a STAC API search that say only what was searched for. `token`, which marks a
/// page in some APIs, is also a name for credentials.
const SEARCH_PARAMETERS: &[&str] = &["bbox", "collections", "datetime", "ids", "limit"];

/// Why a schema that is not part of terrio was not used. Names the option in Rust and Python, and on
/// the command line.
const NOT_DOWNLOADED: &str = "it is not part of terrio, so it was not checked; `download_schemas` (`--download-schemas` on \
                              the command line) allows its download";

/// The links checked at the same time.
const LINK_THREADS: usize = 8;

/// The URIs that name no file, which `resolve_href` would take for relative links.
const NOT_FILES: &[&str] = &["data:", "mailto:", "tel:", "urn:"];

/// Options for [`validate_stac`].
#[derive(Debug, Clone, Default)]
pub struct StacValidationOptions {
    /// Also checks that the assets and links exist, by reading one byte of each remote file; links that
    /// are templates or need a request other than `GET` are passed over. A
    /// document's links are followed under the rules for opening its assets: those that would use
    /// configured credentials are left unchecked, with a warning, unless
    /// `TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS=YES`.
    pub check_links: bool,
    /// Downloads the schemas that are not part of terrio, from the URLs that the document and its
    /// schemas name, under the same rules. Headers configured for every request are sent only to the
    /// origin (scheme, host and port) of the location that the caller gives. Without it no schema is
    /// requested, and a document that declares such a schema is not valid: an error names the schema
    /// that was not checked.
    pub download_schemas: bool,
    /// Leaves what the document holds out of the report: values, ids, the names of properties that are
    /// not allowed and the URLs of schemas that are not part of terrio. Paths are kept, which hold the
    /// names of what they lead to. For callers that are not to read the document through its errors.
    pub mask_values: bool,
}

/// Something wrong with a document, or not checked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StacIssue {
    /// The id of the item, collection or catalog, when it has one.
    pub id: Option<String>,
    /// Where in the document, such as `features[3].properties.datetime`; empty for all of it.
    pub path: String,
    /// What is wrong there.
    pub message: String,
    /// The URL of the schema that is not met. `None` for a link.
    pub schema: Option<String>,
}

/// The result of [`validate_stac`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StacValidation {
    /// Whether there are no errors.
    pub valid: bool,
    /// `Item`, `Collection`, `Catalog`, `ItemCollection` (a list of items, such as search results)
    /// or `Collections` (the list of a STAC API's collections).
    #[serde(rename = "type")]
    pub kind: &'static str,
    /// The items, collections or catalogs validated: 1 unless the document is a list.
    pub count: usize,
    /// What does not meet a schema, or does not exist.
    pub errors: Vec<StacIssue>,
    /// What could not be checked.
    pub warnings: Vec<StacIssue>,
    /// The URLs of the schemas validated against.
    pub schemas: Vec<String>,
    /// The number of links and assets found to exist, when they are checked.
    pub links_checked: Option<usize>,
}

/// Validates the STAC document at `location`, local or remote: JSON, or items as newline-delimited
/// JSON. Of a list in pages, such as search results, this page is validated.
///
/// ```no_run
/// let report = terrio::stac_validate::validate_stac("item.json", &Default::default())?;
/// for e in &report.errors {
///     println!("{}: {}", e.path, e.message);
/// }
/// # Ok::<(), terrio::Error>(())
/// ```
///
/// # Errors
///
/// When the document cannot be read, or its `type` is not that of an item, collection, catalog or list
/// of them. An invalid one is not an error: see [`StacValidation::valid`].
pub fn validate_stac(location: &str, options: &StacValidationOptions) -> Result<StacValidation> {
    let asked = location;
    let (bytes, location) = crate::stac::fetch_document(asked)?;
    let document = parse(bytes).map_err(|e| Error::InvalidData(format!("STAC: {}: {e}", shown_location(&location))))?;
    validate_from(&document, &location, asked, options)
}

/// A document's JSON, or an ItemCollection of the items of STAC GeoParquet or newline-delimited JSON.
fn parse(bytes: Vec<u8>) -> std::result::Result<Value, String> {
    let collection = |items: Vec<Value>| serde_json::json!({ "type": "FeatureCollection", "features": items });
    if bytes.starts_with(b"PAR1") {
        #[cfg(feature = "parquet")]
        return crate::stac_geoparquet::from_bytes(bytes).map(collection).map_err(|e| e.to_string());
        #[cfg(not(feature = "parquet"))]
        return Err("STAC GeoParquet needs terrio's 'parquet' feature".into());
    }
    let text = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes);
    let mut values = serde_json::Deserializer::from_slice(text).into_iter::<Value>();
    let first = values.next().unwrap_or_else(|| serde_json::from_slice(text)).map_err(|e| e.to_string())?;
    let mut items = vec![first];
    for value in values {
        items.push(value.map_err(|e| e.to_string())?);
    }
    Ok(if items.len() == 1 { items.remove(0) } else { collection(items) })
}

/// Validates a STAC document in memory. `location` is where it is or will be, from which its
/// relative links are resolved.
pub fn validate_stac_document(document: &Value, location: &str, options: &StacValidationOptions) -> Result<StacValidation> {
    validate_from(document, location, location, options)
}

/// [`validate_stac_document`] of a document read from `location`, where redirects led from `asked`.
fn validate_from(document: &Value, location: &str, asked: &str, options: &StacValidationOptions) -> Result<StacValidation> {
    let list = |key: &str| document[key].as_array().map(|a| (0..a.len()).map(|i| (format!("{key}[{i}]"), &a[i])).collect::<Vec<_>>());
    let (kind, parts) = match document["type"].as_str() {
        Some("Feature") => ("Item", None),
        Some("Collection") => ("Collection", None),
        Some("Catalog") => ("Catalog", None),
        Some("FeatureCollection") => ("ItemCollection", list("features")),
        None => ("Collections", list("collections")),
        _ => ("", None),
    };
    let parts = match parts {
        Some(parts) => parts,
        None if matches!(kind, "Item" | "Collection" | "Catalog") => vec![(String::new(), document)],
        None => {
            return Err(Error::InvalidData(format!(
                "STAC: '{}' is not an item, collection or catalog, or a list of them",
                shown_location(location)
            )));
        }
    };
    let mut run = Run {
        mask: options.mask_values,
        schemas: Schemas::new(location, asked, options.download_schemas),
        errors: Vec::new(),
        warnings: Vec::new(),
    };
    // What a list is of.
    let member = match kind {
        "ItemCollection" => Some("Feature"),
        "Collections" => Some("Collection"),
        _ => None,
    };
    for (at, part) in &parts {
        run.document(part, at, member);
    }
    if parts.is_empty() {
        run.warnings.push(StacIssue { id: None, path: String::new(), message: "the list is empty".into(), schema: None });
    }
    let links_checked = if options.check_links {
        // A list has links of its own.
        let list = member.map(|_| (String::new(), document));
        Some(run.links(&list.into_iter().chain(parts.iter().cloned()).collect::<Vec<_>>(), location)?)
    } else {
        None
    };
    let mut schemas = run.schemas.used;
    schemas.retain(|url| !run.mask || builtin(url).is_some());
    Ok(StacValidation {
        valid: run.errors.is_empty(),
        kind,
        count: parts.len(),
        errors: run.errors,
        warnings: run.warnings,
        schemas,
        links_checked,
    })
}

/// `location` as messages show it. Of a URL's query, only the parameters of a STAC API search known
/// to hold no credentials are shown, and the values of any others are redacted.
pub fn shown_location(location: &str) -> String {
    let http = |scheme: &str| location.get(..scheme.len()).is_some_and(|s| s.eq_ignore_ascii_case(scheme));
    let Some((address, query)) = location.split_once('?').filter(|(a, _)| !a.contains('#') && (http("https://") || http("http://"))) else {
        return crate::vsi::redact_diagnostic_location(location).to_string();
    };
    let (query, fragment) = query.split_once('#').map_or((query, ""), |(q, _)| (q, "#<redacted>"));
    // What could end the value and begin another parameter, in this or a nested URL.
    let plain = |value: &str| {
        let lower = value.to_ascii_lowercase();
        !value.contains(|c: char| "=;?".contains(c) || c.is_control())
            && !["://", "%25", "%26", "%3b", "%3d", "%3f", "%23"].iter().any(|s| lower.contains(s))
    };
    let shown = query.split('&').map(|parameter| match parameter.split_once('=') {
        Some((name, value)) if SEARCH_PARAMETERS.contains(&name) && plain(value) => parameter.to_string(),
        // A key can stand alone, with or without the padding of base64.
        Some((name, value)) if !value.trim_matches('=').is_empty() && plain(name) => format!("{name}=<redacted>"),
        _ => "<redacted>".to_string(),
    });
    format!("{}?{}{fragment}", redact_url(address), shown.collect::<Vec<_>>().join("&"))
}

struct Run {
    /// [`StacValidationOptions::mask_values`].
    mask: bool,
    schemas: Schemas,
    errors: Vec<StacIssue>,
    warnings: Vec<StacIssue>,
}

impl Run {
    /// Validates an item, collection or catalog, `at` this path of the document, which in a list has to
    /// be of the type `member`.
    fn document(&mut self, part: &Value, at: &str, member: Option<&str>) {
        let mask = self.mask;
        let id = part["id"].as_str().filter(|_| !mask).map(str::to_string);
        let mut fail = |path: &str, message: String, schema: Option<&str>| {
            let schema = schema.filter(|url| !mask || builtin(url).is_some()).map(shown_schema);
            self.errors.push(StacIssue { id: id.clone(), path: join(at, path), message, schema });
        };
        if let Some(member) = member.filter(|m| part["type"] != *m) {
            return fail("type", format!("is not \"{member}\", which this list is of"), None);
        }
        let kind = match part["type"].as_str() {
            Some("Feature") => "item",
            Some("Collection") => "collection",
            Some("Catalog") => "catalog",
            _ => return fail("type", "is not \"Feature\", \"Collection\" or \"Catalog\"".into(), None),
        };
        let version = match &part["stac_version"] {
            Value::String(v) if !v.is_empty() && v.bytes().all(|b| b.is_ascii_alphanumeric() || b".-+".contains(&b)) => v,
            Value::Null => return fail("stac_version", "is required".into(), None),
            _ => return fail("stac_version", "is not a version, such as \"1.1.0\"".into(), None),
        };
        let mut urls = vec![(String::new(), format!("https://schemas.stacspec.org/v{version}/{kind}-spec/json-schema/{kind}.json"))];
        for (i, url) in part["stac_extensions"].as_array().into_iter().flatten().enumerate() {
            // The core schema reports one that is not text.
            if let Some(url) = url.as_str() {
                urls.push((format!("stac_extensions[{i}]"), url.to_string()));
            }
        }
        for (declared, url) in urls {
            match &*self.schemas.validator(&url) {
                Ok(validator) => {
                    let mut found = Vec::new();
                    for e in validator.iter_errors(part) {
                        explain(&e, part, mask, &mut found);
                    }
                    for (path, message) in found {
                        fail(&path, message, Some(&url));
                    }
                }
                // For each member of a list, as none of them is checked against it.
                Err(e) => {
                    let declared = if declared.is_empty() { "stac_version" } else { &declared };
                    let message = if mask {
                        "its schema is not part of terrio or could not be used, so it was not checked".to_string()
                    } else {
                        format!("its schema could not be used: {e}")
                    };
                    fail(declared, message, Some(&url));
                }
            }
        }
    }

    /// Checks that the assets and links of `parts` exist, and returns how many do.
    fn links(&mut self, parts: &[(String, &Value)], location: &str) -> Result<usize> {
        let mask = self.mask;
        // `what` happened, with the details that quote the document.
        let said = |what: &str, details: String| if mask { what.to_string() } else { details };
        let mut wanted: Vec<(String, StacIssue)> = Vec::new();
        let not_a_file = |href: &str| NOT_FILES.iter().any(|s| href.get(..s.len()).is_some_and(|h| h.eq_ignore_ascii_case(s)));
        let unopened = "was not checked: terrio does not open such links";
        for (at, part) in parts {
            let issue = |path: String, message: &str| StacIssue {
                id: part["id"].as_str().filter(|_| !mask).map(str::to_string),
                path: join(at, &path),
                message: message.into(),
                schema: None,
            };
            for (key, asset) in part["assets"].as_object().into_iter().flatten() {
                let Some(href) = asset["href"].as_str() else { continue };
                let path = join("assets", &join(key, "href"));
                if not_a_file(href) {
                    self.warnings.push(issue(path, unopened));
                    continue;
                }
                let href = crate::stac::resolve_href(location, href);
                match crate::stac::signed_asset(href, part, location) {
                    Ok(href) => wanted.push((href, issue(path, ""))),
                    Err(e) => self
                        .warnings
                        .push(issue(path, &said("was not checked", format!("was not checked: {}", redact_url(&e.to_string()))))),
                }
            }
            for (i, link) in part["links"].as_array().into_iter().flatten().enumerate() {
                let Some(href) = link["href"].as_str() else { continue };
                // A request with a body, or a URL to fill in.
                if link["method"].as_str().is_some_and(|m| !m.eq_ignore_ascii_case("GET")) || link["templated"] == true {
                    continue;
                }
                let path = format!("links[{i}].href");
                if not_a_file(href) {
                    self.warnings.push(issue(path, unopened));
                    continue;
                }
                wanted.push((crate::stac::resolve_href(location, href), issue(path, "")));
            }
        }
        // Each file once, whatever links it: the items of a search share their collection.
        let mut index: HashMap<&str, usize> = HashMap::new();
        let mut hrefs: Vec<&str> = Vec::new();
        for (href, _) in &wanted {
            index.entry(href).or_insert_with(|| {
                hrefs.push(href);
                hrefs.len() - 1
            });
        }
        let found = crate::par::map_waiting(hrefs.len(), LINK_THREADS, |i| Ok(look(location, hrefs[i])))?;
        let mut exist = 0;
        for (href, mut issue) in wanted.iter().map(|(href, issue)| (href, issue.clone())) {
            let shown = shown_location(href);
            match &found[index[href.as_str()]] {
                Look::Exists => exist += 1,
                Look::Missing => {
                    issue.message = said("does not exist", format!("'{shown}' does not exist"));
                    self.errors.push(issue);
                }
                Look::Failed(why) => {
                    issue.message = said("could not be opened", format!("could not be opened: {why}"));
                    self.errors.push(issue);
                }
                Look::Unchecked(why) => {
                    issue.message = said("was not checked", format!("'{shown}' was not checked: {why}"));
                    self.warnings.push(issue);
                }
            }
        }
        Ok(exist)
    }
}

/// What was found at a link.
enum Look {
    Exists,
    Missing,
    Failed(String),
    Unchecked(String),
}

fn look(document: &str, href: &str) -> Look {
    use crate::vfs::Location;
    let at = Location::parse(href);
    if at.is_local() && href.contains("://") && !href.starts_with("file://") {
        return Look::Unchecked("terrio does not open such links".into());
    }
    if names_other_host(href) {
        return Look::Unchecked("it names a file of another host".into());
    }
    if let Err(e) = crate::stac::check_asset_access(document, href) {
        return Look::Unchecked(redact_url(&e.to_string()).into_owned());
    }
    let exists = crate::stac::with_asset_read(document, href, || match &at {
        Location::Local(path) => match std::fs::metadata(file_uri_path(href).as_ref().unwrap_or(path)) {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e.into()),
        },
        #[cfg(remote)]
        Location::Url(_) | Location::S3 { .. } => {
            let remote = at.remote().ok_or_else(|| Error::InvalidArgument("is not a remote file".into()))?;
            Ok(crate::http::store::stat_or_refused(&remote, Some(" (it is missing or needs credentials)"))?.is_some())
        }
        _ => Ok(crate::vsi::stat(href)?.is_some()),
    });
    match exists {
        Ok(true) => Look::Exists,
        Ok(false) => Look::Missing,
        Err(e) => Look::Failed(redact_url(&e.to_string()).into_owned()),
    }
}

/// Whether a `file://` URI names a host, which only Windows has paths for (network shares). Its path
/// would otherwise be taken for one in the current directory.
fn names_other_host(uri: &str) -> bool {
    !cfg!(windows) && uri.strip_prefix("file://").is_some_and(|rest| !rest.starts_with('/') && !rest.starts_with("localhost/"))
}

/// The path that a `file://` URI names.
fn file_uri_path(uri: &str) -> Option<std::path::PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let rest = rest.strip_prefix("localhost/").map_or(rest, |_| &rest["localhost".len()..]);
    let path = crate::vsi::listing::percent_decoded(rest.split(['?', '#']).next().unwrap_or(rest));
    let drive = |p: &str| p.as_bytes().get(1) == Some(&b':') && p.as_bytes()[0].is_ascii_alphabetic();
    Some(match path.strip_prefix('/') {
        Some(p) if cfg!(windows) && drive(p) => p.into(),
        // The host of a network share.
        None if cfg!(windows) && !drive(&path) => format!("//{path}").into(),
        _ => path.into(),
    })
}

/// The schemas read for one validation, by URL.
struct Schemas {
    source: Source,
    validators: HashMap<String, Arc<std::result::Result<Validator, String>>>,
    /// The URLs asked for, in order.
    used: Vec<String>,
}

impl Schemas {
    fn new(document: &str, asked: &str, download: bool) -> Self {
        let source = Source { document: document.into(), asked: asked.into(), download, read: Default::default() };
        Self { source, validators: HashMap::new(), used: Vec::new() }
    }

    fn validator(&mut self, url: &str) -> Arc<std::result::Result<Validator, String>> {
        if let Some(known) = self.validators.get(url) {
            return known.clone();
        }
        let schema = match url.split_once('#') {
            // The part of a schema that the fragment names, asked for from a schema with another URL.
            Some((whole, part)) if !part.is_empty() => {
                self.source.get(whole).map(|_| (serde_json::json!({ "$ref": url }), "json-schema:///".to_string()))
            }
            _ => self.source.get(url.trim_end_matches('#')),
        };
        let built = schema.and_then(|(schema, base)| {
            jsonschema::options()
                .with_base_uri(base)
                .with_retriever(self.source.clone())
                .should_validate_formats(true)
                .build(&schema)
                .map_err(|e| quoted(&e.to_string()))
        });
        if built.is_ok() {
            self.used.push(shown_schema(url));
        }
        let built = Arc::new(built);
        self.validators.insert(url.to_string(), built.clone());
        built
    }
}

/// Where schemas are read from: terrio's own, else their URLs, as links of `document`.
#[derive(Clone)]
struct Source {
    document: String,
    /// The location that the caller gave for the document, before any redirect.
    asked: String,
    /// Whether the schemas that are not part of terrio may be downloaded.
    download: bool,
    read: Arc<Mutex<HashMap<String, std::result::Result<Schema, String>>>>,
}

/// A schema and where it was read from, which its relative references are resolved from: another URL
/// than was asked for after a redirect.
type Schema = (Value, String);

impl Source {
    fn get(&self, url: &str) -> std::result::Result<Schema, String> {
        if let Some(text) = builtin(url) {
            return serde_json::from_str(text).map(|schema| (schema, url.to_string())).map_err(|e| e.to_string());
        }
        if let Some(known) = self.read.lock().unwrap_or_else(|e| e.into_inner()).get(url) {
            return known.clone();
        }
        let read = self.fetch(url);
        self.read.lock().unwrap_or_else(|e| e.into_inner()).insert(url.to_string(), read.clone());
        read
    }

    fn fetch(&self, url: &str) -> std::result::Result<Schema, String> {
        if !(url.starts_with("https://") || url.starts_with("http://")) {
            return Err(format!("'{}' is not an HTTP(S) URL", quoted(url)));
        }
        if !self.download {
            return Err(NOT_DOWNLOADED.into());
        }
        // The headers configured for all requests can be credentials, and the document chose this URL:
        // only the origin (scheme, host and port) that the caller named is sent them. Those configured
        // for a URL's prefix are sent there.
        let mut options = crate::config::ThreadOptions::default();
        if !crate::stac::same_http_asset_origin(&self.asked, url) {
            options.insert("GDAL_HTTP_HEADERS".into(), None);
            options.insert("TERRIO_HTTP_HEADERS".into(), None);
        }
        let _options = options.enter();
        let (bytes, location) = crate::stac::with_asset_read(&self.document, url, || crate::stac::fetch_link(url))
            .map_err(|e| redact_url(&e.to_string()).into_owned())?;
        let base = location.split('#').next().unwrap_or(&location).to_string();
        serde_json::from_slice(&bytes).map(|schema| (schema, base)).map_err(|e| format!("it is not JSON: {e}"))
    }
}

impl jsonschema::Retrieve for Source {
    fn retrieve(&self, uri: &jsonschema::Uri<String>) -> std::result::Result<Value, Box<dyn std::error::Error + Send + Sync>> {
        let asked = uri.as_str().trim_end_matches('#');
        let (schema, location) = self.get(asked)?;
        Ok(if location == asked { schema } else { with_location(schema, &location) })
    }
}

/// A schema that says where it was read from, for its relative references: the validator knows only the
/// URL that it asked for.
fn with_location(mut schema: Value, location: &str) -> Value {
    if let Some(members) = schema.as_object_mut() {
        let draft4 = members.get("$schema").and_then(Value::as_str).is_some_and(|s| s.contains("draft-04"));
        let key = if draft4 { "id" } else { "$id" };
        let id = match members.get(key).and_then(Value::as_str) {
            None => Some(location.to_string()),
            Some(id) if id.starts_with('#') => None,
            Some(id) => jsonschema::uri::from_str(location)
                .and_then(|base| jsonschema::uri::resolve_against(&base.borrow(), id))
                .ok()
                .map(|id| id.to_string()),
        };
        if let Some(id) = id {
            members.insert(key.into(), id.into());
        }
    }
    schema
}

fn builtin(url: &str) -> Option<&'static str> {
    let name = url.strip_prefix("https://").or_else(|| url.strip_prefix("http://"))?;
    SCHEMAS.iter().find(|(n, _)| *n == name).map(|(_, text)| *text)
}

/// `path` below `at`.
fn join(at: &str, path: &str) -> String {
    if at.is_empty() || path.is_empty() || path.starts_with('[') { format!("{at}{path}") } else { format!("{at}.{path}") }
}

/// A JSON Pointer into `document`, as `assets.data.bands[0]`.
fn dotted(document: &Value, pointer: &str) -> String {
    let mut out = String::new();
    let mut here = document;
    for part in pointer.split('/').skip(1) {
        let key = part.replace("~1", "/").replace("~0", "~");
        if let (Value::Array(items), Ok(i)) = (here, key.parse::<usize>()) {
            out.push_str(&format!("[{i}]"));
            here = items.get(i).unwrap_or(&Value::Null);
        } else {
            out = join(&out, &key);
            here = &here[key.as_str()];
        }
    }
    out
}

/// A schema's URL as reports show it: without what its query could hold.
fn shown_schema(url: &str) -> String {
    shown_location(url.trim_end_matches('#'))
}

/// Text without the credentials of its URLs, cut to [`MAX_QUOTED`] characters.
fn quoted(text: &str) -> String {
    let text = redact_url(text);
    match text.char_indices().nth(MAX_QUOTED) {
        Some((end, _)) => format!("{}...", &text[..end]),
        None => text.into_owned(),
    }
}

/// Adds the path and message of an error. Of alternatives that all fail, the errors are those of the
/// alternative that the document comes closest to. With `mask`, messages do not quote the document.
fn explain(e: &ValidationError<'_>, document: &Value, mask: bool, out: &mut Vec<(String, String)>) {
    let mut add = |message: String| {
        let entry = (dotted(document, e.instance_path().as_str()), message);
        if !out.contains(&entry) {
            out.push(entry);
        }
    };
    match e.kind() {
        ValidationErrorKind::AnyOf { context } | ValidationErrorKind::OneOfNotValid { context } => {
            let here = e.instance_path().as_str();
            // Alternatives that each only ask for a property: any of them would do.
            let asked: Option<Vec<&str>> = context
                .iter()
                .map(|branch| match branch.as_slice() {
                    [only] if only.instance_path().as_str() == here => match only.kind() {
                        ValidationErrorKind::Required { property } => property.as_str(),
                        _ => None,
                    },
                    _ => None,
                })
                .collect();
            if let Some(names) = asked.filter(|names| !names.is_empty()) {
                return add(format!("needs one of the properties {}", names.join(", ")));
            }
            match context.iter().filter(|branch| !branch.is_empty()).min_by_key(|branch| distance(branch, here)) {
                Some(branch) => branch.iter().for_each(|e| explain(e, document, mask, out)),
                None => add("matches none of the alternatives allowed here".into()),
            }
        }
        ValidationErrorKind::OneOfMultipleValid { .. } => add("matches several alternatives, of which only one is allowed".into()),
        ValidationErrorKind::Not { .. } | ValidationErrorKind::FalseSchema => add("is not allowed here".into()),
        ValidationErrorKind::Required { property } => add(format!("{property} is required")),
        ValidationErrorKind::Format { format } if mask && (format == "iri" || format == "uri") => add("is not an absolute URL".into()),
        // Their messages name the properties.
        ValidationErrorKind::AdditionalProperties { .. }
        | ValidationErrorKind::UnevaluatedProperties { .. }
        | ValidationErrorKind::PropertyNames { .. }
            if mask =>
        {
            add("has properties that are not allowed".into())
        }
        ValidationErrorKind::Format { format } if format == "iri" || format == "uri" => {
            // The query of a relative URL could hold a credential by any name, which only an absolute
            // one is known to be redacted of.
            let url = e.instance().as_str().unwrap_or_default();
            let shown = url.find(['?', '#']).map_or(url.to_string(), |q| format!("{}<redacted>", &url[..=q]));
            add(format!("{} is not an absolute URL", quoted(&Value::from(shown).to_string())))
        }
        // The message quotes the value, which for an object or array is long.
        _ if mask || e.instance().is_object() || e.instance().is_array() => add(quoted(&e.masked().to_string())),
        _ => add(quoted(&e.to_string())),
    }
}

/// How far the document at `here` is from an alternative: first whether it is of another kind (its
/// type, or a constant such as a geometry's `type`, differs, or it has what the alternative excludes,
/// such as a null `datetime`), then the number of errors.
fn distance(branch: &[ValidationError<'static>], here: &str) -> (bool, usize) {
    let other = branch.iter().any(|e| {
        let below = e.instance_path().as_str().strip_prefix(here).unwrap_or_default();
        let kind = matches!(e.kind(), ValidationErrorKind::Constant { .. } | ValidationErrorKind::Enum { .. });
        matches!(e.kind(), ValidationErrorKind::Not { .. })
            || kind && below == "/type"
            || below.is_empty() && (kind || matches!(e.kind(), ValidationErrorKind::Type { .. }))
    });
    (other, branch.len())
}

#[cfg(test)]
mod tests {
    use super::{StacValidationOptions, builtin, file_uri_path, shown_location, validate_stac_document};

    #[cfg(remote)]
    const DOWNLOAD: StacValidationOptions = StacValidationOptions { check_links: false, download_schemas: true, mask_values: false };

    /// A server that gives each request, in lower case, its `answer`, and the requests it was sent.
    #[cfg(remote)]
    fn serve(answer: fn(&str) -> String) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let requests = seen.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let (mut stream, requests) = (stream.unwrap(), requests.clone());
                std::thread::spawn(move || {
                    let mut request = Vec::new();
                    let mut buffer = [0; 1024];
                    while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                        match stream.read(&mut buffer) {
                            Ok(n) if n > 0 => request.extend_from_slice(&buffer[..n]),
                            _ => return,
                        }
                    }
                    let request = String::from_utf8_lossy(&request).to_ascii_lowercase();
                    let answer = answer(&request);
                    requests.lock().unwrap().push(request);
                    // Long enough for the other threads to ask for the other links.
                    std::thread::sleep(std::time::Duration::from_millis(50));
                    let _ = stream.write_all(answer.as_bytes());
                });
            }
        });
        (url, seen)
    }

    #[cfg(remote)]
    #[test]
    fn links_are_checked_with_the_options_of_the_caller() {
        let (url, seen) = serve(|_| {
            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-0/1\r\nContent-Length: 1\r\nConnection: close\r\n\r\nx".into()
        });
        let links: Vec<_> = (0..12).map(|i| serde_json::json!({ "rel": "child", "href": format!("{i}.json") })).collect();
        let catalog = serde_json::json!({ "type": "Catalog", "stac_version": "1.1.0", "id": "c", "description": "d", "links": links });
        let report = crate::config::with_options(&[("GDAL_HTTP_HEADERS", "X-Scoped: yes")], || {
            validate_stac_document(
                &catalog,
                &format!("{url}/catalog.json"),
                &StacValidationOptions { check_links: true, ..Default::default() },
            )
        })
        .unwrap();
        assert_eq!((report.links_checked, report.errors, report.warnings), (Some(12), vec![], vec![]));
        let seen = seen.lock().unwrap();
        assert!(seen.len() >= 12 && seen.iter().all(|r| r.contains("x-scoped: yes")), "{seen:?}");
    }

    #[cfg(remote)]
    #[test]
    fn schemas_are_downloaded_only_on_request() {
        let (url, seen) = serve(|request| {
            let body = match request.split(' ').nth(1).unwrap() {
                "/ext.json" => r#"{"$ref": "part.json"}"#,
                "/part.json" => r#"{"required": ["x:field"]}"#,
                _ => "{}",
            };
            format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
        });
        let asked =
            || std::mem::take(&mut *seen.lock().unwrap()).iter().map(|r| r.split(' ').nth(1).unwrap().to_string()).collect::<Vec<_>>();
        let catalog = |extension: String| {
            serde_json::json!({
                "type": "Catalog", "stac_version": "1.1.0", "id": "c", "description": "d", "stac_extensions": [extension],
                "links": [{ "rel": "child", "href": format!("{url}/child.json") }],
            })
        };
        for extension in ["ext.json", "ext.json#/$defs/a"] {
            let catalog = catalog(format!("{url}/{extension}"));
            let report = validate_stac_document(&catalog, "", &Default::default()).unwrap();
            assert!(!report.valid && report.errors.len() == 1, "{report:?}");
            let error = &report.errors[0];
            assert!(error.path == "stac_extensions[0]" && error.message.contains("was not checked"), "{error:?}");
            assert!(error.message.contains("--download-schemas") && error.schema.as_ref().unwrap().contains("/ext.json"), "{error:?}");
            assert_eq!(report.schemas.len(), 1, "{report:?}");
            assert_eq!(asked(), Vec::<String>::new());
        }
        // Each option does only its own part.
        let catalog = catalog(format!("{url}/ext.json"));
        let links = StacValidationOptions { check_links: true, ..Default::default() };
        let report = validate_stac_document(&catalog, "", &links).unwrap();
        assert!(report.errors.len() == 1 && report.errors[0].message.contains("was not checked"), "{report:?}");
        let requests = asked();
        assert!(!requests.is_empty() && requests.iter().all(|r| r == "/child.json"), "{requests:?}");
        let report = validate_stac_document(&catalog, "", &DOWNLOAD).unwrap();
        assert!(report.errors.len() == 1 && report.errors[0].message.contains("x:field"), "{report:?}");
        assert_eq!(asked(), ["/ext.json", "/part.json"]);
        assert!(report.schemas.contains(&format!("{url}/ext.json")), "{report:?}");
        // The URL is the document's, which no part of a masked report shows.
        let masked = validate_stac_document(&catalog, "", &StacValidationOptions { mask_values: true, ..DOWNLOAD }).unwrap();
        assert_eq!((masked.valid, masked.errors.len(), masked.schemas.len()), (false, 1, 1), "{masked:?}");
        assert!(!format!("{masked:?}").contains(&url), "{masked:?}");
    }

    /// Answers as the host of documents and schemas. `/catalog/TAG/PORT-PORT.json` declares `/TAG/ext.json`
    /// of each port, whose URLs differ from those of other tags, as responses are cached; `/to/PORT/`
    /// redirects to that port.
    #[cfg(remote)]
    fn host(request: &str) -> String {
        let path = request.split(' ').nth(1).unwrap();
        if let Some((port, rest)) = path.strip_prefix("/to/").and_then(|p| p.split_once('/')) {
            return format!(
                "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{port}/{rest}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
        }
        let body = match path.strip_prefix("/catalog/").and_then(|p| p.strip_suffix(".json")?.split_once('/')) {
            Some((tag, ports)) => serde_json::json!({
                "type": "Catalog", "stac_version": "1.1.0", "id": "c", "description": "d", "links": [],
                "stac_extensions": ports.split('-').map(|port| format!("http://127.0.0.1:{port}/{tag}/ext.json")).collect::<Vec<_>>(),
            })
            .to_string(),
            None if path.ends_with("/ext.json") => r#"{"$ref": "part.json"}"#.to_string(),
            None => "{}".to_string(),
        };
        format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
    }

    /// The paths asked of a server, each with whether its request had a header with the secret.
    #[cfg(remote)]
    fn taken(seen: &std::sync::Mutex<Vec<String>>) -> Vec<(String, bool)> {
        let requests = std::mem::take(&mut *seen.lock().unwrap());
        requests.iter().map(|r| (r.split(' ').nth(1).unwrap().to_string(), r.contains("secret"))).collect()
    }

    #[cfg(remote)]
    #[test]
    fn schemas_are_requested_without_credentials_from_other_hosts() {
        let (document_host, at_document) = serve(host);
        let (other, at_other) = serve(host);
        let port = |url: &str| url.rsplit(':').next().unwrap().to_string();
        let (here, there) = (port(&document_host), port(&other));
        let schemas = |tag: &str, secret: bool| vec![(format!("/{tag}/ext.json"), secret), (format!("/{tag}/part.json"), secret)];
        let dir = tempfile::tempdir().unwrap();
        // The path of a document on this computer.
        let local = |tag: &str| {
            let answer = host(&format!("get /catalog/{tag}/{there}.json http"));
            let path = dir.path().join(format!("{tag}.json"));
            std::fs::write(&path, answer.split("\r\n\r\n").nth(1).unwrap()).unwrap();
            path.to_str().unwrap().to_string()
        };
        for (i, (name, consent)) in
            [("GDAL_HTTP_HEADERS", "NO"), ("GDAL_HTTP_HEADERS", "YES"), ("TERRIO_HTTP_HEADERS", "NO")].into_iter().enumerate()
        {
            let options = [(name, "Authorization: Bearer SECRET"), ("TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS", consent)];
            crate::config::with_options(&options, || {
                let validate = |location: &str| {
                    let report = super::validate_stac(location, &DOWNLOAD).unwrap();
                    assert!(report.valid, "{options:?}: {report:?}");
                };
                validate(&local(&format!("local{i}")));
                assert_eq!(taken(&at_other), schemas(&format!("local{i}"), false), "{options:?}");
                // The origin of a remote document that the caller named is sent the headers, for its schemas too.
                let tag = format!("remote{i}");
                validate(&format!("{document_host}/catalog/{tag}/{here}-{there}.json"));
                assert_eq!(taken(&at_other), schemas(&tag, false), "{options:?}");
                assert_eq!(taken(&at_document)[1..], schemas(&tag, true), "{options:?}");
                // An origin that it redirects to is not.
                let tag = format!("moved{i}");
                validate(&format!("{document_host}/to/{there}/catalog/{tag}/{there}.json"));
                assert_eq!(taken(&at_other)[1..], schemas(&tag, false), "{options:?}");
                taken(&at_document);
            });
        }
        // Headers configured for the schemas' own origin are sent to it.
        let prefix = format!("{other}/");
        crate::http::set_path_specific_option(&prefix, "GDAL_HTTP_HEADERS", Some("X-Key: SECRET"));
        let report = super::validate_stac(&local("own"), &DOWNLOAD);
        crate::http::set_path_specific_option(&prefix, "GDAL_HTTP_HEADERS", None);
        assert!(report.as_ref().unwrap().valid, "{report:?}");
        assert_eq!(taken(&at_other), schemas("own", true));
    }

    #[cfg(remote)]
    #[test]
    fn errors_of_reading_a_document_show_no_credentials() {
        let (url, _) = serve(|request| {
            let answer = |status: &str, more: &str, body: &str| {
                format!("HTTP/1.1 {status}\r\n{more}Content-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
            };
            match request.split([' ', '?']).nth(1).unwrap().trim_end_matches(".json") {
                "/403" => answer("403 Forbidden", "", "sig=SECRET"),
                "/404" => answer("404 Not Found", "", ""),
                "/400" => answer("400 Bad Request", "", "custom=SECRET"),
                "/moved" => answer("302 Found", "Location: /403.json?custom=SECRET\r\n", ""),
                "/away" => answer("302 Found", "Location: http://127.0.0.1:9/a.json?custom=SECRET\r\n", ""),
                "/text" => answer("200 OK", "", "SECRET"),
                _ => answer("200 OK", "", r#"{"type": "SECRET"}"#),
            }
        });
        let host = url.strip_prefix("http://").unwrap();
        let mut locations = vec!["http://127.0.0.1:9/a.json?custom=SECRET".to_string(), "/no/such/a.json?sig=SECRET".to_string()];
        for path in ["403", "404", "400", "moved", "away", "text", "other"] {
            for suffix in [".json", ""] {
                locations.push(format!("http://user:SECRET@{host}/{path}{suffix}?custom=SECRET&sig=SECRET"));
            }
        }
        crate::config::with_options(&[("GDAL_HTTP_MAX_RETRY", "0")], || {
            for location in &locations {
                let error = super::validate_stac(location, &Default::default()).unwrap_err().to_string();
                assert!(!error.contains("SECRET"), "{location}: {error}");
            }
        });
    }

    /// A schema of terrio that referred to one that is not would need a download.
    #[test]
    fn schemas_of_terrio_need_no_download() {
        let mut schemas = super::Schemas::new("", "", false);
        for (name, _) in super::SCHEMAS {
            let built = schemas.validator(&format!("https://{name}"));
            assert!(built.is_ok(), "{name}: {:?}", built.as_ref().as_ref().err());
        }
    }

    #[cfg(remote)]
    #[test]
    fn schemas_are_read_through_redirects() {
        let (url, seen) = serve(|request| {
            let ok = |body: &str| format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            match request.split(' ').nth(1).unwrap() {
                "/moved.json" => "HTTP/1.1 302 Found\r\nLocation: /v2/schema.json\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into(),
                "/v2/schema.json" => ok(r#"{"$ref": "defs.json"}"#),
                "/v2/defs.json" => ok(r#"{"required": ["x:field"]}"#),
                _ => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into(),
            }
        });
        let collection = |id: &str| {
            serde_json::json!({
                "type": "Collection", "stac_version": "1.1.0", "id": id, "description": "d", "license": "CC0-1.0", "links": [],
                "extent": { "spatial": { "bbox": [[0, 0, 1, 1]] }, "temporal": { "interval": [["2024-01-01T00:00:00Z", null]] } },
                "stac_extensions": [format!("{url}/moved.json"), format!("{url}/gone.json")],
            })
        };
        let list = serde_json::json!({ "collections": [collection("a"), collection("b")] });
        let report = validate_stac_document(&list, "", &DOWNLOAD).unwrap();
        let errors: Vec<_> = report.errors.iter().map(|e| (e.path.as_str(), e.message.contains("could not be used"))).collect();
        // A schema that cannot be read is reported for each document that declares it.
        let expected = [
            ("collections[0]", false),
            ("collections[0].stac_extensions[1]", true),
            ("collections[1]", false),
            ("collections[1].stac_extensions[1]", true),
        ];
        assert_eq!(errors, expected);
        // Each schema is asked for once.
        let asked = |path: &str| seen.lock().unwrap().iter().filter(|r| r.split(' ').nth(1) == Some(path)).count();
        assert_eq!((asked("/moved.json"), asked("/gone.json")), (1, 1));
        // Nor is a member shown as checked when downloads are off.
        let offline = validate_stac_document(&list, "", &Default::default()).unwrap();
        for member in ["a", "b"] {
            let errors: Vec<_> = offline.errors.iter().filter(|e| e.id.as_deref() == Some(member)).collect();
            assert!(errors.len() == 2 && errors.iter().all(|e| e.message.contains("was not checked")), "{offline:?}");
        }
        assert!(report.errors[0].message.contains("x:field"), "{report:?}");
    }

    #[cfg(remote)]
    #[test]
    fn references_and_parts_of_schemas_are_read_through_redirects() {
        let (url, _) = serve(|request| {
            let ok = |body: &str| format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            match request.split(' ').nth(1).unwrap() {
                "/ext.json" => ok(r##"{"required": ["x:whole"], "$defs": {"part": {"$ref": "/latest/a.json"}}}"##),
                "/latest/a.json" => {
                    "HTTP/1.1 302 Found\r\nLocation: /v1/sub/a.json\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into()
                }
                "/v1/sub/a.json" => ok(r#"{"allOf": [{"$ref": "b.json"}]}"#),
                "/v1/sub/b.json" => ok(r#"{"required": ["x:part"]}"#),
                _ => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into(),
            }
        });
        let errors = |extension: String| {
            let catalog = serde_json::json!({
                "type": "Catalog", "stac_version": "1.1.0", "id": "c", "description": "d", "links": [], "stac_extensions": [extension],
            });
            let report = validate_stac_document(&catalog, "", &DOWNLOAD).unwrap();
            report.errors.into_iter().map(|e| e.message).collect::<Vec<_>>()
        };
        assert_eq!(errors(format!("{url}/ext.json#/$defs/part")), ["\"x:part\" is required"]);
        assert_eq!(errors(format!("{url}/ext.json#")), ["\"x:whole\" is required"]);
        let missing = errors(format!("{url}/ext.json#/$defs/none"));
        assert!(missing.len() == 1 && missing[0].contains("could not be used"), "{missing:?}");
    }

    #[test]
    fn moved_schemas_keep_their_identifiers() {
        let id = |schema| super::with_location(schema, "https://h/v1/a.json");
        assert_eq!(id(serde_json::json!({}))["$id"], "https://h/v1/a.json");
        assert_eq!(id(serde_json::json!({ "$id": "b.json" }))["$id"], "https://h/v1/b.json");
        assert_eq!(id(serde_json::json!({ "$id": "https://x/c.json" }))["$id"], "https://x/c.json");
        assert_eq!(id(serde_json::json!({ "$id": "//x/v2/c.json" }))["$id"], "https://x/v2/c.json");
        assert_eq!(id(serde_json::json!({ "$id": "/c.json" }))["$id"], "https://h/c.json");
        assert_eq!(id(serde_json::json!({ "$id": "urn:x:c" }))["$id"], "urn:x:c");
        assert_eq!(id(serde_json::json!({ "$id": "#c" }))["$id"], "#c");
        assert_eq!(id(serde_json::json!({ "$schema": "http://json-schema.org/draft-04/schema#" }))["id"], "https://h/v1/a.json");
        assert_eq!(id(serde_json::json!(true)), true);
    }

    #[test]
    fn schemas_of_terrio_are_known_by_either_scheme() {
        let name = "stac-extensions.github.io/raster/v2.0.0/schema.json";
        assert!(builtin(&format!("https://{name}")).is_some() && builtin(&format!("http://{name}")).is_some());
    }

    #[test]
    fn file_uris_name_paths() {
        let path = |uri: &str| file_uri_path(uri).map(|p| p.to_str().unwrap().to_string());
        assert_eq!(path("file:///data/a%20b.tif").as_deref(), Some("/data/a b.tif"));
        assert_eq!(path("file://localhost/data/a.tif").as_deref(), Some("/data/a.tif"));
        assert_eq!(path("/data/a.tif"), None);
        if cfg!(windows) {
            assert_eq!(path("file:///C:/data/a.tif").as_deref(), Some("C:/data/a.tif"));
            assert_eq!(path("file://server/share/a.tif").as_deref(), Some("//server/share/a.tif"));
        }
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a b.json"), "{}").unwrap();
        let folder = dir.path().to_str().unwrap().replace('\\', "/");
        let link = |name: &str| serde_json::json!({ "rel": "child", "href": format!("file:///{}/{name}", folder.trim_start_matches('/')) });
        let links = [link("a%20b.json"), link("gone.json")];
        let catalog = serde_json::json!({ "type": "Catalog", "stac_version": "1.1.0", "id": "c", "description": "d", "links": links });
        let report = validate_stac_document(&catalog, "", &StacValidationOptions { check_links: true, ..Default::default() }).unwrap();
        assert_eq!((report.links_checked, report.errors.len(), report.errors[0].path.as_str()), (Some(1), 1, "links[1].href"));
    }

    /// The tests run in the crate's folder, which has a `src/lib.rs`.
    #[cfg(not(windows))]
    #[test]
    fn files_of_other_hosts_are_not_taken_for_relative_ones() {
        assert!(std::path::Path::new("src/lib.rs").exists());
        let links = [serde_json::json!({ "rel": "child", "href": "file://src/lib.rs" })];
        let catalog = serde_json::json!({ "type": "Catalog", "stac_version": "1.1.0", "id": "c", "description": "d", "links": links });
        let options = StacValidationOptions { check_links: true, ..Default::default() };
        let report = validate_stac_document(&catalog, "", &options).unwrap();
        assert_eq!((report.links_checked, report.errors.len(), report.warnings.len()), (Some(0), 0, 1), "{report:?}");
        assert!(report.warnings[0].message.contains("another host"), "{report:?}");
    }

    #[test]
    fn masked_reports_of_links_do_not_quote_the_document() {
        let dir = tempfile::tempdir().unwrap();
        let location = dir.path().join("catalog.json");
        std::fs::write(dir.path().join("SECRET.json"), "{}").unwrap();
        // One that exists, is missing, cannot be opened (a name with a null character) and is not checked.
        let hrefs = ["SECRET.json", "SECRET-gone.json", "SECRET\0.json", "ftp://SECRET/a.json", "mailto:SECRET"];
        let links: Vec<_> = hrefs.iter().map(|href| serde_json::json!({ "rel": "child", "href": href })).collect();
        let catalog = serde_json::json!({ "type": "Catalog", "stac_version": "1.1.0", "id": "SECRET", "description": "d", "links": links });
        let report = |mask_values| {
            let options = StacValidationOptions { check_links: true, mask_values, ..Default::default() };
            validate_stac_document(&catalog, location.to_str().unwrap(), &options).unwrap()
        };
        let (masked, open) = (report(true), report(false));
        assert!(!format!("{masked:?}").contains("SECRET"), "{masked:?}");
        // They differ in what they quote only.
        let places = |issues: &[super::StacIssue]| issues.iter().map(|i| i.path.clone()).collect::<Vec<_>>();
        assert_eq!(
            (masked.links_checked, places(&masked.errors), places(&masked.warnings)),
            (Some(1), places(&open.errors), places(&open.warnings))
        );
        let messages: Vec<_> = masked.errors.iter().chain(&masked.warnings).map(|i| i.message.as_str()).collect();
        for expected in ["does not exist", "could not be opened", "was not checked"] {
            assert!(messages.contains(&expected), "{expected}: {masked:?}");
        }
        assert!(open.errors.iter().any(|e| e.id.as_deref() == Some("SECRET") && e.message.contains("SECRET-gone.json")), "{open:?}");
    }

    #[test]
    fn queries_of_relative_links_are_not_quoted() {
        for query in ["?token=SECRET", "?custom=SECRET", "#SECRET"] {
            let links = [serde_json::json!({ "rel": "self", "href": format!("items/a.json{query}") })];
            let catalog = serde_json::json!({ "type": "Catalog", "stac_version": "1.1.0", "id": "c", "description": "d", "links": links });
            let report = validate_stac_document(&catalog, "", &Default::default()).unwrap();
            assert!(report.errors.iter().any(|e| e.message.contains("items/a.json") && e.message.contains("absolute URL")), "{report:?}");
            assert!(!format!("{report:?}").contains("SECRET"), "{report:?}");
        }
    }

    #[test]
    fn only_search_parameters_are_shown() {
        for (location, shown) in [
            (
                "https://a.com/search?collections=dem,laz&limit=20&bbox=-85,37,-84,38&datetime=2026-01-01%2F..",
                "https://a.com/search?collections=dem,laz&limit=20&bbox=-85,37,-84,38&datetime=2026-01-01%2F..",
            ),
            ("https://a.com/search?limit=2&api_key=SECRET&ids=x", "https://a.com/search?limit=2&api_key=<redacted>&ids=x"),
            ("https://u:SECRET@a.com/search?token=SECRET", "https://a.com/search?token=<redacted>"),
            ("https://a.com/x.tif?SECRET", "https://a.com/x.tif?<redacted>"),
            ("https://a.com/x.tif?SECRET==&limit=1", "https://a.com/x.tif?<redacted>&limit=1"),
            ("https://a.com/?limit=1;sig=SECRET", "https://a.com/?limit=<redacted>"),
            ("https://a.com/?ids=1%26sig%3DSECRET", "https://a.com/?ids=<redacted>"),
            ("https://a.com/?ids=1%2526sig%253DSECRET", "https://a.com/?ids=<redacted>"),
            ("https://a.com/?ids=https://u:SECRET@b.com", "https://a.com/?ids=<redacted>"),
            ("https://a.com/?limit=1#SECRET", "https://a.com/?limit=1#<redacted>"),
            ("https://a.com/#SECRET?limit=1", "https://a.com/#<redacted>"),
            ("https://a.com/items/x", "https://a.com/items/x"),
            ("items/x.json", "items/x.json"),
        ] {
            assert_eq!(shown_location(location), shown);
        }
        for secret in
            ["https://a.com/?LIMIT=SECRET", "HTTPS://a.com/?sig=SECRET", "https://a.com/?limit%3DSECRET", "https://a.com/?a=b=SECRET"]
        {
            assert!(!shown_location(secret).contains("SECRET"), "{secret}: {}", shown_location(secret));
        }
    }
}
