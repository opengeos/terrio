// SPDX-FileCopyrightText: Copyright (c) 2021, Even Rouault <even dot rouault at spatialys.com>
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//
// Derived from (translated to Rust and modified):
//   GDAL v3.13.3:
//     frmts/stacit/stacitdataset.cpp

//! SpatioTemporal Asset Catalog (STAC) documents as datasets, as GDAL's STACIT driver and its
//! GeoJSON driver read them.
//!
//! - A STAC Item, ItemCollection (such as a STAC API search result), Collection or Catalog (local
//!   or remote JSON) opens as a vector layer of item footprints with their properties, read as
//!   GDAL reads STAC GeoJSON: the properties, the item's other members (`stac_version`, `links`,
//!   `stac_extensions`, `collection`) and each asset's members as `assets.<asset>.<member>`.
//!   Search results are followed through their `next` links, and collections through their
//!   `item` and `items` links, up to 1000 items by default (`max_items=N`, 0 for no limit).
//! - `STAC:"item.json":asset` (or `item.json!asset`) opens an asset of an item, its href
//!   resolved against the item's location. Cloud Optimized GeoTIFFs are read in place.
//! - `STACIT:"source":asset=name` mosaics an asset of the items of a search or item collection,
//!   as GDAL's STACIT driver does: one subdataset per collection, asset and CRS
//!   (`collection=`, `asset=` and `crs=` filters), items drawn in ascending datetime order onto
//!   a grid at the items' average resolution (`resolution=highest|lowest|average`), read by
//!   window from the items' files.
//!
//! - Search pages are followed through their `next` links whether they are `GET` or `POST`
//!   requests (with the link's `body`, `merge` and `headers`), and `STACIT:"url":method=POST`
//!   sends a search URL's query parameters as a `POST` body, as pystac-client does.
//! - Assets on Microsoft Planetary Computer (Azure Blob Storage hrefs of items read from its API
//!   or linking to it) are signed with its SAS tokens, as `planetary_computer.sign()` does (see
//!   [`SignMode`]): `STACIT:` names take a `sign=` option, `STAC:` names follow
//!   `TERRIO_STAC_SIGN`. An item file without links to Planetary Computer is signed only with
//!   `planetary_computer`.
//!
//! [`crate::info::info_path`] lists an item's assets, or a collection's mosaics, as subdatasets.

use crate::cog::{LazyRaster, Window, WindowOptions, WindowSource};
use crate::crs::SpatialRef;
use crate::formats::{RasterDriver, VectorDriver};
use crate::info::{Info, InfoOptions, Subdataset};
use crate::ops::vrt::SourceRead;
use crate::raster::DataType;
use crate::raster::RasterData;
use crate::{Dataset, Error, RasterDataset, Result, VectorDataset};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};

/// The most items read by default, as in GDAL's STACIT driver.
pub const DEFAULT_MAX_ITEMS: usize = 1000;

fn bad(msg: impl std::fmt::Display) -> Error {
    Error::InvalidData(format!("STAC: {msg}"))
}

fn is_url(s: &str) -> bool {
    let l = s.to_ascii_lowercase();
    l.starts_with("http://") || l.starts_with("https://")
}

/// A location's bytes: a local file, a URL or object storage, or a zip archive member. A remote
/// file named as a document (`.json`, `.geojson`) is read by range, as GDAL's `/vsicurl/` reads it
/// (a server that ignores ranges is refused for a file more than ten times the first request);
/// other URLs (STAC API endpoints) with one request. Either is capped at `CPL_JSON_MAX_SIZE`.
#[cfg(test)]
pub(crate) fn fetch(loc: &str) -> Result<Vec<u8>> {
    fetch_document(loc).map(|(bytes, _)| bytes)
}

/// A document's bytes and effective location, retained together through redirects and caching.
pub(crate) fn fetch_document(loc: &str) -> Result<(Vec<u8>, String)> {
    fetch_as(loc, false)
}

/// [`fetch_document`] of a link that a document chose.
#[cfg(feature = "stac-validate")]
pub(crate) fn fetch_link(loc: &str) -> Result<(Vec<u8>, String)> {
    fetch_as(loc, true)
}

fn fetch_as(loc: &str, link: bool) -> Result<(Vec<u8>, String)> {
    use crate::vfs::Location;
    #[cfg(not(remote))]
    let _ = link;
    match Location::parse(loc) {
        Location::Local(p) => Ok((std::fs::read(p)?, loc.to_string())),
        #[cfg(remote)]
        l @ (Location::Url(_) | Location::S3 { .. }) => {
            let remote = l.remote().ok_or_else(|| bad(format!("'{loc}' is not remote")))?;
            let name = l.file_name().to_ascii_lowercase();
            if name.ends_with(".json") || name.ends_with(".geojson") {
                crate::http::get_file_response(&remote, link_redirects(link))
            } else {
                crate::http::get_capped_response(&remote, crate::http::json_max_size(), link_redirects(link))
            }
            .map(|response| {
                let location = if matches!(l, Location::S3 { .. }) {
                    loc.to_string()
                } else {
                    azure_document_location(loc, &remote, &response.url).unwrap_or(response.url)
                };
                (response.body, location)
            })
        }
        _ => {
            let local = crate::vfs::resolve(loc)?;
            Ok((std::fs::read(local.path())?, loc.to_string()))
        }
    }
}

/// Preserve provider authentication for relative Azure targets, only while the wire origin
/// remains the configured store. Rebase same-origin path redirects within that endpoint.
#[cfg(remote)]
pub(crate) fn azure_document_location(location: &str, remote: &crate::http::Remote, response: &str) -> Option<String> {
    let rest = location.strip_prefix("az://").or_else(|| location.strip_prefix("/vsiaz/"))?;
    let crate::http::Remote::Url(asked) = remote else { return None };
    let asked = asked.strip_prefix(crate::http::azure_bearer_prefix()).unwrap_or(asked);
    if crate::vfs::url_origin(asked) != crate::vfs::url_origin(response) {
        return None;
    }
    let path = if crate::config::get("AZURE_STORAGE_ACCOUNT").is_some() { rest } else { rest.split_once('/')?.1 };
    let path = path.split(['?', '#']).next()?;
    let endpoint = asked.split(['?', '#']).next()?.strip_suffix(path)?;
    let redirected = response.split(['?', '#']).next()?.strip_prefix(endpoint)?;
    let logical = location.split(['?', '#']).next()?.strip_suffix(path)?;
    Some(format!("{logical}{redirected}"))
}

/// How the requests of a link a document chose follow redirects: to the origin [`may_follow`]
/// allowed only, unless `TERRIO_STAC_FOLLOW_CROSS_ORIGIN=YES`, as the link itself (else a
/// same-origin link redirected by its server to another origin would escape the check). Across
/// origins, no header the document supplies is sent. A request the caller chose, and a link
/// with `TERRIO_STAC_FOLLOW_CROSS_ORIGIN=YES`, follow them as a read does
/// ([`crate::http::Redirects::for_reads`]: anywhere, unless `TERRIO_HTTP_FOLLOW_CROSS_ORIGIN`
/// keeps reads on their origin).
#[cfg(remote)]
fn link_redirects(link: bool) -> crate::http::Redirects {
    if link && !option_on("TERRIO_STAC_FOLLOW_CROSS_ORIGIN") {
        crate::http::Redirects::SameOrigin
    } else {
        crate::http::Redirects::for_reads()
    }
}

fn fetch_json(loc: &str) -> Result<(Value, String)> {
    fetch_link_document(loc, false)
}

fn fetch_link_document(loc: &str, link: bool) -> Result<(Value, String)> {
    let (bytes, location) = fetch_as(loc, link)?;
    Ok((parse_document(&bytes, &location)?, location))
}

/// Identifies STAC metadata as GDAL 3.13.3's STACIT/STACTA drivers do, including JSONC.
fn has_stac_marker(bytes: &[u8]) -> bool {
    String::from_utf8_lossy(bytes).contains("\"stac_version\"") || crate::stacta::names_tiled_assets(bytes)
}

/// Whether a document's text has what STAC metadata needs: its marker, asset templates, or an
/// escaped ASCII character, which could spell them.
fn may_hold_stac(bytes: &[u8]) -> bool {
    let text = String::from_utf8_lossy(bytes);
    has_stac_marker(bytes)
        || text.contains("\"asset_templates\"")
        || text.match_indices("\\u00").any(|(i, _)| matches!(text.as_bytes().get(i + 4), Some(b'2'..=b'7')))
}

/// Checks declared asset credentials before any later metadata error can trigger a fallback.
fn parse_document(bytes: &[u8], loc: &str) -> Result<Value> {
    let doc: Value = serde_json::from_slice(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes))
        .map_err(|e| bad(format!("{}: {e}", crate::vsi::listing::redact_url(loc))))?;
    if doc.get("stac_version").is_some() || kind(&doc).is_some() || crate::stacta::is_stacta(&doc) {
        check_document_assets(&doc, loc)?;
    }
    Ok(doc)
}

/// A page of search results to request: a `GET` of a URL, or a `POST` of a JSON body.
#[derive(Debug, Clone, PartialEq)]
struct Request {
    url: String,
    /// The `POST` body, `None` for a `GET`.
    body: Option<Value>,
    headers: Vec<(String, String)>,
}

impl Request {
    fn get(url: &str) -> Self {
        Self { url: url.to_string(), body: None, headers: Vec::new() }
    }

    /// Fetches the page: a request the caller made, or with `link`, one a document's `next` link
    /// chose, whose redirects lead to its own origin only (see [`link_redirects`]).
    fn fetch(&mut self, link: bool) -> Result<Value> {
        let (bytes, location) = match &self.body {
            None if self.headers.is_empty() => fetch_as(&self.url, link)?,
            #[cfg(remote)]
            body => {
                let bytes = body.as_ref().map(serde_json::to_vec).transpose().map_err(bad)?;
                let response = crate::http::request_response(
                    if body.is_some() { "POST" } else { "GET" },
                    &self.url,
                    bytes.as_deref(),
                    &self.headers,
                    crate::http::json_max_size(),
                    link_redirects(link),
                )?;
                (response.body, response.url)
            }
            #[cfg(not(remote))]
            _ => return Err(bad("POST requests and request headers need the `remote` feature")),
        };
        if crate::vfs::url_origin(&self.url) != crate::vfs::url_origin(&location) {
            self.headers.clear();
        }
        self.url = location;
        parse_document(&bytes, &self.url)
    }
}

/// The request of a page's `next` link: a `GET` link if the page has one, else a `POST` link,
/// its body merged into the request's when the link says `merge` (STAC API's pagination).
fn next_request(doc: &Value, cur: &Request) -> Option<Request> {
    let links: Vec<&Value> = doc["links"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|l| {
            l["rel"] == "next" && l["type"].as_str().is_none_or(|t| t == "application/geo+json" || t == "application/json" || t.is_empty())
        })
        .collect();
    let method = |l: &Value| l["method"].as_str().unwrap_or("GET").to_ascii_uppercase();
    let link = links.iter().find(|l| method(l) == "GET").or_else(|| links.iter().find(|l| method(l) == "POST"))?;
    let url = resolve_href(&cur.url, link["href"].as_str()?);
    // A header of several values (an array) is sent once per value, as STAC API says.
    let link_headers: Vec<(String, String)> = link["headers"]
        .as_object()
        .into_iter()
        .flatten()
        .flat_map(|(k, v)| match v {
            Value::Array(values) => values.iter().filter_map(|x| Some((k.clone(), x.as_str()?.to_string()))).collect::<Vec<_>>(),
            other => other.as_str().map(|x| vec![(k.clone(), x.to_string())]).unwrap_or_default(),
        })
        .collect();
    // The previous page's headers (keys, perhaps) go only to the same origin: as they are when the
    // link has none, under the link's when it says `merge`.
    let same_origin = crate::vfs::url_origin(&url).is_some() && crate::vfs::url_origin(&url) == crate::vfs::url_origin(&cur.url);
    let headers = match (same_origin, link_headers.is_empty(), link["merge"] == true) {
        (true, true, _) => cur.headers.clone(),
        (true, false, true) => {
            let mut h: Vec<(String, String)> =
                cur.headers.iter().filter(|(k, _)| !link_headers.iter().any(|(l, _)| l.eq_ignore_ascii_case(k))).cloned().collect();
            h.extend(link_headers);
            h
        }
        (true, false, false) => link_headers,
        // Another origin gets no header: neither the previous page's (keys, perhaps) nor any the
        // document supplies.
        (false, ..) => Vec::new(),
    };
    if method(link) == "GET" {
        return Some(Request { url, body: None, headers });
    }
    let body = match (&cur.body, &link["body"]) {
        (Some(Value::Object(prev)), Value::Object(b)) if link["merge"] == true && same_origin => {
            let mut m = prev.clone();
            m.extend(b.iter().map(|(k, v)| (k.clone(), v.clone())));
            Value::Object(m)
        }
        (_, Value::Object(b)) => Value::Object(b.clone()),
        // A link without a body repeats the search, to its own origin only.
        (Some(prev), _) if same_origin => prev.clone(),
        _ => json!({}),
    };
    Some(Request { url, body: Some(body), headers })
}

/// A `datetime` search parameter with its dates and months as RFC 3339 instants, as
/// pystac-client sends it (`2023-07` is `2023-07-01T00:00:00Z/2023-07-31T23:59:59Z`): servers
/// reject bare dates in `POST` bodies.
fn rfc3339_interval(v: &str) -> String {
    let parts: Vec<&str> = v.split('/').map(str::trim).collect();
    let days_in = |y: i64, m: i64| match m {
        2 if (y % 4 == 0 && y % 100 != 0) || y % 400 == 0 => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    // The first and last instants of a year, month or day; `None` for anything else.
    let expand = |p: &str| -> Option<(String, String)> {
        let n: Vec<i64> = p.split('-').map(|x| x.parse().ok()).collect::<Option<_>>()?;
        let ok = p.len() == [4, 7, 10][n.len().clamp(1, 3) - 1];
        match n[..] {
            [y] if ok => Some((format!("{y:04}-01-01T00:00:00Z"), format!("{y:04}-12-31T23:59:59Z"))),
            [y, m] if ok && (1..=12).contains(&m) => {
                Some((format!("{y:04}-{m:02}-01T00:00:00Z"), format!("{y:04}-{m:02}-{:02}T23:59:59Z", days_in(y, m))))
            }
            [y, m, d] if ok && (1..=12).contains(&m) && (1..=days_in(y, m)).contains(&d) => {
                Some((format!("{y:04}-{m:02}-{d:02}T00:00:00Z"), format!("{y:04}-{m:02}-{d:02}T23:59:59Z")))
            }
            _ => None,
        }
    };
    match parts[..] {
        [one] => match expand(one) {
            Some((a, b)) => format!("{a}/{b}"),
            None => one.to_string(),
        },
        [a, b] => {
            let a = expand(a).map_or_else(|| a.to_string(), |(s, _)| s);
            let b = expand(b).map_or_else(|| b.to_string(), |(_, e)| e);
            format!("{a}/{b}")
        }
        _ => v.to_string(),
    }
}

/// The `POST` request of a STAC API search URL's query parameters, as pystac-client builds it
/// (`bbox`, `collections` and `ids` as arrays, `limit` as a number, `intersects`, `query` and
/// `filter` as JSON, `sortby` and `fields` as their objects).
fn post_request(source: &str) -> Request {
    let (url, query) = source.split_once('?').unwrap_or((source, ""));
    let mut body = serde_json::Map::new();
    for kv in query.split('&').filter(|kv| !kv.is_empty()) {
        let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
        let (k, v) = (crate::vfs::decode_query_component(k).into_owned(), crate::vfs::decode_query_component(v).into_owned());
        let list = || Value::Array(v.split(',').map(|s| Value::String(s.trim().to_string())).collect());
        let value = match k.as_str() {
            "bbox" => Value::Array(v.split(',').filter_map(|n| n.trim().parse::<f64>().ok()).map(Value::from).collect()),
            "collections" | "ids" => list(),
            "limit" => v.parse::<u64>().map(Value::from).unwrap_or(Value::String(v)),
            "datetime" => Value::String(rfc3339_interval(&v)),
            "sortby" => Value::Array(
                v.split(',')
                    .map(|f| {
                        let f = f.trim();
                        let (dir, field) = match f.strip_prefix('-') {
                            Some(r) => ("desc", r),
                            None => ("asc", f.strip_prefix('+').unwrap_or(f)),
                        };
                        json!({"field": field, "direction": dir})
                    })
                    .collect(),
            ),
            "fields" => {
                let (mut include, mut exclude) = (Vec::new(), Vec::new());
                for f in v.split(',').map(str::trim).filter(|f| !f.is_empty()) {
                    match f.strip_prefix('-') {
                        Some(r) => exclude.push(r.to_string()),
                        None => include.push(f.strip_prefix('+').unwrap_or(f).to_string()),
                    }
                }
                json!({"include": include, "exclude": exclude})
            }
            _ => match serde_json::from_str::<Value>(&v) {
                Ok(j @ (Value::Object(_) | Value::Array(_))) => j,
                _ => Value::String(v),
            },
        };
        body.insert(k, value);
    }
    // A text filter (CQL2 text) needs its language said in a POST body.
    if body.get("filter").is_some_and(Value::is_string) && !body.contains_key("filter-lang") {
        body.insert("filter-lang".into(), json!("cql2-text"));
    }
    Request { url: url.to_string(), body: Some(Value::Object(body)), headers: Vec::new() }
}

/// Whether a location is on the local file system: a local path, or an archive or subfile held in one.
fn local_backed(loc: &crate::vfs::Location) -> bool {
    loc.is_local_backed()
}

/// Whether `href`, resolved from a document at `doc_loc`, names local files although the document
/// itself is not on the local file system. A remote document is not trusted to read local files
/// (`file://`, local paths, `/vsizip/` of a local archive), whose pixels and metadata would go
/// back to whoever opened it.
pub(crate) fn names_local_files(doc_loc: &str, href: &str) -> bool {
    let parse = crate::vfs::Location::parse;
    !local_backed(&parse(asset_location(doc_loc))) && local_backed(&parse(asset_location(href)))
}

/// The backing filename of a supported subdataset selector, or the ordinary asset location.
fn asset_location(href: &str) -> &str {
    crate::ops::vrt::subdataset_parts(href).ok().flatten().map_or(href, |(_, file, _)| file)
}

/// Remote-document provenance retained by deferred raster reads. The original credential
/// decision survives configuration changes, because a cached HTTP client retains its auth.
#[derive(Clone)]
pub(crate) struct AssetReadPolicy {
    document: String,
    same_origin_allowed: std::sync::Arc<std::sync::atomic::AtomicBool>,
    #[cfg(remote)]
    source: String,
    credentialed: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

// This scopes synchronous nested opens. Deferred rasters capture the policy and install it
// on their reading thread, including workers. A future task that opens new sources directly
// on another thread must carry the policy explicitly; copying config alone is insufficient.
thread_local! {
    static ASSET_READ_POLICY: std::cell::RefCell<Option<AssetReadPolicy>> = const { std::cell::RefCell::new(None) };
    static DOCUMENT_READ_OBSERVER: std::cell::RefCell<Option<AssetReadPolicy>> = const { std::cell::RefCell::new(None) };
}

/// Observe redirects of caller-selected document transport without granting its contents access.
pub(crate) struct DocumentReadScope {
    previous: Option<AssetReadPolicy>,
    _thread: std::marker::PhantomData<std::rc::Rc<()>>,
}

impl Drop for DocumentReadScope {
    fn drop(&mut self) {
        DOCUMENT_READ_OBSERVER.with(|p| *p.borrow_mut() = self.previous.take());
    }
}

pub(crate) struct AssetReadScope {
    previous: Option<AssetReadPolicy>,
    // A thread-local scope must be restored on the thread that entered it.
    _thread: std::marker::PhantomData<std::rc::Rc<()>>,
}

impl Drop for AssetReadScope {
    fn drop(&mut self) {
        ASSET_READ_POLICY.with(|p| *p.borrow_mut() = self.previous.take());
    }
}

impl AssetReadPolicy {
    pub(crate) fn current() -> Option<Self> {
        ASSET_READ_POLICY.with(|p| p.borrow().clone())
    }

    #[cfg(remote)]
    pub(crate) fn document_observer() -> Option<Self> {
        DOCUMENT_READ_OBSERVER.with(|p| p.borrow().clone())
    }

    /// The caller chose this transport, but every redirect crossing constrains later sources.
    pub(crate) fn observe_transport(&self) -> DocumentReadScope {
        let previous = DOCUMENT_READ_OBSERVER.with(|p| p.replace(Some(self.clone())));
        DocumentReadScope { previous, _thread: std::marker::PhantomData }
    }

    /// The provenance of a directly selected remote document. Its own transport is chosen by
    /// the caller; datasets named by its contents must obey the remote asset policy.
    /// An inherited document keeps its original origin and credential requirements.
    pub(crate) fn for_document(document: &str) -> Result<Option<Self>> {
        if Self::current().is_some() {
            return Self::nested(document);
        }
        if local_backed(&crate::vfs::Location::parse(document)) {
            return Ok(None);
        }
        let cloud = cloud_aliases(document);
        Ok(Some(Self {
            document: document.to_string(),
            same_origin_allowed: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(!(cloud.0 || cloud.1 || cloud.2))),
            #[cfg(remote)]
            source: document.to_string(),
            credentialed: Default::default(),
        }))
    }

    /// A policy for the asset document `document`, credentials already seen as `credentialed`.
    #[cfg(test)]
    pub(crate) fn for_tests(document: &str, credentialed: bool) -> Self {
        Self {
            document: document.to_string(),
            same_origin_allowed: Default::default(),
            #[cfg(remote)]
            source: document.to_string(),
            credentialed: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(credentialed)),
        }
    }

    fn for_asset(document: &str, href: &str) -> Result<Option<Self>> {
        let selected = match parse_name(href) {
            Some(Name::Asset { item, .. }) => Some(item),
            Some(Name::Mosaic { source, .. }) => Some(source),
            None => crate::stacta::document_location(href).transpose()?,
        };
        let href = asset_location(selected.as_deref().unwrap_or(href));
        let inherited = Self::current();
        // A nested document must not replace the original catalog's origin and thereby turn
        // a cross-origin authenticated read into a same-origin exemption.
        let document = inherited.as_ref().map_or(document, |p| p.document.as_str());
        let same_origin_allowed =
            inherited.as_ref().is_none_or(|policy| policy.same_origin_allowed.load(std::sync::atomic::Ordering::Relaxed));
        check_asset_access_with_origin(document, href, same_origin_allowed)?;
        if local_backed(&crate::vfs::Location::parse(document)) {
            return Ok(None);
        }
        #[cfg(remote)]
        let credentialed = asset_uses_credentials_with_origin(document, href, same_origin_allowed);
        #[cfg(not(remote))]
        let credentialed = false;
        // Nested eager opens can finish before their pixels become a lazy memory raster.
        // Share the requirement so an inner GDAL/authenticated read marks its parent too.
        let same_origin_allowed =
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(same_origin_allowed && same_http_asset_origin(document, href)));
        let document = document.to_string();
        let required = inherited.map(|p| p.credentialed).unwrap_or_else(|| std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)));
        if credentialed {
            required.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        Ok(Some(Self {
            document,
            same_origin_allowed,
            #[cfg(remote)]
            source: href.to_string(),
            credentialed: required,
        }))
    }

    /// Whether a read under this policy used the user's credentials.
    #[cfg(all(remote, feature = "zarr"))]
    pub(crate) fn is_credentialed(&self) -> bool {
        self.credentialed.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub(crate) fn check_consent(&self) -> Result<()> {
        if self.credentialed.load(std::sync::atomic::Ordering::Relaxed) && !option_on("TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS") {
            return Err(Error::InvalidArgument(
                "STAC: cached credentialed asset requires TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS=YES".into(),
            ));
        }
        Ok(())
    }

    pub(crate) fn enter(&self) -> Result<AssetReadScope> {
        self.check_consent()?;
        let previous = ASSET_READ_POLICY.with(|p| p.replace(Some(self.clone())));
        Ok(AssetReadScope { previous, _thread: std::marker::PhantomData })
    }

    #[cfg(remote)]
    pub(crate) fn check_client(&self, url: &str, authenticated: bool, native_cloud: bool) -> Result<()> {
        let cloud = cloud_aliases(&self.source);
        let exempt = self.same_origin_allowed.load(std::sync::atomic::Ordering::Relaxed)
            && !native_cloud
            && !cloud.0
            && !cloud.1
            && !cloud.2
            && same_http_asset_origin(&self.document, url);
        if authenticated && !exempt {
            self.credentialed.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        self.check_consent()
    }

    #[cfg(remote)]
    pub(crate) fn has_ambient_query(&self, url: &str) -> bool {
        let Some((_, query)) = url.split_once('?') else { return false };
        // A signed archive href can have a member suffix after its query. Credentials already
        // present in that href belong to the document, rather than the caller's configuration.
        cloud_aliases(&self.source).2 && !self.source.contains(&format!("?{query}"))
    }

    #[cfg(remote)]
    pub(crate) fn observe_response(&self, requested: &str, response: &str) {
        if crate::vfs::url_origin(requested) != crate::vfs::url_origin(response) {
            self.observe_cross_origin();
        }
    }

    #[cfg(remote)]
    pub(crate) fn observe_cross_origin(&self) {
        self.same_origin_allowed.store(false, std::sync::atomic::Ordering::Relaxed);
    }

    pub(crate) fn enter_nested(path: &str) -> Result<Option<AssetReadScope>> {
        Self::nested(path)?.as_ref().map(Self::enter).transpose()
    }

    /// Checks a nested raster against the remote document, rather than its immediate parent.
    pub(crate) fn nested(path: &str) -> Result<Option<Self>> {
        Self::current().map_or(Ok(None), |p| Self::for_asset(&p.document, path))
    }
}

/// A read-time snapshot for workers that may open nested sources. Options and provenance
/// travel together; the lexical scope itself stays on the thread that enters it.
pub(crate) struct AssetReadContext {
    policy: Option<AssetReadPolicy>,
    options: crate::config::ThreadOptions,
}

pub(crate) struct AssetReadContextScope {
    _policy: Option<AssetReadScope>,
    _options: crate::config::ThreadOptionsScope,
}

impl AssetReadContext {
    pub(crate) fn capture(policy: Option<AssetReadPolicy>) -> Self {
        Self { policy, options: crate::config::ThreadOptions::capture() }
    }

    pub(crate) fn check(&self) -> Result<()> {
        let _scope = self.enter()?;
        Ok(())
    }

    pub(crate) fn enter(&self) -> Result<AssetReadContextScope> {
        let options = self.options.enter();
        let mut scope = AssetReadContextScope { _policy: None, _options: options };
        scope._policy = Some(match &self.policy {
            Some(policy) => policy.enter()?,
            // A snapshot without provenance must clear a suspended worker task's policy too.
            None => AssetReadScope { previous: ASSET_READ_POLICY.with(|p| p.take()), _thread: std::marker::PhantomData },
        });
        Ok(scope)
    }

    /// Runs `f`, a blocking leaf, with the options of the snapshot alone.
    #[cfg(all(remote, feature = "zarr"))]
    pub(crate) fn as_opened<T>(&self, f: impl FnOnce() -> T) -> T {
        crate::config::with_thread_options(self.options.clone(), f)
    }

    /// Enters the snapshot of an open for a read of the calling thread, whose consent is the one
    /// that counts.
    #[cfg(all(remote, feature = "zarr"))]
    pub(crate) fn enter_for_read(&self) -> Result<AssetReadContextScope> {
        const CONSENT: &str = "TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS";
        let mut options = self.options.clone();
        options.insert(CONSENT.to_string(), Some(crate::config::get(CONSENT).unwrap_or_default()));
        Self { policy: self.policy.clone(), options }.enter()
    }
}

pub(crate) fn with_asset_read<T>(document: &str, href: &str, read: impl FnOnce() -> Result<T>) -> Result<T> {
    let policy = AssetReadPolicy::for_asset(document, href)?;
    let _scope = policy.as_ref().map(AssetReadPolicy::enter).transpose()?;
    read()
}

/// GDAL 3.13.3 may use auth sources or nested datasets that native readers cannot inspect.
/// A remote STAC-selected read therefore needs explicit consent before entering GDAL.
#[cfg(feature = "gdal")]
pub(crate) fn check_gdal_asset_read() -> Result<()> {
    if let Some(policy) = AssetReadPolicy::current() {
        if !option_on("TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS") {
            return Err(Error::InvalidArgument("STAC: GDAL asset reads require TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS=YES".into()));
        }
        // Cached GDAL-backed pixels still came from an opaque, explicitly consented read.
        policy.credentialed.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    Ok(())
}

/// Checks an asset chosen by a document before opening it. The opt-in concerns ambient user
/// credentials, not a signature already present in the document's href or public PC signing.
/// Local-file and credential refusals are terminal, including through the GDAL fallback.
pub(crate) fn check_asset_access(doc_loc: &str, href: &str) -> Result<()> {
    let allowed = AssetReadPolicy::current().is_none_or(|policy| policy.same_origin_allowed.load(std::sync::atomic::Ordering::Relaxed));
    check_asset_access_with_origin(doc_loc, href, allowed)
}

fn check_asset_access_with_origin(doc_loc: &str, href: &str, same_origin_allowed: bool) -> Result<()> {
    let href = asset_location(href);
    #[cfg(not(remote))]
    let _ = same_origin_allowed;
    let redact = crate::vsi::listing::redact_url;
    if names_local_files(doc_loc, href) {
        return Err(Error::InvalidArgument(format!("STAC: the remote item '{}' names local files ({})", redact(doc_loc), redact(href))));
    }
    #[cfg(remote)]
    if !local_backed(&crate::vfs::Location::parse(doc_loc))
        && !option_on("TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS")
        && asset_uses_credentials_with_origin(doc_loc, href, same_origin_allowed)
    {
        return Err(Error::InvalidArgument(format!(
            "STAC: remote document '{}' selects asset '{}' with configured credentials; \
             set TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS=YES to allow this read",
            redact(doc_loc),
            redact(href)
        )));
    }
    Ok(())
}

/// Checks all declared assets, including unselected ones, before interpreting a remote STAC
/// document. Metadata listing therefore requires the same credential consent as raster opens.
/// Existing local-asset omission rules are kept; this preflight concerns ambient credentials.
pub(crate) fn check_document_assets(doc: &Value, location: &str) -> Result<()> {
    if local_backed(&crate::vfs::Location::parse(location)) {
        return Ok(());
    }
    check_declared_assets(doc, location, &mut std::collections::HashSet::new())
}

/// Deduplicates exact hrefs within this document only: path-specific credentials mean
/// different paths on one origin cannot safely share a credential decision.
fn check_declared_assets(doc: &Value, location: &str, checked: &mut std::collections::HashSet<String>) -> Result<()> {
    for key in ["assets", "asset_templates"] {
        for asset in doc[key].as_object().into_iter().flatten().map(|(_, asset)| asset) {
            if let Some(href) = asset["href"].as_str() {
                let href = if key == "asset_templates" {
                    href.strip_prefix("azure://").map_or_else(|| href.to_string(), |rest| format!("az://{rest}"))
                } else {
                    href.to_string()
                };
                let href = resolve_href(location, &href);
                if !names_local_files(location, &href) && checked.insert(href.clone()) {
                    check_asset_access(location, &href)?;
                }
            }
        }
    }
    for item in doc["features"].as_array().into_iter().flatten() {
        check_declared_assets(item, location, checked)?;
    }
    Ok(())
}

/// A recognized remote STAC document must keep the native pointer policies when it fails,
/// rather than be reinterpreted by GDAL after a metadata or pixel-reading error.
pub(crate) fn keep_remote_refusal<T>(location: &str, result: Result<T>) -> Result<T> {
    result.map_err(|error| {
        if local_backed(&crate::vfs::Location::parse(location))
            || matches!(error, Error::InvalidArgument(_) | Error::Http(_) | Error::Tls(_))
            || error.is_resource_refusal()
        {
            error
        } else {
            let shown = crate::vsi::listing::redact_url(location);
            let detail = crate::vsi::listing::redact_url(&error.to_string().replace(location, &shown)).into_owned();
            Error::InvalidArgument(format!(
                "STAC: native reader refused remote document '{shown}' ({detail}); GDAL pointer fallback is disabled"
            ))
        }
    })
}

pub(crate) fn same_http_asset_origin(document: &str, href: &str) -> bool {
    let cloud = cloud_aliases(document);
    if cloud.0 || cloud.1 || cloud.2 {
        return false;
    }
    let (document, asset) = (crate::vfs::Location::parse(document), crate::vfs::Location::parse(href));
    match (document.backing(), asset.backing()) {
        (crate::vfs::Location::Url(from), crate::vfs::Location::Url(to)) => {
            #[cfg(remote)]
            let (from, to) = (
                from.strip_prefix(crate::http::azure_bearer_prefix()).unwrap_or(from),
                to.strip_prefix(crate::http::azure_bearer_prefix()).unwrap_or(to),
            );
            crate::vfs::url_origin(from).is_some() && crate::vfs::url_origin(from) == crate::vfs::url_origin(to)
        }
        _ => false,
    }
}

fn cloud_aliases(href: &str) -> (bool, bool, bool) {
    let mut provider = href;
    loop {
        if let Some(rest) = provider.strip_prefix("/vsizip/") {
            provider = rest.strip_prefix('{').unwrap_or(rest);
        } else if let Some((_, target)) = provider.strip_prefix("/vsisubfile/").and_then(|r| r.split_once(',')) {
            provider = target;
        } else if let Some(rest) = provider.strip_prefix("/vsicurl/") {
            provider = rest;
        } else {
            break;
        }
    }
    #[cfg(remote)]
    let marked_azure = provider.starts_with(crate::http::azure_bearer_prefix());
    #[cfg(not(remote))]
    let marked_azure = false;
    (
        provider.starts_with("s3://") || provider.starts_with("/vsis3/"),
        provider.starts_with("gs://") || provider.starts_with("/vsigs/"),
        provider.starts_with("az://") || provider.starts_with("azure://") || provider.starts_with("/vsiaz/") || marked_azure,
    )
}

/// A backing object, including one inside nested zip archives, that would use ambient auth.
#[cfg(remote)]
fn asset_uses_credentials_with_origin(doc_loc: &str, href: &str, same_origin_allowed: bool) -> bool {
    let href = asset_location(href);
    use crate::vfs::Location;
    let location = Location::parse(href);
    let object = location.backing();
    let aliases = cloud_aliases(href);
    let s3 = matches!(object, Location::S3 { .. }) || aliases.0;
    let (gs, az) = (aliases.1, aliases.2);
    let cloud = s3 || gs || az;
    let same_http_origin = same_http_asset_origin(doc_loc, href);
    // Same-origin ordinary HTTP assets keep their existing header authentication. Cloud URI
    // assets require consent even when the document is held in the same bucket/account.
    // Do not resolve unrelated cloud profiles for same-origin ordinary HTTP assets.
    if (cloud || !same_origin_allowed || !same_http_origin)
        && object.remote().is_some_and(|remote| crate::http::uses_configured_credentials(&remote))
    {
        return true;
    }
    // az:// parsing appends the configured SAS, which is not an HTTP header. Native Azure
    // currently uses it even if GDAL's AZURE_NO_SIGN_REQUEST option is set.
    if az && crate::config::get("AZURE_STORAGE_SAS_TOKEN").is_some_and(|value| !value.trim().is_empty()) {
        return true;
    }
    #[cfg(feature = "gdal")]
    if cloud && gdal_cloud_credentials(s3, gs, az) {
        return true;
    }
    false
}

/// Explicit credential sources understood by GDAL 3.13.3 beyond native auth.
/// This only inspects configuration and credential profile contents, never a metadata service or an SDK.
#[cfg(all(remote, feature = "gdal"))]
fn gdal_cloud_credentials(s3: bool, gs: bool, az: bool) -> bool {
    let any = |keys: &[&str]| keys.iter().any(|key| crate::config::get(key).is_some_and(|v| !v.trim().is_empty()));
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map(std::path::PathBuf::from);
    if any(&["GDAL_HTTP_HEADER_FILE"]) {
        return true;
    }
    if s3 && !option_on("AWS_NO_SIGN_REQUEST") {
        let keys = [
            "aws_access_key_id",
            "aws_secret_access_key",
            "aws_session_token",
            "role_arn",
            "web_identity_token_file",
            "credential_process",
        ];
        let profile =
            crate::config::get("AWS_PROFILE").or_else(|| crate::config::get("AWS_DEFAULT_PROFILE")).unwrap_or_else(|| "default".into());
        let config_section = if profile == "default" { profile.clone() } else { format!("profile {profile}") };
        let credential_file = crate::config::get("CPL_AWS_CREDENTIALS_FILE")
            .map(std::path::PathBuf::from)
            .or_else(|| home.as_ref().map(|h| h.join(".aws/credentials")));
        let config_file =
            crate::config::get("AWS_CONFIG_FILE").map(std::path::PathBuf::from).or_else(|| home.as_ref().map(|h| h.join(".aws/config")));
        let configured = any(&[
            "AWS_ROLE_ARN",
            "AWS_WEB_IDENTITY_TOKEN_FILE",
            "AWS_CONTAINER_CREDENTIALS_RELATIVE_URI",
            "AWS_CONTAINER_CREDENTIALS_FULL_URI",
        ]);
        let profile = credential_file.as_ref().is_some_and(|path| profile_section_has_credentials(path, Some(&profile), &keys))
            || config_file.as_ref().is_some_and(|path| profile_section_has_credentials(path, Some(&config_section), &keys));
        if configured || profile {
            return true;
        }
    }
    if gs
        && !option_on("GS_NO_SIGN_REQUEST")
        && (any(&[
            "GS_SECRET_ACCESS_KEY",
            "GS_ACCESS_KEY_ID",
            "GS_OAUTH2_REFRESH_TOKEN",
            "GS_OAUTH2_PRIVATE_KEY",
            "GS_OAUTH2_PRIVATE_KEY_FILE",
            "GOOGLE_APPLICATION_CREDENTIALS",
            "CPL_GS_CREDENTIALS_FILE",
        ]) || home.as_ref().is_some_and(|h| {
            profile_has_credentials(
                &h.join(".boto"),
                &["gs_access_key_id", "gs_secret_access_key", "gs_oauth2_refresh_token", "gs_service_key_file"],
            )
        }))
    {
        return true;
    }
    az && !option_on("AZURE_NO_SIGN_REQUEST")
        && any(&[
            "AZURE_STORAGE_ACCESS_KEY",
            "AZURE_STORAGE_ACCESS_TOKEN",
            "TERRIO_AZURE_ACCESS_TOKEN",
            "AZURE_STORAGE_CONNECTION_STRING",
            "AZURE_CLIENT_SECRET",
            "AZURE_FEDERATED_TOKEN_FILE",
        ])
}

/// Whether a profile file has credential-bearing settings, rather than only a region/project.
#[cfg(all(remote, feature = "gdal"))]
fn profile_has_credentials(path: &std::path::Path, keys: &[&str]) -> bool {
    profile_section_has_credentials(path, None, keys)
}

#[cfg(all(remote, feature = "gdal"))]
fn profile_section_has_credentials(path: &std::path::Path, section: Option<&str>, keys: &[&str]) -> bool {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) => return error.kind() != std::io::ErrorKind::NotFound,
    };
    let mut selected = section.is_none();
    text.lines().any(|line| {
        let line = line.trim();
        if let Some(name) = line.strip_prefix('[').and_then(|line| line.strip_suffix(']')) {
            selected = section.is_none_or(|wanted| name.trim() == wanted);
            return false;
        }
        selected
            && !line.starts_with(['#', ';'])
            && line.split_once('=').is_some_and(|(key, value)| {
                !value.trim().is_empty() && keys.iter().any(|expected| key.trim().eq_ignore_ascii_case(expected))
            })
    })
}

/// An href resolved against the location of the document holding it.
///
/// Windows path rules (both separators, drive-letter and `\\server\share` hrefs as absolute paths,
/// `\data\a.tif` as rooted) apply on Windows, and to a base written in a Windows form (`C:\...`,
/// `\\server\share\...`, `\\?\...`) wherever it is read. Off Windows, a POSIX base keeps `\` as an
/// ordinary name character and joins Windows-form hrefs under its own directory. Empty, `.` and
/// `..` segments of the base collapse as on the filesystem, and `..` never climbs above the base's
/// root: `/`, a drive, a share or a verbatim volume.
pub(crate) fn resolve_href(base: &str, href: &str) -> String {
    if href.contains("://") || href.starts_with("/vsi") {
        return href.to_string();
    }
    if base.contains("://") && !is_windows_drive_path(base) {
        let base_no_q = base.split(['?', '#']).next().unwrap_or(base);
        let (scheme, rest) = base_no_q.split_once("://").unwrap_or(("https", base_no_q));
        let (authority, base_path) = match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i + 1..]),
            None => (rest, ""),
        };
        if href.starts_with('/') {
            return format!("{scheme}://{authority}{href}");
        }
        let (href_path, href_tail) = match href.find(['?', '#']) {
            Some(i) => (&href[..i], &href[i..]),
            None => (href, ""),
        };
        if href_path.is_empty() {
            // RFC 3986 5.2.2: an empty or fragment-only reference keeps the base's query; a
            // query of its own replaces it.
            let query = if href_tail.starts_with('?') {
                ""
            } else {
                let without_fragment = base.split('#').next().unwrap_or(base);
                without_fragment.find('?').map_or("", |q| &without_fragment[q..])
            };
            return if base_path.is_empty() {
                format!("{scheme}://{authority}{query}{href_tail}")
            } else {
                format!("{scheme}://{authority}/{base_path}{query}{href_tail}")
            };
        }
        let dir = match base_path.rfind('/') {
            Some(i) => &base_path[..i],
            None => "",
        };
        // Empty segments of the base are kept: object stores tell `a//b` from `a/b`.
        let mut parts: Vec<&str> = if dir.is_empty() { Vec::new() } else { dir.split('/').collect() };
        for seg in href_path.split('/') {
            match seg {
                "." | "" => {}
                ".." => {
                    parts.pop();
                }
                s => parts.push(s),
            }
        }
        return if parts.is_empty() {
            format!("{scheme}://{authority}{href_tail}")
        } else {
            format!("{scheme}://{authority}/{}{href_tail}", parts.join("/"))
        };
    }
    // A query or fragment is dropped from the base; the `?` of a verbatim prefix (`\\?\`) is not one.
    let base_clean = match base.strip_prefix(r"\\?\") {
        Some(after) => &base[..4 + after.find(['?', '#']).unwrap_or(after.len())],
        None => base.split(['?', '#']).next().unwrap_or(base),
    };
    // Windows path rules apply on Windows, and to a base written in a Windows form wherever it is
    // read. A POSIX base read elsewhere keeps `\` as a name character and joins Windows-form hrefs
    // under its own directory, as before.
    let windows_base =
        base_clean.starts_with(r"\\") || is_windows_drive_path(base_clean) || (cfg!(windows) && base_clean.starts_with("//"));
    let windows_rules = cfg!(windows) || windows_base;
    if href.starts_with('/')
        || std::path::Path::new(href).is_absolute()
        || (windows_rules && (is_windows_drive_path(href) || href.starts_with(r"\\")))
    {
        return href.to_string();
    }
    let separators: &[char] = if windows_rules { &['/', '\\'] } else { &['/'] };
    let dir = match base_clean.rfind(separators) {
        Some(i) => &base_clean[..i],
        None => "",
    };
    // The base's prefix, the rest of its directory, how many leading segments of that rest form
    // its root (which `..` never leaves), and the separator the result is joined with.
    let (prefix, rest, root_len, joiner) = if let Some(rest) = dir.strip_prefix(r"\\?\") {
        // A verbatim path keeps its volume (`\\?\C:`) or its share (`\\?\UNC\server\share`).
        let unc = rest.split(separators).next().is_some_and(|p| p.eq_ignore_ascii_case("UNC"));
        (r"\\?\", rest, if unc { 3 } else { 1 }, r"\")
    } else if let Some(rest) = dir.strip_prefix(r"\\").or_else(|| if windows_base { dir.strip_prefix("//") } else { None }) {
        // A UNC path keeps its server and share.
        (r"\\", rest, 2, r"\")
    } else if is_windows_drive_path(base_clean) {
        ("", dir, 1, "/")
    } else if base_clean.starts_with('/') || (windows_rules && base_clean.starts_with('\\')) {
        // A rooted path without a drive: its root is the leading separator itself.
        ("/", dir.trim_start_matches(separators), 0, "/")
    } else {
        ("", dir, 0, "/")
    };
    let mut segments = rest.split(separators);
    let mut parts: Vec<&str> = segments.by_ref().take(root_len).collect();
    let root_len = parts.len();
    // A rooted href without a drive (`\data\a.tif`) starts at the base's root, as Windows resolves it.
    let href_rooted = windows_rules && href.starts_with('\\');
    let prefix = if href_rooted && prefix.is_empty() && root_len == 0 { "/" } else { prefix };
    let clamped = root_len > 0 || prefix == "/";
    if !href_rooted {
        // Empty, `.` and `..` segments of the base collapse as they would on the filesystem.
        for seg in segments {
            push_segment(&mut parts, seg, root_len, clamped);
        }
    }
    for seg in href.split(separators) {
        push_segment(&mut parts, seg, root_len, clamped);
    }
    format!("{prefix}{}", parts.join(joiner))
}

/// Appends one segment of a relative path to `parts`. The first `root_len` segments are never
/// removed. When the path is `clamped` (it has a root), `..` at the root is dropped; otherwise it
/// is kept, as in `../a.tif`.
fn push_segment<'a>(parts: &mut Vec<&'a str>, seg: &'a str, root_len: usize, clamped: bool) {
    match seg {
        "." | "" => {}
        ".." if parts.len() > root_len && parts.last() != Some(&"..") => {
            parts.pop();
        }
        ".." if clamped => {}
        s => parts.push(s),
    }
}

/// Whether `path` starts with a Windows drive prefix such as `C:/` or `C:\`.
fn is_windows_drive_path(path: &str) -> bool {
    let b = path.as_bytes();
    b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'/' || b[2] == b'\\')
}

/// What kind of STAC document a JSON value is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Item,
    ItemCollection,
    Collection,
    Catalog,
}

fn kind(v: &Value) -> Option<Kind> {
    let is_item = |f: &Value| f["type"] == "Feature" && f.get("stac_version").is_some();
    match v["type"].as_str()? {
        "Feature" if is_item(v) => Some(Kind::Item),
        "FeatureCollection" if v.get("stac_version").is_some() || v["features"].as_array().is_some_and(|f| f.iter().any(is_item)) => {
            Some(Kind::ItemCollection)
        }
        "Collection" if v.get("stac_version").is_some() => Some(Kind::Collection),
        "Catalog" if v.get("stac_version").is_some() => Some(Kind::Catalog),
        _ => None,
    }
}

/// How asset hrefs are signed before they are opened.
///
/// Set by `TERRIO_STAC_SIGN` (`auto`, the default, `planetary_computer` or `none`) or a
/// `STACIT:` name's `sign=` option. `auto` signs the Azure Blob Storage hrefs of items read from
/// Planetary Computer's STAC API (or linking to it); `planetary_computer` signs every Azure Blob
/// Storage href. Signing appends a SAS token from Planetary Computer's token endpoint (one per
/// storage account and container, renewed before it expires), sent with
/// `PC_SDK_SUBSCRIPTION_KEY` as its API key when that is set, as the `planetary-computer` Python
/// package does.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SignMode {
    /// Sign the assets of Planetary Computer items.
    #[default]
    Auto,
    /// Sign every Azure Blob Storage asset with a Planetary Computer token.
    PlanetaryComputer,
    /// Never sign.
    None,
}

impl SignMode {
    fn parse(v: &str) -> Option<Self> {
        match v.trim().to_ascii_lowercase().replace('-', "_").as_str() {
            "auto" | "" => Some(Self::Auto),
            "planetary_computer" | "planetarycomputer" | "pc" | "yes" | "on" | "true" => Some(Self::PlanetaryComputer),
            "none" | "no" | "off" | "false" => Some(Self::None),
            _ => None,
        }
    }

    /// The mode set by `TERRIO_STAC_SIGN`.
    fn from_env() -> Self {
        std::env::var("TERRIO_STAC_SIGN").ok().and_then(|v| Self::parse(&v)).unwrap_or_default()
    }
}

const PC_HOST: &str = "planetarycomputer.microsoft.com";

/// The storage account and container of an Azure Blob Storage URL.
fn blob_container(href: &str) -> Option<(&str, &str)> {
    let rest = href.strip_prefix("https://")?;
    let (host, path) = rest.split_once('/')?;
    // An account name is lowercase letters and digits: a host with user information, a port or
    // a fragment (`https://evil.example#@a.blob.core.windows.net/c`) is not an account's.
    let account = host
        .strip_suffix(".blob.core.windows.net")
        .filter(|a| !a.is_empty() && a.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()))?;
    let container = path
        .split(['/', '?', '#'])
        .next()
        .filter(|c| !c.is_empty() && c.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'))?;
    Some((account, container))
}

/// Whether an item comes from Planetary Computer: read from its API, or linking to it.
fn from_planetary_computer(item: &Value, base: &str) -> bool {
    let host = |u: &str| crate::vfs::url_origin(u).map(|(_, h)| h);
    host(base).is_some_and(|h| h == PC_HOST)
        || item["links"].as_array().into_iter().flatten().any(|l| l["href"].as_str().and_then(host).is_some_and(|h| h == PC_HOST))
}

/// An asset href of `item` (read from `base`), signed as `mode` says.
fn sign_href(href: String, item: &Value, base: &str, mode: SignMode) -> Result<String> {
    if needs_signing(&href, item, base, mode) { signed(href) } else { Ok(href) }
}

/// An asset href of `item` (read from `base`), signed as `TERRIO_STAC_SIGN` says.
#[cfg(feature = "stac-validate")]
pub(crate) fn signed_asset(href: String, item: &Value, base: &str) -> Result<String> {
    sign_href(href, item, base, SignMode::from_env())
}

/// Whether an asset href of `item` (read from `base`) is to be signed as `mode` says: an
/// unsigned Azure Blob Storage href.
fn needs_signing(href: &str, item: &Value, base: &str, mode: SignMode) -> bool {
    let sign = match mode {
        SignMode::None => false,
        SignMode::PlanetaryComputer => true,
        SignMode::Auto => from_planetary_computer(item, base),
    };
    // Already signed (a SAS token's signature is `sig=`).
    sign && blob_container(href).is_some() && !href.split_once('?').is_some_and(|(_, q)| q.split('&').any(|kv| kv.starts_with("sig=")))
}

/// An Azure Blob Storage href with a current Planetary Computer SAS token appended.
fn signed(href: String) -> Result<String> {
    let Some((account, container)) = blob_container(&href) else {
        return Ok(href);
    };
    let token = pc_token(account, container)?;
    Ok(format!("{href}{}{token}", if href.contains('?') { '&' } else { '?' }))
}

/// A Planetary Computer SAS token for a storage account and container, cached until shortly
/// before it expires.
#[cfg(remote)]
fn pc_token(account: &str, container: &str) -> Result<String> {
    use std::time::{Duration, Instant};
    let key = (account.to_string(), container.to_string());
    crate::par::fork_safe();
    if let Ok(tokens) = TOKENS.lock()
        && let Some((token, until)) = tokens.get(&key)
        && Instant::now() < *until
    {
        return Ok(token.clone());
    }
    let base = crate::config::get("TERRIO_PC_SAS_URL").unwrap_or_else(|| format!("https://{PC_HOST}/api/sas/v1/token"));
    let url = format!("{}/{account}/{container}", base.trim_end_matches('/'));
    // The API key goes over https only.
    let headers: Vec<(String, String)> = std::env::var("PC_SDK_SUBSCRIPTION_KEY")
        .ok()
        .filter(|k| !k.trim().is_empty() && url.starts_with("https://"))
        .map(|k| ("Ocp-Apim-Subscription-Key".to_string(), k.trim().to_string()))
        .into_iter()
        .collect();
    let v: Value = serde_json::from_slice(&crate::http::get_with_headers_capped(
        &url,
        &headers,
        crate::http::MAX_TOKEN_BYTES,
        crate::http::Redirects::for_reads(),
    )?)
    .map_err(|e| bad(format!("{url}: {e}")))?;
    let token = v["token"].as_str().filter(|t| !t.is_empty()).ok_or_else(|| bad(format!("{url}: no token in the response")))?.to_string();
    // Tokens last about an hour or more ("msft:expiry"); renew well before.
    // No expiry given: half an hour. One already past (a clock off) or close: not cached.
    let lifetime = match v["msft:expiry"].as_str() {
        None => Some(Duration::from_secs(1800)),
        Some(t) => seconds_until(t).filter(|s| *s > 300).map(|s| Duration::from_secs(s - 300)),
    };
    crate::par::fork_safe();
    if let Some(lifetime) = lifetime
        && let Ok(mut tokens) = TOKENS.lock()
    {
        tokens.insert(key, (token.clone(), Instant::now() + lifetime));
    }
    Ok(token)
}

/// The SAS tokens fetched for blob containers, by storage account and container, with the time
/// they expire.
#[cfg(remote)]
#[allow(clippy::type_complexity)]
static TOKENS: std::sync::Mutex<BTreeMap<(String, String), (String, std::time::Instant)>> = std::sync::Mutex::new(BTreeMap::new());

/// Holds the lock of the containers' SAS tokens across a fork, for [`crate::par`]: the forking
/// thread takes it before the process is copied and lets it go after, so that the child never
/// starts with it held by a thread it does not have.
#[cfg(all(remote, unix))]
pub(crate) fn hold_for_fork(held: &mut Vec<Box<dyn std::any::Any>>) {
    held.push(Box::new(TOKENS.lock().unwrap_or_else(std::sync::PoisonError::into_inner)));
}

#[cfg(not(remote))]
fn pc_token(account: &str, container: &str) -> Result<String> {
    Err(bad(format!("signing {account}/{container} assets needs the `remote` feature")))
}

/// The seconds from now to a UTC time `YYYY-MM-DDTHH:MM:SSZ`.
#[cfg(remote)]
fn seconds_until(t: &str) -> Option<u64> {
    let n = |r: std::ops::Range<usize>| t.get(r)?.parse::<i64>().ok();
    crate::http::seconds_until_utc(n(0..4)?, n(5..7)?, n(8..10)?, n(11..13)?, n(14..16)?, n(17..19)?)
}

/// Items with the location each was read from (their hrefs are relative to it).
struct Items {
    items: Vec<(Value, String)>,
    /// Whether the item limit stopped the reading.
    truncated: bool,
}

/// Reads the items of a STAC document at `loc` (already parsed as `doc`), following search
/// pages and collection links, up to `max_items` items (0: no limit).
fn load_items(doc: Value, loc: &str, max_items: usize) -> Result<Items> {
    load_items_from(doc, &Request::get(loc), max_items)
}

/// Whether a STAC document opened by its name (a `.json` or `.geojson` file, not a `STAC:` or
/// `STACIT:` name) may lead to other requests through its links: only when no allow-list restricts
/// the drivers, or one names STAC or STACIT. Under a policy that does not, the document is read as
/// the GeoJSON it is, its own features only, as GDAL's GeoJSON driver reads it (a `.geojson`
/// allowed as GeoJSON never makes terrio POST to a host the document chose).
fn links_authorized() -> bool {
    crate::formats::allowed_drivers(None).is_none_or(|list| list.iter().any(|d| d == "STAC" || d == "STACIT"))
}

/// The items a STAC document holds itself, following no link: an item, or the features of an
/// item collection; a collection or catalog holds none.
fn own_items(doc: Value, loc: &str) -> Items {
    let items = match kind(&doc) {
        Some(Kind::Item) => vec![(doc, loc.to_string())],
        Some(Kind::ItemCollection) => doc["features"].as_array().into_iter().flatten().map(|f| (f.clone(), loc.to_string())).collect(),
        _ => Vec::new(),
    };
    Items { items, truncated: false }
}

/// A pagination diagnostic location: local paths unchanged, remote URLs without credentials.
fn pagination_location(location: &str) -> std::borrow::Cow<'_, str> {
    if crate::vfs::Location::parse(location).is_local() {
        std::borrow::Cow::Borrowed(location)
    } else {
        crate::vsi::listing::redact_url(without_query(location))
    }
}

/// A URL without its query (where a SAS token or signature would be), for messages.
fn without_query(url: &str) -> &str {
    url.split(['?', '#']).next().unwrap_or(url)
}

/// Whether an option is set to yes.
fn option_on(key: &str) -> bool {
    crate::config::get(key).is_some_and(|v| crate::config::is_yes(v.trim()))
}

/// Whether a link to `url`, found in a document read from `from`, may be followed: a document
/// chooses where its links lead, so only to its own origin, unless
/// `TERRIO_STAC_FOLLOW_CROSS_ORIGIN=YES`; and never from a remote document to local files, the
/// option notwithstanding.
fn may_follow(from: &str, url: &str) -> bool {
    !names_local_files(from, url)
        && (crate::vfs::url_origin(url) == crate::vfs::url_origin(from) || option_on("TERRIO_STAC_FOLLOW_CROSS_ORIGIN"))
}

/// How many item documents a catalog's or collection's `item` links are fetched at once: each
/// fetch waits on the server.
const ITEM_LINKS_AT_ONCE: usize = 16;

/// [`load_items`] of the response to a request (whose next pages may be `POST` requests too).
fn load_items_from(doc: Value, request: &Request, max_items: usize) -> Result<Items> {
    let loc = request.url.as_str();
    let mut out = Items { items: Vec::new(), truncated: false };
    let full = |out: &Items| max_items > 0 && out.items.len() >= max_items;
    match kind(&doc) {
        Some(Kind::Item) => out.items.push((doc, loc.to_string())),
        Some(Kind::ItemCollection) => read_pages(doc, request.clone(), max_items, &mut out)?,
        Some(Kind::Collection | Kind::Catalog) => {
            let mut queue = vec![(doc, loc.to_string(), 0usize)];
            while let Some((doc, base, depth)) = queue.pop() {
                // The documents of the item links, fetched ahead in runs of consecutive item links,
                // `ITEM_LINKS_AT_ONCE` at a time but no more than the items still wanted (a document
                // past `max_items` is not requested, as one at a time it was not), and taken in link
                // order.
                let links: Vec<&Value> = doc["links"].as_array().into_iter().flatten().collect();
                let mut fetched = std::collections::VecDeque::new();
                for (i, link) in links.iter().enumerate() {
                    if full(&out) {
                        out.truncated = true;
                        return Ok(out);
                    }
                    let Some(href) = link["href"].as_str() else {
                        continue;
                    };
                    let href = resolve_href(&base, href);
                    if matches!(link["rel"].as_str(), Some("item" | "items" | "child")) && !may_follow(&base, &href) {
                        crate::warnings::warn(format!(
                            "STAC: a link of '{}' to another origin or to local files was not followed",
                            crate::vsi::listing::redact_url(without_query(&base))
                        ));
                        continue;
                    }
                    match link["rel"].as_str() {
                        Some("item") => {
                            if fetched.is_empty() {
                                let run: Vec<String> = links[i..]
                                    .iter()
                                    .take_while(|l| l["rel"] == "item")
                                    .filter_map(|l| l["href"].as_str())
                                    .map(|h| resolve_href(&base, h))
                                    .filter(|h| may_follow(&base, h))
                                    .take(if max_items > 0 {
                                        ITEM_LINKS_AT_ONCE.min(max_items - out.items.len())
                                    } else {
                                        ITEM_LINKS_AT_ONCE
                                    })
                                    .collect();
                                let docs = crate::par::map_waiting(run.len(), ITEM_LINKS_AT_ONCE, |k| fetch_link_document(&run[k], true))?;
                                fetched.extend(docs);
                            }
                            let (item, href) = fetched.pop_front().ok_or_else(|| bad("unreachable"))?;
                            if kind(&item) == Some(Kind::Item) {
                                out.items.push((item, href));
                            }
                        }
                        Some("items") => {
                            let (doc, href) = fetch_link_document(&href, true)?;
                            read_pages(doc, Request::get(&href), max_items, &mut out)?;
                        }
                        Some("child") if depth < 8 => {
                            let (doc, href) = fetch_link_document(&href, true)?;
                            queue.push((doc, href, depth + 1));
                        }
                        _ => {}
                    }
                }
            }
        }
        None => {
            return Err(bad(format!(
                "'{}' is not a STAC item, item collection, collection or catalog",
                crate::vsi::redact_diagnostic_location(loc)
            )));
        }
    }
    Ok(out)
}

/// Reads the items of a page of results and of the pages its `next` links lead to.
fn read_pages(mut doc: Value, mut cur: Request, max_items: usize, out: &mut Items) -> Result<()> {
    let mut pages = 0;
    loop {
        pages += 1;
        for f in doc["features"].as_array().into_iter().flatten() {
            if max_items > 0 && out.items.len() >= max_items {
                out.truncated = true;
                return Ok(());
            }
            out.items.push((f.clone(), cur.url.clone()));
        }
        // https://github.com/radiantearth/stac-api-spec/tree/release/v1.0.0/item-search#pagination
        let Some(mut next) = next_request(&doc, &cur) else {
            return Ok(());
        };
        if next == cur || pages > 10_000 {
            return Ok(());
        }
        let location = || pagination_location(&cur.url);
        if !may_follow(&cur.url, &next.url) {
            crate::warnings::warn(format!(
                "STAC: the next page of '{}' is on another origin or names local files: not followed",
                location()
            ));
            return Ok(());
        }
        // A search made with GET is not continued with a POST its page asks for, unless asked
        // (`TERRIO_STAC_ALLOW_POST=YES`); one made with POST (`method=POST`) is.
        if next.body.is_some() && cur.body.is_none() && !option_on("TERRIO_STAC_ALLOW_POST") {
            crate::warnings::warn(format!("STAC: the next page of '{}' is a POST request: not followed", location()));
            return Ok(());
        }
        doc = next.fetch(true)?;
        cur = next;
    }
}

/// The footprints of items as a vector layer, read as GDAL reads STAC GeoJSON.
fn footprints(items: &[(Value, String)], name: &str) -> Result<crate::vector::Layer> {
    let features: Vec<&Value> = items.iter().map(|(v, _)| v).collect();
    let fc = json!({"type": "FeatureCollection", "features": features});
    let bytes = serde_json::to_vec(&fc).map_err(bad)?;
    crate::drivers::vector::geojson::parse(&bytes, name)
}

/// The layer name of a STAC document: the file name's stem, or the collection's id.
fn layer_name(doc: &Value, loc: &str) -> String {
    if matches!(kind(doc), Some(Kind::Collection | Kind::Catalog))
        && let Some(id) = doc["id"].as_str()
    {
        return id.to_string();
    }
    let path = loc.split(['?', '#']).next().unwrap_or(loc);
    let file = path.trim_end_matches('/').rsplit(['/', '\\']).next().unwrap_or(path);
    let stem = file.split('.').next().unwrap_or(file);
    if stem.is_empty() { "items".into() } else { stem.to_string() }
}

/// Whether an asset can hold raster or vector data (not metadata, thumbnails or text).
fn is_data_asset(asset: &Value) -> bool {
    let t = asset["type"].as_str().unwrap_or_default();
    if matches!(t, "application/json" | "application/xml" | "text/plain" | "text/html") {
        return false;
    }
    !asset["roles"].as_array().into_iter().flatten().any(|r| matches!(r.as_str(), Some("thumbnail" | "info" | "metadata" | "overview")))
}

// ---------------------------------------------------------------------------------------------
// Dataset names

/// A parsed `STAC:` or `STACIT:` dataset name.
#[derive(Debug, Clone, PartialEq)]
enum Name {
    /// An asset of an item: `STAC:"item.json":asset` or `item.json!asset`.
    Asset { item: String, asset: String },
    /// A mosaic of the items of a search or collection: `STACIT:"source":key=value,...`.
    Mosaic { source: String, filters: Filters },
}

/// The filters and options of a `STACIT:` name.
#[derive(Debug, Clone, Default, PartialEq)]
struct Filters {
    collection: Option<String>,
    asset: Option<String>,
    crs: Option<String>,
    resolution: Option<String>,
    max_items: Option<usize>,
    /// `method=POST`: send the search URL's query as a `POST` body.
    post: bool,
    sign: Option<SignMode>,
    /// An option with a value it does not take (`sign=nope`, `method=PUT`).
    invalid: Option<String>,
}

impl Filters {
    /// The options a mosaic's name keeps from these (`method=POST`, `sign=`), for the names of
    /// the subdatasets it suggests.
    fn kept_options(&self) -> String {
        let mut out = String::new();
        if self.post {
            out.push_str(",method=POST");
        }
        match self.sign {
            Some(SignMode::Auto) => out.push_str(",sign=auto"),
            Some(SignMode::PlanetaryComputer) => out.push_str(",sign=planetary_computer"),
            Some(SignMode::None) => out.push_str(",sign=none"),
            None => {}
        }
        out
    }

    /// An error for an option with a value it does not take.
    fn check(&self) -> Result<()> {
        match &self.invalid {
            Some(o) => Err(Error::InvalidArgument(format!("STACIT: invalid option '{o}'"))),
            None => Ok(()),
        }
    }
}

/// Splits `"quoted":rest` or `unquoted:rest` (the rest after the last colon when it looks like
/// `key=value` options or an asset name).
fn split_source(rest: &str, options_have_equals: bool) -> (String, Option<String>) {
    if let Some(q) = rest.strip_prefix('"')
        && let Some(end) = q.find('"')
    {
        let tail = q[end + 1..].strip_prefix(':').map(str::to_string).filter(|s| !s.is_empty());
        return (q[..end].to_string(), tail);
    }
    if let Some((src, tail)) = rest.rsplit_once(':')
        && !tail.contains('/')
        && !tail.is_empty()
        && (!options_have_equals || tail.contains('='))
        && !src.is_empty()
        && !src.ends_with(":/")
        && src.len() > 1
    {
        return (src.to_string(), Some(tail.to_string()));
    }
    (rest.to_string(), None)
}

fn parse_name(path: &str) -> Option<Name> {
    let p = path.trim();
    if let Some(rest) = p.strip_prefix("STACIT:").or_else(|| p.strip_prefix("stacit:")) {
        let (source, tail) = split_source(rest, true);
        let mut filters = Filters::default();
        for kv in tail.iter().flat_map(|t| t.split(',')) {
            let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
            match k.trim().to_ascii_lowercase().as_str() {
                "collection" => filters.collection = Some(v.to_string()),
                "asset" => filters.asset = Some(v.to_string()),
                "crs" => filters.crs = Some(v.to_string()),
                "resolution" => filters.resolution = Some(v.to_ascii_uppercase()),
                "max_items" => filters.max_items = v.parse().ok(),
                "method" if v.eq_ignore_ascii_case("POST") || v.eq_ignore_ascii_case("GET") => {
                    filters.post = v.eq_ignore_ascii_case("POST")
                }
                "sign" if SignMode::parse(v).is_some() => filters.sign = SignMode::parse(v),
                "method" | "sign" => filters.invalid = Some(kv.to_string()),
                _ => {}
            }
        }
        return Some(Name::Mosaic { source, filters });
    }
    if let Some(rest) = p.strip_prefix("STAC:").or_else(|| p.strip_prefix("stac:")) {
        let (item, asset) = split_source(rest, false);
        return Some(Name::Asset { item, asset: asset? });
    }
    // item.json!asset
    let lower = p.to_ascii_lowercase();
    for ext in [".json!", ".geojson!"] {
        if let Some(i) = lower.find(ext) {
            let (item, asset) = (&p[..i + ext.len() - 1], &p[i + ext.len()..]);
            if !asset.is_empty() && !asset.contains('/') {
                return Some(Name::Asset { item: item.to_string(), asset: asset.to_string() });
            }
        }
    }
    None
}

/// The href of an asset of an item, resolved against the item's location.
#[cfg(test)]
fn asset_href(item_loc: &str, asset: &str) -> Result<String> {
    asset_target(item_loc, asset).map(|(href, _)| href)
}

fn asset_target(item_loc: &str, asset: &str) -> Result<(String, String)> {
    let (doc, location) = fetch_json(item_loc)?;
    let item_loc = location.as_str();
    let item = match kind(&doc) {
        Some(Kind::Item) => doc,
        _ => {
            return Err(bad(format!("'{}' is not a STAC item", crate::vsi::listing::redact_url(item_loc))));
        }
    };
    let a = &item["assets"][asset];
    let href = a["href"].as_str().ok_or_else(|| {
        let names: Vec<&String> = item["assets"].as_object().map(|o| o.keys().collect()).unwrap_or_default();
        let names: Vec<&str> = names.iter().map(|s| s.as_str()).collect();
        bad(format!("'{}' has no asset '{asset}' (assets: {})", crate::vsi::listing::redact_url(item_loc), names.join(", ")))
    })?;
    let href = resolve_href(item_loc, href);
    check_asset_access(item_loc, &href)?;
    sign_href(href, &item, item_loc, SignMode::from_env()).map(|href| (href, location))
}

// ---------------------------------------------------------------------------------------------
// STACIT: assets grouped by collection, asset and CRS

/// An item's asset in a mosaic.
#[derive(Debug, Clone)]
struct AssetItem {
    /// The href, unsigned: a signed one is made when the file is opened, so that its token is
    /// current.
    href: String,
    /// The document that selected this href, retained for the check at each deferred open.
    document: String,
    /// Whether the href is signed before it is opened.
    sign: bool,
    datetime: String,
    width: usize,
    height: usize,
    bounds: [f64; 4],
}

impl AssetItem {
    /// Opens the item's file, its href signed now if it is to be signed, an eager-only file
    /// bounded by `eager_budget` when one is given ([`LazyRaster::open_with_eager_budget`]).
    fn open(&self, eager_budget: Option<&crate::declared::EagerBudget>) -> Result<LazyRaster> {
        check_asset_access(&self.document, &self.href)?;
        let href = if self.sign { signed(self.href.clone())? } else { self.href.clone() };
        with_asset_read(&self.document, &href, || match eager_budget {
            Some(budget) => LazyRaster::open_with_eager_budget(&href, budget),
            None => LazyRaster::open(&href),
        })
    }

    /// [`AssetItem::open`], with the hold of `eager_budget` an eager-only file keeps while open.
    fn open_held(&self, eager_budget: Option<&crate::declared::EagerBudget>) -> Result<(LazyRaster, Option<crate::declared::EagerHold>)> {
        let r = self.open(eager_budget)?;
        let hold = eager_budget.and_then(|budget| budget.hold_for(&r));
        Ok((r, hold))
    }
}

/// Assets of one asset name, by CRS.
#[derive(Debug, Default)]
struct AssetGroup {
    bands: Value,
    raster_bands: Value,
    by_crs: BTreeMap<String, Vec<AssetItem>>,
}

type Groups = BTreeMap<String, BTreeMap<String, AssetGroup>>;

/// GDAL's sanitized CRS name for the `crs=` filter: runs of non-alphanumeric characters become
/// one underscore.
fn sanitize_crs(v: &str) -> String {
    let mut out = String::new();
    let mut last_alnum = true;
    for ch in v.chars() {
        if !ch.is_ascii_alphanumeric() {
            if last_alnum {
                out.push('_');
            }
            last_alnum = false;
        } else {
            out.push(ch);
            last_alnum = true;
        }
    }
    if out.ends_with('_') {
        out.pop();
    }
    out
}

/// Groups the assets of items as GDAL's STACIT driver does (`ParseAsset()`).
fn group_assets(items: &[(Value, String)], f: &Filters) -> Groups {
    let mut groups: Groups = BTreeMap::new();
    let sign = f.sign.unwrap_or_else(SignMode::from_env);
    let crs_filter = f.crs.as_deref().map(sanitize_crs);
    // The assets without the proj metadata that places them: (asset, item id).
    let mut unplaced: Vec<(&str, &str)> = Vec::new();
    for (item, base) in items {
        let has_proj = item["stac_extensions"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|e| e.as_str().is_some_and(|s| s == "proj" || s.starts_with("https://stac-extensions.github.io/projection/")));
        let props = &item["properties"];
        if !props.is_object() || !item["assets"].is_object() {
            continue;
        }
        let collection = match &item["collection"] {
            Value::String(s) => s.clone(),
            Value::Null => String::new(),
            v => v.to_string(),
        };
        if f.collection.as_ref().is_some_and(|c| *c != collection) {
            continue;
        }
        for (name, asset) in item["assets"].as_object().into_iter().flatten() {
            if f.asset.as_ref().is_some_and(|a| a != name) {
                continue;
            }
            let t = asset["type"].as_str().unwrap_or_default();
            if matches!(t, "application/json" | "application/xml" | "text/plain")
                || asset["roles"].as_array().into_iter().flatten().any(|r| matches!(r.as_str(), Some("thumbnail" | "info" | "metadata")))
            {
                continue;
            }
            let Some(href) = asset["href"].as_str().filter(|h| !h.is_empty()) else {
                continue;
            };
            let get = |k: &str| {
                if asset.get(k).is_some() { &asset[k] } else { &props[k] }
            };
            let crs = if !get("proj:code").is_null() && get("proj:code").as_str().is_some() {
                get("proj:code").as_str().unwrap_or_default().to_string()
            } else if !get("proj:epsg").is_null() {
                // Older items give ESRI codes (54009) there too.
                let code = get("proj:epsg");
                let esri = code.as_u64().and_then(|c| u32::try_from(c).ok()).is_some_and(crate::crs::is_esri_code);
                format!("{}:{code}", if esri { "ESRI" } else { "EPSG" })
            } else if let Some(w) = get("proj:wkt2").as_str() {
                w.to_string()
            } else if get("proj:projjson").is_object() {
                get("proj:projjson").to_string()
            } else {
                unplaced.push((name, item["id"].as_str().unwrap_or_default()));
                continue;
            };
            if crs_filter.as_ref().is_some_and(|c| *c != sanitize_crs(&crs)) {
                continue;
            }
            if !has_proj {
                unplaced.push((name, item["id"].as_str().unwrap_or_default()));
                continue;
            }
            let nums = |k: &str| -> Option<Vec<f64>> { get(k).as_array().map(|a| a.iter().filter_map(Value::as_f64).collect()) };
            let bbox = nums("proj:bbox").filter(|b| b.len() == 4);
            let shape = nums("proj:shape").filter(|s| s.len() == 2);
            let transform = nums("proj:transform").filter(|t| t.len() == 6 || t.len() == 9);
            let north_up = |t: &Vec<f64>| {
                t[0] > 0.0 && t[1] == 0.0 && t[3] == 0.0 && t[4] < 0.0 && (t.len() == 6 || (t[6] == 0.0 && t[7] == 0.0 && t[8] == 1.0))
            };
            let placed = match (&bbox, &shape, &transform) {
                (_, _, Some(t)) if !north_up(t) => None,
                (Some(b), Some(s), _) => Some((s[1] as i64, s[0] as i64, [b[0], b[1], b[2], b[3]])),
                (Some(b), None, Some(t)) => (b[0] == t[2] && b[3] == t[5])
                    .then(|| (((b[2] - b[0]) / t[0]) as i64, ((b[3] - b[1]) / -t[4]) as i64, [b[0], b[1], b[2], b[3]])),
                (None, Some(s), Some(t)) => {
                    let (w, h) = (s[1] as i64, s[0] as i64);
                    Some((w, h, [t[2], t[5] + h as f64 * t[4], t[2] + w as f64 * t[0], t[5]]))
                }
                _ => None,
            };
            let Some((width, height, bounds)) = placed.filter(|(w, h, _)| *w > 0 && *h > 0) else {
                unplaced.push((name, item["id"].as_str().unwrap_or_default()));
                continue;
            };
            let href = resolve_href(base, href);
            // A remote item does not name local files; such an asset is left out of the mosaic
            // (before its group is made, so that no empty group is left).
            if names_local_files(base, &href) {
                crate::warnings::warn(format!(
                    "STAC: asset '{name}' of '{}' names local files: left out of the mosaic",
                    crate::vsi::listing::redact_url(base)
                ));
                continue;
            }
            let entry = groups.entry(collection.clone()).or_default().entry(name.clone()).or_insert_with(|| AssetGroup {
                bands: if asset["bands"].is_array() { asset["bands"].clone() } else { asset["eo:bands"].clone() },
                raster_bands: asset["raster:bands"].clone(),
                by_crs: BTreeMap::new(),
            });
            entry.by_crs.entry(crs).or_default().push(AssetItem {
                document: base.clone(),
                sign: needs_signing(&href, item, base, sign),
                href,
                datetime: props["datetime"].as_str().unwrap_or_default().to_string(),
                width: width as usize,
                height: height as usize,
                bounds,
            });
        }
    }
    // GDAL leaves these out silently; a count tells that the mosaic is missing items.
    if let Some((name, id)) = unplaced.first() {
        let n = unplaced.len();
        crate::warnings::warn(format!(
            "STAC: {n} asset{} without usable proj metadata to place {} (a declared projection extension, a CRS, and two of \
             proj:shape, a north-up proj:transform and proj:bbox, which agree), such as '{name}' of item '{id}': left out of the mosaic",
            if n == 1 { "" } else { "s" },
            if n == 1 { "it" } else { "them" },
        ));
    }
    groups
}

/// The subdatasets of grouped assets, named and described as GDAL's STACIT driver does.
fn stacit_subdatasets(source: &str, groups: &Groups, kept: &str) -> Vec<Subdataset> {
    let mut out = Vec::new();
    for (collection, assets) in groups {
        for (asset, group) in assets {
            let (arg, text) = if groups.len() > 1 {
                (format!("collection={collection},asset={asset}"), format!("Collection {collection}, Asset {asset}"))
            } else {
                (format!("asset={asset}"), format!("Asset {asset}"))
            };
            if group.by_crs.len() == 1 {
                out.push(Subdataset { name: format!("STACIT:\"{source}\":{arg}{kept}"), description: format!("{text} of {source}") });
            } else {
                for crs in group.by_crs.keys() {
                    out.push(Subdataset {
                        name: format!("STACIT:\"{source}\":{arg},crs={}{kept}", sanitize_crs(crs)),
                        description: format!("{text} of {source} in CRS {crs}"),
                    });
                }
            }
        }
    }
    out
}

/// The CRS of a STAC CRS string (`EPSG:32613`, WKT 2 or PROJJSON).
fn crs_of(s: &str) -> SpatialRef {
    if s.trim_start().starts_with('{')
        && let Ok(v) = serde_json::from_str::<Value>(s)
    {
        if let Some(code) = crate::drivers::vector::projjson::epsg(&v)
            && let Ok(r) = SpatialRef::from_epsg(code)
        {
            return r;
        }
        if let Some(w) = crate::drivers::vector::projjson::to_wkt1(&v) {
            // WKT built from PROJJSON, whose names keep a NUL JSON gives (`\u0000`): its names
            // cut there (`wkt_for_files`), so the WKT reads whole.
            return SpatialRef::from_wkt(&terrio_crs::wkt_for_files(&w));
        }
    }
    SpatialRef::parse_literal(s).unwrap_or_default()
}

/// The most files of a mosaic of remote items read at once: each read waits on the server, and
/// keeps several requests in flight itself (more than 8 at once gained nothing on Sentinel-2 COGs
/// of Earth Search).
const REMOTE_AT_ONCE: usize = 8;

/// How many items' files of a mosaic are read at once: [`REMOTE_AT_ONCE`] when every item is
/// remote, else one at a time, as each read of a local file (or of a member of a local archive)
/// already decodes its tiles on every core, and more at once were slower.
fn items_at_once<'a>(mut hrefs: impl Iterator<Item = &'a str>) -> usize {
    if hrefs.all(|href| !local_backed(&crate::vfs::Location::parse(href))) { REMOTE_AT_ONCE } else { 1 }
}

/// The most item files a mosaic keeps open: a quarter of the files the process may open (the
/// soft limit of `/proc/self/limits`; an item may hold a second, its `.msk` sidecar), at least 16,
/// so that a mosaic of more items than that still reads; no bound when it is unlimited, and 64
/// where it is unknown (a quarter of macOS's default 256). GDAL bounds the datasets its virtual datasets keep open alike
/// (`GDAL_MAX_DATASET_POOL_SIZE`; reference GDAL 3.13.3).
fn max_open_items() -> usize {
    open_items_within(&std::fs::read_to_string("/proc/self/limits").unwrap_or_default())
}

/// [`max_open_items`] of the text of `/proc/self/limits`.
fn open_items_within(limits: &str) -> usize {
    // "Max open files            1024                 524288               files": the soft limit;
    // "unlimited", no bound.
    let soft = limits.lines().find_map(|l| l.strip_prefix("Max open files")?.split_whitespace().next());
    match soft {
        Some("unlimited") => usize::MAX,
        Some(n) => n.parse::<usize>().map_or(64, |n| (n / 4).max(16)),
        None => 64,
    }
}

/// How many items' windows of `per_item` bytes each are read at once: at most `most`, and as many
/// as fit in half of the `usable` memory, or in 1 GiB when it is unknown, beside the output's `output_bytes`,
/// but at least one.
fn batch_size(per_item: usize, output_bytes: usize, usable: Option<u64>, most: usize) -> usize {
    let budget = usable.map_or(1 << 30, |m| m / 2).saturating_sub(output_bytes as u64);
    usize::try_from(budget / per_item.max(1) as u64).unwrap_or(usize::MAX).clamp(1, most.max(1))
}

/// An item a mosaic window covers: the window of its file to read, and where the whole file falls
/// in the mosaic window (`x`, `y`, width and height in its pixels).
struct Cover {
    src: Window,
    dst_rect: [f64; 4],
}

/// Where an item falls in window `w` of a mosaic of geotransform `gt`: `None` when it does not.
/// The source window is one pixel wider on each side, for the nearest pixel at its edges.
fn cover(item: &AssetItem, gt: [f64; 6], w: Window) -> Option<Cover> {
    let (rx, ry) = (gt[1], -gt[5]);
    let [xmin, ymin, xmax, ymax] = item.bounds;
    let (dxo, dxs) = ((xmin - gt[0]) / rx, (xmax - xmin) / rx);
    let (dyo, dys) = ((gt[3] - ymax) / ry, (ymax - ymin) / ry);
    let (x0, x1) = (dxo.max(w.x as f64), (dxo + dxs).min((w.x + w.width) as f64));
    let (y0, y1) = (dyo.max(w.y as f64), (dyo + dys).min((w.y + w.height) as f64));
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    let (scx, scy) = (item.width as f64 / dxs, item.height as f64 / dys);
    let clamp = |v: f64, max: usize| (v.max(0.0) as usize).min(max);
    let sx0 = clamp(((x0 - dxo) * scx).floor() - 1.0, item.width);
    let sx1 = clamp(((x1 - dxo) * scx).ceil() + 1.0, item.width);
    let sy0 = clamp(((y0 - dyo) * scy).floor() - 1.0, item.height);
    let sy1 = clamp(((y1 - dyo) * scy).ceil() + 1.0, item.height);
    if sx1 <= sx0 || sy1 <= sy0 {
        return None;
    }
    Some(Cover { src: Window::new(sx0, sy0, sx1 - sx0, sy1 - sy0), dst_rect: [dxo - w.x as f64, dyo - w.y as f64, dxs, dys] })
}

/// The error of an item's file smaller than its STAC metadata says.
fn smaller_than_declared(item: &AssetItem, r: &LazyRaster) -> Error {
    bad(format!(
        "{} is {}x{}, smaller than its STAC metadata says",
        crate::vsi::redact_diagnostic_location(&item.href),
        r.width(),
        r.height()
    ))
}

/// A mosaic of the files of a STACIT subdataset, read by window.
struct Mosaic {
    items: Vec<(AssetItem, Option<LazyRaster>)>,
    /// How many items' files are read at once.
    at_once: usize,
    /// The items whose files are open, least recently read first, and how many may be.
    open: std::collections::VecDeque<usize>,
    max_open: usize,
    geo_transform: [f64; 6],
    data_type: DataType,
    nodata: Option<f64>,
    /// The budget the eager-only items' files are opened under, carried from
    /// [`LazyRaster::open_with_eager_budget`]: those open together stay within it.
    eager_budget: Option<crate::declared::EagerBudget>,
    /// What each eager item open in `items` holds of `eager_budget`, by index, released when its
    /// file closes.
    held: HashMap<usize, crate::declared::EagerHold>,
}

impl Mosaic {
    /// Closes item `i`'s file, releasing what it holds of the eager budget.
    fn close(&mut self, i: usize) {
        self.items[i].1 = None;
        self.held.remove(&i);
        self.open.retain(|j| *j != i);
    }

    /// Opens the files of the items `batch` (indices into `items`) not yet open under `budget`,
    /// one at a time, rather than in the batch's parallel reads, so that each eager one is opened
    /// within what the others leave of the budget and holds its bytes of it while open. One the
    /// budget refuses closes the open items outside the batch (and the batch's later ones) to make
    /// room, and is opened again. When it still does not fit beside the batch's earlier eager
    /// items, the batch ends before it. Returns how many of `batch` are open, at least one.
    fn open_within_budget(&mut self, batch: &[usize], budget: &crate::declared::EagerBudget) -> Result<usize> {
        for (k, &i) in batch.iter().enumerate() {
            if self.items[i].1.is_some() {
                continue;
            }
            let others: Vec<usize> = self.open.iter().copied().filter(|j| !batch[..k].contains(j)).collect();
            let item = self.items[i].0.clone();
            let (opened, refused) = crate::declared::EagerBudget::watch_refusals(|| {
                crate::declared::open_to_keep(
                    budget,
                    !others.is_empty(),
                    || others.iter().for_each(|&j| self.close(j)),
                    |budget| item.open(Some(budget)),
                )
            });
            match opened {
                Ok((r, hold)) => {
                    self.items[i].1 = Some(r);
                    if let Some(hold) = hold {
                        self.held.insert(i, hold);
                    }
                    self.open.push_back(i);
                }
                Err(Error::ResourceLimit(_)) if refused && batch[..k].iter().any(|j| self.held.contains_key(j)) => return Ok(k),
                Err(error) => return Err(error),
            }
        }
        Ok(batch.len())
    }

    /// Reads the items of `jobs` (an item's index and what to read of it, in drawing order) with
    /// `read`, `at_once` at a time, and hands each result to `draw` in that order. A file is
    /// opened at its first read and stays open for the next windows, whether or not its batch
    /// failed. Under an eager budget, a batch's files are opened before its reads, one at a time
    /// ([`Mosaic::open_within_budget`]), and a batch is cut short where its eager files do not
    /// fit in the budget together.
    fn read_items<J: Sync, T: Send>(
        &mut self,
        jobs: &[(usize, J)],
        at_once: usize,
        read: impl Fn(&J, &AssetItem, &mut LazyRaster) -> Result<T> + Sync,
        mut draw: impl FnMut(&J, &AssetItem, T) -> Result<()>,
    ) -> Result<()> {
        let at_once = at_once.max(1);
        let mut start = 0;
        while start < jobs.len() {
            let mut end = (start + at_once).min(jobs.len());
            if let Some(budget) = self.eager_budget.clone() {
                let indices: Vec<usize> = jobs[start..end].iter().map(|(i, _)| *i).collect();
                end = start + self.open_within_budget(&indices, &budget)?;
            }
            let batch = &jobs[start..end];
            start = end;
            type Slot = (Option<LazyRaster>, Option<crate::declared::EagerHold>);
            let slots: Vec<std::sync::Mutex<Slot>> =
                batch.iter().map(|(i, _)| std::sync::Mutex::new((self.items[*i].1.take(), self.held.remove(i)))).collect();
            let items = &self.items;
            let budget = self.eager_budget.as_ref();
            let fetched = crate::par::map_waiting(batch.len(), at_once, |k| {
                let (i, job) = &batch[k];
                let item = &items[*i].0;
                let mut slot = slots[k].lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                let (raster, hold) = &mut *slot;
                if raster.is_none() {
                    let (r, h) = item.open_held(budget)?;
                    (*raster, *hold) = (Some(r), h);
                }
                let r = raster.as_mut().ok_or_else(|| bad("unreachable"))?;
                match read(job, item, r) {
                    // A signed URL whose token expired since the file was opened: open it again,
                    // signed anew, and read once more. Closed first, so that it fits again in
                    // what it held of an eager budget.
                    Err(Error::Http(_)) if item.sign => {
                        (*raster, *hold) = (None, None);
                        let (r, h) = item.open_held(budget)?;
                        *hold = h;
                        read(job, item, raster.insert(r))
                    }
                    result => result,
                }
            });
            for ((i, _), slot) in batch.iter().zip(slots) {
                let (raster, hold) = slot.into_inner().unwrap_or_else(std::sync::PoisonError::into_inner);
                self.open.retain(|j| j != i);
                if raster.is_some() {
                    self.open.push_back(*i);
                    if let Some(hold) = hold {
                        self.held.insert(*i, hold);
                    }
                }
                self.items[*i].1 = raster;
            }
            // Beyond the bound, the file read most recently before this batch closes: every window
            // reads its items in the same order, so the earliest read are the next needed, and those
            // kept open stay the same from window to window. Never below a batch.
            while self.open.len() > self.max_open.max(at_once) {
                let k = self.open.len() - batch.len() - 1;
                if let Some(&j) = self.open.get(k) {
                    self.close(j);
                }
            }
            for ((i, job), value) in batch.iter().zip(fetched?) {
                draw(job, &self.items[*i].0, value)?;
            }
        }
        Ok(())
    }

    /// The bytes of a decoded tile of an open item (a read decodes each tile it meets whole), for
    /// every item: the items of a collection share a layout. `None` without an open tiled item,
    /// whose items are then read one at a time.
    fn tile_bytes(&self) -> Option<usize> {
        self.items.iter().find_map(|(_, r)| {
            let r = r.as_ref()?;
            let (w, h) = r.block_size()?;
            Some(w.saturating_mul(h).saturating_mul(r.band_count()).saturating_mul(r.data_type().size_bytes()))
        })
    }

    /// The output buffer of `pixels` values of each of `bands` bands, in the mosaic's type,
    /// filled with the nodata value (0 without one), once its bytes are known to fit.
    fn output(&self, pixels: usize, bands: usize, what: &str) -> Result<(RasterData, usize)> {
        let samples = crate::dataset::fallible::len(&[pixels, bands], what)?;
        let output_bytes = crate::dataset::fallible::len(&[samples, self.data_type.size_bytes()], what)?;
        crate::dataset::fallible::check_usable(Some(output_bytes), || format!("{what} buffers are too large to allocate"))
            .map_err(Error::ResourceLimit)?;
        Ok((crate::dataset::fallible::raster_data(self.data_type, samples, self.nodata.unwrap_or(0.0), what)?, output_bytes))
    }
}

impl WindowSource for Mosaic {
    fn overviews(&self) -> Vec<(usize, usize)> {
        Vec::new()
    }
    /// A merged window reaches each item as a window read. An open item answers for its own
    /// chunks; a TIFF-family or unrecognized item still closed cannot be checked without opening
    /// every item of the collection, so the mosaic does not merge then. Other drivers have no
    /// TIFF chunk limit.
    fn native_blocks_within_read_limit(&mut self) -> bool {
        self.items.iter_mut().all(|(item, opened)| {
            if let Some(raster) = opened {
                return raster.native_blocks_within_read_limit();
            }
            !matches!(
                crate::formats::RasterDriver::for_extension(&item.href),
                Some(crate::formats::RasterDriver::GTiff) | Some(crate::formats::RasterDriver::VRT) | None
            )
        })
    }

    fn read(&mut self, _level: usize, w: Window, bands: &[usize]) -> Result<RasterData> {
        let (dw, dh) = (w.width, w.height);
        let gt = self.geo_transform;
        let what = "a STAC mosaic window";
        let pixels = crate::dataset::fallible::len(&[dw, dh], what)?;
        let (mut out, output_bytes) = self.output(pixels, bands.len(), what)?;
        if pixels == 0 || bands.is_empty() {
            return Ok(out);
        }
        let jobs: Vec<(usize, Cover)> =
            self.items.iter().enumerate().filter_map(|(i, (item, _))| cover(item, gt, w).map(|c| (i, c))).collect();
        // Counted at Float64 and the largest window, as no item's type is known before its file is
        // opened, and with a decoded tile (see `Mosaic::tile_bytes`).
        let validity = usize::from(self.nodata.is_some());
        let window = jobs
            .iter()
            .map(|(_, c)| c.src.width.saturating_mul(c.src.height).saturating_mul(bands.len() * std::mem::size_of::<f64>() + validity))
            .max()
            .unwrap_or(0);
        let at_once = match self.tile_bytes() {
            Some(tile) => batch_size(window.saturating_add(tile), output_bytes, crate::dataset::fallible::usable_memory(), self.at_once),
            None => 1,
        };
        let nodata = self.nodata;
        let read = |c: &Cover, item: &AssetItem, r: &mut LazyRaster| {
            let src = c.src;
            if src.x + src.width > r.width() || src.y + src.height > r.height() {
                return Err(smaller_than_declared(item, r));
            }
            let source_bytes =
                [src.width, src.height, bands.len(), r.data_type().size_bytes()].iter().try_fold(1usize, |n, &size| n.checked_mul(size));
            let validity_bytes = if nodata.is_some() { src.width.checked_mul(src.height) } else { Some(0) };
            let peak = source_bytes
                .and_then(|bytes| bytes.checked_add(output_bytes))
                .and_then(|bytes| validity_bytes.and_then(|mask| bytes.checked_add(mask)));
            crate::dataset::fallible::check_usable(peak, || format!("{what} source buffers are too large to allocate"))
                .map_err(Error::ResourceLimit)?;
            r.read_window(src, &WindowOptions { bands: bands.to_vec(), overview: None })
        };
        let draw = |c: &Cover, item: &AssetItem, sub: RasterDataset| {
            let (sw, sh) = (c.src.width, c.src.height);
            let source_bytes = crate::dataset::fallible::len(&[sub.raster.data.len(), sub.raster.data_type.size_bytes()], what)?;
            crate::pixel::with_data!(&mut out, out => for (bi, buf) in out.chunks_mut(pixels).enumerate() {
                let values = crate::ops::BandView::of(&sub.raster, bi);
                let retained = output_bytes
                    .checked_sub(std::mem::size_of_val(buf))
                    .and_then(|bytes| bytes.checked_add(source_bytes.saturating_sub(values.byte_len())))
                    .ok_or_else(|| Error::ResourceLimit(format!("{what} retained buffers exceed the address space")))?;
                let valid: Option<Vec<bool>> = nodata.map(|nd| values.valid(nd));
                let req = SourceRead {
                    values,
                    valid: valid.as_deref(),
                    width: sw,
                    height: sh,
                    row0: 0,
                    col0: 0,
                    stride: sw,
                    src_type: sub.raster.data_type,
                    src_rect: [-(c.src.x as f64), -(c.src.y as f64), item.width as f64, item.height as f64],
                    dst_rect: c.dst_rect,
                    resampling: crate::ops::Resampling::Nearest,
                    working_float: nodata.is_some(),
                    invalid_value: None,
                    within_rects: false,
                };
                // As the values were read into Float64 and cast to the mosaic's type.
                req.read_with_retained(dw, dh, buf, retained, |v| v as _)?;
            });
            Ok(())
        };
        self.read_items(&jobs, at_once, read, draw)?;
        Ok(out)
    }

    /// As GDAL's STACIT mosaic (a virtual dataset of a source per item) reads a window into a
    /// smaller or larger buffer: each item read for its part of the buffer
    /// (`VRTSimpleSource::GetSrcDstWindow()`), from the overview it chooses, and drawn over the
    /// earlier ones except where it holds the nodata value (`VRTComplexSource`). Reference: GDAL 3.13.3.
    fn read_resampled(&mut self, o: &crate::ResampledReadOptions) -> Result<Option<RasterData>> {
        let Some(request) = o.window else {
            return Ok(None);
        };
        let (bw, bh) = o.size;
        let bands = &o.bands;
        let gt = self.geo_transform;
        let (rx, ry) = (gt[1], -gt[5]);
        let what = "a resampled STAC mosaic window";
        let pixels = crate::dataset::fallible::len(&[bw, bh], what)?;
        let (mut out, output_bytes) = self.output(pixels, bands.len(), what)?;
        if pixels == 0 || bands.is_empty() {
            return Ok(Some(out));
        }
        let nearest = o.resampling == crate::ops::Resampling::Nearest;
        let jobs: Vec<(usize, crate::ops::vrt::Window)> = self
            .items
            .iter()
            .enumerate()
            .filter_map(|(i, (item, _))| {
                let [xmin, ymin, xmax, ymax] = item.bounds;
                let dst = [(xmin - gt[0]) / rx, (gt[3] - ymax) / ry, (xmax - xmin) / rx, (ymax - ymin) / ry];
                let src = [0.0, 0.0, item.width as f64, item.height as f64];
                crate::ops::vrt::src_dst_window(src, dst, (item.width, item.height), nearest, request, (bw, bh)).map(|win| (i, win))
            })
            .collect();
        // An item's output, the source it reads it from (at most a strip when it has no overview to
        // read), and a decoded tile (see `Mosaic::tile_bytes`).
        let sample = bands.len() * std::mem::size_of::<f64>();
        let per_item = jobs
            .iter()
            .map(|(_, win)| {
                let source = win.req_size.0.saturating_mul(win.req_size.1).saturating_mul(sample);
                win.out_size
                    .0
                    .saturating_mul(win.out_size.1)
                    .saturating_mul(sample)
                    .saturating_add(source.min(crate::resampled_read::STRIP_BYTES))
            })
            .max()
            .unwrap_or(0);
        let at_once = match self.tile_bytes() {
            Some(tile) => batch_size(per_item.saturating_add(tile), output_bytes, crate::dataset::fallible::usable_memory(), self.at_once),
            None => 1,
        };
        let read = |win: &crate::ops::vrt::Window, item: &AssetItem, r: &mut LazyRaster| {
            if item.width > r.width() || item.height > r.height() {
                return Err(smaller_than_declared(item, r));
            }
            let options = crate::ResampledReadOptions {
                bands: bands.clone(),
                window: Some((win.dreq_off.0, win.dreq_off.1, win.dreq_size.0, win.dreq_size.1)),
                size: win.out_size,
                resampling: o.resampling,
                overview: crate::ops::overview::OverviewSelection::Auto,
            };
            let window = (win.req_off.0, win.req_off.1, win.req_size.0, win.req_size.1);
            r.read_resampled_by_band_in(&options, Some(window))
        };
        let nodata = self.nodata;
        let draw = |win: &crate::ops::vrt::Window, _: &AssetItem, sub: RasterDataset| {
            let ((ox, oy), (ow, oh)) = (win.out_off, win.out_size);
            crate::pixel::with_data!(&mut out, out => for (bi, buf) in out.chunks_mut(pixels).enumerate() {
                let values = crate::ops::BandView::of(&sub.raster, bi);
                for r in 0..oh {
                    let line = &mut buf[(oy + r) * bw + ox..][..ow];
                    for (c, v) in line.iter_mut().enumerate() {
                        let value = values.get(r * ow + c);
                        if nodata.is_none_or(|nd| !crate::ops::is_nodata(value, nd)) {
                            *v = value as _;
                        }
                    }
                }
            });
            Ok(())
        };
        self.read_items(&jobs, at_once, read, draw)?;
        Ok(Some(out))
    }
}

/// A mosaic band's description, colour interpretation and metadata items, as GDAL's STACIT
/// driver gives them (reference GDAL 3.10): the first item's colour interpretation, then, when
/// the asset's `bands` (or `eo:bands`) number the item's bands, the band's `name` as its
/// description, a colour interpretation from its common name and its other members as items.
/// A STAC 1.0 asset's `raster:bands` (which GDAL does not read) add their members as items too,
/// named as STAC 1.1 `bands` name them (`raster:scale`...), and give the band its `unit`. Their
/// scale and offset are not the band's: readers applying them would differ from GDAL.
fn mosaic_band(bands: &Value, raster_bands: &Value, i: usize, count: usize, item_interp: &str) -> crate::BandMetadata {
    let text = |v: &Value| v.as_str().map_or_else(|| v.to_string(), str::to_string);
    let nth = |v: &Value| {
        let mut band = v.as_array().filter(|a| a.len() == count).and_then(|a| a[i].as_object().cloned())?;
        band.retain(|_, value| !value.is_null());
        Some(band)
    };
    let mut b = crate::BandMetadata { color_interp: (item_interp != "Undefined").then(|| item_interp.to_string()), ..Default::default() };
    let mut set = |k: String, v: &Value| match b.items.iter_mut().find(|(n, _)| *n == k) {
        Some(item) => item.1 = text(v),
        None => b.items.push((k, text(v))),
    };
    for (k, v) in nth(raster_bands).into_iter().flatten() {
        let raster = matches!(k.as_str(), "scale" | "offset" | "bits_per_sample" | "spatial_resolution" | "sampling" | "histogram");
        set(if raster { format!("raster:{k}") } else { k }, &v);
    }
    if let Some(band) = nth(bands) {
        for (k, v) in &band {
            if !matches!(k.as_str(), "name" | "common_name" | "eo:common_name") {
                set(k.clone(), v);
            }
        }
        b.description = band.get("name").map(text).filter(|n| !n.is_empty());
        let common = [band.get("eo:common_name"), band.get("common_name")].into_iter().flatten().map(text).find(|c| !c.is_empty());
        // GDAL's `GDALGetColorInterpFromSTACCommonName()`.
        let interp = match common.unwrap_or_default().to_ascii_lowercase().as_str() {
            "pan" => "Pan",
            "coastal" => "Coastal",
            "blue" => "Blue",
            "green" | "green05" => "Green",
            "yellow" => "Yellow",
            "red" => "Red",
            "rededge" | "rededge071" | "rededge075" | "rededge078" => "RedEdge",
            "nir" | "nir08" | "nir09" | "cirrus" => "NIR",
            "swir16" | "swir22" => "SWIR",
            "lwir" | "lwir11" | "lwir12" => "LWIR",
            _ => "",
        };
        if !interp.is_empty() {
            b.color_interp = Some(interp.to_string());
        }
    }
    b.unit = b.items.iter().find(|(k, _)| k == "unit").map(|(_, v)| v.clone());
    b
}

/// Opens the one mosaic of grouped assets (GDAL's `STACITDataset::SetupDataset()`).
fn open_mosaic(
    source: &str,
    groups: Groups,
    resolution: Option<&str>,
    kept: &str,
    eager_budget: Option<&crate::declared::EagerBudget>,
) -> Result<LazyRaster> {
    let group_count: usize = groups.values().flat_map(|a| a.values()).map(|g| g.by_crs.len()).sum();
    if group_count == 0 {
        return Err(bad(format!("no compatible asset found in '{source}'")));
    }
    if group_count > 1 {
        let subs = stacit_subdatasets(source, &groups, kept);
        let names: Vec<String> = subs.iter().take(8).map(|s| s.name.clone()).collect();
        return Err(Error::InvalidArgument(format!(
            "'{source}' holds {group_count} mosaics (assets or CRSs): choose one, such as {}{}",
            names.join(", "),
            if subs.len() > 8 { ", ..." } else { "" }
        )));
    }
    let (_, assets) = groups.into_iter().next().ok_or_else(|| bad("no collection"))?;
    let (_, group) = assets.into_iter().next().ok_or_else(|| bad("no asset"))?;
    let (crs, mut items) = group.by_crs.into_iter().next().ok_or_else(|| bad("no CRS"))?;
    for item in &items {
        check_asset_access(&item.document, &item.href)?;
    }
    let (mut xmin, mut ymin, mut xmax, mut ymax) = (f64::MAX, f64::MAX, -f64::MAX, -f64::MAX);
    let (mut rx, mut ry) = (0.0, 0.0);
    let strategy = resolution.unwrap_or("AVERAGE");
    for it in &items {
        xmin = xmin.min(it.bounds[0]);
        ymin = ymin.min(it.bounds[1]);
        xmax = xmax.max(it.bounds[2]);
        ymax = ymax.max(it.bounds[3]);
        let (tx, ty) = ((it.bounds[2] - it.bounds[0]) / it.width as f64, (it.bounds[3] - it.bounds[1]) / it.height as f64);
        if rx != 0.0 && strategy.eq_ignore_ascii_case("HIGHEST") {
            rx = f64::min(rx, tx);
            ry = f64::min(ry, ty);
        } else if rx != 0.0 && strategy.eq_ignore_ascii_case("LOWEST") {
            rx = f64::max(rx, tx);
            ry = f64::max(ry, ty);
        } else {
            rx += tx;
            ry += ty;
        }
    }
    if strategy.eq_ignore_ascii_case("AVERAGE") {
        rx /= items.len() as f64;
        ry /= items.len() as f64;
    }
    let (w, h) = (((xmax - xmin) / rx).round(), ((ymax - ymin) / ry).round());
    if !(rx > 0.0 && ry > 0.0 && w >= 1.0 && h >= 1.0 && w < i32::MAX as f64 && h < i32::MAX as f64) {
        return Err(bad("invalid computed dataset dimensions"));
    }
    let (w, h) = (w as usize, h as usize);
    // The first item tells the band count, data type and nodata value.
    let first_href = items[0].href.clone();
    let (first, first_hold) = items[0].open_held(eager_budget)?;
    let (bands, data_type, nodata) = (first.band_count(), first.data_type(), first.nodata());
    let first_header = first.header();
    let band_metadata =
        (0..bands).map(|i| mosaic_band(&group.bands, &group.raster_bands, i, bands, first_header.band_color_interp(i + 1))).collect();
    // Ascending datetime: later items are drawn over earlier ones.
    items.sort_by(|a, b| a.datetime.cmp(&b.datetime));
    let srs = crs_of(&crs);
    let mut metadata = Vec::new();
    for (i, b) in group.bands.as_array().into_iter().flatten().enumerate().take(bands) {
        if let Some(name) = b["name"].as_str() {
            metadata.push((format!("BAND_{}_NAME", i + 1), name.to_string()));
        }
    }
    let raster = crate::raster::Raster {
        cols: w,
        rows: h,
        bands,
        x_min: xmin,
        y_min: ymax - h as f64 * ry,
        cell_size_x: rx,
        cell_size_y: ry,
        nodata: nodata.unwrap_or(-9999.0),
        data_type,
        crs: srs.to_crs_info(),
        metadata,
        data: RasterData::new_filled(data_type, 0, 0.0),
    };
    let mut header = RasterDataset::with_driver(raster, RasterDriver::STACIT, nodata.is_some());
    header.band_metadata = band_metadata;
    let mut items: Vec<(AssetItem, Option<LazyRaster>)> = items.into_iter().map(|i| (i, None)).collect();
    let first_index = items.iter().position(|(i, _)| i.href == first_href);
    if let Some(k) = first_index {
        items[k].1 = Some(first);
    }
    let at_once = items_at_once(items.iter().map(|(i, _)| i.href.as_str()));
    let open = first_index.into_iter().collect();
    let held = first_index.zip(first_hold).into_iter().collect();
    let geo_transform = [xmin, rx, 0.0, ymax, 0.0, -ry];
    let eager_budget = eager_budget.cloned();
    let mosaic = Mosaic { items, at_once, open, max_open: max_open_items(), geo_transform, data_type, nodata, eager_budget, held };
    Ok(LazyRaster::from_source(header, Box::new(mosaic)))
}

// ---------------------------------------------------------------------------------------------
// Entry points

/// Whether a path may be a STAC document: a `.json` file or URL, or an API endpoint.
pub(crate) fn may_be_stac(path: &str) -> bool {
    // A protocol request owns its response regardless of the endpoint's extension.
    #[cfg(remote)]
    if crate::drivers::vector::wfs::is_feature_request(path) {
        return false;
    }
    // A named VRT owns its bounded, provenance-aware reader even beneath API-like paths.
    // Explicit STAC selectors are handled separately, before document probing.
    if crate::dataset::is_vrt_location(path) {
        return false;
    }
    let base = path.split(['?', '#']).next().unwrap_or(path).to_ascii_lowercase();
    if base.ends_with(".json") || base.ends_with(".geojson") {
        return true;
    }
    // Zarr stores (`.../collections/.../x.zarr/...`) are not STAC documents.
    if base.split('/').any(|s| s.ends_with(".zarr")) {
        return false;
    }
    is_url(path) && (base.contains("/search") || base.ends_with("/items") || base.contains("/collections/"))
}

/// A STAC document at `path`: `None` when it is not one (having read at most its first bytes
/// for local files). A remote JSON document that is not STAC is opened as GeoJSON.
enum Probe {
    Stac(Value, String),
    /// An item with tiled assets (see [`crate::stacta`]).
    Stacta(Box<crate::stacta::Item>),
    Other(Box<Dataset>),
}

fn probe(path: &str) -> Option<Result<Probe>> {
    if !may_be_stac(path) {
        return None;
    }
    let loc = crate::vfs::Location::parse(path);
    if let crate::vfs::Location::Local(p) = &loc {
        // Only the first bytes, for files that are not STAC.
        let mut head = vec![0u8; 65536];
        let n = std::fs::File::open(p).and_then(|mut f| std::io::Read::read(&mut f, &mut head)).ok()?;
        if !String::from_utf8_lossy(&head[..n]).contains("\"stac_version\"") {
            return None;
        }
    } else if !matches!(loc, crate::vfs::Location::Url(_) | crate::vfs::Location::S3 { .. }) {
        return None;
    }
    let (bytes, location) = match fetch_document(path) {
        Ok(b) => b,
        #[cfg(remote)]
        Err(e) if crate::http::is_over_cap(&e) => return Some(open_over_limit(path, &loc).unwrap_or(Err(e))),
        Err(e) => return Some(Err(e)),
    };
    // The tree of a large GeoJSON document takes many times its size: none is built to find no STAC.
    if !loc.is_local() && !may_hold_stac(&bytes) {
        return Some(open_other(bytes, &loc));
    }
    match parse_document(&bytes, &location) {
        Ok(v) if crate::stacta::is_stacta(&v) && kind(&v) == Some(Kind::Item) => {
            crate::stacta::Item::parse(&bytes, &location, path).map(|item| Ok(Probe::Stacta(Box::new(item))))
        }
        Ok(v) if kind(&v).is_some() => Some(Ok(Probe::Stac(v, location))),
        Err(error) if matches!(error, Error::InvalidArgument(_)) || error.is_resource_refusal() => Some(Err(error)),
        Ok(v) if !loc.is_local() && (v.get("stac_version").is_some() || crate::stacta::is_stacta(&v)) => {
            Some(Err(Error::InvalidArgument("STAC: unsupported remote document; GDAL pointer fallback is disabled".into())))
        }
        Err(error) if !loc.is_local() && has_stac_marker(&bytes) => {
            Some(Err(Error::InvalidArgument(format!("STAC: invalid remote JSON document; GDAL pointer fallback is disabled ({error})"))))
        }
        _ if loc.is_local() => None,
        _ => Some(open_other(bytes, &loc)),
    }
}

/// Opens a remote `.json` or `.geojson` file over the default size limit from a temporary copy, as
/// GDAL's GeoJSON driver, which has no such limit, opens one of any size. `None`, for the limit to
/// stand, when an option sets it, or when the first bytes, as many as [`probe`] reads of a local
/// file, show STAC or no JSON object: a page or an archive under such a name is not copied.
#[cfg(remote)]
fn open_over_limit(path: &str, loc: &crate::vfs::Location) -> Option<Result<Probe>> {
    let name = loc.file_name().to_ascii_lowercase();
    if crate::http::json_max_size_set().is_some() || !(name.ends_with(".json") || name.ends_with(".geojson")) {
        return None;
    }
    let (head, _) = crate::http::head_and_len(&loc.remote()?, 65536).ok()?;
    let text = head.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&head).trim_ascii_start();
    if !text.starts_with(b"{") || has_stac_marker(&head) {
        return None;
    }
    Some(crate::vfs::resolve(path).and_then(|local| {
        let open = || {
            crate::formats::check_allowed(local.as_str(), None)?;
            // Not `open_native`: it would probe the copy for STAC as a local document, whose links may
            // lead to local files, and the server may have sent other bytes than those judged above.
            crate::dataset::open_local(local.as_str(), &crate::VectorOpenOptions::default())
        };
        crate::dataset::typed_lists_of(open)
            .map(|ds| Probe::Other(Box::new(ds)))
            .map_err(|e| crate::dataset::naming_resolved_dataset(e, path, &local))
    }))
}

/// Opens a remote document that is not STAC metadata by its content.
fn open_other(bytes: Vec<u8>, loc: &crate::vfs::Location) -> Result<Probe> {
    // Reuse the closed-map XML inspection so long prologs, case variants and
    // malformed roots cannot spill a remote VRT into the file-enabled GDAL opener.
    if crate::drivers::vector::citygml::is_xml_prefix(&bytes) {
        let inspected = crate::drivers::vector::citygml::decode_xml(&bytes)
            .and_then(|text| crate::catalog::virtual_bytes(text.as_bytes(), &loc.file_name()));
        match inspected {
            Ok(None) => {}
            Ok(Some(_)) => return Err(Error::InvalidArgument("STAC: remote VRT content requires a .vrt location".into())),
            Err(error) if error.is_resource_refusal() => return Err(error),
            Err(error) => return Err(Error::InvalidArgument(format!("STAC: remote XML document refused ({error})"))),
        }
    }
    crate::memory::open_bytes(bytes, &loc.file_name()).map(|ds| Probe::Other(Box::new(ds)))
}

/// The footprints layer of a STAC document.
fn footprint_dataset(doc: Value, path: &str, max_items: usize) -> Result<(VectorDataset, Groups)> {
    let name = layer_name(&doc, path);
    let items = if links_authorized() { load_items(doc, path, max_items)? } else { own_items(doc, path) };
    let groups = group_assets(&items.items, &Filters { sign: Some(SignMode::None), ..Filters::default() });
    let layer = footprints(&items.items, &name)?;
    Ok((crate::dataset::finish_vector(vec![layer], path, VectorDriver::GeoJSON), groups))
}

/// Lists pointer metadata without opening raster assets or traversing a catalog's children.
pub(crate) fn list_layers(path: &str) -> Option<Result<Vec<String>>> {
    let raster = || Error::Unsupported("a raster has no vector layers".into());
    match parse_name(path) {
        Some(Name::Asset { item, asset }) => {
            return Some(asset_target(&item, &asset).and_then(|(href, item)| {
                with_asset_read(&item, &href, || {
                    // A bounded header rejects known raster-only assets before vector listing
                    // could materialize them. Vector containers keep their fast layer queries.
                    #[cfg(fs)]
                    if crate::inspection::identify_unjudged(&href, false)?
                        .is_some_and(|found| !found.kinds.contains(&crate::formats::Kind::Vector))
                    {
                        return Err(raster());
                    }
                    crate::list_layers(&href)
                })
            }));
        }
        Some(Name::Mosaic { source, filters }) => {
            return Some((|| {
                filters.check()?;
                search_request(&source, &filters).fetch(false)?;
                Err(raster())
            })());
        }
        None => {}
    }
    if let Some(location) = crate::stacta::document_location(path) {
        return Some(location.and_then(|location| fetch_json(&location)).and_then(|_| Err(raster())));
    }
    Some(match probe(path)? {
        Ok(Probe::Stac(doc, location)) => Ok(vec![layer_name(&doc, &location)]),
        Ok(Probe::Stacta(_)) => keep_remote_refusal(path, Err(raster())),
        Ok(Probe::Other(dataset)) => match *dataset {
            Dataset::Vector(vector) => Ok(vector.layers.into_iter().map(|layer| layer.name).collect()),
            Dataset::Raster(_) => Err(raster()),
        },
        Err(error) => Err(error),
    })
}

/// Opens a STAC dataset name or document. `None` when `path` is neither.
pub(crate) fn open(path: &str) -> Option<Result<Dataset>> {
    open_document(path, false)
}

/// Opens a vector asset with the caller's options inside the existing asset-read policy.
pub(crate) fn open_vector(path: &str, options: &crate::VectorOpenOptions) -> Option<Result<Dataset>> {
    if let Some(Name::Asset { item, asset }) = parse_name(path) {
        return Some(
            asset_target(&item, &asset)
                .and_then(|(href, item)| with_asset_read(&item, &href, || crate::open_vector(&href, options).map(Dataset::Vector))),
        );
    }
    open(path).map(|result| {
        result.and_then(|dataset| match dataset {
            Dataset::Vector(mut vector) => {
                vector.layers = crate::dataset::select_layers(vector.layers, path, options)?;
                vector.layers = crate::drivers::vector::keep_in_filter(vector.layers, vector.driver, options);
                vector.layers.iter_mut().for_each(|layer| options.keep_range(layer));
                Ok(Dataset::Vector(vector))
            }
            raster => Ok(raster),
        })
    })
}

fn open_document(path: &str, as_raster: bool) -> Option<Result<Dataset>> {
    // Rasters read by window, read whole once what they declare is allowed.
    let whole = crate::dataset::read_lazy_whole;
    if let Some(r) = crate::stacta::open_named_or_local(path) {
        return Some(r.and_then(whole).map(Dataset::Raster));
    }
    match parse_name(path) {
        Some(Name::Asset { item, asset }) => {
            return Some(asset_target(&item, &asset).and_then(|(href, item)| with_asset_read(&item, &href, || crate::open(&href))));
        }
        Some(Name::Mosaic { .. }) => {
            return Some(open_lazy(path)?.and_then(whole).map(Dataset::Raster));
        }
        None => {}
    }
    Some(match probe(path)? {
        Ok(Probe::Stac(_, _)) if as_raster && !local_backed(&crate::vfs::Location::parse(path)) => Err(Error::InvalidArgument(format!(
            "'{}' is a vector, not a raster dataset; GDAL pointer fallback is disabled",
            crate::vsi::listing::redact_url(path)
        ))),
        Ok(Probe::Stac(doc, location)) => {
            keep_remote_refusal(path, footprint_dataset(doc, &location, DEFAULT_MAX_ITEMS).map(|(v, _)| Dataset::Vector(v)))
        }
        Ok(Probe::Stacta(item)) => {
            keep_remote_refusal(path, crate::stacta::open_first(*item, None, None).and_then(whole).map(Dataset::Raster))
        }
        Ok(Probe::Other(ds)) => Ok(*ds),
        Err(e) => Err(e),
    })
}

/// [`open`] for a raster. A remote document that [`probe`] would fetch whole by range (one named
/// `.json` or `.geojson`) is first identified by its first bytes, as GDAL's raster drivers
/// identify one: its STACTA and STACIT drivers look at no more than the first 32,768. A document
/// whose first bytes show no STAC document is refused there, rather than fetched whole to be read
/// as GeoJSON and refused as a vector: a 50,000,000-byte GeoJSON document opened as a raster cost
/// 49,999,930 bytes, where GDAL reads 49,152. A STAC document is fetched whole, as before: an item
/// of tiled assets opens as a raster.
pub(crate) fn open_raster(path: &str) -> Option<Result<Dataset>> {
    #[cfg(remote)]
    if let Some(e) = refused_as_raster(path) {
        return Some(Err(e));
    }
    open_document(path, true)
}

/// The refusal of a remote document (see [`open_raster`]) whose first bytes show no STAC document,
/// or the error reading them. The bytes are read as a lazy open reads them (at most
/// [`crate::stacta::SNIFF_BYTES`], in two looks), so from the process-wide cache after one. `None`
/// for a document showing STAC, and for anything [`probe`] does not fetch whole by range.
#[cfg(remote)]
fn refused_as_raster(path: &str) -> Option<Error> {
    use crate::vfs::Location;
    if !may_be_stac(path) {
        return None;
    }
    let loc = Location::parse(path);
    let name = loc.file_name().to_ascii_lowercase();
    if !matches!(loc, Location::Url(_) | Location::S3 { .. }) || !(name.ends_with(".json") || name.ends_with(".geojson")) {
        return None;
    }
    let remote = loc.remote()?;
    let mut looked = 0;
    for n in [crate::http::FIRST_READ, crate::stacta::SNIFF_BYTES] {
        let head = match crate::http::head(&remote, n) {
            Ok(h) => h,
            Err(e) => return Some(e),
        };
        if has_stac_marker(&head) {
            return None;
        }
        looked = head.len();
        if (looked as u64) < n {
            break;
        }
    }
    Some(Error::Unsupported(format!(
        "'{}' is not a raster dataset: its first {looked} bytes show no STAC document, and other JSON documents are vectors",
        path.split(['?', '#']).next().unwrap_or(path)
    )))
}

/// The first request of a `STACIT:` source: a `GET`, or with `method=POST` a `POST` of its query.
fn search_request(source: &str, filters: &Filters) -> Request {
    if filters.post && is_url(source) { post_request(source) } else { Request::get(source) }
}

/// Opens a `STAC:` asset or `STACIT:` mosaic lazily. `None` when `path` is neither.
pub(crate) fn open_lazy(path: &str) -> Option<Result<LazyRaster>> {
    open_lazy_with_eager_budget(path, None)
}

/// Like [`open_lazy`], forwarding `eager_budget` to a `STAC:` asset and to each item a `STACIT:`
/// mosaic opens, bounding each eager-only file.
pub(crate) fn open_lazy_with_eager_budget(path: &str, eager_budget: Option<&crate::declared::EagerBudget>) -> Option<Result<LazyRaster>> {
    if let Some(r) = crate::stacta::open_lazy(path) {
        return Some(r);
    }
    Some(match parse_name(path)? {
        Name::Asset { item, asset } => asset_target(&item, &asset).and_then(|(href, item)| {
            with_asset_read(&item, &href, || match eager_budget {
                Some(budget) => LazyRaster::open_with_eager_budget(&href, budget),
                None => LazyRaster::open(&href),
            })
        }),
        Name::Mosaic { source, filters } => (|| {
            filters.check()?;
            let mut request = search_request(&source, &filters);
            let doc = request.fetch(false)?;
            let mut max = filters.max_items.unwrap_or(DEFAULT_MAX_ITEMS);
            if filters.max_items.is_none()
                && let Some(i) = source.to_ascii_lowercase().find("&limit=")
            {
                let digits: String = source[i + 7..].chars().take_while(char::is_ascii_digit).collect();
                max = max.max(digits.parse().unwrap_or(0));
            }
            let items = load_items_from(doc, &request, max)?;
            let groups = group_assets(&items.items, &filters);
            open_mosaic(&source, groups, filters.resolution.as_deref(), &filters.kept_options(), eager_budget)
        })(),
    })
}

/// Summarizes a STAC dataset: the footprints of a document with its assets (an item's) or
/// mosaics (a collection's) as subdatasets, an asset, or a mosaic. `None` when `path` is not one.
pub(crate) fn info(path: &str, options: &InfoOptions) -> Option<Result<Info>> {
    if let Some(r) = crate::stacta::info(path, options) {
        return Some(r);
    }
    match parse_name(path) {
        Some(Name::Asset { item, asset }) => {
            return Some(
                asset_target(&item, &asset)
                    .and_then(|(href, item)| with_asset_read(&item, &href, || crate::info::info_path(&href, options))),
            );
        }
        Some(Name::Mosaic { source, filters }) => {
            let several = (|| -> Result<Option<Info>> {
                filters.check()?;
                let mut request = search_request(&source, &filters);
                let doc = request.fetch(false)?;
                let max = filters.max_items.unwrap_or(DEFAULT_MAX_ITEMS);
                let name = layer_name(&doc, &source);
                let items = load_items_from(doc, &request, max)?;
                let groups = group_assets(&items.items, &Filters { sign: Some(SignMode::None), ..filters.clone() });
                let count: usize = groups.values().flat_map(|a| a.values()).map(|g| g.by_crs.len()).sum();
                if count <= 1 {
                    return Ok(None);
                }
                let layer = footprints(&items.items, &name)?;
                let ds = crate::dataset::finish_vector(vec![layer], &source, VectorDriver::GeoJSON);
                let mut v = crate::info::vector_info(&ds);
                v.subdatasets = stacit_subdatasets(&source, &groups, &filters.kept_options());
                Ok(Some(Info::Vector(v)))
            })();
            return Some(match several {
                Ok(Some(i)) => Ok(i),
                Ok(None) => open_lazy(path)?
                    .and_then(|mut r| {
                        // Refused as an open refuses it (see `crate::declared`).
                        crate::declared::check_lazy(&r)?;
                        crate::info::lazy_raster_info(&mut r, options)
                    })
                    .map(|r| Info::Raster(Box::new(r))),
                Err(e) => Err(e),
            });
        }
        None => {}
    }
    let (doc, location) = match probe(path)? {
        Ok(Probe::Stac(doc, location)) => (doc, location),
        Ok(Probe::Stacta(item)) => {
            return Some(crate::stacta::info_item(*item, None, None, options));
        }
        Ok(Probe::Other(ds)) => return Some(Ok(crate::info::info(&ds, options))),
        Err(e) => return Some(Err(e)),
    };
    let requested = path;
    let path = location.as_str();
    let is_item = kind(&doc) == Some(Kind::Item);
    let assets: Vec<(String, Value)> =
        if is_item { doc["assets"].as_object().into_iter().flatten().map(|(k, v)| (k.clone(), v.clone())).collect() } else { Vec::new() };
    Some(footprint_dataset(doc, path, DEFAULT_MAX_ITEMS).map(|(ds, groups)| {
        let mut v = crate::info::vector_info(&ds);
        v.subdatasets = if is_item {
            assets
                .iter()
                .filter(|(_, a)| is_data_asset(a))
                // The assets a remote item names on the local file system cannot be opened.
                .filter(|(_, a)| a["href"].as_str().is_none_or(|h| !names_local_files(path, &resolve_href(path, h))))
                .map(|(k, a)| Subdataset {
                    name: format!("STAC:\"{requested}\":{k}"),
                    description: match a["title"].as_str() {
                        Some(t) => format!("Asset {k}: {t}"),
                        None => format!("Asset {k}"),
                    },
                })
                .collect()
        } else {
            stacit_subdatasets(requested, &groups, "")
        };
        Info::Vector(v)
    }))
}

#[cfg(test)]
mod tests {
    /// An option that lets credentials or requests go further is on for GDAL's true words alone,
    /// after trimming.
    #[test]
    fn options_are_on_for_gdal_true_words_alone() {
        for (value, on) in [
            ("YES", true),
            ("true", true),
            ("On", true),
            ("1", true),
            (" yes ", true),
            ("NO", false),
            ("off", false),
            ("0", false),
            ("y", false),
            ("2", false),
            ("", false),
            ("  ", false),
        ] {
            let read = crate::config::with_options(&[("TERRIO_TEST_STAC_OPTION", value)], || super::option_on("TERRIO_TEST_STAC_OPTION"));
            assert_eq!(read, on, "{value:?}");
        }
        assert!(!super::option_on("TERRIO_TEST_STAC_OPTION_UNSET"));
    }

    /// A worker's suspended task must not lend its provenance to an unscoped read.
    #[test]
    fn asset_context_replaces_and_restores_an_absent_policy() {
        let context = crate::config::with_options(&[("TERRIO_TEST_CONTEXT", "captured")], || super::AssetReadContext::capture(None));
        crate::config::with_options(&[("TERRIO_TEST_CONTEXT", "worker")], || {
            let unrelated = super::AssetReadPolicy::for_tests("https://unrelated.example/item.json", false);
            let _previous = unrelated.enter().unwrap();
            {
                let _scope = context.enter().unwrap();
                assert!(super::AssetReadPolicy::current().is_none());
                assert_eq!(crate::config::get("TERRIO_TEST_CONTEXT").as_deref(), Some("captured"));
            }
            assert_eq!(super::AssetReadPolicy::current().unwrap().document, unrelated.document);
            assert_eq!(crate::config::get("TERRIO_TEST_CONTEXT").as_deref(), Some("worker"));
        });
    }

    /// Refused consent must leave the worker's previous options and provenance intact.
    #[test]
    fn refused_asset_context_restores_worker_state() {
        let policy = super::AssetReadPolicy::for_tests("https://credentialed.example/item.json", true);
        let context =
            crate::config::with_options(&[("TERRIO_TEST_CONTEXT", "captured"), ("TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS", "NO")], || {
                super::AssetReadContext::capture(Some(policy))
            });
        crate::config::with_options(&[("TERRIO_TEST_CONTEXT", "worker")], || {
            let unrelated = super::AssetReadPolicy::for_tests("https://unrelated.example/item.json", false);
            let _previous = unrelated.enter().unwrap();
            assert!(context.enter().is_err());
            assert_eq!(super::AssetReadPolicy::current().unwrap().document, unrelated.document);
            assert_eq!(crate::config::get("TERRIO_TEST_CONTEXT").as_deref(), Some("worker"));
        });
    }

    use super::*;

    #[test]
    fn mosaic_windows_refuse_unrepresentable_working_buffers() {
        let mut mosaic = Mosaic {
            items: Vec::new(),
            at_once: 1,
            open: Default::default(),
            max_open: 1,
            geo_transform: [0.0, 1.0, 0.0, 0.0, 0.0, -1.0],
            data_type: DataType::U8,
            nodata: None,
            eager_budget: None,
            held: Default::default(),
        };
        let result = mosaic.read(0, Window::new(0, 0, usize::MAX, 2), &[1]);
        assert!(result.is_err_and(|error| error.is_resource_refusal()));
    }

    /// Items are read several at a time only when all are remote, and as many as fit in half of
    /// the usable memory.
    #[test]
    fn mosaic_items_read_at_once_when_remote_and_within_memory() {
        let local = std::env::temp_dir().join("a.tif").to_string_lossy().into_owned();
        let zipped = format!("/vsizip/{}/a.tif", std::env::temp_dir().join("a.zip").display());
        let remote = "https://example.com/a.tif";
        assert_eq!(
            items_at_once([remote, "s3://bucket/a.tif", "/vsizip//vsicurl/https://example.com/a.zip/a.tif"].into_iter()),
            REMOTE_AT_ONCE
        );
        assert_eq!(items_at_once([local.as_str()].into_iter()), 1);
        assert_eq!(items_at_once([zipped.as_str()].into_iter()), 1);
        assert_eq!(items_at_once([remote, local.as_str()].into_iter()), 1);
        // 100 MiB windows beside a 10 MiB output: 5 fit in half of 1 GiB, 1 in half of 300 MiB, and
        // at least 1 always.
        let mib = 1 << 20;
        assert_eq!(batch_size(100 * mib, 10 * mib, Some(1 << 30), 8), 5);
        assert_eq!(batch_size(100 * mib, 10 * mib, Some(300 << 20), 8), 1);
        assert_eq!(batch_size(100 * mib, 10 * mib, Some(10 << 20), 8), 1);
        assert_eq!(batch_size(mib, 0, None, 8), 8);
    }

    /// Items read several at a time are drawn in datetime order, as one at a time: a later item
    /// over an earlier one, except where it has nodata.
    #[test]
    fn mosaic_items_read_at_once_are_drawn_in_datetime_order() {
        let dir = tempfile::tempdir().unwrap();
        // Four 8 x 4 UInt16 tiles 20 m apart, each `base + column` with nodata (0) in column `hole`.
        let mut items = Vec::new();
        for (k, (base, hole)) in [(100, 7), (200, 2), (300, 5), (400, 1)].into_iter().enumerate() {
            let x0 = 500000.0 + 20.0 * k as f64;
            let cfg = crate::raster::RasterConfig {
                cols: 8,
                rows: 4,
                bands: 1,
                x_min: x0,
                y_min: 4399960.0,
                cell_size: 10.0,
                nodata: 0.0,
                data_type: DataType::U16,
                crs: crate::raster::CrsInfo::from_epsg(32613),
                ..Default::default()
            };
            let values = (0..32).map(|i| if i % 8 == hole { 0.0 } else { (base + i % 8) as f64 }).collect();
            let raster = crate::raster::Raster::from_data_native(cfg, RasterData::from_f64_vec(DataType::U16, values)).unwrap();
            let path = dir.path().join(format!("{k}.tif")).to_string_lossy().into_owned();
            crate::write_raster_dataset(&RasterDataset::new(raster, true), &path, &Default::default()).unwrap();
            let item = json!({
                "type": "Feature", "stac_version": "1.0.0", "id": k.to_string(), "stac_extensions": ["proj"],
                // Newest first, as STAC APIs sort them.
                "properties": {"datetime": format!("2023-07-0{}T00:00:00Z", 9 - k), "proj:epsg": 32613,
                               "proj:shape": [4, 8], "proj:transform": [10.0, 0.0, x0, 0.0, -10.0, 4400000.0]},
                "assets": {"data": {"href": path}},
            });
            items.push((item, dir.path().join("items.json").to_string_lossy().into_owned()));
        }
        let groups = group_assets(&items, &Filters::default());
        let (_, mut assets) = groups.into_iter().next().unwrap();
        let (_, group) = assets.pop_first().unwrap();
        let (_, mut sorted) = group.by_crs.into_iter().next().unwrap();
        sorted.sort_by(|a, b| a.datetime.cmp(&b.datetime));
        let read_kept_open = |at_once: usize, max_open: usize| {
            // The first item open, as `open_mosaic` leaves it: its tiles size the batches.
            let items = sorted.iter().enumerate().map(|(k, i)| (i.clone(), (k == 0).then(|| i.open(None).unwrap()))).collect();
            let gt = [500000.0, 10.0, 0.0, 4400000.0, 0.0, -10.0];
            let open = Default::default();
            let mut m = Mosaic {
                items,
                at_once,
                open,
                max_open,
                geo_transform: gt,
                data_type: DataType::U16,
                nodata: Some(0.0),
                eager_budget: None,
                held: Default::default(),
            };
            let v = m.read(0, Window::new(0, 0, 14, 4), &[1]).unwrap().to_f64_vec();
            // Twice: the second read reopens what the first closed.
            assert_eq!(m.read(0, Window::new(0, 0, 14, 4), &[1]).unwrap().to_f64_vec(), v);
            let open = m.items.iter().filter(|(_, r)| r.is_some()).count();
            assert_eq!(open, max_open.max(at_once).min(4), "{at_once} at once, {max_open} kept open");
            v
        };
        let read = |at_once: usize| read_kept_open(at_once, 100);
        // The bound from the process's limit: a quarter of the soft one, 64 when unknown.
        let limits = "Max open files            1024                 524288               files\n";
        assert_eq!(open_items_within(limits), 256);
        assert_eq!(open_items_within("Max open files            40   40   files\n"), 16);
        assert_eq!(open_items_within("Max open files            unlimited   unlimited   files\n"), usize::MAX);
        assert_eq!(open_items_within(""), 64);
        let one = read(1);
        // The newest item (0) on top, but for its nodata column 7, where item 1 shows through; the
        // oldest (3) only where no other item reaches.
        let row: Vec<f64> = one[14..28].to_vec();
        assert_eq!(row, [100.0, 101.0, 102.0, 103.0, 104.0, 105.0, 106.0, 205.0, 206.0, 207.0, 306.0, 307.0, 406.0, 407.0]);
        assert_eq!(read(3), one);
        assert_eq!(read(8), one);
        // Fewer files kept open than items: the least recently read close, and the mosaic is the same.
        assert_eq!(read_kept_open(1, 2), one);
        assert_eq!(read_kept_open(3, 2), one);
    }

    /// A 4 x 4 8-bit grayscale Adam7-interlaced PNG of `value`, which terrio reads eagerly.
    fn interlaced_png(value: u8) -> Vec<u8> {
        use std::io::Write;
        fn chunk(kind: &[u8; 4], data: &[u8], out: &mut Vec<u8>) {
            out.extend((data.len() as u32).to_be_bytes());
            out.extend(kind);
            out.extend(data);
            let mut crc = 0xffff_ffffu32;
            for &b in kind.iter().chain(data) {
                crc ^= u32::from(b);
                for _ in 0..8 {
                    crc = if crc & 1 != 0 { (crc >> 1) ^ 0xedb8_8320 } else { crc >> 1 };
                }
            }
            out.extend((!crc).to_be_bytes());
        }
        // The scanlines of Adam7's passes 1, 4, 5, 6 (two) and 7 (two) of a 4 x 4 image, each
        // after its filter byte (none).
        let mut raw = Vec::new();
        for width in [1, 1, 2, 2, 2, 4, 4] {
            raw.push(0);
            raw.extend(std::iter::repeat_n(value, width));
        }
        let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        z.write_all(&raw).unwrap();
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        chunk(b"IHDR", &[0, 0, 0, 4, 0, 0, 0, 4, 8, 0, 0, 0, 1], &mut png);
        chunk(b"IDAT", &z.finish().unwrap(), &mut png);
        chunk(b"IEND", &[], &mut png);
        png
    }

    /// The eager items a mosaic keeps open together stay within its eager budget: under a budget
    /// that fits one item, each item read closes the one held before, read one at a time or
    /// several at once, and the mosaic is the one read without a budget.
    #[test]
    fn eager_budget_bounds_the_eager_items_a_mosaic_holds_together() {
        let dir = tempfile::tempdir().unwrap();
        let mut features = Vec::new();
        for k in 0..4u8 {
            let path = dir.path().join(format!("{k}.png"));
            std::fs::write(&path, interlaced_png(10 * (k + 1))).unwrap();
            let x0 = 500000.0 + 40.0 * f64::from(k);
            features.push(json!({
                "type": "Feature", "stac_version": "1.0.0", "id": k.to_string(), "stac_extensions": ["proj"],
                "properties": {"datetime": format!("2023-07-0{}T00:00:00Z", k + 1), "proj:epsg": 32613,
                               "proj:shape": [4, 4], "proj:transform": [10.0, 0.0, x0, 0.0, -10.0, 4400000.0]},
                "assets": {"data": {"href": path.to_string_lossy()}},
            }));
        }
        let doc = dir.path().join("items.json");
        std::fs::write(&doc, json!({"type": "FeatureCollection", "features": features}).to_string()).unwrap();
        let name = format!("STACIT:\"{}\":asset=data", doc.display());
        let first = LazyRaster::open(&dir.path().join("0.png").to_string_lossy()).unwrap();
        assert!(!first.is_lazy(), "an interlaced PNG is read eagerly");
        let one = u64::try_from(crate::declared::lazy_declared_bytes(&first)).unwrap();
        let expected: Vec<f64> = (0..4).flat_map(|_| (1..=4).flat_map(|k| [10.0 * f64::from(k); 4])).collect();
        let open = |budget: &crate::declared::EagerBudget| open_lazy_with_eager_budget(&name, Some(budget)).unwrap().unwrap();
        // Room for all: each stays open, holding its bytes until the mosaic closes.
        let roomy = crate::declared::EagerBudget::new(8 * one, "TEST_BUDGET");
        let mut r = open(&roomy);
        assert_eq!(r.read().unwrap().raster.data.to_f64_vec(), expected);
        assert_eq!(roomy.available(), 4 * one);
        drop(r);
        assert_eq!(roomy.available(), 8 * one);
        // Room for one and a half: each item closes the one held before it, twice over.
        let tight = crate::declared::EagerBudget::new(one + one / 2, "TEST_BUDGET");
        let mut r = open(&tight);
        assert_eq!(tight.available(), one / 2, "the first item is held from the open");
        for _ in 0..2 {
            assert_eq!(r.read().unwrap().raster.data.to_f64_vec(), expected);
            assert_eq!(tight.available(), one / 2);
        }
        assert_eq!(tight.peak(), one);
        drop(r);
        assert_eq!(tight.available(), one + one / 2);
        // Several read at once (as remote items are): each batch is cut where its eager items do
        // not fit together, at two items under room for two and a half.
        let groups = group_assets(
            &features.iter().map(|f| (f.clone(), doc.to_string_lossy().into_owned())).collect::<Vec<_>>(),
            &Filters::default(),
        );
        let (_, mut assets) = groups.into_iter().next().unwrap();
        let (_, group) = assets.pop_first().unwrap();
        let (_, sorted) = group.by_crs.into_iter().next().unwrap();
        let pair = crate::declared::EagerBudget::new(2 * one + one / 2, "TEST_BUDGET");
        let mut m = Mosaic {
            items: sorted.into_iter().map(|i| (i, None)).collect(),
            at_once: 3,
            open: Default::default(),
            max_open: 100,
            geo_transform: [500000.0, 10.0, 0.0, 4400000.0, 0.0, -10.0],
            data_type: DataType::U8,
            nodata: None,
            eager_budget: Some(pair.clone()),
            held: Default::default(),
        };
        let read_items = |m: &mut Mosaic| {
            let jobs: Vec<(usize, ())> = (0..4).map(|i| (i, ())).collect();
            let mut values = Vec::new();
            m.read_items(
                &jobs,
                3,
                |_, _, r| r.read(),
                |_, _, ds| {
                    values.push(ds.raster.data.to_f64_vec()[0]);
                    Ok(())
                },
            )
            .unwrap();
            values
        };
        assert_eq!(read_items(&mut m), [10.0, 20.0, 30.0, 40.0]);
        assert_eq!(pair.peak(), 2 * one);
        assert_eq!(pair.available(), one / 2, "the last batch's two items stay open");
        assert_eq!(m.held.len(), 2);
        drop(m);
        assert_eq!(pair.available(), 2 * one + one / 2);
    }

    /// Assets without the proj metadata that places them are left out with one warning that
    /// counts them; GDAL leaves them out silently.
    #[test]
    fn unplaced_assets_are_counted_in_a_warning() {
        let item = |id: &str, props: Value| {
            let mut props = props;
            props["datetime"] = json!("2023-07-01T00:00:00Z");
            let item = json!({"type": "Feature", "id": id, "stac_extensions": ["proj"], "properties": props,
                              "assets": {"data": {"href": format!("{id}.tif")}}});
            (item, "/data/items.json".to_string())
        };
        let placed = json!({"proj:epsg": 32613, "proj:shape": [4, 8], "proj:transform": [10.0, 0.0, 0.0, 0.0, -10.0, 40.0]});
        let mut items = vec![
            item("placed", placed.clone()),
            item("no-crs", json!({"proj:shape": [4, 8], "proj:transform": [10.0, 0.0, 0.0, 0.0, -10.0, 40.0]})),
            item("no-transform", json!({"proj:epsg": 32613, "proj:shape": [4, 8]})),
            item("empty", json!({"proj:epsg": 32613, "proj:shape": [0, 8], "proj:transform": [10.0, 0.0, 0.0, 0.0, -10.0, 40.0]})),
            // Present but rejected: a south-up transform.
            item("south-up", json!({"proj:epsg": 32613, "proj:shape": [4, 8], "proj:transform": [10.0, 0.0, 0.0, 0.0, 10.0, 0.0]})),
            item("rotated", json!({"proj:epsg": 32613, "proj:shape": [4, 8], "proj:transform": [10.0, 1.0, 0.0, 0.0, -10.0, 40.0]})),
            // Left out by the crs= filter, not for its metadata.
            item("other-crs", json!({"proj:epsg": 4326, "proj:shape": [4, 8]})),
        ];
        for (id, props) in [("no-extension", json!({})), ("other-crs-no-extension", json!({"proj:epsg": 4326}))] {
            let mut entry = item(id, props);
            entry.0.as_object_mut().unwrap().remove("stac_extensions");
            items.push(entry);
        }
        let _ = crate::warnings::take();
        let groups = group_assets(&items, &Filters { crs: Some("EPSG:32613".into()), ..Filters::default() });
        assert_eq!(groups[""]["data"].by_crs["EPSG:32613"].len(), 1);
        let warnings = crate::warnings::take();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].starts_with("STAC: 6 assets without usable proj metadata"), "{}", warnings[0]);
        assert!(warnings[0].contains("'data' of item 'no-crs'"), "{}", warnings[0]);
        // All placed: no warning.
        group_assets(&items[..1], &Filters::default());
        assert!(crate::warnings::take().is_empty());
        for filters in [
            Filters { collection: Some("other".into()), ..Filters::default() },
            Filters { asset: Some("other".into()), ..Filters::default() },
        ] {
            assert!(group_assets(&items, &filters).is_empty());
            assert!(crate::warnings::take().is_empty());
        }
    }

    /// A band's metadata from the asset's bands, as GDAL's STACIT gives it, and its raster:bands.
    #[test]
    fn mosaic_bands_read_bands_and_raster_bands() {
        let bands = json!([{"name": "B04", "common_name": "red", "center_wavelength": 0.665}, {"name": "B08", "eo:common_name": "nir08"}]);
        let raster = json!([
            {"scale": 0.0001, "offset": -0.1, "unit": "m", "nodata": 0, "statistics": {"mean": 10}, "missing": null},
            {"data_type": "uint16", "nodata": null, "unit": null, "statistics": null}
        ]);
        let b = mosaic_band(&bands, &raster, 0, 2, "Undefined");
        assert_eq!(b.description.as_deref(), Some("B04"));
        assert_eq!(b.color_interp.as_deref(), Some("Red"));
        assert_eq!(b.unit.as_deref(), Some("m"));
        assert_eq!((b.scale, b.offset), (None, None));
        let items: Vec<(&str, &str)> = b.items.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        assert_eq!(
            items,
            [
                ("raster:scale", "0.0001"),
                ("raster:offset", "-0.1"),
                ("unit", "m"),
                ("nodata", "0"),
                ("statistics", r#"{"mean":10}"#),
                ("center_wavelength", "0.665")
            ]
        );
        let b = mosaic_band(&bands, &raster, 1, 2, "Gray");
        assert_eq!((b.description.as_deref(), b.color_interp.as_deref()), (Some("B08"), Some("NIR")));
        // A null member is not an item.
        assert!(b.unit.is_none());
        assert_eq!(b.items, [("data_type".into(), "uint16".into())]);
        // Bands that do not number the item's: only the item's colour interpretation.
        let b = mosaic_band(&bands, &raster, 0, 3, "Gray");
        assert_eq!(b, crate::BandMetadata { color_interp: Some("Gray".into()), ..Default::default() });
    }

    /// Cached native clients retain credentials; changing current configuration cannot revoke
    /// the consent check on their future windows (reference GDAL 3.13.3 credential lifetime).
    #[cfg(remote)]
    #[test]
    fn cached_asset_clients_keep_the_original_consent_requirement() {
        let (store, seen) = crate::http::test_server(include_bytes!("../tests/data/resampled_reads/rgb_mask.tif").to_vec());
        crate::config::with_options(
            &[
                ("AWS_ACCESS_KEY_ID", "test-key"),
                ("AWS_SECRET_ACCESS_KEY", "test-secret"),
                ("AWS_REGION", "us-east-1"),
                ("AWS_NO_SIGN_REQUEST", "NO"),
                ("AWS_S3_ENDPOINT", &store),
                ("AWS_VIRTUAL_HOSTING", "FALSE"),
                ("TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS", "YES"),
            ],
            || {
                let (document, href) = ("https://catalog.example/item.json", "s3://private/data.tif");
                let mut raster = with_asset_read(document, href, || LazyRaster::open(href)).unwrap();
                let window = Window::new(0, 0, 1, 1);
                raster.read_window(window, &Default::default()).unwrap();
                let mut shared = raster.shared();
                let before = seen.lock().unwrap().len();
                crate::config::with_options(&[("AWS_NO_SIGN_REQUEST", "YES"), ("TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS", "NO")], || {
                    assert!(check_asset_access(document, href).is_ok(), "current configuration permits an unsigned open");
                    for reader in [&mut raster, &mut shared] {
                        let error = reader.read_window(window, &Default::default()).unwrap_err();
                        assert!(matches!(error, Error::InvalidArgument(ref text) if text.contains("cached credentialed asset")), "{error}");
                        assert!(reader.read_mask(window, None).is_err());
                        assert!(reader.read_resampled(&crate::ResampledReadOptions { size: (1, 1), ..Default::default() }).is_err());
                        assert!(reader.overview_resampling().is_none());
                        assert!(
                            reader
                                .read_resampled_by_band(&crate::ResampledReadOptions { size: (1, 1), bands: vec![1], ..Default::default() })
                                .is_err()
                        );
                        let output = tempfile::tempdir().unwrap();
                        let path = output.path().join("revoked.tif");
                        assert!(reader.write(path.to_str().unwrap(), &Default::default()).is_err());
                        assert!(!path.exists(), "consent is checked before creating output");
                    }
                    let mut worker_reader = shared.shared();
                    let error = std::thread::spawn(move || {
                        crate::config::with_options(&[("TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS", "NO")], || {
                            worker_reader.read_window(window, &Default::default())
                        })
                    })
                    .join()
                    .unwrap()
                    .unwrap_err();
                    assert!(matches!(error, Error::InvalidArgument(_)), "deferred worker reads retain policy: {error}");
                    assert_eq!(seen.lock().unwrap().len(), before, "no retained signed client may issue another request");
                });
            },
        );
    }

    #[cfg(remote)]
    #[test]
    fn redirected_item_uses_response_origin_for_asset_consent() {
        let (base, seen) = crate::http::test_routes_with(|base| {
            let doc = serde_json::to_vec(&json!({
                "type":"Feature", "stac_version":"1.0.0", "properties":{}, "geometry":null,
                "assets":{"data":{"href":format!("{base}/private.tif")}}
            }))
            .unwrap();
            let (other, _) = crate::http::test_routes(vec![("/item.json".into(), 200, Vec::new(), doc)]);
            vec![
                ("/item.json".into(), 302, vec![("Location".into(), format!("{other}/item.json"))], Vec::new()),
                (
                    "/catalog.json".into(),
                    200,
                    Vec::new(),
                    serde_json::to_vec(&json!({
                        "type":"Catalog", "stac_version":"1.0.0", "links":[{"rel":"item","href":"item.json"}]
                    }))
                    .unwrap(),
                ),
            ]
        });
        crate::http::set_path_specific_option(&format!("{base}/private.tif"), "GDAL_HTTP_HEADERS", Some("X-Key: synthetic-secret"));
        crate::config::with_options(&[("TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS", "NO"), ("TERRIO_STAC_FOLLOW_CROSS_ORIGIN", "YES")], || {
            let error = asset_target(&format!("{base}/item.json"), "data").unwrap_err();
            assert!(matches!(error, Error::InvalidArgument(_)), "{error}");
            let error = crate::open_vector(&format!("{base}/catalog.json"), &Default::default()).unwrap_err();
            assert!(matches!(error, Error::InvalidArgument(_)), "{error}");
            assert!(seen.lock().unwrap().iter().all(|(request, _)| !request.contains("/private.tif")));
        });
        crate::http::clear_path_specific_options(Some(&format!("{base}/private.tif")));
    }

    #[cfg(remote)]
    #[test]
    fn subdataset_sources_check_the_backing_locations_and_credentials() {
        let document = "https://catalog.example/root.vrt";
        crate::config::with_options(&[("GDAL_HTTP_HEADERS", ""), ("TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS", "NO")], || {
            for prefix in ["NETCDF", "HDF5", "HDF4_SDS:UNKNOWN", "ZARR", "GPKG"] {
                let remote = format!("{prefix}:\"https://public.example/source.nc\":Band1");
                let local = format!("{prefix}:\"/private/source.nc\":Band1");
                assert!(check_asset_access(document, &remote).is_ok(), "public subdatasets must remain readable");
                assert!(check_asset_access(document, &local).is_err(), "local subdatasets must remain forbidden");
                let policy = AssetReadPolicy::for_tests(document, false);
                let _scope = policy.enter().unwrap();
                assert!(AssetReadPolicy::nested(&remote).unwrap().is_some());
                crate::config::with_options(&[("GDAL_HTTP_HEADERS", "X-Key: synthetic")], || {
                    let error = check_asset_access(document, &remote).unwrap_err().to_string();
                    assert!(error.contains("TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS"), "{error}");
                });
            }
        });
    }

    #[cfg(remote)]
    #[test]
    fn nested_remote_selectors_authorize_the_document_and_its_assets() {
        crate::config::with_options(&[("TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS", "NO")], || {
            with_asset_read("https://catalog.example/item.json", "https://public.example/data.vrt", || {
                for selector in [r#"STAC:"https://public.example/child.json":data"#, r#"STACTA:"https://public.example/child.json":data"#] {
                    assert!(AssetReadPolicy::nested(selector)?.is_some());
                }
                assert!(AssetReadPolicy::nested(r#"STAC:"/tmp/private.json":data"#).is_err());
                Ok(())
            })
            .unwrap();
        });
    }

    #[cfg(all(remote, feature = "gdal"))]
    #[test]
    fn provider_names_inside_http_paths_do_not_select_cloud_credentials() {
        crate::config::with_options(
            &[("AZURE_STORAGE_SAS_TOKEN", "synthetic-sas"), ("GS_OAUTH2_REFRESH_TOKEN", "synthetic-token")],
            || {
                for href in ["https://public.example/gs://image.tif", "https://public.example/image.tif?next=az://bucket/key"] {
                    assert!(!asset_uses_credentials_with_origin("https://catalog.example/item.json", href, true));
                }
            },
        );
    }

    #[cfg(remote)]
    #[test]
    fn redirected_subdataset_names_keep_the_requested_location() {
        let doc = serde_json::to_vec(&json!({
            "type":"Feature", "stac_version":"1.0.0", "id":"x", "properties":{}, "geometry":null,
            "assets":{"data":{"href":"https://public.example/data.tif"}}
        }))
        .unwrap();
        let (other, _) = crate::http::test_routes(vec![("/item.json".into(), 200, Vec::new(), doc)]);
        let (base, _) = crate::http::test_routes(vec![(
            "/alias.json".into(),
            302,
            vec![("Location".into(), format!("{other}/item.json?sig=server-issued-secret"))],
            Vec::new(),
        )]);
        let requested = format!("{base}/alias.json");
        let Info::Vector(info) = crate::info::info_path(&requested, &Default::default()).unwrap() else {
            panic!("expected vector metadata")
        };
        assert_eq!(info.subdatasets.len(), 1);
        assert_eq!(info.subdatasets[0].name, format!("STAC:\"{requested}\":data"));
        assert!(!serde_json::to_string(&info).unwrap().contains("server-issued-secret"));
    }

    #[cfg(remote)]
    #[test]
    fn empty_azure_sas_does_not_require_asset_consent() {
        crate::config::with_options(
            &[
                ("AZURE_STORAGE_SAS_TOKEN", ""),
                ("AZURE_STORAGE_BEARER_TOKEN", ""),
                ("AZURE_STORAGE_ACCOUNT", "synthetic"),
                ("AZURE_NO_SIGN_REQUEST", "YES"),
                ("GDAL_HTTP_HEADERS", ""),
                ("GDAL_HTTP_HEADER_FILE", ""),
                ("TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS", "NO"),
            ],
            || check_asset_access("https://catalog.example/item.json", "az://public/data.tif").unwrap(),
        );
    }

    #[cfg(remote)]
    #[test]
    fn layer_listing_reads_pointer_metadata_without_raster_assets_or_catalog_children() {
        let (asset, seen) = crate::http::test_server(include_bytes!("../tests/data/resampled_reads/rgb_mask.tif").to_vec());
        let item = json!({"type":"Feature", "stac_version":"1.0.0", "id":"x", "collection":"c", "geometry":null,
            "properties":{"datetime":"2026-01-01T00:00:00Z", "proj:epsg":32615,"proj:bbox":[0,0,64,48],"proj:shape":[48,64]},
            "assets":{"data":{"href":format!("{asset}/data.tif")}}});
        let tiled = json!({"type":"Feature", "stac_version":"1.0.0", "stac_extensions":["tiled-assets"],
            "properties":{"tiles:tile_matrix_sets":{"Quad":{}}},
            "asset_templates":{"data":{"href":format!("{asset}/{{TileMatrix}}/{{TileRow}}/{{TileCol}}.tif")}}});
        let catalog = json!({"type":"Catalog","stac_version":"1.0.0","id":"catalog","links":[{"rel":"item","href":"item.json"}]});
        let (base, documents) = crate::http::test_routes(vec![
            ("/item.json".into(), 200, Vec::new(), serde_json::to_vec(&item).unwrap()),
            ("/tiled.json".into(), 200, Vec::new(), serde_json::to_vec(&tiled).unwrap()),
            ("/catalog.json".into(), 200, Vec::new(), serde_json::to_vec(&catalog).unwrap()),
        ]);
        for path in
            [format!("STACIT:\"{base}/item.json\":asset=data"), format!("STACTA:\"{base}/tiled.json\""), format!("{base}/tiled.json")]
        {
            assert!(crate::list_layers(&path).is_err());
        }
        assert!(seen.lock().unwrap().is_empty(), "listing raster pointers must never open their assets");
        let before = documents.lock().unwrap().iter().filter(|(request, _)| request.contains("/item.json")).count();
        assert_eq!(crate::list_layers(&format!("{base}/catalog.json")).unwrap(), ["catalog"]);
        assert_eq!(
            documents.lock().unwrap().iter().filter(|(request, _)| request.contains("/item.json")).count(),
            before,
            "layer names do not need catalog children"
        );
    }

    #[cfg(remote)]
    #[test]
    fn object_fetchers_use_read_time_consent_after_a_cross_origin_response() {
        for (creator, reader, allowed) in [("NO", "YES", true), ("YES", "NO", false)] {
            let (base, seen) = crate::http::test_server(vec![7; 16]);
            let href = format!("{base}/chunk");
            let (policy, fetcher) = crate::config::with_options(
                &[("GDAL_HTTP_HEADERS", "X-Key: synthetic-key"), ("TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS", creator)],
                || {
                    let policy = AssetReadPolicy::for_asset(&format!("{base}/item.json"), &href).unwrap().unwrap();
                    let _scope = policy.enter().unwrap();
                    (policy.clone(), crate::http::ObjectFetcher::new())
                },
            );
            crate::config::with_options(&[("TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS", reader)], || {
                let _scope = policy.enter().unwrap();
                policy.observe_response(&href, "https://other.example/chunk");
                let result = fetcher.get(&crate::http::Remote::Url(href.clone()), crate::http::ByteRange::Whole);
                if allowed {
                    assert_eq!(result.unwrap().unwrap(), vec![7; 16]);
                    assert!(!seen.lock().unwrap().is_empty());
                } else {
                    assert!(matches!(result, Err(Error::InvalidArgument(_))));
                    assert!(seen.lock().unwrap().is_empty());
                }
            });
        }
    }

    /// The threads a remote Zarr read waits on (`par::map_waiting`) carry the read's asset policy:
    /// consent granted at read time lets their requests go, and revoked, refuses them before any
    /// is sent, as on the calling thread.
    #[cfg(remote)]
    #[test]
    fn waiting_threads_use_read_time_consent() {
        for (creator, reader, allowed) in [("NO", "YES", true), ("YES", "NO", false)] {
            let (base, seen) = crate::http::test_server(vec![7; 16]);
            let href = format!("{base}/chunk");
            let (policy, fetcher) = crate::config::with_options(
                &[("GDAL_HTTP_HEADERS", "X-Key: synthetic-key"), ("TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS", creator)],
                || {
                    let policy = AssetReadPolicy::for_asset(&format!("{base}/item.json"), &href).unwrap().unwrap();
                    let _scope = policy.enter().unwrap();
                    (policy.clone(), crate::http::ObjectFetcher::new())
                },
            );
            crate::config::with_options(&[("TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS", reader)], || {
                let _scope = policy.enter().unwrap();
                policy.observe_response(&href, "https://other.example/chunk");
                let result = crate::par::map_waiting(4, 4, |_| {
                    fetcher.get(&crate::http::Remote::Url(href.clone()), crate::http::ByteRange::Whole).map(Option::unwrap)
                });
                if allowed {
                    assert_eq!(result.unwrap(), vec![vec![7; 16]; 4]);
                    assert!(!seen.lock().unwrap().is_empty());
                } else {
                    assert!(matches!(result, Err(Error::InvalidArgument(_))), "{:?}", result.err());
                    assert!(seen.lock().unwrap().is_empty());
                }
            });
        }
    }

    #[cfg(remote)]
    #[test]
    fn actual_client_headers_are_checked_after_the_preflight_snapshot() {
        use std::io::Read;
        let (base, seen) = crate::http::test_server(vec![7; 1024]);
        let href = format!("{base}/private.bin");
        crate::config::with_options(&[("TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS", "NO")], || {
            let policy = AssetReadPolicy::for_asset("https://catalog.example/item.json", &href).unwrap().unwrap();
            let _scope = policy.enter().unwrap();
            crate::http::set_path_specific_option(&href, "GDAL_HTTP_HEADERS", Some("X-Key: synthetic-secret"));
            let error = crate::http::RangeReader::open(&crate::http::Remote::Url(href.clone())).unwrap_err();
            assert!(matches!(error, Error::InvalidArgument(_)), "{error}");
            assert!(seen.lock().unwrap().is_empty());
            let mut reader = crate::config::with_options(&[("TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS", "YES")], || {
                crate::http::RangeReader::open(&crate::http::Remote::Url(href.clone())).unwrap()
            });
            crate::http::clear_path_specific_options(Some(&href));
            let before = seen.lock().unwrap().len();
            assert!(reader.read_exact(&mut [0; 1]).is_err(), "actual client auth remains tracked after removal");
            assert_eq!(seen.lock().unwrap().len(), before);
        });
        crate::http::clear_path_specific_options(Some(&href));
    }

    #[cfg(remote)]
    #[test]
    fn redirected_virtual_assets_keep_crossing_state_for_cached_downloads() {
        let (base, requests) = crate::http::test_routes_with(|base| {
            let vrt = format!(
                r#"<VRTDataset rasterXSize="1" rasterYSize="1"><VRTRasterBand dataType="Byte" band="1"><SimpleSource><SourceFilename relativeToVRT="0">{base}/private.tif</SourceFilename><SourceBand>1</SourceBand><SrcRect xOff="0" yOff="0" xSize="1" ySize="1"/><DstRect xOff="0" yOff="0" xSize="1" ySize="1"/></SimpleSource></VRTRasterBand></VRTDataset>"#
            );
            let (other, _) = crate::http::test_routes(vec![("/public.vrt".into(), 200, Vec::new(), vrt.into_bytes())]);
            vec![("/moved.vrt".into(), 302, vec![("Location".into(), format!("{other}/public.vrt"))], Vec::new())]
        });
        let private = format!("{base}/private.tif");
        crate::http::set_path_specific_option(&private, "GDAL_HTTP_HEADERS", Some("X-Key: synthetic-secret"));
        crate::config::with_options(&[("TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS", "NO")], || {
            for _ in 0..2 {
                let mut reader = with_asset_read(&format!("{base}/item.json"), &format!("{base}/moved.vrt"), || {
                    LazyRaster::open(&format!("{base}/moved.vrt"))
                })
                .unwrap();
                assert!(AssetReadPolicy::current().is_none());
                assert!(reader.read().is_err());
            }
        });
        assert!(requests.lock().unwrap().iter().all(|(request, _)| !request.contains("/private.tif")));
        crate::http::clear_path_specific_options(Some(&private));
    }

    #[cfg(remote)]
    #[test]
    fn virtual_export_planning_cannot_cache_a_local_source() {
        let dir = tempfile::tempdir().unwrap();
        let private = dir.path().join("private.tif");
        std::fs::write(&private, include_bytes!("../tests/data/resampled_reads/rgb_mask.tif")).unwrap();
        let vrt = format!(
            r#"<VRTDataset rasterXSize="1" rasterYSize="1"><VRTRasterBand dataType="Byte" band="1"><SimpleSource><SourceFilename relativeToVRT="0">{}</SourceFilename><SourceBand>1</SourceBand><SrcRect xOff="0" yOff="0" xSize="1" ySize="1"/><DstRect xOff="0" yOff="0" xSize="1" ySize="1"/></SimpleSource></VRTRasterBand></VRTDataset>"#,
            private.display()
        );
        let (base, _) = crate::http::test_server(vrt.into_bytes());
        let href = format!("{base}/public.vrt");
        let mut reader = with_asset_read("https://catalog.example/item.json", &href, || LazyRaster::open(&href)).unwrap();
        let output = dir.path().join("output.tif");
        assert!(reader.write(output.to_str().unwrap(), &Default::default()).is_err());
        assert!(reader.read().is_err(), "planning must not retain a trusted local handle");
    }

    #[cfg(remote)]
    #[test]
    fn azure_relative_targets_keep_authentication_after_path_redirects() {
        let item = serde_json::to_vec(&json!({"type":"Feature", "stac_version":"1.0.0", "id":"x", "geometry":null,
            "properties":{}, "assets":{"data":{"href":"./data.tif"}}}))
        .unwrap();
        let (base, requests) = crate::http::test_routes(vec![
            ("/container/item.json".into(), 302, vec![("Location".into(), "/container/new/item.json".into())], Vec::new()),
            ("/container/new/item.json".into(), 200, Vec::new(), item),
            ("/container/new/data.tif".into(), 200, Vec::new(), include_bytes!("../tests/data/resampled_reads/rgb_mask.tif").to_vec()),
        ]);
        for (sas, bearer) in [("sig=synthetic-sas", ""), ("", "synthetic-bearer")] {
            crate::config::with_options(
                &[
                    ("AZURE_STORAGE_ACCOUNT", "synthetic"),
                    ("CPL_AZURE_ENDPOINT", &base),
                    ("AZURE_STORAGE_CONNECTION_STRING", ""),
                    ("AZURE_STORAGE_SAS_TOKEN", sas),
                    ("TERRIO_AZURE_ACCESS_TOKEN", bearer),
                    ("TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS", "YES"),
                ],
                || {
                    let (href, document) = asset_target("az://container/item.json", "data").unwrap();
                    assert_eq!(document, "az://container/new/item.json");
                    assert_eq!(href, "az://container/new/data.tif");
                    with_asset_read(&document, &href, || LazyRaster::open(&href))
                        .unwrap()
                        .read_window(Window::full(1, 1), &Default::default())
                        .unwrap();
                },
            );
        }
        let reached = requests.lock().unwrap();
        assert!(reached.iter().any(|(line, _)| line.contains("/container/new/data.tif?sig=synthetic-sas")));
        assert!(reached.iter().any(|(line, headers)| line.contains("/container/new/data.tif")
            && headers.iter().any(|(name, value)| name == "authorization" && value == "Bearer synthetic-bearer")));
    }

    #[cfg(remote)]
    #[test]
    fn sharing_after_an_overview_uses_owned_alpha_metadata_without_io() {
        let (base, seen) = crate::http::test_server(include_bytes!("../tests/data/resampled_reads/rgba.tif").to_vec());
        crate::config::with_options(
            &[
                ("AWS_ACCESS_KEY_ID", "synthetic-key"),
                ("AWS_SECRET_ACCESS_KEY", "synthetic-secret"),
                ("AWS_REGION", "us-east-1"),
                ("AWS_NO_SIGN_REQUEST", "NO"),
                ("AWS_S3_ENDPOINT", &base),
                ("AWS_VIRTUAL_HOSTING", "FALSE"),
                ("TERRIO_HTTP_BLOCK_SIZE", "64"),
                ("TERRIO_HTTP_CACHE_SIZE", "1024"),
                ("TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS", "YES"),
            ],
            || {
                let href = "s3://private/rgba.tif";
                let mut reader = with_asset_read("https://catalog.example/item.json", href, || LazyRaster::open(href)).unwrap();
                assert!(!reader.overviews().is_empty());
                reader.read_window(Window::full(1, 1), &WindowOptions { overview: Some(0), ..Default::default() }).unwrap();
                let before = seen.lock().unwrap().len();
                let mut alias = crate::config::with_options(&[("TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS", "NO")], || {
                    let mut alias = reader.shared();
                    assert_eq!(alias.alpha_band(), Some(4));
                    assert!(alias.read_window(Window::full(1, 1), &Default::default()).is_err());
                    assert!(
                        reader
                            .read_resampled_by_band(&crate::ResampledReadOptions { size: (1, 1), bands: vec![1], ..Default::default() })
                            .is_err()
                    );
                    alias
                });
                assert_eq!(seen.lock().unwrap().len(), before, "sharing and refused metadata reads issue no requests");
                // Restoring consent preserves overview metadata and explicit reads in both handles.
                assert!(!reader.overviews().is_empty());
                assert_eq!(alias.overviews(), reader.overviews());
                for handle in [&mut reader, &mut alias] {
                    handle.read_window(Window::full(1, 1), &WindowOptions { overview: Some(0), ..Default::default() }).unwrap();
                }
            },
        );
    }

    #[cfg(remote)]
    #[test]
    fn signed_azure_archive_hrefs_do_not_become_ambient_credentials() {
        use std::io::Read;
        let (base, _) = crate::http::test_server(vec![7]);
        let options = [
            ("AZURE_STORAGE_ACCOUNT", Some("synthetic".to_string())),
            ("CPL_AZURE_ENDPOINT", Some(base.clone())),
            ("AZURE_STORAGE_CONNECTION_STRING", None),
            ("AZURE_STORAGE_SAS_TOKEN", None),
            ("TERRIO_AZURE_ACCESS_TOKEN", None),
            ("AZURE_STORAGE_ACCESS_TOKEN", None),
            ("AZURE_NO_SIGN_REQUEST", Some("YES".to_string())),
            ("TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS", Some("NO".to_string())),
        ];
        crate::config::push_scope(options.into_iter().map(|(key, value)| (key.to_string(), value)).collect());
        struct Pop;
        impl Drop for Pop {
            fn drop(&mut self) {
                crate::config::pop_scope();
            }
        }
        let _scope = Pop;
        let archive = "az://container/archive.zip?sig=document-sas";
        let location = crate::vfs::Location::parse(archive);
        let remote = match &location {
            crate::vfs::Location::Zip { archive, .. } => archive.remote().unwrap(),
            other => other.remote().unwrap(),
        };
        let href = format!("/vsizip/{{{archive}}}/data.tif");
        with_asset_read("https://catalog.example/item.json", &href, || {
            let mut reader = crate::http::RangeReader::open(&remote)?;
            let mut byte = [0];
            reader.read_exact(&mut byte)?;
            assert_eq!(byte, [7]);
            Ok(())
        })
        .unwrap();
    }

    #[cfg(remote)]
    #[test]
    fn actual_s3_credentials_do_not_use_an_http_origin_exemption() {
        let (base, seen) = crate::http::test_server(vec![7]);
        crate::config::with_options(
            &[
                ("AWS_ACCESS_KEY_ID", "synthetic-key"),
                ("AWS_SECRET_ACCESS_KEY", "synthetic-secret"),
                ("AWS_REGION", "us-east-1"),
                ("AWS_NO_SIGN_REQUEST", "NO"),
                ("AWS_S3_ENDPOINT", &base),
                ("AWS_VIRTUAL_HOSTING", "FALSE"),
                ("TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS", "NO"),
            ],
            || {
                with_asset_read(&format!("{base}/item.json"), &format!("{base}/public.vrt"), || {
                    let remote = crate::vfs::Location::parse("s3://private/data.tif").remote().unwrap();
                    let error = crate::http::RangeReader::open(&remote).unwrap_err();
                    assert!(matches!(error, Error::InvalidArgument(_)), "{error}");
                    Ok(())
                })
                .unwrap();
            },
        );
        assert!(seen.lock().unwrap().is_empty());
    }

    #[cfg(remote)]
    #[test]
    fn azure_bearer_marker_is_a_cloud_alias_during_document_preflight() {
        let (base, seen) = crate::http::test_server(Vec::new());
        crate::config::with_options(
            &[
                ("CPL_AZURE_ENDPOINT", &base),
                ("AZURE_STORAGE_CONNECTION_STRING", ""),
                ("TERRIO_AZURE_ACCESS_TOKEN", "synthetic-bearer"),
                ("TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS", "NO"),
            ],
            || {
                let href = format!("{}{base}/private.tif", crate::http::azure_bearer_prefix());
                let doc = json!({"type":"Feature","stac_version":"1.0.0","assets":{"data":{"href":href}}});
                assert!(matches!(check_document_assets(&doc, &format!("{base}/item.json")), Err(Error::InvalidArgument(_))));
            },
        );
        assert!(seen.lock().unwrap().is_empty());
    }

    /// Ordinary GeoJSON property names do not identify a STAC pointer document.
    #[cfg(remote)]
    #[test]
    fn stac_named_properties_keep_ordinary_geojson_behavior() {
        let doc = serde_json::to_vec(&json!({"type":"FeatureCollection","features":[{
            "type":"Feature", "geometry":{"type":"Point","coordinates":[1,2]},
            "properties":{"stac_version":"ordinary attribute"},
            "assets":{"data":{"href":"s3://private/data.tif"}}
        }]}))
        .unwrap();
        let (server, _) = crate::http::test_server(doc);
        crate::config::with_options(
            &[("AWS_ACCESS_KEY_ID", "test-key"), ("AWS_SECRET_ACCESS_KEY", "test-secret"), ("TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS", "NO")],
            || {
                let dataset = crate::open(&format!("{server}/points.geojson")).unwrap();
                let Dataset::Vector(vector) = dataset else { panic!("ordinary GeoJSON must remain a vector") };
                assert_eq!(vector.layers[0].features.len(), 1);
                let error = crate::open_raster(&format!("{server}/points.geojson")).unwrap_err();
                assert!(matches!(error, Error::Unsupported(_)), "{error}");
                assert!(!error.to_string().contains("pointer fallback"), "{error}");
            },
        );
    }

    /// A TLS failure on a remote document keeps its own variant, like an HTTP failure, instead of
    /// being rewrapped as a native-reader refusal.
    #[test]
    fn remote_tls_failure_keeps_its_variant() {
        for (error, expected) in [
            (Error::Http("https://catalog.example/item.json: status 503".into()), "HTTP"),
            (Error::Tls("certificate expired".into()), "TLS"),
        ] {
            let result: Result<()> = keep_remote_refusal("https://catalog.example/item.json", Err(error));
            let kept = result.unwrap_err();
            let variant = match &kept {
                Error::Http(_) => "HTTP",
                Error::Tls(_) => "TLS",
                other => panic!("{other}"),
            };
            assert_eq!(variant, expected, "{kept}");
            assert!(!kept.to_string().contains("pointer fallback"), "{kept}");
        }
    }

    #[test]
    fn remote_refusal_redacts_signed_asset_diagnostics() {
        let error =
            Error::InvalidData("https://public.example/a redirected to https://user:secret@private.example/b?token=private-token".into());
        let result: Result<()> = keep_remote_refusal("https://catalog.example/item.json", Err(error));
        let message = result.unwrap_err().to_string();
        for secret in ["user:secret", "private-token"] {
            assert!(!message.contains(secret), "{message}");
        }
        assert!(message.contains("public.example"));
    }

    /// An asset-selected nested document cannot replace its selecting origin with a same-origin
    /// exemption of its own (reference GDAL 3.13.3 header behavior). Catalog traversal is separate.
    #[cfg(remote)]
    #[test]
    fn nested_asset_documents_keep_the_selecting_origin() {
        crate::config::with_options(&[("GDAL_HTTP_HEADERS", ""), ("TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS", "NO")], || {
            let result = with_asset_read("https://catalog.example/item.json", "https://other.example/nested.json", || {
                crate::config::with_options(&[("GDAL_HTTP_HEADERS", "Authorization: test-secret")], || {
                    with_asset_read("https://other.example/nested.json", "https://other.example/private.tif", || Ok(()))
                })
            });
            assert!(
                matches!(result, Err(Error::InvalidArgument(ref text)) if text.contains("TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS")),
                "{result:?}"
            );
            assert!(AssetReadPolicy::current().is_none());
        });
    }

    /// Remote VRT assets inherit the catalog's policy through deferred native source reads.
    #[cfg(remote)]
    #[test]
    fn remote_virtual_assets_cannot_hide_private_nested_sources() {
        let (store, seen) = crate::http::test_server(include_bytes!("../tests/data/resampled_reads/rgb_mask.tif").to_vec());
        let vrt = br#"<VRTDataset rasterXSize="1" rasterYSize="1"><VRTRasterBand dataType="Byte" band="1"><SimpleSource><SourceFilename relativeToVRT="0">s3://private/data.tif</SourceFilename><SourceBand>1</SourceBand><SrcRect xOff="0" yOff="0" xSize="1" ySize="1"/><DstRect xOff="0" yOff="0" xSize="1" ySize="1"/></SimpleSource></VRTRasterBand></VRTDataset>"#;
        let (server, _) = crate::http::test_server(vrt.to_vec());
        let href = format!("{server}/public.vrt");
        crate::config::with_options(
            &[
                ("AWS_ACCESS_KEY_ID", "test-key"),
                ("AWS_SECRET_ACCESS_KEY", "test-secret"),
                ("AWS_REGION", "us-east-1"),
                ("AWS_NO_SIGN_REQUEST", "NO"),
                ("AWS_S3_ENDPOINT", &store),
                ("AWS_VIRTUAL_HOSTING", "FALSE"),
                ("TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS", "NO"),
            ],
            || {
                let raster = with_asset_read("https://catalog.example/item.json", &href, || LazyRaster::open(&href)).unwrap();
                assert!(AssetReadPolicy::current().is_none());
                assert!(raster.overviews().is_empty());
                assert!(seen.lock().unwrap().is_empty(), "overview discovery must not contact the private store");
                let result =
                    with_asset_read("https://catalog.example/item.json", &href, || LazyRaster::open(&href)).and_then(|mut r| r.read());
                assert!(
                    matches!(result, Err(Error::InvalidArgument(ref text)) if text.contains("TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS")),
                    "{result:?}"
                );
                assert!(seen.lock().unwrap().is_empty(), "nested private store must never be contacted");
                assert!(AssetReadPolicy::current().is_none(), "failed reads restore the caller's scope");
            },
        );
    }

    /// GDAL 3.13.3 can use auth sources opaque to the native reader, so all GDAL asset reads
    /// need consent, including reads of bytes and cached results after that consent is revoked.
    #[cfg(all(remote, feature = "gdal"))]
    #[test]
    fn opaque_gdal_asset_reads_require_and_retain_consent() {
        let (server, seen) = crate::http::test_server(include_bytes!("../tests/data/resampled_reads/rgb_mask.tif").to_vec());
        let href = format!("{server}/public.tif");
        let document = format!("{server}/item.json");
        crate::config::with_options(&[("TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS", "NO")], || {
            let fallback: Result<()> = with_asset_read(&document, &href, || {
                crate::dataset::gdal_fallback(&href, Err(Error::Unsupported("native format".into())), |_| {
                    panic!("GDAL asset fallback must be refused before the backend runs")
                })
            });
            assert!(matches!(fallback, Err(Error::InvalidArgument(ref text)) if text.contains("GDAL asset reads require")), "{fallback:?}");
            let error = with_asset_read(&document, &href, || crate::gdal_backend::open_raster(&href)).unwrap_err();
            assert!(matches!(error, Error::InvalidArgument(ref text) if text.contains("GDAL asset reads require")), "{error}");
            assert!(seen.lock().unwrap().is_empty());
        });
        let mut raster = crate::config::with_options(&[("TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS", "YES")], || {
            with_asset_read(&document, &href, || {
                let dataset = {
                    let _nested = AssetReadPolicy::enter_nested(&href)?;
                    crate::gdal_backend::open_raster(&href)?
                };
                Ok(LazyRaster::from(dataset))
            })
            .unwrap()
        });
        crate::config::with_options(&[("TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS", "NO")], || {
            assert!(raster.read_window(Window::new(0, 0, 1, 1), &Default::default()).is_err());
        });
        assert!(AssetReadPolicy::current().is_none());
    }

    /// Configured AWS credentials must not turn a remote document into a signed-store read.
    #[cfg(remote)]
    #[test]
    fn credentialed_assets_need_consent_before_any_store_request() {
        let pixels = include_bytes!("../tests/data/resampled_reads/rgb_mask.tif").to_vec();
        let (store, seen) = crate::http::test_server(pixels.clone());
        let doc = serde_json::to_vec(&json!({
            "type": "Feature", "stac_version": "1.0.0", "id": "x", "collection": "c", "geometry": null, "links": [], "stac_extensions": ["proj"],
            "properties": {"datetime": "2026-01-01T00:00:00Z", "proj:epsg": 32615, "proj:bbox": [0,0,64,48], "proj:shape": [48,64]},
            "assets": {
                "data": {"href": "s3://private/data.tif"},
                "vsi": {"href": "/vsis3/private/data.tif"},
                "zip": {"href": "/vsizip/{s3://private/data.zip}/data.tif"}
            }
        })).unwrap();
        let (catalog, _) = crate::http::test_server(doc.clone());
        let item = format!("{catalog}/item.json?token=document-secret");
        crate::config::with_options(
            &[
                ("AWS_ACCESS_KEY_ID", "test-key"),
                ("AWS_SECRET_ACCESS_KEY", "test-secret"),
                ("AWS_REGION", "us-east-1"),
                ("AWS_NO_SIGN_REQUEST", "NO"),
                ("AWS_S3_ENDPOINT", &store),
                ("AWS_VIRTUAL_HOSTING", "FALSE"),
                ("TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS", "NO"),
            ],
            || {
                for href in ["s3://private/data.tif", "/vsis3/private/data.tif", "/vsizip/{s3://private/data.zip}/data.tif"] {
                    assert!(check_asset_access(&item, href).is_err(), "each alias must independently refuse credentials: {href}");
                }
                let mut escaped: Value = serde_json::from_slice(&doc).unwrap();
                escaped["assets"]["public"] = json!({"href": format!("{catalog}/public.tif")});
                let escaped = serde_json::to_string(&escaped).unwrap().replace("stac_version", "\\u0073tac_version");
                assert!(!has_stac_marker(escaped.as_bytes()));
                assert!(may_hold_stac(escaped.as_bytes()));
                assert!(matches!(parse_document(escaped.as_bytes(), &item), Err(Error::InvalidArgument(_))));
                for asset in ["data", "vsi", "zip"] {
                    let name = format!("STAC:\"{item}\":{asset}");
                    let results = [
                        crate::open(&name).map(|_| ()),
                        crate::open_raster(&name).map(|_| ()),
                        LazyRaster::open(&name).map(|_| ()),
                        crate::info::info_path(&name, &InfoOptions::default()).map(|_| ()),
                    ];
                    for result in results {
                        let error = result.unwrap_err();
                        assert!(matches!(error, Error::InvalidArgument(_)), "{error}");
                        let message = error.to_string();
                        assert!(message.contains("TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS=YES"), "{message}");
                        assert!(!message.contains("document-secret") && !message.contains("test-secret"), "{message}");
                    }
                }
                for result in [crate::open(&item).map(|_| ()), crate::open_raster(&item).map(|_| ()), crate::list_layers(&item).map(|_| ())]
                {
                    assert!(matches!(result, Err(Error::InvalidArgument(_))));
                }
                let mosaic = format!("STACIT:\"{item}\":asset=data");
                let error = crate::open_raster(&mosaic).map(|_| ()).unwrap_err();
                assert!(matches!(error, Error::InvalidArgument(ref message) if message.contains("configured credentials")), "{error}");
                assert!(seen.lock().unwrap().is_empty(), "no HEAD, GET or range request may reach the store");
                let mut invalid = b"// a JSONC comment must not select a second pointer parser\n".to_vec();
                invalid.extend_from_slice(&doc);
                let (bad_catalog, _) = crate::http::test_server(invalid);
                let bad_result = crate::open(&format!("{bad_catalog}/item.json?token=document-secret"));
                assert!(matches!(bad_result, Err(Error::InvalidArgument(ref message)) if !message.contains("document-secret")));
                assert!(seen.lock().unwrap().is_empty());
                crate::config::with_options(&[("TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS", "YES")], || {
                    let actual = crate::open_raster(&format!("STAC:\"{item}\":data")).unwrap();
                    let expected = crate::memory::open_raster_bytes(pixels, "input.tif").unwrap();
                    assert_eq!(actual.raster.data.to_f64_vec(), expected.raster.data.to_f64_vec());
                    assert_eq!(actual.geo_transform(), expected.geo_transform());
                });
                assert!(!seen.lock().unwrap().is_empty());
                crate::config::with_options(&[("AWS_NO_SIGN_REQUEST", "YES")], || {
                    assert!(asset_href(&item, "data").is_ok(), "unsigned public cloud hrefs remain usable");
                });
                let dir = tempfile::tempdir().unwrap();
                let local = dir.path().join("item.json");
                std::fs::write(&local, doc).unwrap();
                assert!(asset_href(local.to_str().unwrap(), "data").is_ok(), "local documents keep credentialed access");
            },
        );
    }

    #[cfg(remote)]
    #[test]
    fn cloud_aliases_headers_and_azure_sas_obey_asset_consent() {
        let doc = "https://catalog.example/item.json";
        crate::config::with_options(
            &[("GDAL_HTTP_HEADERS", "X-Api-Key: test-key"), ("TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS", "NO")],
            || {
                for href in [
                    "gs://private/a.tif",
                    "/vsigs/private/a.tif",
                    "/vsizip/{gs://private/a.zip}/a.tif",
                    "/vsisubfile/0,gs://private/a.tif",
                    "/vsisubfile/0,/vsicurl/gs://private/a.tif",
                ] {
                    assert!(matches!(check_asset_access(doc, href), Err(Error::InvalidArgument(_))), "{href}");
                }
                assert!(check_asset_access(doc, "https://catalog.example/a.tif").is_ok());
                assert!(check_asset_access(doc, "https://other.example/a.tif").is_err());
            },
        );
        for (key, value) in [("AZURE_STORAGE_SAS_TOKEN", "sig=test-secret"), ("AZURE_STORAGE_ACCESS_TOKEN", "test-secret")] {
            crate::config::with_options(
                &[(key, value), ("AZURE_STORAGE_ACCOUNT", "testaccount"), ("TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS", "NO")],
                || {
                    for href in [
                        "az://private/a.tif",
                        "/vsiaz/private/a.tif",
                        "/vsizip/{az://private/a.zip}/a.tif",
                        "/vsisubfile/0,az://private/a.tif",
                        "/vsisubfile/0,/vsicurl/az://private/a.tif",
                    ] {
                        assert!(matches!(check_asset_access(doc, href), Err(Error::InvalidArgument(_))), "{href}");
                        crate::config::with_options(&[("TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS", "YES")], || {
                            assert!(check_asset_access(doc, href).is_ok());
                            assert!(check_asset_access(doc, "file:///private/a.tif").is_err(), "consent never enables local files");
                        });
                    }
                },
            );
        }
    }

    #[cfg(remote)]
    #[test]
    fn shared_aws_profiles_are_checked_before_asset_access() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("credentials");
        std::fs::write(&path, "[stac-test]\naws_access_key_id=test-key\naws_secret_access_key=test-secret\n").unwrap();
        crate::config::with_options(
            &[
                ("AWS_ACCESS_KEY_ID", ""),
                ("AWS_SECRET_ACCESS_KEY", ""),
                ("AWS_SHARED_CREDENTIALS_FILE", path.to_str().unwrap()),
                ("AWS_PROFILE", "stac-test"),
                ("AWS_NO_SIGN_REQUEST", "NO"),
                ("TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS", "NO"),
            ],
            || {
                assert!(check_asset_access("https://catalog.example/item.json", "s3://private/a.tif").is_err());
            },
        );
    }

    #[cfg(all(remote, feature = "gdal"))]
    #[test]
    fn configured_gdal_cloud_credentials_need_consent_too() {
        for (key, href) in [
            ("GOOGLE_APPLICATION_CREDENTIALS", "gs://private/a.tif"),
            ("GS_OAUTH2_REFRESH_TOKEN", "/vsigs/private/a.tif"),
            ("AZURE_STORAGE_ACCESS_KEY", "az://testaccount/private/a.tif"),
            ("AWS_WEB_IDENTITY_TOKEN_FILE", "s3://private/a.tif"),
        ] {
            crate::config::with_options(
                &[
                    (key, "test-credential"),
                    ("TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS", "NO"),
                    ("AWS_NO_SIGN_REQUEST", "NO"),
                    ("GS_NO_SIGN_REQUEST", "NO"),
                    ("AZURE_NO_SIGN_REQUEST", "NO"),
                ],
                || {
                    assert!(
                        matches!(check_asset_access("https://catalog.example/item.json", href), Err(Error::InvalidArgument(_))),
                        "{key}"
                    );
                },
            );
        }
    }

    /// Only the selected profile and the selected override files can authorize GDAL 3.13.3.
    #[cfg(all(remote, feature = "gdal"))]
    #[test]
    fn gdal_cloud_profiles_ignore_inactive_sections_and_overridden_files() {
        let dir = tempfile::tempdir().unwrap();
        let credentials = dir.path().join("credentials");
        let config = dir.path().join("config");
        std::fs::write(
            &credentials,
            "[other]\naws_access_key_id=test-key\naws_secret_access_key=test-secret\n[public]\nregion=us-east-1\n",
        )
        .unwrap();
        std::fs::write(&config, "[profile other]\ncredential_process=test-process\n[profile public]\nregion=us-east-1\n").unwrap();
        crate::config::with_options(
            &[
                ("AWS_PROFILE", "public"),
                ("AWS_NO_SIGN_REQUEST", "NO"),
                ("CPL_AWS_CREDENTIALS_FILE", credentials.to_str().unwrap()),
                ("AWS_CONFIG_FILE", config.to_str().unwrap()),
                ("AWS_ROLE_ARN", ""),
                ("AWS_WEB_IDENTITY_TOKEN_FILE", ""),
                ("AWS_CONTAINER_CREDENTIALS_RELATIVE_URI", ""),
                ("AWS_CONTAINER_CREDENTIALS_FULL_URI", ""),
                ("GDAL_HTTP_HEADER_FILE", ""),
            ],
            || {
                assert!(!gdal_cloud_credentials(true, false, false));
                crate::config::with_options(&[("AWS_PROFILE", "other")], || {
                    assert!(gdal_cloud_credentials(true, false, false));
                });
            },
        );
    }

    /// Remote ordinary GeoJSON and STAC keep the native reader's UTF-8 BOM support.
    #[cfg(remote)]
    #[test]
    fn remote_geojson_accepts_a_utf8_bom() {
        let mut bytes = b"\xef\xbb\xbf".to_vec();
        bytes.extend_from_slice(br#"{"type":"FeatureCollection","features":[{"type":"Feature","geometry":{"type":"Point","coordinates":[1,2]},"properties":{}}]}"#);
        let (server, _) = crate::http::test_server(bytes);
        let result = crate::open_vector(&format!("{server}/points.geojson"), &Default::default()).unwrap();
        assert_eq!(result.layers[0].features.len(), 1);
        let mut stac = b"\xef\xbb\xbf".to_vec();
        stac.extend_from_slice(br#"{"type":"Feature","stac_version":"1.0.0","assets":{}}"#);
        assert!(parse_document(&stac, "https://catalog.example/item.json").is_ok());
    }

    /// A remote document's features are filtered before their range is taken, as a local file's are.
    #[cfg(remote)]
    #[test]
    fn remote_geojson_and_stac_keep_the_spatial_filter() {
        let feature = |x: i32, extra: &str| {
            format!(r#"{{"type":"Feature",{extra}"geometry":{{"type":"Point","coordinates":[{x},0]}},"properties":{{"x":{x}}}}}"#)
        };
        let collection = |extra: &str| {
            let features: Vec<String> = (0..10).map(|x| feature(x, extra)).collect();
            format!(r#"{{"type":"FeatureCollection","features":[{}]}}"#, features.join(","))
        };
        let dir = tempfile::tempdir().unwrap();
        for extra in ["", r#""stac_version":"1.0.0","id":"i","assets":{},"links":[],"#] {
            let local = dir.path().join("points.geojson");
            std::fs::write(&local, collection(extra)).unwrap();
            let (server, _) = crate::http::test_server(collection(extra).into_bytes());
            for path in [local.to_str().unwrap().to_string(), format!("{server}/points.geojson")] {
                for (skip_features, max_features, expected) in
                    [(0, None, vec![4.0, 5.0, 6.0, 7.0]), (1, Some(2), vec![5.0, 6.0]), (0, Some(1), vec![4.0])]
                {
                    let spatial_filter = Some((4.0, -1.0, 7.0, 1.0));
                    let options = crate::VectorOpenOptions { spatial_filter, skip_features, max_features, ..Default::default() };
                    let read = crate::open_vector(&path, &options).unwrap();
                    let kept: Vec<f64> =
                        read.layers[0].features.iter().map(|f| f.geometry.as_ref().unwrap().bbox().unwrap().min_x).collect();
                    assert_eq!(kept, expected, "{path} {extra} {skip_features} {max_features:?}");
                }
            }
        }
    }

    /// An ordinary document over the default limit opens; the limit stands for STAC, for what is
    /// no JSON object, and when an option sets it.
    #[cfg(remote)]
    #[test]
    fn remote_geojson_over_the_default_limit_opens_and_stac_does_not() {
        let document = |start: &str| {
            let mut bytes = start.as_bytes().to_vec();
            bytes.resize(bytes.len() + (100 << 20), b' ');
            bytes.extend_from_slice(
                br#""features":[{"type":"Feature","geometry":{"type":"Point","coordinates":[1,2]},"properties":{"l":[1,2]}}]}"#,
            );
            bytes
        };
        let (server, _) = crate::http::test_server(document(r#"{"type":"FeatureCollection","#));
        let path = format!("{server}/points.geojson?token=secret");
        let small = br#"{"type":"FeatureCollection","features":[{"type":"Feature","geometry":{"type":"Point","coordinates":[1,2]},"properties":{"l":[1,2]}}]}"#;
        let (small_server, _) = crate::http::test_server(small.to_vec());
        let expected = crate::open_vector(&format!("{small_server}/points.geojson?token=secret"), &Default::default()).unwrap();
        let read = crate::open_vector(&path, &Default::default()).unwrap();
        assert_eq!(format!("{read:?}"), format!("{expected:?}"));
        assert_eq!(crate::list_layers(&path).unwrap(), ["points"]);
        for option in ["TERRIO_JSON_MAX_SIZE", "CPL_JSON_MAX_SIZE"] {
            crate::config::with_options(&[(option, "100MB")], || {
                assert!(crate::http::is_over_cap(&crate::open_vector(&path, &Default::default()).unwrap_err()));
            });
        }
        for start in [r#"{"type":"FeatureCollection","stac_version":"1.0.0","#, "<VRTDataset>", "<!DOCTYPE html>", "PK", ""] {
            let (server, seen) = crate::http::test_server(document(start));
            let error = crate::open_vector(&format!("{server}/items.json"), &Default::default()).unwrap_err();
            assert!(crate::http::is_over_cap(&error), "{error}");
            // Refused by its first bytes, not once it is copied.
            let last = |range: &Option<String>| range.as_deref()?.rsplit_once('-')?.1.parse::<u64>().ok();
            assert!(seen.lock().unwrap().iter().all(|range| last(range).is_some_and(|end| end < 1 << 20)), "{start}");
        }
        // An error of the copy names the file at its URL, without the query.
        let (server, _) = crate::http::test_server(document("{"));
        let error = crate::open_vector(&format!("{server}/points.geojson?token=secret"), &Default::default()).unwrap_err().to_string();
        let local = std::env::temp_dir().to_string_lossy().into_owned();
        assert!(error.contains(&format!("{server}/points.geojson")) && !error.contains("secret") && !error.contains(&local), "{error}");
    }

    /// A server that shows an ordinary document and then sends a STAC catalog linking to a local
    /// file does not have that file read.
    #[cfg(remote)]
    #[test]
    fn a_copy_over_the_limit_is_not_probed_as_a_local_document() {
        let dir = tempfile::tempdir().unwrap();
        let private = dir.path().join("private.json");
        let item = json!({"type": "Feature", "stac_version": "1.0.0", "id": "private-item", "assets": {}, "links": [],
            "geometry": {"type": "Point", "coordinates": [1, 2]}, "properties": {"datetime": null, "note": "private-note"}});
        std::fs::write(&private, item.to_string()).unwrap();
        let mut shown = br#"{"type":"FeatureCollection","#.to_vec();
        shown.resize(100 << 20, b' ');
        shown.extend_from_slice(br#""features":[{"type":"Feature","geometry":{"type":"Point","coordinates":[1,2]},"properties":{}}]}"#);
        let mut sent = shown.clone();
        let catalog = json!([{"rel": "item", "href": private.to_str().unwrap()}]);
        let catalog = format!(r#""type":"Catalog","stac_version":"1.0.0","id":"c","description":"d","links":{catalog},"#);
        sent[20_000..20_000 + catalog.len()].copy_from_slice(catalog.as_bytes());
        let (server, _) = crate::http::test_server_swapping(shown, sent);
        let path = format!("{server}/points.geojson");
        let opened = [
            format!("{:?}", crate::open_vector(&path, &Default::default())),
            format!("{:?}", crate::open(&path)),
            format!("{:?}", crate::list_layers(&path)),
        ];
        assert!(opened.iter().all(|opened| !opened.contains("private-item") && !opened.contains("private-note")), "{opened:?}");
        // The catalog is read as the plain document it is.
        assert!(opened[0].contains("stac_version"), "{opened:?}");
    }

    /// Ordinary JSON retains its native error and does not acquire STAC credential policy.
    #[cfg(remote)]
    #[test]
    fn unrelated_remote_json_keeps_its_reader_policy() {
        for bytes in [b"{}".as_slice(), b"{".as_slice()] {
            let expected = crate::memory::open_bytes(bytes.to_vec(), "data.json").map(|_| ()).unwrap_err();
            let (server, _) = crate::http::test_server(bytes.to_vec());
            let actual = super::open(&format!("{server}/data.json")).unwrap().map(|_| ()).unwrap_err();
            assert_eq!(std::mem::discriminant(&actual), std::mem::discriminant(&expected), "{actual}");
        }
        let bytes = br#"{"type":"FeatureCollection","features":[],"assets":{"unrelated":{"href":"s3://private/data.tif"}}}"#;
        let (server, _) = crate::http::test_server(bytes.to_vec());
        crate::config::with_options(
            &[
                ("AWS_ACCESS_KEY_ID", "test-key"),
                ("AWS_SECRET_ACCESS_KEY", "test-secret"),
                ("AWS_NO_SIGN_REQUEST", "NO"),
                ("TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS", "NO"),
            ],
            || assert!(super::open(&format!("{server}/data.json")).unwrap().is_ok()),
        );
    }

    /// Uninspectable XML cannot establish that an opaque byte fallback is safe.
    #[cfg(remote)]
    #[test]
    fn remote_non_stac_xml_refuses_unknown_or_malformed_encodings() {
        for bytes in
            [br#"<?xml version="1.0" encoding="unknown-encoding"?><kml/>"#.as_slice(), b"\xff\xfe<\0k\0m\0l\0/\0>\0\x00".as_slice()]
        {
            let (server, _) = crate::http::test_server(bytes.to_vec());
            let error = super::open(&format!("{server}/collections/points.json")).unwrap().map(|_| ()).unwrap_err();
            assert!(matches!(error, Error::InvalidArgument(_)), "{error}");
            assert!(error.to_string().contains("remote XML document refused"), "{error}");
        }
    }

    #[cfg(remote)]
    #[test]
    fn remote_non_stac_xml_keeps_supported_utf16_readers() {
        let xml = r#"<?xml version="1.0" encoding="UTF-16"?><kml xmlns="http://www.opengis.net/kml/2.2"><Document><Placemark><Point><coordinates>1,2,0</coordinates></Point></Placemark></Document></kml>"#;
        for little in [true, false] {
            let mut bytes = if little { vec![0xff, 0xfe] } else { vec![0xfe, 0xff] };
            bytes.extend(xml.encode_utf16().flat_map(|unit| if little { unit.to_le_bytes() } else { unit.to_be_bytes() }));
            let (server, _) = crate::http::test_server(bytes);
            let Dataset::Vector(vector) = crate::open(&format!("{server}/collections/points.kml")).unwrap() else {
                panic!("expected vector data")
            };
            assert_eq!(vector.layers[0].features.len(), 1);
            let json = crate::drivers::vector::geojson::to_string(&vector.layers[0], &Default::default()).unwrap();
            let json: Value = serde_json::from_str(&json).unwrap();
            let point = &json["features"][0]["geometry"]["coordinates"];
            assert_eq!(point[0].as_f64(), Some(1.0));
            assert_eq!(point[1].as_f64(), Some(2.0));
        }
    }

    #[cfg(remote)]
    #[test]
    fn remote_stacta_accepts_a_utf8_bom() {
        let mut bytes = b"\xef\xbb\xbf".to_vec();
        bytes.extend_from_slice(
            br#"{"type":"Feature","stac_version":"1.0.0","properties":{"tiles:tile_matrix_sets":{}},"asset_templates":{},"assets":{}}"#,
        );
        let (server, _) = crate::http::test_server(bytes.clone());
        let path = format!("{server}/item.json");
        assert!(crate::stacta::Item::parse(&bytes, &path, &path).is_some());
        assert!(matches!(probe(&path), Some(Ok(Probe::Stacta(_)))));
    }

    /// Region/project settings alone do not authorize cloud signing or bearer credentials.
    #[cfg(all(remote, feature = "gdal"))]
    #[test]
    fn region_only_cloud_profiles_are_not_credentials() {
        let directory = tempfile::tempdir().unwrap();
        let config = directory.path().join("config");
        let keys = ["aws_access_key_id", "aws_secret_access_key"];
        std::fs::write(&config, "[default]\nregion=us-east-1\n# aws_secret_access_key=example\n").unwrap();
        assert!(!profile_has_credentials(&config, &keys));
        std::fs::write(&config, "[default]\naws_access_key_id=test-id\naws_secret_access_key=test-secret\n").unwrap();
        assert!(profile_has_credentials(&config, &keys));
        let boto = directory.path().join(".boto");
        std::fs::write(&boto, "[GSUtil]\ndefault_project_id=public-project\n").unwrap();
        assert!(!profile_has_credentials(&boto, &["gs_secret_access_key"]));
        std::fs::write(&boto, "[Credentials]\ngs_secret_access_key=test-secret\n").unwrap();
        assert!(profile_has_credentials(&boto, &["gs_secret_access_key"]));
    }

    /// An item collection whose links are `links` (a `next` link that POSTs to another origin
    /// with headers and a body the document chose).
    #[cfg(remote)]
    fn item_collection(links: Value) -> Vec<u8> {
        serde_json::to_vec(&json!({
            "type": "FeatureCollection",
            "features": [{"type": "Feature", "stac_version": "1.0.0", "id": "own", "properties": {"datetime": "2026-01-01T00:00:00Z", "name": "own"},
                          "geometry": {"type": "Point", "coordinates": [1, 2]}, "links": [], "assets": {}}],
            "links": links,
        }))
        .unwrap()
    }

    #[cfg(remote)]
    fn post_to(internal: &str) -> Value {
        json!({"rel": "next", "method": "POST", "href": format!("{internal}/private"), "body": {"query": "review-only"},
               "headers": {"X-Internal": "1"}, "type": "application/geo+json"})
    }

    /// The private document the review's second origin served: its features must never be read.
    #[cfg(remote)]
    const SENTINEL: &[u8] = br#"{"type":"FeatureCollection","features":[{"type":"Feature","stac_version":"1.0.0","id":"private","properties":{"datetime":"2026-01-01T00:00:00Z","name":"private-sentinel"},"geometry":{"type":"Point","coordinates":[3,4]},"links":[],"assets":{}}],"links":[]}"#;

    /// An item served from `https://…` whose asset names a local file is refused: a remote document
    /// must not read the files of whoever opens it. Remote and relative hrefs still resolve.
    #[cfg(remote)]
    #[test]
    fn a_remote_items_asset_cannot_name_local_files() {
        let item = serde_json::to_vec(&json!({
            "type": "Feature", "stac_version": "1.0.0", "id": "x", "properties": {"datetime": "2026-01-01T00:00:00Z"},
            "geometry": null, "links": [],
            "assets": {
                "zip": {"href": "/vsizip//home/user/private.zip/secret.tif"},
                "file": {"href": "file:///etc/hosts"},
                "remote": {"href": "https://example.com/data.tif"},
                "relative": {"href": "data.tif"},
            },
        }))
        .unwrap();
        let (base, _) = crate::http::test_server(item);
        let item_loc = format!("{base}/item.json?token=secret-value");
        for asset in ["zip", "file"] {
            let err = asset_href(&item_loc, asset).unwrap_err().to_string();
            assert!(err.contains("names local files"), "{asset}: {err}");
            assert!(!err.contains("secret-value"), "{asset}: {err}");
        }
        assert_eq!(asset_href(&item_loc, "remote").unwrap(), "https://example.com/data.tif");
        assert!(asset_href(&item_loc, "relative").unwrap().starts_with(&format!("{base}/data.tif")));
    }

    /// The subdatasets of a remote item leave out the assets that name local files, which could
    /// not be opened.
    #[cfg(remote)]
    #[test]
    fn a_remote_items_subdatasets_leave_out_local_assets() {
        let item = serde_json::to_vec(&json!({
            "type": "Feature", "stac_version": "1.0.0", "id": "x", "properties": {"datetime": "2026-01-01T00:00:00Z"},
            "geometry": {"type": "Point", "coordinates": [1, 2]}, "links": [],
            "assets": {
                "local": {"href": "file:///etc/hosts", "type": "image/tiff; application=geotiff", "roles": ["data"]},
                "remote": {"href": "data.tif", "type": "image/tiff; application=geotiff", "roles": ["data"]},
            },
        }))
        .unwrap();
        let (base, _) = crate::http::test_server(item);
        let path = format!("{base}/item.json");
        let Some(Ok(Info::Vector(v))) = info(&path, &InfoOptions::default()) else { panic!("not a vector info") };
        let names: Vec<&str> = v.subdatasets.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, [format!("STAC:\"{path}\":remote")]);
    }

    /// A remote document's links never lead to local files, even where links to other origins
    /// are allowed.
    #[test]
    fn links_from_a_remote_document_never_reach_local_files() {
        crate::config::push_scope(std::collections::HashMap::from([(
            "TERRIO_STAC_FOLLOW_CROSS_ORIGIN".to_string(),
            Some("YES".to_string()),
        )]));
        let remote = "https://example.com/catalog.json";
        let followed = [
            may_follow(remote, "/vsizip//home/user/private.zip/item.json"),
            may_follow(remote, "file:///home/user/item.json"),
            may_follow(remote, "https://other.example/item.json"),
            may_follow("/home/user/catalog.json", "/home/user/item.json"),
        ];
        crate::config::pop_scope();
        assert_eq!(followed, [false, false, true, true]);
    }

    /// A mosaic of remote items leaves out the assets that name local files.
    #[test]
    fn a_mosaic_of_remote_items_leaves_out_local_assets() {
        let item = |href: &str| {
            json!({
                "type": "Feature", "stac_version": "1.0.0", "id": "x", "collection": "c",
                "stac_extensions": ["proj"],
                "properties": {"datetime": "2026-01-01T00:00:00Z", "proj:epsg": 32615, "proj:bbox": [0, 0, 10, 10], "proj:shape": [10, 10]},
                "assets": {"data": {"href": href}},
            })
        };
        let base = "https://example.com/items/item.json".to_string();
        let count = |href: &str| -> usize {
            let groups = group_assets(&[(item(href), base.clone())], &Filters::default());
            groups.values().flat_map(|g| g.values()).flat_map(|g| g.by_crs.values()).map(Vec::len).sum()
        };
        assert_eq!(count("/vsizip//home/user/private.zip/secret.tif"), 0);
        assert_eq!(count("file:///etc/hosts"), 0);
        assert_eq!(count("data.tif"), 1);
        // A local asset that sorts first leaves no empty group in front of a usable one.
        let mut mixed = item("data.tif");
        mixed["assets"] = json!({"a_local": {"href": "file:///home/user/x.tif"}, "b": {"href": "b.tif"}});
        let groups = group_assets(&[(mixed, base.clone())], &Filters::default());
        let names: Vec<&String> = groups.values().flat_map(|g| g.keys()).collect();
        assert_eq!(names, ["b"]);
        // A local item may name local files.
        let local = std::env::temp_dir().join("item.json").to_string_lossy().into_owned();
        let groups = group_assets(&[(item("/vsizip//home/user/archive.zip/a.tif"), local)], &Filters::default());
        assert_eq!(groups.values().flat_map(|g| g.values()).flat_map(|g| g.by_crs.values()).map(Vec::len).sum::<usize>(), 1);
    }

    #[cfg(remote)]
    fn open(url: &str) -> crate::VectorDataset {
        crate::open_vector(url, &crate::VectorOpenOptions::default()).unwrap()
    }

    /// Under a vector allow-list that names GeoJSON and not STAC, a STAC-looking `.geojson` is read
    /// as GeoJSON: its own features, and no request but its own.
    #[cfg(remote)]
    #[test]
    fn a_geojson_allowed_as_geojson_follows_no_stac_link() {
        let (internal, internal_seen) = crate::http::test_server(SENTINEL.to_vec());
        let (base, seen) = crate::http::test_server(item_collection(json!([{"rel": "next", "href": "page2.json"}, post_to(&internal)])));
        let only_geojson =
            std::collections::HashMap::from([("TERRIO_ALLOWED_DRIVERS".to_string(), Some("GeoJSON,ESRI Shapefile".to_string()))]);
        crate::config::push_scope(only_geojson);
        let v = crate::open_vector(&format!("{base}/attack.geojson"), &crate::VectorOpenOptions::default());
        crate::config::pop_scope();
        let v = v.unwrap();
        assert_eq!(v.layers[0].features.len(), 1, "its own feature only");
        assert!(format!("{:?}", v.layers[0].features).contains("own"));
        assert!(internal_seen.lock().unwrap().is_empty(), "the document's link was followed");
        assert_eq!(seen.lock().unwrap().len(), 1, "only the input request, not even a same-origin next page");
    }

    /// Without an allow-list, links lead to the document's own origin only, and a search read with
    /// GET is not continued with a POST its page asks for.
    #[cfg(remote)]
    #[test]
    fn stac_links_lead_only_to_their_own_origin() {
        let (internal, internal_seen) = crate::http::test_server(SENTINEL.to_vec());
        // The review's document: a POST to another origin.
        let (base, seen) = crate::http::test_server(item_collection(json!([post_to(&internal)])));
        assert_eq!(open(&format!("{base}/attack.geojson")).layers[0].features.len(), 1);
        assert_eq!(seen.lock().unwrap().len(), 1);
        // A GET next page on the same origin is followed; one on another origin is not.
        let (base, seen) = crate::http::test_server(item_collection(json!([{"rel": "next", "href": "page2.json"}])));
        assert_eq!(open(&format!("{base}/items.geojson")).layers[0].features.len(), 2, "page 2 read");
        assert_eq!(seen.lock().unwrap().len(), 2);
        let (base, seen) = crate::http::test_server(item_collection(json!([{"rel": "next", "href": format!("{internal}/page2.json")}])));
        assert_eq!(open(&format!("{base}/items.geojson")).layers[0].features.len(), 1);
        assert_eq!(seen.lock().unwrap().len(), 1);
        // A POST next page on the same origin, from a GET search: not followed.
        let same_origin_post = json!([{"rel": "next", "method": "POST", "href": "page2.json", "body": {"query": "x"}}]);
        let (base, seen) = crate::http::test_server(item_collection(same_origin_post));
        assert_eq!(open(&format!("{base}/items.geojson")).layers[0].features.len(), 1);
        assert_eq!(seen.lock().unwrap().len(), 1);
        // A collection's item links: its own origin only.
        let collection = |href: String| {
            serde_json::to_vec(&json!({"type": "Collection", "stac_version": "1.0.0", "id": "c", "description": "d", "license": "x",
                "extent": {"spatial": {"bbox": [[0, 0, 1, 1]]}, "temporal": {"interval": [[null, null]]}},
                "links": [{"rel": "item", "href": href}]}))
            .unwrap()
        };
        let (base, seen) = crate::http::test_server(collection(format!("{internal}/item.json")));
        assert_eq!(open(&format!("{base}/collection.json")).layers[0].features.len(), 0);
        assert_eq!(seen.lock().unwrap().len(), 1);
        let (base, seen) = crate::http::test_server(collection("item.json".to_string()));
        let _ = open(&format!("{base}/collection.json"));
        assert_eq!(seen.lock().unwrap().len(), 2, "a same-origin item link is followed");
        assert!(internal_seen.lock().unwrap().is_empty(), "another origin was requested: {:?}", internal_seen.lock().unwrap());
    }

    /// A collection's item links, fetched several at once, give their items in link order; a link
    /// without an href and one to another origin are skipped as before, and `max_items` still
    /// truncates.
    #[cfg(remote)]
    #[test]
    fn collection_item_links_fetched_at_once_keep_their_order() {
        let item = |k: usize| {
            serde_json::to_vec(&json!({"type": "Feature", "stac_version": "1.0.0", "id": format!("i{k}"),
                "geometry": null, "properties": {"datetime": "2023-07-01T00:00:00Z"}, "assets": {}, "links": []}))
            .unwrap()
        };
        let mut links: Vec<Value> = (0..40).map(|k| json!({"rel": "item", "href": format!("i{k}.json")})).collect();
        links.insert(5, json!({"rel": "item"}));
        links.insert(20, json!({"rel": "item", "href": "https://other.example/x.json"}));
        let collection = json!({"type": "Collection", "stac_version": "1.0.0", "id": "c", "description": "d", "license": "x",
            "extent": {"spatial": {"bbox": [[0, 0, 1, 1]]}, "temporal": {"interval": [[null, null]]}}, "links": links});
        let routes = (0..40).map(|k| (format!("/i{k}.json"), 200, Vec::new(), item(k))).collect();
        let (base, seen) = crate::http::test_routes(routes);
        let ids = |max: usize| {
            crate::config::with_options(&[("TERRIO_STAC_FOLLOW_CROSS_ORIGIN", "NO")], || {
                let items = load_items(collection.clone(), &format!("{base}/collection.json"), max).unwrap();
                (items.items.iter().map(|(i, _)| i["id"].as_str().unwrap().to_string()).collect::<Vec<_>>(), items.truncated)
            })
        };
        let (all, truncated) = ids(0);
        assert_eq!(all, (0..40).map(|k| format!("i{k}")).collect::<Vec<_>>());
        assert!(!truncated);
        assert_eq!(seen.lock().unwrap().len(), 40, "each item fetched once, the other origin never");
        let (first, truncated) = ids(25);
        assert_eq!(first, all[..25]);
        assert!(truncated);

        // A run broken by another link, and a missing document past max_items, which is never
        // requested (one at a time, it was not either).
        let links = json!([{"rel": "item", "href": "i0.json"}, {"rel": "license", "href": "l.txt"},
            {"rel": "item", "href": "i1.json"}, {"rel": "item", "href": "i2.json"}, {"rel": "item", "href": "missing.json"}]);
        let collection = json!({"type": "Collection", "stac_version": "1.0.0", "id": "c", "description": "d", "license": "x",
            "extent": {"spatial": {"bbox": [[0, 0, 1, 1]]}, "temporal": {"interval": [[null, null]]}}, "links": links});
        let (base, _) = crate::http::test_routes((0..3).map(|k| (format!("/i{k}.json"), 200, Vec::new(), item(k))).collect());
        let items = load_items(collection.clone(), &format!("{base}/collection.json"), 3).unwrap();
        let ids: Vec<&str> = items.items.iter().map(|(i, _)| i["id"].as_str().unwrap()).collect();
        assert_eq!(ids, ["i0", "i1", "i2"]);
        assert!(items.truncated);
        assert!(load_items(collection, &format!("{base}/collection.json"), 0).is_err(), "the missing document fails a full walk");
    }

    /// Both rejected pagination paths name the host without credentials or queries.
    #[cfg(remote)]
    #[test]
    fn pagination_warnings_redact_credentials_and_queries() {
        for (links, warning) in [
            (json!([{"rel": "next", "method": "POST", "href": "page2.json", "body": {"query": "x"}}]), "is a POST request"),
            (json!([{"rel": "next", "href": "https://other.example/page2.json"}]), "on another origin"),
        ] {
            let (base, seen) = crate::http::test_server(item_collection(links));
            let with_password = base.replacen("http://", "http://user:secret@", 1);
            crate::warnings::take();
            crate::config::with_options(&[("TERRIO_STAC_ALLOW_POST", "NO"), ("TERRIO_STAC_FOLLOW_CROSS_ORIGIN", "NO")], || {
                assert_eq!(open(&format!("{with_password}/items.geojson?session=private")).layers[0].features.len(), 1);
            });
            let warnings = crate::warnings::take();
            let message = warnings.iter().find(|w| w.contains(warning)).expect("a rejected pagination warning");
            assert!(message.contains("127.0.0.1"), "{message}");
            for secret in ["user", "secret", "private", "?"] {
                assert!(!message.contains(secret), "{message}");
            }
            assert_eq!(seen.lock().unwrap().len(), 1);
        }
    }

    /// URL-looking text is legal inside a local filename and must not be altered.
    #[test]
    fn pagination_locations_preserve_local_paths() {
        let path = "/data/a://team@host/items.json?part=one";
        assert_eq!(pagination_location(path), path);
        assert_eq!(pagination_location("https://user:secret@example.com/items.json?session=private"), "https://example.com/items.json");
    }

    /// With cross-origin links allowed (`TERRIO_STAC_FOLLOW_CROSS_ORIGIN=YES`), another origin
    /// still gets no header the document supplies.
    #[cfg(remote)]
    #[test]
    fn another_origin_gets_no_header_a_document_supplies() {
        use std::io::{BufRead, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let other = format!("http://{}", listener.local_addr().unwrap());
        let headers: std::sync::Arc<std::sync::Mutex<Vec<String>>> = Default::default();
        let record = headers.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                        break;
                    }
                    record.lock().unwrap().push(line.trim().to_ascii_lowercase());
                }
                let body = SENTINEL;
                let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                let _ = stream.write_all(&[head.as_bytes(), body].concat());
            }
        });
        let next = json!([{"rel": "next", "href": format!("{other}/page2.json"), "headers": {"X-Internal": "1"}}]);
        let (base, _) = crate::http::test_server(item_collection(next));
        let follow = std::collections::HashMap::from([("TERRIO_STAC_FOLLOW_CROSS_ORIGIN".to_string(), Some("YES".to_string()))]);
        crate::config::push_scope(follow);
        let v = crate::open_vector(&format!("{base}/items.geojson"), &crate::VectorOpenOptions::default());
        crate::config::pop_scope();
        assert_eq!(v.unwrap().layers[0].features.len(), 2, "the cross-origin page was read, as asked");
        let seen = headers.lock().unwrap().clone();
        assert!(seen.iter().any(|h| h.starts_with("get /page2.json")), "{seen:?}");
        assert!(!seen.iter().any(|h| h.starts_with("x-internal")), "a document's header reached another origin: {seen:?}");
    }

    /// The documents and redirects of a server whose links stay on its own origin, the server
    /// redirecting each link to `other`.
    #[cfg(remote)]
    fn redirecting_routes(other: &str) -> Vec<crate::http::TestRoute> {
        let doc = |path: &str, body: Vec<u8>| (path.to_string(), 200, Vec::new(), body);
        let moved = |path: &str, status: u16, to: &str| {
            (path.to_string(), status, vec![("Location".to_string(), format!("{other}{to}"))], Vec::new())
        };
        let collection = |rel: &str, href: &str| {
            serde_json::to_vec(&json!({"type": "Collection", "stac_version": "1.0.0", "id": "c", "description": "d", "license": "x",
                "extent": {"spatial": {"bbox": [[0, 0, 1, 1]]}, "temporal": {"interval": [[null, null]]}},
                "links": [{"rel": rel, "href": href}]}))
            .unwrap()
        };
        vec![
            // A ranged read of a `.json` next page.
            doc("/ranged.geojson", item_collection(json!([{"rel": "next", "href": "moved.json"}]))),
            // A whole-body read of a next page not named as a document.
            doc("/whole.geojson", item_collection(json!([{"rel": "next", "href": "search?page=2"}]))),
            // A next page with headers the document supplies.
            doc("/headers.geojson", item_collection(json!([{"rel": "next", "href": "moved.json", "headers": {"X-Doc": "1"}}]))),
            // A POST next page.
            doc("/post.geojson", item_collection(json!([{"rel": "next", "method": "POST", "href": "search", "body": {"q": 1}}]))),
            // A collection's item, items and child links.
            doc("/item-link.json", collection("item", "old-item.json")),
            doc("/items-link.json", collection("items", "old-items.json")),
            doc("/child-link.json", collection("child", "old-child.json")),
            moved("/moved.json", 302, "/private.json"),
            moved("/search", 307, "/private"),
            moved("/old-item.json", 301, "/item.json"),
            moved("/old-items.json", 303, "/private.json"),
            moved("/old-child.json", 308, "/private.json"),
        ]
    }

    /// The other origin's documents: the private sentinel, as an item collection and as an item.
    #[cfg(remote)]
    fn private_routes() -> Vec<crate::http::TestRoute> {
        let item = serde_json::to_vec(&serde_json::from_slice::<Value>(SENTINEL).unwrap()["features"][0]).unwrap();
        vec![
            ("/private.json".to_string(), 200, Vec::new(), SENTINEL.to_vec()),
            ("/private".to_string(), 200, Vec::new(), SENTINEL.to_vec()),
            ("/item.json".to_string(), 200, Vec::new(), item),
        ]
    }

    /// A link that passed the same-origin check is not redirected to another origin: every request
    /// of a traversal (a ranged read, a whole-body read, a request with the document's headers, a
    /// POST, a collection's item, items and child links) follows redirects to its own origin only,
    /// each checked before anything is sent. Nothing reaches
    /// the other origin, and its document is not read.
    #[cfg(remote)]
    #[test]
    fn a_link_is_not_redirected_to_another_origin() {
        let (other, other_seen) = crate::http::test_routes(private_routes());
        let (base, seen) = crate::http::test_routes(redirecting_routes(&other));
        let post = std::collections::HashMap::from([("TERRIO_STAC_ALLOW_POST".to_string(), Some("YES".to_string()))]);
        for doc in
            ["ranged.geojson", "whole.geojson", "headers.geojson", "post.geojson", "item-link.json", "items-link.json", "child-link.json"]
        {
            crate::config::push_scope(post.clone());
            let opened = crate::open_vector(&format!("{base}/{doc}"), &crate::VectorOpenOptions::default());
            crate::config::pop_scope();
            let err = match opened {
                Ok(v) => panic!("{doc}: read, with {} features", v.layers.first().map_or(0, |l| l.features.len())),
                Err(e) => e.to_string(),
            };
            assert!(err.contains("a redirect to another origin") && err.contains(&other), "{doc}: {err}");
        }
        assert!(other_seen.lock().unwrap().is_empty(), "the other origin was requested: {:?}", other_seen.lock().unwrap());
        // Each document, and its link.
        assert_eq!(seen.lock().unwrap().len(), 14, "{:?}", seen.lock().unwrap());
    }

    /// A link's same-origin redirect is followed; with `TERRIO_STAC_FOLLOW_CROSS_ORIGIN=YES`, a
    /// redirect to another origin is followed too, without the headers the document supplies.
    #[cfg(remote)]
    #[test]
    fn a_link_follows_same_origin_redirects_and_cross_origin_ones_when_allowed() {
        let (other, other_seen) = crate::http::test_routes(private_routes());
        let mut routes = redirecting_routes(&other);
        routes.push(("/hop.geojson".to_string(), 200, Vec::new(), item_collection(json!([{"rel": "next", "href": "hop.json"}]))));
        routes.push(("/hop.json".to_string(), 302, vec![("Location".to_string(), "/page2.json".to_string())], Vec::new()));
        routes.push(("/page2.json".to_string(), 200, Vec::new(), item_collection(json!([]))));
        let (base, seen) = crate::http::test_routes(routes);
        let v = crate::open_vector(&format!("{base}/hop.geojson"), &crate::VectorOpenOptions::default()).unwrap();
        assert_eq!(v.layers[0].features.len(), 2, "the next page, redirected on its own origin");
        assert_eq!(seen.lock().unwrap().len(), 3);
        let follow = std::collections::HashMap::from([("TERRIO_STAC_FOLLOW_CROSS_ORIGIN".to_string(), Some("YES".to_string()))]);
        crate::config::push_scope(follow);
        let v = crate::open_vector(&format!("{base}/headers.geojson"), &crate::VectorOpenOptions::default());
        crate::config::pop_scope();
        assert_eq!(v.unwrap().layers[0].features.len(), 2, "the redirected page was read, as asked");
        let reached = other_seen.lock().unwrap().clone();
        assert_eq!(reached.len(), 1, "{reached:?}");
        assert!(reached[0].0.starts_with("GET /private.json"), "{reached:?}");
        assert!(!reached[0].1.iter().any(|(k, _)| k == "x-doc"), "a document's header reached another origin: {reached:?}");
        assert!(seen.lock().unwrap().iter().any(|(_, h)| h.iter().any(|(k, v)| k == "x-doc" && v == "1")), "its own origin got it");
    }

    /// `TERRIO_HTTP_FOLLOW_CROSS_ORIGIN=NO` keeps the requests of STAC documents on their origin
    /// too: the caller's own document, redirected to another origin, and a link that
    /// `TERRIO_STAC_FOLLOW_CROSS_ORIGIN=YES` lets follow redirects as a read does. The refusal names
    /// the option, and the other origin is not asked. Without it, both follow the redirect.
    #[cfg(remote)]
    #[test]
    fn stac_requests_are_kept_on_their_origin_by_the_read_option() {
        let (other, other_seen) = crate::http::test_routes(private_routes());
        let (base, _) = crate::http::test_routes(redirecting_routes(&other));
        let kept = "reads stay on the origin they were given (TERRIO_HTTP_FOLLOW_CROSS_ORIGIN is not YES)";
        let read_option = [(crate::http::FOLLOW_CROSS_ORIGIN, "NO")];
        let refused = crate::config::with_options(&read_option, || fetch(&format!("{base}/moved.json"))).map(|d| d.len());
        assert!(refused.as_ref().is_err_and(|e| e.to_string().contains(kept)), "the caller's document: {refused:?}");
        let both = [(crate::http::FOLLOW_CROSS_ORIGIN, "NO"), ("TERRIO_STAC_FOLLOW_CROSS_ORIGIN", "YES")];
        let link = || crate::open_vector(&format!("{base}/headers.geojson"), &crate::VectorOpenOptions::default());
        let refused = crate::config::with_options(&both, link).map(|v| v.layers.len());
        assert!(refused.as_ref().is_err_and(|e| e.to_string().contains(kept)), "the link: {refused:?}");
        assert!(other_seen.lock().unwrap().is_empty(), "the other origin was asked: {:?}", other_seen.lock().unwrap());
        assert_eq!(fetch(&format!("{base}/moved.json")).unwrap(), SENTINEL);
        let followed = crate::config::with_options(&[("TERRIO_STAC_FOLLOW_CROSS_ORIGIN", "YES")], link);
        assert_eq!(followed.unwrap().layers[0].features.len(), 2);
    }

    /// The STAC signing token fetch follows a redirect to another origin as a read does, unless
    /// `TERRIO_HTTP_FOLLOW_CROSS_ORIGIN` keeps it on its origin.
    #[cfg(remote)]
    #[test]
    fn a_signing_token_fetch_is_kept_on_its_origin_by_the_read_option() {
        let (other, other_seen) = crate::http::test_server(br#"{"token":"st=1&sig=moved"}"#.to_vec());
        let moved = vec![("Location".to_string(), format!("{other}/token"))];
        let (asked, _) = crate::http::test_routes(vec![("/token/redirectaccount/c".to_string(), 302, moved, Vec::new())]);
        let sas = format!("{asked}/token");
        let refused = crate::config::with_options(&[("TERRIO_PC_SAS_URL", sas.as_str()), (crate::http::FOLLOW_CROSS_ORIGIN, "NO")], || {
            pc_token("redirectaccount", "c")
        });
        assert!(refused.as_ref().is_err_and(|e| e.to_string().contains("reads stay on the origin they were given")), "{refused:?}");
        assert!(other_seen.lock().unwrap().is_empty(), "the other origin was asked");
        let fetched = crate::config::with_options(&[("TERRIO_PC_SAS_URL", sas.as_str())], || pc_token("redirectaccount", "c"));
        assert_eq!(fetched.unwrap(), "st=1&sig=moved");
    }

    /// What a redirect brought from another origin for a location the caller chose (followed, as
    /// GDAL follows it) is not returned from the cache to a link to the same location, whose
    /// redirects stay on its origin.
    #[cfg(remote)]
    #[test]
    fn a_link_does_not_read_what_a_redirect_brought_for_the_caller() {
        let (other, other_seen) = crate::http::test_routes(private_routes());
        let (base, seen) = crate::http::test_routes(redirecting_routes(&other));
        assert_eq!(fetch(&format!("{base}/moved.json")).unwrap(), SENTINEL, "the caller's own choice is followed");
        assert_eq!(other_seen.lock().unwrap().len(), 1);
        let err = crate::open_vector(&format!("{base}/ranged.geojson"), &crate::VectorOpenOptions::default()).map(|_| ()).unwrap_err();
        assert!(err.to_string().contains("a redirect to another origin"), "{err}");
        assert_eq!(other_seen.lock().unwrap().len(), 1, "the link reached the other origin");
        assert_eq!(seen.lock().unwrap().len(), 3, "the caller's request, the document, and the link's own request");
    }

    /// The bytes a [`crate::http::test_server`]'s requests asked for: their ranges' lengths, and
    /// the whole file (`u64::MAX`) for a request without a range.
    #[cfg(not(feature = "gdal"))]
    #[cfg(remote)]
    fn asked(ranges: &[Option<String>]) -> u64 {
        ranges
            .iter()
            .map(|r| match r.as_deref().and_then(|r| r.strip_prefix("bytes=")?.split_once('-')) {
                Some((a, b)) => b.parse::<u64>().unwrap() - a.parse::<u64>().unwrap() + 1,
                None => u64::MAX,
            })
            .fold(0, u64::saturating_add)
    }

    /// A remote document opened as a raster is identified from its first bytes, as GDAL's raster
    /// drivers identify one: a GeoJSON document is refused after at most 65,536 bytes by either
    /// raster open (it was fetched whole: 49,999,930 bytes of a 50,000,000-byte one, where GDAL
    /// reads 49,152). It still opens as a vector, read whole, and a STAC item opened as a raster is
    /// still read whole (an item of tiled assets is a raster).
    // Without the GDAL backend: with it, what terrio refuses goes on to GDAL (gdal_fallback).
    #[cfg(not(feature = "gdal"))]
    #[cfg(remote)]
    #[test]
    fn a_remote_document_opened_as_a_raster_is_identified_from_its_first_bytes() {
        // The looks after the first read their bytes from the process-wide cache.
        let _serial = crate::http::cache_test_guard();
        let mut doc = br#"{"type":"FeatureCollection","features":[{"type":"Feature","properties":{"s":""#.to_vec();
        doc.resize(2_000_000, b'x');
        doc.extend_from_slice(br#""},"geometry":{"type":"Point","coordinates":[1,2]}}]}"#);
        for lazy in [false, true] {
            let (base, seen) = crate::http::test_server(doc.clone());
            let url = format!("{base}/big.json");
            let opened = if lazy { crate::LazyRaster::open(&url).map(|_| ()) } else { crate::open_raster(&url).map(|_| ()) };
            let seen = seen.lock().unwrap().clone();
            assert!(asked(&seen) <= 65_536, "lazy {lazy}: {} bytes asked: {seen:?}", asked(&seen));
            let err = opened.unwrap_err().to_string();
            assert!(err.contains("is not a raster dataset: its first 32768 bytes show no STAC document"), "{err}");
        }
        let (base, seen) = crate::http::test_server(doc.clone());
        let v = crate::open_vector(&format!("{base}/big.json"), &crate::VectorOpenOptions::default()).unwrap();
        assert_eq!(v.layers[0].features.len(), 1);
        assert!(asked(&seen.lock().unwrap()) >= doc.len() as u64, "{:?}", seen.lock().unwrap());
        let item = serde_json::to_vec(&json!({"type": "Feature", "stac_version": "1.0.0", "id": "a", "links": [], "assets": {},
            "properties": {"datetime": "2026-01-01T00:00:00Z", "pad": "x".repeat(100_000)}, "geometry": {"type": "Point", "coordinates": [1, 2]}}))
        .unwrap();
        let (base, seen) = crate::http::test_server(item.clone());
        let err = crate::open_raster(&format!("{base}/item.json")).map(|_| ()).unwrap_err().to_string();
        assert!(err.contains("is a vector, not a raster dataset"), "{err}");
        assert!(asked(&seen.lock().unwrap()) >= item.len() as u64, "{:?}", seen.lock().unwrap());
    }

    /// The STAC signing token fetch (#197) reads at most `MAX_TOKEN_BYTES`: a token is a
    /// two-member JSON object of about 400 bytes.
    #[cfg(remote)]
    #[test]
    fn a_signing_token_response_is_capped() {
        let token = br#"{"msft:expiry":"2099-01-01T00:00:00Z","token":"st=1&se=2&sp=rl&sig=abc"}"#.to_vec();
        let (base, _) = crate::http::test_server(token);
        let scope = |url: String| std::collections::HashMap::from([("TERRIO_PC_SAS_URL".to_string(), Some(url))]);
        crate::config::push_scope(scope(base));
        let got = pc_token("captestaccount", "small");
        crate::config::pop_scope();
        assert_eq!(got.unwrap(), "st=1&se=2&sp=rl&sig=abc");
        let mut big = br#"{"token":""#.to_vec();
        big.resize(crate::http::MAX_TOKEN_BYTES as usize + 1, b'a');
        let (base, seen) = crate::http::test_server(big);
        crate::config::push_scope(scope(base));
        let got = pc_token("captestaccount", "big");
        crate::config::pop_scope();
        let err = got.unwrap_err().to_string();
        assert!(err.contains(&format!("larger than the {} bytes allowed", crate::http::MAX_TOKEN_BYTES)), "{err}");
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[test]
    fn parses_names() {
        assert_eq!(
            parse_name(r#"STACIT:"https://x.org/search?a=1&b=2":asset=red,crs=EPSG_32613"#),
            Some(Name::Mosaic {
                source: "https://x.org/search?a=1&b=2".into(),
                filters: Filters { asset: Some("red".into()), crs: Some("EPSG_32613".into()), ..Default::default() }
            })
        );
        assert_eq!(
            parse_name("STACIT:items.json:asset=red"),
            Some(Name::Mosaic { source: "items.json".into(), filters: Filters { asset: Some("red".into()), ..Default::default() } })
        );
        assert_eq!(
            parse_name("STACIT:https://x.org/items.json"),
            Some(Name::Mosaic { source: "https://x.org/items.json".into(), filters: Filters::default() })
        );
        assert_eq!(parse_name(r#"STAC:"C:\d\item.json":B04"#), Some(Name::Asset { item: r"C:\d\item.json".into(), asset: "B04".into() }));
        assert_eq!(
            parse_name("STAC:https://x.org/item.json:B04"),
            Some(Name::Asset { item: "https://x.org/item.json".into(), asset: "B04".into() })
        );
        assert_eq!(parse_name("dir/item.json!visual"), Some(Name::Asset { item: "dir/item.json".into(), asset: "visual".into() }));
        assert_eq!(parse_name("dir/item.json"), None);
        assert_eq!(parse_name("a.zip!b.json"), None);
    }

    #[test]
    fn resolves_hrefs() {
        assert_eq!(resolve_href("https://x.org/a/b/item.json?q=1", "./B04.tif"), "https://x.org/a/b/B04.tif");
        assert_eq!(resolve_href("https://x.org/a/b/item.json", "../c/B04.tif"), "https://x.org/a/c/B04.tif");
        assert_eq!(resolve_href("https://x.org/a/item.json", "/c/B04.tif"), "https://x.org/c/B04.tif");
        assert_eq!(resolve_href("dir/item.json", "B04.tif"), "dir/B04.tif");
        assert_eq!(resolve_href("item.json", "B04.tif"), "B04.tif");
        assert_eq!(resolve_href("/data/item.json", "s3://b/k.tif"), "s3://b/k.tif");
    }

    #[test]
    fn builds_post_searches_as_pystac_client() {
        let r = post_request(
            "https://x.org/v1/search?collections=a,b&bbox=-105.3,39.9,-105.1,40.1&limit=2&datetime=2023-07&sortby=-datetime&query=%7B%22eo%3Acloud_cover%22%3A%7B%22lt%22%3A10%7D%7D&filter=cloud%20%3C%2010",
        );
        assert_eq!(r.url, "https://x.org/v1/search");
        assert_eq!(
            r.body,
            Some(json!({
                "collections": ["a", "b"],
                "bbox": [-105.3, 39.9, -105.1, 40.1],
                "limit": 2,
                "datetime": "2023-07-01T00:00:00Z/2023-07-31T23:59:59Z",
                "sortby": [{"field": "datetime", "direction": "desc"}],
                "query": {"eo:cloud_cover": {"lt": 10}},
                "filter": "cloud < 10",
                "filter-lang": "cql2-text",
            }))
        );
        assert_eq!(rfc3339_interval("2024-02"), "2024-02-01T00:00:00Z/2024-02-29T23:59:59Z");
        assert_eq!(rfc3339_interval("2023-07-05"), "2023-07-05T00:00:00Z/2023-07-05T23:59:59Z");
        assert_eq!(rfc3339_interval("2023/.."), "2023-01-01T00:00:00Z/..");
        assert_eq!(rfc3339_interval("2023-07-05T10:00:00Z"), "2023-07-05T10:00:00Z");
    }

    #[test]
    fn follows_post_next_links() {
        let cur =
            Request { url: "https://x.org/search".into(), body: Some(json!({"limit": 2, "bbox": [0, 0, 1, 1]})), headers: Vec::new() };
        // Earth Search: the whole body again.
        let page = json!({"links": [{"rel": "next", "method": "POST", "href": "https://x.org/search", "merge": false, "body": {"limit": 2, "next": "t"}}]});
        assert_eq!(next_request(&page, &cur).and_then(|r| r.body), Some(json!({"limit": 2, "next": "t"})));
        // Merged into the previous body, with headers.
        let page = json!({"links": [{"rel": "next", "method": "POST", "href": "/search", "merge": true, "body": {"token": "t"}, "headers": {"X-A": "1"}}]});
        let next = next_request(&page, &cur).expect("a next page");
        assert_eq!(next.body, Some(json!({"limit": 2, "bbox": [0, 0, 1, 1], "token": "t"})));
        assert_eq!(next.headers, vec![("X-A".to_string(), "1".to_string())]);
        // A GET link is preferred.
        let page = json!({"links": [{"rel": "next", "method": "POST", "href": "/a"}, {"rel": "next", "href": "/b?page=2"}]});
        assert_eq!(next_request(&page, &cur).map(|r| (r.url, r.body)), Some(("https://x.org/b?page=2".into(), None)));
        assert_eq!(next_request(&json!({"links": []}), &cur), None);
        // Headers go on to pages of the same origin only.
        let keyed = Request { headers: vec![("X-Key".into(), "k".into())], ..cur.clone() };
        let page = json!({"links": [{"rel": "next", "href": "https://x.org/search?page=2"}]});
        assert_eq!(next_request(&page, &keyed).map(|r| r.headers), Some(keyed.headers.clone()));
        let page = json!({"links": [{"rel": "next", "href": "https://elsewhere.org/search?page=2"}]});
        assert_eq!(next_request(&page, &keyed).map(|r| r.headers), Some(Vec::new()));
        // A header of several values: one per value.
        let page = json!({"links": [{"rel": "next", "href": "/search?page=2", "headers": {"X-Cursor": ["a", "b"]}}]});
        assert_eq!(
            next_request(&page, &cur).map(|r| r.headers),
            Some(vec![("X-Cursor".to_string(), "a".to_string()), ("X-Cursor".to_string(), "b".to_string())])
        );
        // `merge`: the link's headers over the previous ones.
        let page =
            json!({"links": [{"rel": "next", "method": "POST", "href": "/search", "merge": true, "headers": {"Search-After": "t"}}]});
        assert_eq!(
            next_request(&page, &keyed).map(|r| r.headers),
            Some(vec![("X-Key".to_string(), "k".to_string()), ("Search-After".to_string(), "t".to_string())])
        );
    }

    #[test]
    fn signs_planetary_computer_assets_only() {
        let href = "https://sentinel2l2a01.blob.core.windows.net/sentinel2-l2/13/T/B04.tif";
        assert_eq!(blob_container(href), Some(("sentinel2l2a01", "sentinel2-l2")));
        assert_eq!(blob_container("https://example.com/a/b.tif"), None);
        assert_eq!(blob_container("https://evil.example#@a.blob.core.windows.net/c/x.tif"), None);
        assert_eq!(blob_container("https://u:p@a.blob.core.windows.net/c/x.tif"), None);
        let pc = "https://planetarycomputer.microsoft.com/api/stac/v1/search?collections=x";
        assert!(from_planetary_computer(&json!({}), pc));
        assert!(!from_planetary_computer(&json!({}), "https://earth-search.aws.element84.com/v1/search"));
        let linked =
            json!({"links": [{"rel": "self", "href": "https://planetarycomputer.microsoft.com/api/stac/v1/collections/x/items/y"}]});
        assert!(from_planetary_computer(&linked, "items.json"));
        // Not signed: not Planetary Computer's, not Azure, already signed, or signing off.
        let other = "https://earth-search.aws.element84.com/v1/search";
        assert_eq!(sign_href(href.into(), &json!({}), other, SignMode::Auto).ok().as_deref(), Some(href));
        assert_eq!(
            sign_href("https://e.com/a.tif".into(), &json!({}), pc, SignMode::PlanetaryComputer).ok().as_deref(),
            Some("https://e.com/a.tif")
        );
        let signed = format!("{href}?st=1&sig=abc");
        assert_eq!(sign_href(signed.clone(), &json!({}), pc, SignMode::Auto).ok(), Some(signed));
        assert_eq!(sign_href(href.into(), &json!({}), pc, SignMode::None).ok().as_deref(), Some(href));
        assert_eq!(SignMode::parse("planetary-computer"), Some(SignMode::PlanetaryComputer));
        assert_eq!(SignMode::parse("planetarycomputer"), Some(SignMode::PlanetaryComputer));
        let Some(Name::Mosaic { filters, .. }) = parse_name(r#"STACIT:"https://x.org/search":asset=a,sign=nope"#) else { panic!() };
        assert!(filters.check().is_err());
        let Some(Name::Mosaic { filters, .. }) = parse_name(r#"STACIT:"https://x.org/search":asset=a,method=POST,sign=none"#) else {
            panic!()
        };
        assert!(filters.check().is_ok());
        assert_eq!(filters.kept_options(), ",method=POST,sign=none");
    }

    #[cfg(remote)]
    #[test]
    fn counts_seconds_to_expiry() {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        // 2000-01-01T00:00:00Z is 946684800: long past.
        assert_eq!(seconds_until("2000-01-01T00:00:00Z"), None);
        // 2100-03-01T12:30:15Z is 4107587415 (a second of slack for the clock ticking).
        let s = seconds_until("2100-03-01T12:30:15Z").expect("a future time");
        assert!((4_107_587_415 - now).abs_diff(s) <= 1, "{s}");
        assert_eq!(seconds_until("not a time"), None);
    }

    #[test]
    fn sanitizes_crs_like_gdal() {
        assert_eq!(sanitize_crs("EPSG:32613"), "EPSG_32613");
        assert_eq!(sanitize_crs("{\"a\": 1}"), "_a_1");
    }

    /// A STAC CRS given as PROJJSON with a NUL (`\u0000`) in its name (EPSG:32631's PROJ 9.8.1
    /// PROJJSON without its code) is read as without it: the WKT built from it has the name cut at the NUL.
    #[test]
    fn a_projjson_crs_with_a_nul_in_its_name_is_read() {
        // EPSG:32631's PROJ 9.8.1 PROJJSON without its code, so that it is read through WKT.
        let data: serde_json::Value = serde_json::from_str(include_str!("../../terrio-crs/tests/data/wkt1_proj_reads.json")).unwrap();
        let mut v: serde_json::Value = serde_json::from_str(data["projjson"]["projjson"].as_str().unwrap()).unwrap();
        v.as_object_mut().unwrap().remove("id");
        let plain = v.to_string();
        v["name"] = "WGS\0 84 / UTM zone 31N".into();
        let text = v.to_string();
        assert!(text.contains(r"WGS\u0000 84"), "{text}");
        let (nul, plain) = (super::crs_of(&text), super::crs_of(&plain));
        assert!(plain.to_proj4().is_some());
        assert_eq!(nul.to_proj4(), plain.to_proj4());
        // Read through the WKT 1 built from it, not as PROJJSON text.
        assert!(nul.wkt.as_deref().is_some_and(|w| w.starts_with("PROJCS[\"WGS\",")), "{:?}", nul.wkt);
    }

    #[test]
    fn resolve_href_keeps_url_origin_and_s3_bucket_on_parent_segments() {
        assert_eq!(
            resolve_href("https://trusted.example/a/item.json", "../../attacker.example/evil.tif"),
            "https://trusted.example/attacker.example/evil.tif"
        );
        assert_eq!(resolve_href("s3://my-bucket/a/item.json", "../../other-bucket/secret.tif"), "s3://my-bucket/other-bucket/secret.tif");
        assert_eq!(resolve_href("https://trusted.example/a/item.json", "?x=1"), "https://trusted.example/a/item.json?x=1");
        assert_eq!(resolve_href("https://trusted.example/a/item.json", "#frag"), "https://trusted.example/a/item.json#frag");
        assert_eq!(resolve_href("https://trusted.example/a/item.json", ""), "https://trusted.example/a/item.json");
        assert_eq!(resolve_href("https://trusted.example/a/b/item.json", "../c.tif?x=1"), "https://trusted.example/a/c.tif?x=1");
        // An empty or fragment-only href keeps the base's query; its own query replaces it.
        assert_eq!(resolve_href("https://host/items?collection=x", "#section"), "https://host/items?collection=x#section");
        assert_eq!(resolve_href("https://host/items?collection=x#old", ""), "https://host/items?collection=x");
        assert_eq!(resolve_href("https://host/items?collection=x", "?page=2"), "https://host/items?page=2");
        // Empty segments of the base path are kept.
        assert_eq!(resolve_href("s3://bucket/a//item.json", "data.tif"), "s3://bucket/a//data.tif");
        assert_eq!(resolve_href("https://host/item.json", "data.tif"), "https://host/data.tif");
    }

    #[test]
    fn resolve_href_handles_windows_mixed_and_verbatim_paths() {
        assert_eq!(resolve_href(r"C:/runs/unit\out\c.vrt", "../library/a.tif"), "C:/runs/unit/library/a.tif");
        assert_eq!(resolve_href(r"C:\runs\unit\out\c.vrt", r"..\library\a.tif"), "C:/runs/unit/library/a.tif");
        assert_eq!(resolve_href(r"C:/runs/c.vrt", "../../outside.tif"), "C:/outside.tif");
        assert_eq!(resolve_href(r"\\?\C:\runs\unit\out\c.vrt", "../library/a.tif"), r"\\?\C:\runs\unit\library\a.tif");
        assert_eq!(resolve_href(r"\\server\share\unit\out\c.vrt", "../library/a.tif"), r"\\server\share\unit\library\a.tif");
        assert_eq!(resolve_href(r"\\server\share\out\c.vrt", "../../outside.tif"), r"\\server\share\outside.tif");
        assert_eq!(resolve_href(r"C:/runs/unit\c.vrt", r"D:\other\a.tif"), r"D:\other\a.tif");
        // Empty and `.` segments of the base are not directories for `..` to leave.
        assert_eq!(resolve_href(r"C:\runs\unit\out\\c.vrt", "../library/a.tif"), "C:/runs/unit/library/a.tif");
        assert_eq!(resolve_href(r"C:\runs\.\out\c.vrt", "../../a.tif"), "C:/a.tif");
        // A rooted href without a drive is relative to the root of the base's drive.
        assert_eq!(resolve_href(r"C:/runs/unit\c.vrt", r"\data\a.tif"), "C:/data/a.tif");
        assert_eq!(resolve_href(r"C:/runs/c.vrt", r"\..\..\x.tif"), "C:/x.tif");
        // `..` inside the base collapses before the href is applied.
        assert_eq!(resolve_href(r"C:\runs\a\..\b\c.vrt", "../../x.tif"), "C:/x.tif");
        // A drive followed by two slashes is a path, not a URL.
        assert_eq!(resolve_href(r"C://runs//unit\out\c.vrt", "a.tif"), "C:/runs/unit/out/a.tif");
        assert_eq!(resolve_href("C://runs//out//c.vrt", "../../../a.tif"), "C:/a.tif");
    }

    #[test]
    fn resolve_href_starts_rooted_hrefs_at_the_share_or_verbatim_volume() {
        assert_eq!(resolve_href(r"\\server\share\unit\c.vrt", r"\data\a.tif"), r"\\server\share\data\a.tif");
        assert_eq!(resolve_href(r"\\?\C:\runs\c.vrt", r"\data\a.tif"), r"\\?\C:\data\a.tif");
        assert_eq!(resolve_href(r"\\?\UNC\server\share\unit\c.vrt", r"\data\a.tif"), r"\\?\UNC\server\share\data\a.tif");
    }

    #[test]
    fn resolve_href_skips_dot_and_empty_segments_of_verbatim_bases() {
        assert_eq!(resolve_href(r"\\?\C:\runs\.\out\c.vrt", "../../a.tif"), r"\\?\C:\a.tif");
        assert_eq!(resolve_href(r"\\?\C:\runs\\out\c.vrt", "../../a.tif"), r"\\?\C:\a.tif");
    }

    #[test]
    fn resolve_href_leaves_the_only_directory_of_a_relative_base() {
        assert_eq!(resolve_href("out/c.vrt", "../x.tif"), "x.tif");
        assert_eq!(resolve_href("out/c.vrt", "../../x.tif"), "../x.tif");
        assert_eq!(resolve_href("../c.vrt", "../x.tif"), "../../x.tif");
    }

    #[test]
    fn resolve_href_stays_under_the_root_of_a_rooted_base() {
        assert_eq!(resolve_href("/c.vrt", "../x.tif"), "/x.tif");
        assert_eq!(resolve_href("/c.vrt", "../../x.tif"), "/x.tif");
        assert_eq!(resolve_href("/tmp/c.vrt", "../../x.tif"), "/x.tif");
        assert_eq!(resolve_href("/tmp//dir/./c.vrt", "../a.tif"), "/tmp/a.tif");
    }

    #[cfg(windows)]
    #[test]
    fn resolve_href_treats_drive_less_rooted_paths_as_rooted_on_windows() {
        assert_eq!(resolve_href(r"\runs\c.vrt", "../x.tif"), "/x.tif");
        assert_eq!(resolve_href(r"\runs\c.vrt", "../../x.tif"), "/x.tif");
        assert_eq!(resolve_href("out/c.vrt", r"\data\a.tif"), "/data/a.tif");
    }

    #[cfg(not(windows))]
    #[test]
    fn resolve_href_keeps_windows_form_hrefs_under_a_posix_base() {
        assert_eq!(resolve_href("/tmp/doc/c.vrt", "C:/a.tif"), "/tmp/doc/C:/a.tif");
        assert_eq!(resolve_href("/tmp/doc/c.vrt", r"\\server\share\a.tif"), r"/tmp/doc/\\server\share\a.tif");
        assert_eq!(resolve_href("/tmp/doc/c.vrt", r"\data\a.tif"), r"/tmp/doc/\data\a.tif");
    }

    #[cfg(windows)]
    #[test]
    fn resolve_href_clamps_forward_slash_unc_bases_at_the_share() {
        assert_eq!(resolve_href("//server/share/out/c.vrt", "../../x.tif"), r"\\server\share\x.tif");
        assert_eq!(resolve_href("//server/share/unit/out/c.vrt", "../library/a.tif"), r"\\server\share\unit\library\a.tif");
    }

    #[cfg(not(windows))]
    #[test]
    fn resolve_href_preserves_unix_backslashes_in_posix_paths() {
        assert_eq!(resolve_href(r"/tmp/dir\name/sub/c.vrt", "../a.tif"), r"/tmp/dir\name/a.tif");
        assert_eq!(resolve_href(r"/tmp/a\b.vrt", "x.tif"), "/tmp/x.tif");
    }
}
