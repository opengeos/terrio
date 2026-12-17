// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! Read-only OGC API Features with a transport-independent request/response reader.
//! Written to OGC API Features Part 1/2, using GDAL 3.13.3 as a behavior reference.
//! This is an original implementation; no GDAL code is translated here.
//! Native callers use the existing synchronous HTTP transport; WebAssembly supplies fetch.

use crate::crs::SpatialRef;
use crate::formats::VectorDriver;
use crate::{Error, FieldDef, FieldType, FieldValue, Layer, Result, VectorDataset, VectorOpenOptions};
use serde_json::{Value, json};
use std::collections::HashSet;

const CRS84: &str = "http://www.opengis.net/def/crs/OGC/1.3/CRS84";
const RESPONSE_CAP: usize = 16 << 20;
// Covers retained JSON Values, the temporary serialized collection and decoder
// buffers. Per-field typed workspace is added separately by check_memory.
const JSON_MEMORY_FACTOR: usize = 32;

/// Options shared by native Rust, CLI/MCP, Python and JavaScript's fetch adapter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OapifOpenOptions {
    /// Requested feature page size (default 1000). A server can return smaller pages.
    pub page_size: usize,
    /// Temporal filter, in the OGC datetime parameter syntax.
    pub datetime: Option<String>,
    /// Explicit advertised CRS, or None to use storageCRS/CRS84.
    pub crs: Option<String>,
    /// Preferred advertised CRS, falling back to storageCRS/CRS84 when unavailable.
    pub preferred_crs: Option<String>,
    /// Whether non-CRS84 coordinates are already in GIS X/Y order.
    pub gis_friendly: bool,
    /// Ignore advertised JSON schemas and infer fields from all received pages.
    pub ignore_schema: bool,
    /// Conservative JSON workspace budget (default 1 GiB), including all response bytes × 32,
    /// so the default admits about 32 MiB of cumulative response bodies. Bytes across all
    /// collections are charged even after decoding; this is an aggregate work budget, not
    /// current heap usage.
    pub max_vector_bytes: usize,
    /// Maximum HTTP pages, including discovery and schemas (default 10000).
    pub max_pages: usize,
    /// Service URL when the dataset name is the bare OAPIF: prefix.
    pub url: Option<String>,
    pub(crate) configured: bool,
}
impl Default for OapifOpenOptions {
    fn default() -> Self {
        Self {
            page_size: 1000,
            datetime: None,
            crs: None,
            preferred_crs: None,
            gis_friendly: false,
            ignore_schema: false,
            max_vector_bytes: 1 << 30,
            max_pages: 10000,
            url: None,
            configured: false,
        }
    }
}
impl OapifOpenOptions {
    /// GDAL-style PAGE_SIZE, DATETIME, CRS, PREFERRED_CRS, SERVER_FEATURE_AXIS_ORDER,
    /// IGNORE_SCHEMA and URL; OAPIF_MAX_VECTOR_BYTES and OAPIF_MAX_PAGES set budgets.
    pub fn set(&mut self, key: &str, value: &str) -> Result<bool> {
        let positive = || {
            value
                .parse::<usize>()
                .ok()
                .filter(|n| *n > 0)
                .ok_or_else(|| Error::InvalidArgument(format!("{key} must be a positive integer")))
        };
        match key.to_ascii_uppercase().as_str() {
            "PAGE_SIZE" | "OAPIF_PAGE_SIZE" => self.page_size = positive()?,
            "DATETIME" => self.datetime = Some(value.into()),
            "CRS" => self.crs = Some(value.into()),
            "PREFERRED_CRS" => self.preferred_crs = Some(value.into()),
            "IGNORE_SCHEMA" => self.ignore_schema = crate::tiles::parse_bool(value)?,
            "SERVER_FEATURE_AXIS_ORDER" => {
                self.gis_friendly = match value.to_ascii_uppercase().as_str() {
                    "GIS_FRIENDLY" => true,
                    "AUTHORITY_COMPLIANT" => false,
                    _ => {
                        return Err(Error::InvalidArgument("SERVER_FEATURE_AXIS_ORDER must be GIS_FRIENDLY or AUTHORITY_COMPLIANT".into()));
                    }
                }
            }
            "OAPIF_MAX_VECTOR_BYTES" => self.max_vector_bytes = positive()?,
            "OAPIF_MAX_PAGES" => self.max_pages = positive()?,
            "URL" => self.url = Some(value.into()),
            _ => return Ok(false),
        }
        self.configured = true;
        Ok(true)
    }
    pub(crate) fn validate_source(&self, path: &str) -> Result<()> {
        if service_target(path).is_none() && self != &Self::default() {
            return Err(Error::InvalidArgument("OAPIF open options require an OAPIF: source".into()));
        }
        Ok(())
    }
}

#[cfg(not(remote))]
pub(crate) fn transport_required() -> Error {
    if cfg!(target_arch = "wasm32") {
        Error::Unsupported("OAPIF in WebAssembly requires openOapif or a transport for oapif::Reader".into())
    } else {
        Error::disabled("remote")
    }
}

/// The public metadata of one collection, without requesting its features.
#[derive(Debug, Clone)]
pub struct Collection {
    /// Stable collection identifier, also its layer name.
    pub id: String,
    /// Advertised human-readable title.
    pub title: Option<String>,
    /// CRS of coordinates returned by this reader, normalized to GIS X/Y order.
    pub crs: SpatialRef,
    /// Advertised extent in CRS84, when available.
    pub wgs84_extent: Option<[f64; 4]>,
    items: String,
    schema: Option<String>,
    crs_uri: String,
    swap: bool,
    crs_error: Option<String>,
}

/// One bounded GET request. Call [`Reader::accept_response`] once its body arrives.
#[derive(Debug, Clone)]
pub struct Request {
    /// Request URL. It may contain caller-supplied authentication; do not log it.
    pub url: String,
    /// HTTP Accept header for JSON content negotiation.
    pub accept: &'static str,
    /// Maximum response bytes. Transports should enforce this while streaming.
    pub byte_limit: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Phase {
    Discover,
    Schema,
    Items,
    Done,
}

/// Portable OAPIF reader. Requests are sequential and pagination follows rel=next links.
/// Same-origin links/redirects, response counts and JSON workspace are bounded.
/// Numeric/string feature IDs and every observed field are retained across pages.
pub struct Reader {
    options: VectorOpenOptions,
    origin: (String, String),
    initial: String,
    phase: Phase,
    request: Option<Request>,
    visited: HashSet<(usize, Phase, String)>,
    requests: usize,
    bytes: usize,
    metadata_only: bool,
    collections: Vec<Collection>,
    collection_ids: HashSet<String>,
    index: usize,
    features: Vec<Value>,
    ids: HashSet<String>,
    retained_cells: usize,
    initial_offset: usize,
    fields: Vec<FieldDef>,
    string_fields: HashSet<String>,
    layers: Vec<Layer>,
    /// The OGR types of the list fields of the layers read, by layer name.
    list_types: super::geojson::ListTypes,
}
impl Reader {
    /// Opens a landing page, collection listing, individual collection, or items URL.
    pub fn new(url: &str, options: &VectorOpenOptions) -> Result<Self> {
        Self::start(url, options, false)
    }
    /// Discovers collections without fetching schema or feature pages.
    pub fn metadata(url: &str, options: &VectorOpenOptions) -> Result<Self> {
        Self::start(url, options, true)
    }
    fn start(url: &str, options: &VectorOpenOptions, metadata_only: bool) -> Result<Self> {
        let url = service_target(url).unwrap_or(url);
        let url = if url.is_empty() { options.oapif.url.as_deref().unwrap_or("") } else { url };
        let url = url.split('#').next().unwrap_or(url);
        let origin = crate::vfs::url_origin(url)
            .filter(|(scheme, host)| matches!(scheme.as_str(), "http" | "https") && !host.is_empty())
            .ok_or_else(|| Error::InvalidArgument("OAPIF requires an HTTP(S) service URL".into()))?;
        crate::formats::check_driver_allowed("OAPIF", "OAPIF:", crate::formats::Kind::Vector)?;
        let o = &options.oapif;
        if o.page_size == 0 || o.max_pages == 0 || o.max_vector_bytes < JSON_MEMORY_FACTOR {
            return Err(Error::InvalidArgument("OAPIF page size, page budget and JSON workspace budget must be positive".into()));
        }
        if o.crs.is_some() && o.preferred_crs.is_some() {
            return Err(Error::InvalidArgument("CRS and PREFERRED_CRS are mutually exclusive".into()));
        }
        if options.spatial_filter.is_some_and(|(a, b, c, d)| [a, b, c, d].iter().any(|n| !n.is_finite()) || a > c || b > d) {
            return Err(Error::InvalidArgument("OAPIF bbox must be finite with ordered bounds".into()));
        }
        let mut options = options.clone();
        let mut initial_offset = 0;
        if let Some(query) = split_url(url).1 {
            for pair in query.split('&') {
                let Some((key, val)) = pair.split_once('=') else { continue };
                let key = crate::vfs::decode_query_component(key).to_ascii_lowercase();
                let val = crate::vfs::decode_query_component(val);
                if key == "offset" && split_url(url).0.trim_end_matches('/').ends_with("/items") {
                    initial_offset = val.parse().map_err(|_| invalid("URL offset must be a nonnegative integer"))?;
                }
                if key == "crs" {
                    if options.oapif.crs.is_some() || options.oapif.preferred_crs.is_some() {
                        return Err(invalid("use either a URL crs or a CRS/PREFERRED_CRS option"));
                    }
                    options.oapif.crs = Some(val.into_owned());
                }
            }
        }
        let mut reader = Self {
            options,
            origin,
            initial: url.into(),
            phase: Phase::Discover,
            request: None,
            visited: HashSet::new(),
            requests: 0,
            bytes: 0,
            metadata_only,
            collections: Vec::new(),
            collection_ids: HashSet::new(),
            index: 0,
            features: Vec::new(),
            ids: HashSet::new(),
            retained_cells: 0,
            initial_offset,
            fields: Vec::new(),
            string_fields: HashSet::new(),
            layers: Vec::new(),
            list_types: Vec::new(),
        };
        let (path, query) = split_url(url);
        let first = if path.trim_end_matches('/').ends_with("/items") {
            let parent = path.trim_end_matches('/').trim_end_matches("/items");
            without_query(
                &format!("{parent}{}", query.map(|q| format!("?{q}")).unwrap_or_default()),
                &["limit", "offset", "bbox", "datetime", "crs", "bbox-crs"],
            )
        } else {
            url.into()
        };
        reader.schedule(first, Phase::Discover)?;
        Ok(reader)
    }
    /// The next request, or None when the complete result is ready.
    pub fn next_request(&self) -> Option<&Request> {
        self.request.as_ref()
    }
    /// Discovered collection metadata; complete once metadata discovery finishes.
    pub fn collections(&self) -> &[Collection] {
        &self.collections
    }
    /// Parses one response and advances the request state. Resource refusals are terminal.
    pub fn accept_response(&mut self, body: &[u8]) -> Result<()> {
        let request = self.request.take().ok_or_else(|| invalid("unexpected response after completion"))?;
        if body.len() > request.byte_limit {
            return Err(limited("response exceeds its byte budget"));
        }
        self.bytes = self.bytes.checked_add(body.len()).ok_or_else(|| limited("response byte counter overflow"))?;
        self.check_memory(0)?;
        let value: Value = serde_json::from_slice(body).map_err(|_| invalid("response is not valid JSON"))?;
        if !value.is_object() {
            return Err(invalid("response must be a JSON object"));
        }
        match self.phase {
            Phase::Discover => self.discover(&value, &request.url),
            Phase::Schema => {
                self.fields = schema_fields_with_strings(&value, &mut self.string_fields)?;
                self.begin_items()
            }
            Phase::Items => self.items(value, &request.url),
            Phase::Done => Err(invalid("unexpected response after completion")),
        }
    }
    /// Accepts a response after a same-origin redirect, resolving relative links against
    /// the effective URL. Use `accept_response` for transports that refuse redirects.
    pub fn accept_response_from(&mut self, body: &[u8], effective_url: &str) -> Result<()> {
        let effective_url = effective_url.split('#').next().unwrap_or(effective_url);
        let request = self.request.as_mut().ok_or_else(|| invalid("unexpected response after completion"))?;
        if request.url != effective_url {
            if crate::vfs::url_origin(effective_url).as_ref() != Some(&self.origin) {
                return Err(invalid("cross-origin redirect is unsupported"));
            }
            if !self.visited.insert((self.index, self.phase, effective_url.into())) {
                return Err(invalid("redirect returns to a previously read service page"));
            }
            if self.phase == Phase::Items {
                let asked = request.url.clone();
                self.check_filters(&asked, effective_url, "redirect")?;
            }
            let request = self.request.as_mut().ok_or_else(|| invalid("unexpected response after completion"))?;
            request.url = effective_url.into();
        }
        self.accept_response(body)
    }

    /// Returns the completed vector dataset. Metadata readers return no materialized layers.
    pub fn finish(self) -> Result<VectorDataset> {
        if self.phase != Phase::Done || self.request.is_some() {
            return Err(invalid("service reader has pending requests"));
        }
        Ok(VectorDataset::new(self.layers, VectorDriver::OAPIF).with_list_types(self.list_types))
    }
    /// Rejects a follow-up items URL whose CRS or query filters differ from `source`.
    fn check_filters(&self, source: &str, target: &str, what: &str) -> Result<()> {
        if has_query(source, "crs") && !has_query(target, "crs") {
            return Err(invalid(format!("{what} drops the requested crs")));
        }
        if let Some(query) = split_url(target).1 {
            for pair in query.split('&') {
                let Some((key, val)) = pair.split_once('=') else { continue };
                if crate::vfs::decode_query_component(key).eq_ignore_ascii_case("crs") {
                    let asked = crate::vfs::decode_query_component(val);
                    let c = &self.collections[self.index];
                    if is_crs84(&asked) != is_crs84(&c.crs_uri) || !SpatialRef::parse_literal(&asked).is_ok_and(|crs| crs.same_as(&c.crs)) {
                        return Err(invalid(format!("{what} changes the collection CRS")));
                    }
                }
            }
        }

        for key in ["datetime", "bbox", "bbox-crs"] {
            let wanted =
                query_parameter(source, key).or_else(|| (key == "bbox-crs" && has_query(source, "bbox")).then(|| CRS84.to_owned()));
            if wanted.is_none() && key != "bbox-crs" && has_query(target, key) {
                return Err(invalid(format!("{what} adds a {key} the request did not set")));
            }
            if let Some(wanted) = wanted {
                let actual = query_parameter(target, key).or_else(|| (key == "bbox-crs").then(|| CRS84.to_owned()));
                let same = actual.is_some_and(|actual| match key {
                    "bbox" => {
                        let parse = |text: &str| text.split(',').map(str::parse::<f64>).collect::<std::result::Result<Vec<_>, _>>();
                        match (parse(&wanted), parse(&actual)) {
                            (Ok(a), Ok(b)) => a == b && a.iter().all(|v| v.is_finite()),
                            _ => false,
                        }
                    }
                    "bbox-crs" => {
                        is_crs84(&wanted) == is_crs84(&actual)
                            && SpatialRef::parse_literal(&wanted)
                                .is_ok_and(|a| SpatialRef::parse_literal(&actual).is_ok_and(|b| a.same_as(&b)))
                    }
                    _ => actual == wanted,
                });
                if !same {
                    return Err(invalid(format!("{what} changes the requested {key}")));
                }
            }
        }
        Ok(())
    }
    fn check_memory(&self, cells: usize) -> Result<()> {
        let estimate = self.bytes.saturating_mul(JSON_MEMORY_FACTOR).saturating_add(self.cell_bytes(cells));
        if estimate > self.options.oapif.max_vector_bytes {
            return Err(limited("cumulative response and typed-cell work budget exceeds OAPIF_MAX_VECTOR_BYTES"));
        }
        Ok(())
    }
    fn cell_bytes(&self, cells: usize) -> usize {
        self.retained_cells.saturating_add(cells).saturating_mul(std::mem::size_of::<FieldValue>()).saturating_mul(2)
    }
    fn schedule(&mut self, mut url: String, phase: Phase) -> Result<()> {
        if let Some(fragment) = url.find('#') {
            url.truncate(fragment);
        }
        if crate::vfs::url_origin(&url).as_ref() != Some(&self.origin) {
            return Err(invalid("cross-origin service links are unsupported; open the linked service explicitly"));
        }
        if !self.visited.insert((self.index, phase, url.clone())) {
            return Err(invalid("service links form a pagination/discovery cycle"));
        }
        self.requests += 1;
        if self.requests > self.options.oapif.max_pages {
            return Err(limited("service exceeds OAPIF_MAX_PAGES"));
        }
        let remaining = self.options.oapif.max_vector_bytes.saturating_sub(self.cell_bytes(0)) / JSON_MEMORY_FACTOR;
        let remaining = remaining.saturating_sub(self.bytes);
        if remaining == 0 {
            return Err(limited("cumulative response and typed-cell work budget exceeds OAPIF_MAX_VECTOR_BYTES"));
        }
        self.phase = phase;
        self.request = Some(Request {
            url,
            accept: if phase == Phase::Items { "application/geo+json, application/json" } else { "application/json" },
            byte_limit: remaining.min(RESPONSE_CAP),
        });
        Ok(())
    }
    fn follow(&self, base: &str, href: &str) -> String {
        let mut resolved = resolve(base, href);
        if let Some(fragment) = resolved.find('#') {
            resolved.truncate(fragment);
        }
        // Preserve caller-supplied query selectors/authentication on this origin, without
        // overriding explicit links or leaking them to another origin.
        if crate::vfs::url_origin(&resolved).as_ref() != Some(&self.origin) {
            return resolved;
        }
        if let Some(query) = split_url(&self.initial).1 {
            for pair in query.split('&').filter(|s| !s.is_empty()) {
                let key = crate::vfs::decode_query_component(pair.split('=').next().unwrap_or(""));
                if ["limit", "offset", "bbox", "datetime", "crs", "bbox-crs"].iter().any(|k| key.eq_ignore_ascii_case(k)) {
                    continue;
                }
                if !has_query(&resolved, &key) {
                    resolved.push(if resolved.contains('?') { '&' } else { '?' });
                    resolved.push_str(pair);
                }
            }
        }
        resolved
    }
    fn discover(&mut self, value: &Value, source: &str) -> Result<()> {
        if value.get("type").and_then(Value::as_str) == Some("Feature") {
            return Err(invalid("single-feature URLs are unsupported; open the collection items URL"));
        }
        if let Some(collections) = value.get("collections").and_then(Value::as_array) {
            for entry in collections {
                self.add_collection(entry, source, true)?;
            }
            if let Some(href) = link(value, "next", false) {
                return self.schedule(self.follow(source, href), Phase::Discover);
            }
        } else if let Some(href) = link(value, "data", false) {
            return self.schedule(self.follow(source, href), Phase::Discover);
        } else if value.get("id").is_some() {
            self.add_collection(value, source, false)?;
        } else if self.requests == 1 {
            return self.schedule(append_path(source, "collections"), Phase::Discover);
        } else {
            return Err(invalid("response has no OGC API collection metadata"));
        }
        for wanted in &self.options.layers {
            if !self.collection_ids.contains(wanted) {
                return Err(invalid(format!("collection '{wanted}' was not advertised")));
            }
        }
        if !self.options.layers.is_empty() {
            let wanted: HashSet<&str> = self.options.layers.iter().map(String::as_str).collect();
            self.collections.retain(|c| wanted.contains(c.id.as_str()));
        }
        if self.metadata_only {
            self.phase = Phase::Done;
            return Ok(());
        }
        self.begin_collection()
    }
    fn add_collection(&mut self, value: &Value, source: &str, listing: bool) -> Result<()> {
        let id = value
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| invalid("collection has no nonempty string id"))?;
        if !self.collection_ids.insert(id.into()) {
            return Err(invalid("collection listing repeats an identifier"));
        }
        if matches!(id, "." | "..") {
            return Err(invalid("collection id cannot be a dot path segment"));
        }
        let base = if listing { append_path(split_url(source).0, &encode(id)) } else { source.into() };
        let items = link(value, "items", true)
            .map(|href| self.follow(source, href))
            .unwrap_or_else(|| self.follow(source, &append_path(&base, "items")));
        let schema = if self.options.oapif.ignore_schema { None } else { schema_link(value).map(|href| self.follow(source, href)) };
        let (crs_uri, crs, swap, crs_error) = match select_crs(value, &self.options.oapif) {
            Ok((uri, crs, swap)) => (uri, crs, swap, None),
            Err(error) => (String::new(), SpatialRef::default(), false, Some(error.to_string())),
        };
        let bbox = value.pointer("/extent/spatial/bbox/0").and_then(Value::as_array);
        let extent_crs = value.pointer("/extent/spatial/crs").and_then(Value::as_str).unwrap_or(CRS84);
        let wgs84_extent = if is_crs84(extent_crs) {
            bbox.and_then(|b| {
                let indexes = match b.len() {
                    4 => [0, 1, 2, 3],
                    6 => [0, 1, 3, 4],
                    _ => return None,
                };
                let a = indexes.map(|i| b[i].as_f64());
                Some([a[0]?, a[1]?, a[2]?, a[3]?])
            })
            .filter(|b| b.iter().all(|v| v.is_finite()) && b[0] <= b[2] && b[1] <= b[3])
        } else {
            None
        };
        self.collections.push(Collection {
            id: id.into(),
            title: value.get("title").and_then(Value::as_str).map(str::to_owned),
            crs,
            wgs84_extent,
            items,
            schema,
            crs_uri,
            swap,
            crs_error,
        });
        Ok(())
    }
    fn begin_collection(&mut self) -> Result<()> {
        // A zero-feature catalog does not need schemas or items. Iterate rather than
        // recursively entering the next collection for every empty layer.
        while self.options.max_features == Some(0) && self.index < self.collections.len() {
            if let Some(error) = &self.collections[self.index].crs_error {
                return Err(Error::InvalidData(error.clone()));
            }
            self.features.clear();
            self.fields.clear();
            self.string_fields.clear();
            self.end_collection()?;
        }
        if self.index == self.collections.len() {
            self.phase = Phase::Done;
            return Ok(());
        }
        if let Some(error) = &self.collections[self.index].crs_error {
            return Err(Error::InvalidData(error.clone()));
        }
        self.features.clear();
        self.ids.clear();
        self.fields.clear();
        self.string_fields.clear();
        if let Some(url) = self.collections[self.index].schema.clone() { self.schedule(url, Phase::Schema) } else { self.begin_items() }
    }
    fn begin_items(&mut self) -> Result<()> {
        let c = &self.collections[self.index];
        let mut url = c.items.clone();
        if let Some(query) = split_url(&self.initial).1 {
            for pair in query.split('&') {
                if let Some((key, value)) = pair.split_once('=') {
                    let key = crate::vfs::decode_query_component(key).to_ascii_lowercase();
                    if ["bbox", "datetime", "crs", "bbox-crs"].contains(&key.as_ref())
                        || (key == "offset" && split_url(&self.initial).0.trim_end_matches('/').ends_with("/items"))
                    {
                        url = query_value(&url, &key, &crate::vfs::decode_query_component(value));
                    }
                }
            }
        }
        let stop = self.options.max_features.map(|n| n.saturating_add(self.options.skip_features));
        let limit = stop.map_or(self.options.oapif.page_size, |n| n.min(self.options.oapif.page_size));
        url = query_value(&url, "limit", &limit.to_string());
        if has_query(&url, "crs") || !is_crs84(&c.crs_uri) {
            url = query_value(&url, "crs", &c.crs_uri);
        }
        if let Some(datetime) = &self.options.oapif.datetime {
            url = query_value(&url, "datetime", datetime);
        }
        if let Some((a, b, d, e)) = self.options.spatial_filter {
            let bounds = if c.swap { [b, a, e, d] } else { [a, b, d, e] };
            url = query_value(&url, "bbox", &bounds.iter().map(f64::to_string).collect::<Vec<_>>().join(","));
            url = if is_crs84(&c.crs_uri) { without_query(&url, &["bbox-crs"]) } else { query_value(&url, "bbox-crs", &c.crs_uri) };
        }
        self.schedule(url, Phase::Items)
    }
    fn items(&mut self, mut value: Value, source: &str) -> Result<()> {
        if value.get("type").and_then(Value::as_str) != Some("FeatureCollection") {
            return Err(invalid("items response is not a GeoJSON FeatureCollection"));
        }
        let next = link(&value, "next", true).map(|href| {
            let mut next = self.follow(source, href);
            if let Some(query) = split_url(source).1 {
                for pair in query.split('&') {
                    let key = crate::vfs::decode_query_component(pair.split('=').next().unwrap_or(""));
                    if ["bbox", "datetime", "crs", "bbox-crs", "limit"].contains(&key.as_ref()) && !has_query(&next, &key) {
                        next.push(if next.contains('?') { '&' } else { '?' });
                        next.push_str(pair);
                    }
                }
            }
            next
        });
        let matched = value.get("numberMatched").and_then(Value::as_u64);
        let returned = value.get("numberReturned").and_then(Value::as_u64);
        let page =
            value.get_mut("features").and_then(Value::as_array_mut).ok_or_else(|| invalid("items response has no features array"))?;
        if returned.is_some_and(|n| n != page.len() as u64) {
            return Err(invalid("numberReturned differs from the page feature count"));
        }
        for feature in page.iter() {
            if feature.get("type").and_then(Value::as_str) != Some("Feature") {
                return Err(invalid("items array contains a non-Feature value"));
            }
            if let Some(id) = feature.get("id").filter(|id| !id.is_null()) {
                if !(id.is_string() || id.is_i64() || id.is_u64()) {
                    return Err(invalid("feature id must be a string or integer"));
                }
                if !self.ids.insert(id.to_string()) {
                    return Err(invalid("service repeats a feature identifier across pages"));
                }
            }
        }
        self.features.append(page);
        let stop = self.options.max_features.map(|n| n.saturating_add(self.options.skip_features));
        if stop.is_some_and(|n| self.features.len() >= n) {
            return self.end_collection();
        }
        if let Some(next) = next {
            self.check_filters(source, &next, "next page")?;
            return self.schedule(next, Phase::Items);
        }
        if matched.is_some_and(|n| n > self.features.len().saturating_add(self.initial_offset) as u64) {
            return Err(invalid("service reports more matching features without a next link"));
        }
        self.end_collection()
    }
    fn end_collection(&mut self) -> Result<()> {
        let c = &self.collections[self.index];
        let mut fields: HashSet<String> = self.fields.iter().map(|f| f.name.clone()).collect();
        for feature in &self.features {
            if let Some(properties) = feature.get("properties").and_then(Value::as_object) {
                fields.extend(properties.keys().cloned());
            }
        }
        self.check_memory(self.features.len().saturating_mul(fields.len().saturating_add(2)))?;
        for feature in &self.features {
            for name in &self.string_fields {
                if feature
                    .get("properties")
                    .and_then(|properties| properties.get(name))
                    .is_some_and(|value| !value.is_null() && !value.is_string())
                {
                    return Err(invalid("feature property disagrees with its advertised string schema"));
                }
            }
        }
        // GeoJSON's shared decoder flattens nested properties. Preserve their complete
        // JSON value as text here, so the advertised top-level schema remains meaningful. A
        // property whose arrays and objects are all arrays of scalars stays as it is: the decoder
        // types it as GDAL's OAPIF driver (its GeoJSON reader) does, as a list of integers, 64-bit
        // integers, reals, strings or booleans (`VectorDataset::list_types`), or JSON.
        let flat = |v: &Value| v.as_array().is_some_and(|a| a.iter().all(|e| !e.is_array() && !e.is_object()));
        let mut nested: HashSet<String> = HashSet::new();
        for feature in &self.features {
            if let Some(properties) = feature.get("properties").and_then(Value::as_object) {
                nested.extend(properties.iter().filter(|(_, v)| (v.is_array() || v.is_object()) && !flat(v)).map(|(k, _)| k.clone()));
            }
        }
        // A string of a property declared an array, among that JSON text, as its JSON when it
        // reads as JSON, so writers that parse the field's JSON give the string back.
        let json: HashSet<&str> = self.fields.iter().filter(|f| f.field_type == FieldType::Json).map(|f| f.name.as_str()).collect();
        for feature in &mut self.features {
            if let Some(properties) = feature.get_mut("properties").and_then(Value::as_object_mut) {
                for (name, value) in properties.iter_mut() {
                    if (value.is_array() || value.is_object()) && nested.contains(name) {
                        *value = Value::String(value.to_string());
                    } else if let Some(text) = value.as_str()
                        && nested.contains(name)
                        && json.contains(name.as_str())
                        && serde_json::from_str::<Value>(text).is_ok()
                    {
                        *value = Value::String(Value::from(text).to_string());
                    }
                }
            }
        }
        // The core model has unsigned FIDs, and its GeoJSON decoder uses a leading
        // id property for string IDs. Preserve signed IDs and conflicting properties
        // separately instead of silently losing either identifier or property data.
        let string_ids = self.features.iter().any(|f| f["id"].is_string());
        let mixed_ids = string_ids && self.features.iter().any(|f| f["id"].is_number());
        // Any source/schema id field must stay distinct from the decoder's synthetic
        // string-id column, including rows with null or absent top-level identifiers.
        let separate_ids =
            mixed_ids || (string_ids && fields.contains("id")) || self.features.iter().any(|f| f["id"].as_i64().is_some_and(|n| n < 0));
        if separate_ids {
            let mut name = "_oapif_id".to_owned();
            while fields.contains(name.as_str()) {
                name.insert(0, '_');
            }
            for feature in &mut self.features {
                if let Some(id) = feature.as_object_mut().and_then(|f| f.remove("id")).filter(|id| !id.is_null()) {
                    let text = id.to_string();
                    let properties = feature.as_object_mut().unwrap().entry("properties").or_insert_with(|| json!({}));
                    if !properties.is_object() {
                        *properties = json!({});
                    }
                    properties.as_object_mut().unwrap().insert(name.clone(), Value::String(text));
                }
            }
        }
        let doc = json!({"type":"FeatureCollection", "name":c.id, "features":std::mem::take(&mut self.features)});
        let bytes = serde_json::to_vec(&doc).map_err(|_| limited("cannot assemble feature pages"))?;
        let (layer, lists) = super::geojson::with_list_types(|| super::geojson::parse(&bytes, &c.id));
        let mut layer = layer?;
        // Fields the decoder typed as lists keep their lists: a scalar beside them is already one.
        let mut kept = nested.clone();
        kept.extend(lists.iter().flat_map(|(_, fields)| fields.iter().map(|(name, _)| name.clone())));
        self.list_types.extend(lists.into_iter().map(|(_, fields)| (layer.name.clone(), fields)));
        apply_schema(&mut layer, &self.fields, doc["features"].as_array().unwrap(), &kept)?;
        normalize_inferred_json(&mut layer, &self.fields, doc["features"].as_array().unwrap(), &kept);
        c.crs.apply_to_layer(&mut layer);
        if c.swap {
            for feature in &mut layer.features {
                if let Some(g) = &mut feature.geometry {
                    crate::vector::map_coords(g, &mut |coord| {
                        std::mem::swap(&mut coord.x, &mut coord.y);
                        Ok(())
                    })?;
                }
            }
            layer.extent = None;
        }
        self.options.keep_range(&mut layer);
        self.retained_cells = self.retained_cells.saturating_add(layer.features.len().saturating_mul(layer.schema.fields().len()));
        self.layers.push(layer);
        self.index += 1;
        if self.options.max_features == Some(0) { Ok(()) } else { self.begin_collection() }
    }
}

/// Recognizes only the explicit service prefix; ordinary GeoJSON URLs keep their I/O behavior.
pub(crate) fn service_target(path: &str) -> Option<&str> {
    path.get(..6).filter(|s| s.eq_ignore_ascii_case("OAPIF:")).map(|_| &path[6..])
}
fn invalid(message: impl std::fmt::Display) -> Error {
    Error::InvalidData(format!("OAPIF: {message}"))
}
fn limited(message: impl std::fmt::Display) -> Error {
    Error::ResourceLimit(format!("OAPIF: {message}"))
}
fn is_crs84(uri: &str) -> bool {
    uri.eq_ignore_ascii_case(CRS84) || uri.eq_ignore_ascii_case("OGC:CRS84")
}
fn split_url(url: &str) -> (&str, Option<&str>) {
    let url = url.split('#').next().unwrap_or(url);
    match url.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (url, None),
    }
}
fn resolve(base: &str, href: &str) -> String {
    if href.is_empty() {
        return base.to_string();
    }
    if href.starts_with('?') {
        return format!("{}{href}", split_url(base).0);
    }
    if href.starts_with("//") {
        return format!("{}:{href}", base.split(':').next().unwrap_or("https"));
    }
    crate::stac::resolve_href(base, href)
}
fn append_path(base: &str, segment: &str) -> String {
    let (path, query) = split_url(base);
    format!("{}/{}{}", path.trim_end_matches('/'), segment, query.map(|q| format!("?{q}")).unwrap_or_default())
}
fn encode(value: &str) -> String {
    let mut out = String::new();
    for b in value.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(char::from(b));
        } else {
            use std::fmt::Write;
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}
fn has_query(url: &str, name: &str) -> bool {
    split_url(url).1.is_some_and(|q| {
        q.split('&').any(|p| crate::vfs::decode_query_component(p.split('=').next().unwrap_or("")).eq_ignore_ascii_case(name))
    })
}
fn query_parameter(url: &str, name: &str) -> Option<String> {
    split_url(url).1?.split('&').find_map(|pair| {
        let (key, value) = pair.split_once('=')?;
        crate::vfs::decode_query_component(key).eq_ignore_ascii_case(name).then(|| crate::vfs::decode_query_component(value).into_owned())
    })
}
fn without_query(url: &str, names: &[&str]) -> String {
    let (path, query) = split_url(url);
    let pairs: Vec<&str> = query
        .unwrap_or("")
        .split('&')
        .filter(|pair| {
            let key = crate::vfs::decode_query_component(pair.split('=').next().unwrap_or(""));
            !pair.is_empty() && !names.iter().any(|name| key.eq_ignore_ascii_case(name))
        })
        .collect();
    if pairs.is_empty() { path.into() } else { format!("{path}?{}", pairs.join("&")) }
}
fn query_value(url: &str, name: &str, value: &str) -> String {
    let (path, query) = split_url(url);
    let mut pairs: Vec<String> = query
        .unwrap_or("")
        .split('&')
        .filter(|p| !p.is_empty() && !crate::vfs::decode_query_component(p.split('=').next().unwrap_or("")).eq_ignore_ascii_case(name))
        .map(str::to_owned)
        .collect();
    pairs.push(format!("{}={}", encode(name), encode(value)));
    format!("{path}?{}", pairs.join("&"))
}
fn link<'a>(value: &'a Value, rel: &str, geojson: bool) -> Option<&'a str> {
    let links = value.get("links")?.as_array()?;
    let matches = |l: &&Value| {
        l.get("href").is_some_and(Value::is_string)
            && l.get("rel")
                .and_then(Value::as_str)
                .is_some_and(|r| r == rel || r == format!("http://www.opengis.net/def/rel/ogc/1.0/{rel}"))
    };
    let preferred = if geojson { "application/geo+json" } else { "application/json" };
    links
        .iter()
        .filter(matches)
        .find(|l| {
            l.get("type")
                .and_then(Value::as_str)
                .is_some_and(|t| t.split(';').next().is_some_and(|t| t.trim().eq_ignore_ascii_case(preferred)))
        })
        .or_else(|| {
            links
                .iter()
                .filter(matches)
                .find(|l| l.get("type").and_then(Value::as_str).is_none_or(|t| t.to_ascii_lowercase().contains("json")))
        })
        .and_then(|l| l.get("href").and_then(Value::as_str))
}
fn schema_link(value: &Value) -> Option<&str> {
    value
        .get("links")?
        .as_array()?
        .iter()
        .find(|l| {
            l.get("rel").and_then(Value::as_str).is_some_and(|r| {
                r == "describedby"
                    || r == "http://www.opengis.net/def/rel/ogc/1.0/schema"
                    || r == "https://www.opengis.net/def/rel/ogc/1.0/schema"
            }) && l.get("type").and_then(Value::as_str).is_some_and(|t| t.to_ascii_lowercase().contains("json"))
        })?
        .get("href")?
        .as_str()
}
fn select_crs(value: &Value, options: &OapifOpenOptions) -> Result<(String, SpatialRef, bool)> {
    let supported: Vec<&str> = value.get("crs").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect();
    let available = |asked: &str| -> Option<&str> {
        if is_crs84(asked) {
            return Some(CRS84);
        }
        let crs = SpatialRef::parse_literal(asked).ok()?;
        supported.iter().copied().find(|s| {
            !is_crs84(s) && SpatialRef::parse_literal(s).is_ok_and(|c| c.epsg == crs.epsg && c.esri == crs.esri && c.same_as(&crs))
        })
    };
    let requested = if let Some(asked) = &options.crs {
        Some(available(asked).ok_or_else(|| invalid("requested CRS is not advertised by the collection"))?)
    } else {
        options.preferred_crs.as_deref().and_then(available)
    };
    let uri = requested.or_else(|| value.get("storageCrs").or_else(|| value.get("storageCRS")).and_then(Value::as_str)).unwrap_or(CRS84);
    let crs = SpatialRef::parse_literal(uri).map_err(|_| invalid("collection uses an unsupported CRS"))?;
    let swap = !is_crs84(uri) && !options.gis_friendly && north_first(&crs)?;
    Ok((uri.into(), crs, swap))
}
fn north_first(crs: &SpatialRef) -> Result<bool> {
    let wkt = crs.to_wkt().ok_or_else(|| invalid("cannot determine the authority axis order"))?;
    match first_axis_direction(&wkt) {
        Some(direction) if direction.eq_ignore_ascii_case("north") => Ok(true),
        Some(direction) if direction.eq_ignore_ascii_case("east") => Ok(false),
        Some(_) => Err(invalid("authority axes other than north/east are unsupported")),
        None => Ok(crs.is_geographic()),
    }
}
/// Root coordinate-system axis, ignoring commas/brackets inside quoted names.
fn first_axis_direction(wkt: &str) -> Option<&str> {
    let bytes = wkt.as_bytes();
    let (mut depth, mut quoted) = (0usize, false);
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'"' {
            quoted = !quoted;
        }
        if quoted {
            continue;
        }
        if depth == 1 && bytes.get(i..i + 5).is_some_and(|word| word.eq_ignore_ascii_case(b"AXIS[")) {
            let tail = &bytes[i + 5..];
            let mut in_name = false;
            for (offset, &b) in tail.iter().enumerate() {
                if b == b'"' {
                    in_name = !in_name;
                }
                if !in_name && b == b',' {
                    let direction = &tail[offset + 1..];
                    let end = direction.iter().position(|b| matches!(b, b',' | b']' | b'[')).unwrap_or(direction.len());
                    return std::str::from_utf8(&direction[..end]).ok().map(str::trim);
                }
                if !in_name && b == b']' {
                    return None;
                }
            }
            return None;
        }
        if b == b'[' {
            depth += 1;
        } else if b == b']' {
            depth = depth.saturating_sub(1);
        }
    }
    None
}

#[cfg(test)]
fn schema_fields(root: &Value) -> Result<Vec<FieldDef>> {
    schema_fields_with_strings(root, &mut HashSet::new())
}
fn schema_fields_with_strings(root: &Value, string_fields: &mut HashSet<String>) -> Result<Vec<FieldDef>> {
    let document = root;
    let root = resolve_ref(document, root, 0)?;
    let Some(properties) = root.get("properties").and_then(Value::as_object) else { return Ok(Vec::new()) };
    let feature_type = properties.get("type").map(|v| resolve_ref(document, v, 0)).transpose()?;
    let is_feature = properties.contains_key("geometry")
        && properties.contains_key("properties")
        && feature_type.is_some_and(|v| {
            v.get("const").and_then(Value::as_str) == Some("Feature")
                || v.get("enum").and_then(Value::as_array).is_some_and(|types| types.iter().any(|t| t.as_str() == Some("Feature")))
        });
    let properties = if is_feature {
        let nested = resolve_ref(document, &properties["properties"], 0)?;
        if let Some(nested_properties) = nested.get("properties").and_then(Value::as_object) {
            nested_properties
        } else if nested.get("type").and_then(Value::as_str).is_some_and(|kind| kind != "object") {
            properties // an explicitly scalar property named "properties" is a flat schema
        } else {
            return Ok(Vec::new()); // a Feature wrapper without usable property hints
        }
    } else {
        properties
    };
    properties
        .iter()
        .map(|(name, value)| {
            let v = resolve_ref(document, value, 0)?;
            if matches!(v.get("x-ogc-role").and_then(Value::as_str), Some("primary-geometry" | "id")) {
                return Ok(None);
            }
            let kind =
                v.get("type").and_then(|t| t.as_str().or_else(|| t.as_array()?.iter().filter_map(Value::as_str).find(|s| *s != "null")));
            let field_type = match (kind, v.get("format").and_then(Value::as_str)) {
                (Some("integer"), _) => FieldType::Integer,
                (Some("number"), _) => FieldType::Float,
                (Some("boolean"), _) => FieldType::Boolean,
                (Some("string"), Some("date")) => FieldType::Date,
                (Some("string"), Some("date-time")) => FieldType::DateTime,
                (Some("string" | "object"), _) => FieldType::Text,
                // JSON text: the list the decoder types it as (see `end_collection`), or the
                // text of an array of arrays or objects.
                (Some("array"), _) => FieldType::Json,
                _ => return Ok(None),
            };
            if kind == Some("string") {
                string_fields.insert(name.clone());
            }
            Ok(Some(FieldDef::new(name, field_type)))
        })
        .filter_map(Result::transpose)
        .collect()
}
fn resolve_ref<'a>(root: &'a Value, value: &'a Value, depth: usize) -> Result<&'a Value> {
    if depth > 32 {
        return Err(invalid("JSON schema references are recursive or too deep"));
    }
    let Some(reference) = value.get("$ref").and_then(Value::as_str) else { return Ok(value) };
    let path =
        reference.strip_prefix('#').ok_or_else(|| invalid("external JSON schema references are unsupported; use IGNORE_SCHEMA=YES"))?;
    // URI fragments preserve literal plus signs; query decoding otherwise handles
    // percent escapes before serde_json applies the JSON-pointer tilde escapes.
    let path = path.replace('+', "%2B");
    let path = crate::vfs::decode_query_component(&path);
    resolve_ref(root, root.pointer(&path).ok_or_else(|| invalid("JSON schema reference does not exist"))?, depth + 1)
}
/// Keeps a string that reads as JSON as its JSON in each field the decoder typed JSON (a string
/// next to a flat array) and no schema declares, so writers that parse the field's JSON give the
/// string back; `apply_schema` does the same for declared fields. Nested properties are already
/// their JSON text (see `end_collection`).
fn normalize_inferred_json(layer: &mut Layer, declared: &[FieldDef], raw: &[Value], nested: &HashSet<String>) {
    let fields: Vec<(usize, String)> = layer
        .schema
        .fields()
        .iter()
        .enumerate()
        .filter(|(_, f)| f.field_type == FieldType::Json && !nested.contains(&f.name) && !declared.iter().any(|d| d.name == f.name))
        .map(|(i, f)| (i, f.name.clone()))
        .collect();
    for (index, name) in fields {
        for (row, feature) in layer.features.iter_mut().enumerate() {
            let value = raw.get(row).and_then(|r| r.get("properties")).and_then(|properties| properties.get(&name));
            if let Some(s) = value.and_then(Value::as_str)
                && serde_json::from_str::<Value>(s).is_ok()
            {
                feature.attributes[index] = FieldValue::Text(Value::from(s).to_string());
            }
        }
    }
}
fn apply_schema(layer: &mut Layer, declared: &[FieldDef], raw: &[Value], nested: &HashSet<String>) -> Result<()> {
    for field in declared {
        if let Some(index) = layer.schema.fields().iter().position(|f| f.name == field.name) {
            let old_type = layer.schema.fields()[index].field_type;
            if old_type != field.field_type {
                for (row, feature) in layer.features.iter_mut().enumerate() {
                    let value = &mut feature.attributes[index];
                    if field.field_type == FieldType::Integer
                        && let Some(integer) =
                            raw[row].get("properties").and_then(|properties| properties.get(&field.name)).and_then(Value::as_i64)
                    {
                        *value = FieldValue::Integer(integer);
                        continue;
                    }
                    match (&*value, field.field_type) {
                        (FieldValue::Null, _) => {}
                        (FieldValue::Text(_), FieldType::Text) => {}
                        (FieldValue::Integer(v), FieldType::Float) => *value = FieldValue::Float(*v as f64),
                        (FieldValue::Float(v), FieldType::Integer)
                            if v.fract() == 0.0 && (i64::MIN as f64..-(i64::MIN as f64)).contains(v) =>
                        {
                            *value = FieldValue::Integer(*v as i64);
                        }
                        (FieldValue::Date(v) | FieldValue::DateTime(v), FieldType::Text) => *value = FieldValue::Text(v.clone()),
                        // A string as its own text, unless that reads as JSON: then as its JSON,
                        // so writers that parse the field's JSON give the string back. The
                        // strings of a property with nested arrays or objects are already that
                        // (see `end_collection`).
                        (_, FieldType::Json)
                            if let Some(s) =
                                raw[row].get("properties").and_then(|properties| properties.get(&field.name)).and_then(Value::as_str) =>
                        {
                            let json = !nested.contains(&field.name) && serde_json::from_str::<Value>(s).is_ok();
                            *value = FieldValue::Text(if json { Value::from(s).to_string() } else { s.to_string() });
                        }
                        // The text of an array or object (see `end_collection`).
                        (FieldValue::Text(_), FieldType::Json) => {}
                        // A number or a boolean as its JSON text.
                        (_, FieldType::Json)
                            if let Some(raw) = raw[row].get("properties").and_then(|properties| properties.get(&field.name)) =>
                        {
                            *value = FieldValue::Text(raw.to_string());
                        }
                        _ => return Err(invalid("feature property disagrees with its advertised JSON schema")),
                    }
                }
                let mut fields = layer.schema.fields().to_vec();
                fields[index] = field.clone();
                let mut schema = crate::vector::Schema::new();
                for field in fields {
                    schema.add_field(field);
                }
                layer.schema = schema;
            } else if field.field_type == FieldType::Json && !nested.contains(&field.name) {
                // Already JSON as inferred (a string next to an array): a string that reads as
                // JSON is kept as its JSON here too, so writers that parse the field's JSON give
                // the string back.
                for (row, feature) in layer.features.iter_mut().enumerate() {
                    let raw = raw[row].get("properties").and_then(|properties| properties.get(&field.name));
                    if let Some(s) = raw.and_then(Value::as_str)
                        && serde_json::from_str::<Value>(s).is_ok()
                    {
                        feature.attributes[index] = FieldValue::Text(Value::from(s).to_string());
                    }
                }
            }
        } else {
            layer.schema.add_field(field.clone());
            for feature in &mut layer.features {
                feature.attributes.push(FieldValue::Null);
            }
        }
    }
    Ok(())
}

#[cfg(remote)]
fn drive(mut reader: Reader) -> Result<Reader> {
    while let Some(request) = reader.next_request() {
        let response = crate::http::get_json_response(&request.url, request.accept, request.byte_limit as u64)?;
        reader.accept_response_from(&response.body, &response.url)?;
    }
    Ok(reader)
}

#[cfg(remote)]
pub(crate) fn open(url: &str, options: &VectorOpenOptions) -> Result<VectorDataset> {
    drive(Reader::new(url, options)?)?.finish()
}
#[cfg(remote)]
pub(crate) fn info(url: &str) -> Result<super::wfs::ServiceInfo> {
    let reader = drive(Reader::metadata(url, &Default::default())?)?;
    Ok(super::wfs::ServiceInfo {
        driver: "OAPIF".into(),
        version: "1.0".into(),
        metadata_only: true,
        layers: reader
            .collections
            .iter()
            .map(|c| super::wfs::ServiceLayerInfo {
                name: c.id.clone(),
                title: c.title.clone(),
                geometry_type: "Unknown".into(),
                feature_count: None,
                crs: crate::info::CrsSummary::new(&c.crs),
                extent: None,
                wgs84_extent: c.wgs84_extent,
                fields: Vec::new(),
            })
            .collect(),
    })
}
#[cfg(remote)]
pub(crate) fn list_layers(url: &str) -> Result<Vec<String>> {
    Ok(drive(Reader::metadata(url, &Default::default())?)?.collections.into_iter().map(|c| c.id).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn accept(reader: &mut Reader, value: Value) {
        reader.accept_response(&serde_json::to_vec(&value).unwrap()).unwrap();
    }
    fn collection(id: &str) -> Value {
        json!({"id":id,"title":"A collection","links":[{"rel":"items","type":"application/geo+json","href":format!("/collections/{id}/items")} ]})
    }
    fn feature(id: Value, properties: Value) -> Value {
        json!({"type":"Feature","id":id,"properties":properties,"geometry":{"type":"Point","coordinates":[8.,52.,3.]}})
    }
    fn page(features: Vec<Value>, next: Option<&str>) -> Value {
        json!({"type":"FeatureCollection","features":features,"links":next.map(|href|vec![json!({"rel":"next","href":href})]).unwrap_or_default()})
    }
    fn at_items(options: &VectorOpenOptions) -> Reader {
        let mut r = Reader::new("https://example.test/collections/a", options).unwrap();
        accept(&mut r, collection("a"));
        r
    }
    fn at_schema(schema: Value) -> Reader {
        let mut r = Reader::new("https://example.test/collections/a", &Default::default()).unwrap();
        let mut c = collection("a");
        c["links"].as_array_mut().unwrap().push(json!({"rel":"describedby","type":"application/schema+json","href":"/schema"}));
        accept(&mut r, c);
        accept(&mut r, schema);
        r
    }
    /// Array properties are typed as GDAL 3.13.3's OAPIF driver types them (its GeoJSON reader),
    /// with or without a schema declaring them arrays: lists of integers, 64-bit integers beyond
    /// 2^53, reals, strings and booleans, null lists, and JSON for an array that is empty first
    /// or mixes types, an object, and an array of objects.
    #[test]
    fn array_properties_keep_their_list_types() {
        use crate::ops::vector_schema::{OgrFieldSubType as S, OgrFieldType as T, OgrType};
        let big = (1i64 << 53) + 1;
        let rows = [
            json!({"ints":[1,2],"reals":[1.25],"texts":["a"],"empty":[],"big":[big],"bools":[true,false],"mixed":[1,"a"],"links":[{"a":1}]}),
            json!({"ints":null,"reals":null,"texts":null,"empty":null,"big":null,"bools":null,"mixed":null,"links":null}),
            json!({"ints":[3],"reals":[2],"texts":[],"empty":[],"big":[-big,1],"bools":[false],"mixed":[],"links":[]}),
        ];
        let array = json!({"type":"array"});
        let schema = json!({"properties":{"ints":array,"reals":array,"texts":array,"empty":array,"big":array,"bools":array,"mixed":array,"links":array}});
        for mut r in [at_items(&Default::default()), at_schema(schema)] {
            accept(&mut r, page(rows.iter().enumerate().map(|(i, p)| feature(json!(i + 1), p.clone())).collect(), None));
            let ds = r.finish().unwrap();
            let l = &ds.layers[0];
            let typed = |name: &str| ds.ogr_type(l, l.schema.field_index(name).unwrap());
            let text = |name: &str, row: usize| match &l.features[row].attributes[l.schema.field_index(name).unwrap()] {
                FieldValue::Text(t) => Some(serde_json::from_str::<Value>(t).unwrap()),
                FieldValue::Null => None,
                v => panic!("{name}: {v:?}"),
            };
            assert_eq!(typed("ints"), OgrType::new(T::IntegerList));
            assert_eq!(typed("reals"), OgrType::new(T::RealList));
            assert_eq!(typed("texts"), OgrType::new(T::StringList));
            assert_eq!(typed("big"), OgrType::new(T::Integer64List));
            assert_eq!(typed("bools"), OgrType { field_type: T::IntegerList, subtype: S::Boolean });
            for json_field in ["empty", "mixed"] {
                assert_eq!(typed(json_field), OgrType { field_type: T::String, subtype: S::Json }, "{json_field}");
            }
            assert_eq!(ds.list_types[&l.name].len(), 5);
            assert_eq!((text("ints", 0), text("ints", 1), text("ints", 2)), (Some(json!([1, 2])), None, Some(json!([3]))));
            assert_eq!(text("reals", 2), Some(json!([2.0])));
            assert_eq!(text("texts", 2), Some(json!([])));
            assert_eq!(text("big", 2), Some(json!([-big, 1])));
            assert_eq!(text("bools", 0), Some(json!([true, false])));
            assert_eq!(text("mixed", 0), Some(json!([1, "a"])));
            assert_eq!(text("links", 0), Some(json!([{"a":1}])));
        }
        // A property declared an array holding an object or a scalar keeps its text: a string's
        // own (its JSON when it reads as JSON), a date-shaped one's too, and that of a number.
        let mut r = at_schema(json!({"properties":{"tags":{"type":["array","string","null"]}}}));
        let values = [
            json!({"a":1}),
            json!("x"),
            json!("2020-01-01"),
            json!("2020-01-01T10:00:00Z"),
            json!(3),
            json!([1, 2]),
            json!("123"),
            json!("null"),
        ];
        accept(&mut r, page(values.iter().enumerate().map(|(i, v)| feature(json!(i), json!({"tags":v}))).collect(), None));
        let l = r.finish().unwrap().layers.remove(0);
        let i = l.schema.field_index("tags").unwrap();
        assert_eq!(l.schema.fields()[i].field_type, FieldType::Json);
        let texts: Vec<_> = l.features.iter().map(|f| f.attributes[i].clone()).collect();
        // A string that reads as JSON is kept as its JSON, so it is written back as a string.
        let want = [r#"{"a":1}"#, "x", "2020-01-01", "2020-01-01T10:00:00Z", "3", "[1,2]", r#""123""#, r#""null""#];
        assert_eq!(texts, want.map(|t| FieldValue::Text(t.into())));
        // The same when the field is inferred as JSON already, from a string next to an array.
        let mut r = at_schema(json!({"properties":{"tags":{"type":["array","string","null"]}}}));
        let values = [json!("123"), json!([1, 2]), json!("null"), json!("x")];
        accept(&mut r, page(values.iter().enumerate().map(|(i, v)| feature(json!(i), json!({"tags":v}))).collect(), None));
        let l = r.finish().unwrap().layers.remove(0);
        let i = l.schema.field_index("tags").unwrap();
        assert_eq!(l.schema.fields()[i].field_type, FieldType::Json);
        let texts: Vec<_> = l.features.iter().map(|f| f.attributes[i].clone()).collect();
        assert_eq!(texts, [r#""123""#, "[1,2]", r#""null""#, "x"].map(|t| FieldValue::Text(t.into())));
        // And without a schema.
        let mut r = at_schema(json!({"properties":{}}));
        accept(&mut r, page(values.iter().enumerate().map(|(i, v)| feature(json!(i), json!({"tags":v}))).collect(), None));
        let l = r.finish().unwrap().layers.remove(0);
        let i = l.schema.field_index("tags").unwrap();
        assert_eq!(l.schema.fields()[i].field_type, FieldType::Json);
        let texts: Vec<_> = l.features.iter().map(|f| f.attributes[i].clone()).collect();
        assert_eq!(texts, [r#""123""#, "[1,2]", r#""null""#, "x"].map(|t| FieldValue::Text(t.into())));
        // A string beside lists of strings is a list of one string, with or without a schema.
        for schema in [json!({"properties":{}}), json!({"properties":{"tags":{"type":["array","string"]}}})] {
            let mut r = at_schema(schema);
            let values = [json!(["a"]), json!("123")];
            accept(&mut r, page(values.iter().enumerate().map(|(i, v)| feature(json!(i), json!({"tags":v}))).collect(), None));
            let ds = r.finish().unwrap();
            let l = &ds.layers[0];
            let i = l.schema.field_index("tags").unwrap();
            assert_eq!(ds.list_types[&l.name]["tags"].field_type, crate::ops::vector_schema::OgrFieldType::StringList);
            let texts: Vec<_> = l.features.iter().map(|f| f.attributes[i].clone()).collect();
            assert_eq!(texts, [r#"["a"]"#, r#"["123"]"#].map(|t| FieldValue::Text(t.into())));
        }
    }
    #[test]
    fn schema_strings_preserve_mixed_text_dates_and_times_without_stringifying_numbers() {
        let schema = json!({"properties":{"label":{"type":"string"}}});
        let values = [json!("2020-01-01"), json!("Lake A"), json!("12:00:00"), json!("2020-01-01T12:00:00Z"), Value::Null];
        let mut r = at_schema(schema.clone());
        accept(&mut r, page(values.iter().enumerate().map(|(i, value)| feature(json!(i), json!({"label":value}))).collect(), None));
        let l = r.finish().unwrap().layers.remove(0);
        for (row, value) in l.features.iter().zip(values) {
            let expected = value.as_str().map_or(FieldValue::Null, |text| FieldValue::Text(text.into()));
            assert_eq!(row.get(&l.schema, "label").unwrap(), &expected);
        }
        for invalid_value in [json!(2), json!(true), json!({}), json!([])] {
            let mut r = at_schema(schema.clone());
            let value = page(vec![feature(json!(1), json!({"label":"Lake A"})), feature(json!(2), json!({"label":invalid_value}))], None);
            assert!(r.accept_response(&serde_json::to_vec(&value).unwrap()).unwrap_err().to_string().contains("string schema"));
        }
    }
    #[test]
    fn schema_integer_endpoints_remain_exact_after_geojson_inference() {
        let mut r = at_schema(json!({"properties":{"v":{"type":"integer"}}}));
        accept(&mut r, page(vec![feature(json!(1), json!({"v":i64::MIN})), feature(json!(2), json!({"v":i64::MAX}))], None));
        let l = r.finish().unwrap().layers.remove(0);
        for (row, value) in l.features.iter().zip([i64::MIN, i64::MAX]) {
            assert_eq!(row.get(&l.schema, "v").unwrap(), &FieldValue::Integer(value));
        }
    }
    #[test]
    fn local_reference_fragments_decode_percent_and_pointer_escapes_but_keep_plus() {
        let mut r = at_schema(json!({"$defs":{"A B+C/~":{"type":"integer"}},
            "properties":{"v":{"$ref":"#/$defs/A%20B+C~1~0"}}}));
        accept(&mut r, page(vec![feature(json!(1), json!({"v":42}))], None));
        let l = r.finish().unwrap().layers.remove(0);
        assert_eq!(l.features[0].get(&l.schema, "v").unwrap(), &FieldValue::Integer(42));
    }
    #[test]
    fn fragment_links_keep_auth_and_page_limits_and_cannot_hide_cycles() {
        let o = VectorOpenOptions::default();
        let mut r = Reader::new("https://example.test/collections/a?key=caller#intro", &o).unwrap();
        assert_eq!(query_parameter(&r.next_request().unwrap().url, "key").as_deref(), Some("caller"));
        accept(&mut r, collection("a"));
        accept(&mut r, page(vec![feature(json!(1), json!({}))], Some("?offset=1#page")));
        let url = &r.next_request().unwrap().url;
        assert!(!url.contains('#'));
        assert_eq!(query_parameter(url, "key").as_deref(), Some("caller"));
        assert_eq!(query_parameter(url, "limit").as_deref(), Some("1000"));
        let duplicate = page(vec![feature(json!(2), json!({}))], Some("?offset=1#other"));
        assert!(r.accept_response(&serde_json::to_vec(&duplicate).unwrap()).unwrap_err().to_string().contains("cycle"));
        let mut r = at_items(&o);
        accept(&mut r, page(vec![feature(json!(1), json!({}))], Some("?offset=1&limit=2")));
        assert_eq!(query_parameter(&r.next_request().unwrap().url, "limit").as_deref(), Some("2"));
    }
    #[test]
    fn url_bbox_uses_server_order_and_case_insensitive_option_names() {
        let mut r = Reader::new(
            "https://example.test/collections/a/items?CRS=EPSG:4326&BBOX=51,7,53,9&BBOX-CRS=EPSG:4326&OFFSET=1",
            &Default::default(),
        )
        .unwrap();
        let mut c = collection("a");
        c["crs"] = json!([CRS84, "http://www.opengis.net/def/crs/EPSG/0/4326"]);
        accept(&mut r, c);
        let url = &r.next_request().unwrap().url;
        assert!(r.collections[0].swap);
        assert_eq!(query_parameter(url, "bbox").as_deref(), Some("51,7,53,9"));
        assert_eq!(query_parameter(url, "offset").as_deref(), Some("1"));
        assert!(!url.contains("BBOX="));
    }
    #[test]
    fn individual_feature_documents_are_rejected_without_deriving_items_urls() {
        let mut r = Reader::new("https://example.test/collections/a/items/1", &Default::default()).unwrap();
        let error = r.accept_response(&serde_json::to_vec(&feature(json!(1), json!({}))).unwrap()).unwrap_err();
        assert!(error.to_string().contains("single-feature URLs are unsupported"));
        assert!(r.next_request().is_none());
    }
    #[test]
    fn catalog_paging_does_not_inherit_items_offsets_and_rejects_dot_ids() {
        let mut r = Reader::new("https://example.test/collections?key=caller", &Default::default()).unwrap();
        accept(&mut r, json!({"collections":[], "links":[{"rel":"next","href":"?offset=1"}]}));
        accept(&mut r, json!({"collections":[{"id":"a"}]}));
        assert_eq!(r.next_request().unwrap().url, "https://example.test/collections/a/items?key=caller&limit=1000");
        for id in [".", ".."] {
            let mut r = Reader::new("https://example.test/collections", &Default::default()).unwrap();
            assert!(r.accept_response(&serde_json::to_vec(&json!({"collections":[{"id":id}]})).unwrap()).is_err());
        }
    }
    #[test]
    fn explicit_items_offset_crs_and_paging_selectors_are_preserved() {
        let mut r =
            Reader::new("https://example.test/collections/a/items?offset=1&crs=EPSG:4326&bbox=1,2,3,4&datetime=2020", &Default::default())
                .unwrap();
        assert_eq!(r.next_request().unwrap().url, "https://example.test/collections/a");
        let mut c = collection("a");
        c["crs"] = json!([CRS84, "http://www.opengis.net/def/crs/EPSG/0/4326"]);
        accept(&mut r, c);
        assert!(r.next_request().unwrap().url.contains("offset=1"));
        assert!(r.collections[0].swap);
        let f = feature(Value::Null, json!({}));
        accept(&mut r, page(vec![f.clone()], Some("?offset=2")));
        let url = &r.next_request().unwrap().url;
        for key in ["bbox", "datetime", "crs"] {
            assert!(has_query(url, key));
        }
        // Identical ID-less pages at distinct next URLs are legitimate duplicates.
        let mut last = page(vec![f], None);
        last["numberMatched"] = json!(3);
        accept(&mut r, last);
        assert_eq!(r.finish().unwrap().layers[0].features.len(), 2);
    }
    #[test]
    fn completed_layer_cells_consume_memory_and_request_headroom() {
        let mut r = at_items(&Default::default());
        r.retained_cells = 1000;
        r.options.oapif.max_vector_bytes = r.cell_bytes(0) + r.bytes * JSON_MEMORY_FACTOR + JSON_MEMORY_FACTOR;
        assert!(r.check_memory(1).is_err());
        r.schedule("https://example.test/new".into(), Phase::Items).unwrap();
        assert_eq!(r.next_request().unwrap().byte_limit, 1);
        assert!(r.accept_response(b"{}").is_err());
    }
    #[test]
    fn replacement_bbox_discards_stale_bbox_crs_and_next_links_cannot_change_crs() {
        let o = VectorOpenOptions { spatial_filter: Some((1., 2., 3., 4.)), ..Default::default() };
        let mut r = Reader::new("https://example.test/collections/a/items?bbox=0,0,9,9&bbox-crs=EPSG:3857&key=caller", &o).unwrap();
        assert_eq!(r.next_request().unwrap().url, "https://example.test/collections/a?key=caller");
        accept(&mut r, collection("a"));
        let url = &r.next_request().unwrap().url;
        assert!(url.contains("bbox=1%2C2%2C3%2C4"));
        assert!(!has_query(url, "bbox-crs"));
        let p = page(vec![feature(json!(1), json!({}))], Some("?offset=1&crs=EPSG:4326"));
        let err = r.accept_response(&serde_json::to_vec(&p).unwrap()).unwrap_err();
        assert!(err.to_string().contains("changes the collection CRS"));
    }
    #[test]
    fn zero_feature_catalogs_iterate_without_schema_or_item_requests() {
        let o = VectorOpenOptions { max_features: Some(0), ..Default::default() };
        let mut r = Reader::new("https://example.test/collections", &o).unwrap();
        let collections: Vec<_> = (0..10000)
            .map(|i| {
                json!({"id":format!("c{i}"), "links":[
            {"rel":"describedby","type":"application/schema+json","href":"/schema"}]})
            })
            .collect();
        accept(&mut r, json!({"collections":collections}));
        assert_eq!(r.requests, 1);
        assert!(r.next_request().is_none());
        assert_eq!(r.finish().unwrap().layers.len(), 10000);
    }
    #[test]
    fn landing_discovery_pagination_and_field_union_preserve_identity() {
        let mut r = Reader::new("OAPIF:https://example.test/api?key=private", &Default::default()).unwrap();
        accept(&mut r, json!({"links":[{"rel":"data","href":"/collections","type":"application/json"}]}));
        assert_eq!(r.next_request().unwrap().url, "https://example.test/collections?key=private");
        accept(&mut r, json!({"collections":[collection("a")]}));
        assert!(r.next_request().unwrap().url.contains("limit=1000"));
        accept(&mut r, page(vec![feature(json!("a-1"), json!({"rank":1}))], Some("?offset=1")));
        assert!(r.next_request().unwrap().url.contains("offset=1&key=private"));
        accept(&mut r, page(vec![feature(json!("a-2"), json!({"rank":2.5,"later":true}))], None));
        let result = r.finish().unwrap();
        let layer = &result.layers[0];
        assert_eq!(result.driver, VectorDriver::OAPIF);
        assert_eq!(layer.name, "a");
        assert_eq!(layer.crs_epsg(), Some(4326));
        assert_eq!(layer.features[0].get(&layer.schema, "id").ok(), Some(&FieldValue::Text("a-1".into())));
        assert_eq!(layer.features[0].get(&layer.schema, "rank").ok(), Some(&FieldValue::Float(1.)));
        assert_eq!(layer.features[0].get(&layer.schema, "later").ok(), Some(&FieldValue::Null));
        let Some(crate::Geometry::Point(p)) = &layer.features[1].geometry else { panic!() };
        assert_eq!((p.x, p.y, p.z), (8., 52., Some(3.)));
    }
    #[test]
    fn schema_local_references_and_missing_properties_are_typed() {
        let mut r = Reader::new("https://example.test/collections/a", &Default::default()).unwrap();
        let mut c = collection("a");
        c["links"].as_array_mut().unwrap().push(json!({"rel":"describedby","type":"application/schema+json","href":"/schema"}));
        accept(&mut r, c);
        accept(
            &mut r,
            json!({"$defs":{"props":{"type":"object","properties":{"v":{"type":["number","null"]},"missing":{"type":"integer"}}}},
            "type":"object","properties":{"type":{"const":"Feature"},"geometry":{"type":["object","null"]},"properties":{"$ref":"#/$defs/props"}}}),
        );
        accept(&mut r, page(vec![feature(json!(7), json!({"v":1}))], None));
        let layer = r.finish().unwrap().layers.remove(0);
        assert_eq!(layer.features[0].fid, 7);
        assert_eq!(layer.features[0].get(&layer.schema, "v").ok(), Some(&FieldValue::Float(1.)));
        assert_eq!(layer.features[0].get(&layer.schema, "missing").ok(), Some(&FieldValue::Null));
        assert_eq!(layer.schema.fields().iter().find(|f| f.name == "missing").unwrap().field_type, FieldType::Integer);
    }
    #[test]
    fn nested_properties_and_conflicting_or_signed_ids_are_lossless() {
        for id in [json!(-7), json!("source-key")] {
            let mut r = at_items(&Default::default());
            accept(&mut r, page(vec![feature(id.clone(), json!({"id":42,"links":[{"href":"a","other":true}]}))], None));
            let layer = r.finish().unwrap().layers.remove(0);
            let f = &layer.features[0];
            assert_eq!(f.get(&layer.schema, "id").unwrap(), &FieldValue::Integer(42));
            let expected = id.to_string();
            assert_eq!(f.get(&layer.schema, "_oapif_id").unwrap(), &FieldValue::Text(expected));
            let FieldValue::Text(text) = f.get(&layer.schema, "links").unwrap() else { panic!() };
            assert_eq!(serde_json::from_str::<Value>(text).unwrap(), json!([{"href":"a","other":true}]));
        }
    }
    #[test]
    fn unusable_schema_falls_back_and_nonconforming_values_fail_explicitly() {
        assert!(schema_fields(&json!({"type":"object"})).unwrap().is_empty());
        // OGC role=id describes the top-level feature identifier, not properties.id.
        assert!(schema_fields(&json!({"properties":{"id":{"type":"string","x-ogc-role":"id"}}})).unwrap().is_empty());
        let referenced = json!({"properties":{"id":{"$ref":"#/$defs/id"}},"$defs":{"id":{"type":"string","x-ogc-role":"id"}}});
        assert!(schema_fields(&referenced).unwrap().is_empty());
        let mut inferred = at_items(&Default::default());
        inferred.fields = schema_fields(&json!({"properties":{
            "optional":{"anyOf":[{"type":"integer"},{"type":"null"}]},
            "unknown":{"description":"no type hint"}, "typed":{"type":"string"}
        }}))
        .unwrap();
        accept(&mut inferred, page(vec![feature(json!(1), json!({"optional":42,"unknown":2.5,"typed":"yes"}))], None));
        let l = inferred.finish().unwrap().layers.remove(0);
        assert_eq!(l.features[0].get(&l.schema, "optional").unwrap(), &FieldValue::Integer(42));
        assert_eq!(l.features[0].get(&l.schema, "unknown").unwrap(), &FieldValue::Float(2.5));
        assert_eq!(l.features[0].get(&l.schema, "typed").unwrap(), &FieldValue::Text("yes".into()));
        let flat = schema_fields(&json!({"properties":{
            "type":{"const":"Feature"},"geometry":{"type":"object"},
            "properties":{"type":"string"},"sibling":{"type":"number"}
        }}))
        .unwrap();
        assert!(flat.iter().any(|f| f.name == "sibling" && f.field_type == FieldType::Float));
        assert!(
            schema_fields(&json!({"properties":{
                "type":{"const":"Feature"},"geometry":{"type":"object"},"properties":{"type":"object"}
            }}))
            .unwrap()
            .is_empty()
        );
        let scalar = schema_fields(&json!({"properties":{"properties":{"type":"string"}}})).unwrap();
        assert_eq!(scalar.len(), 1);
        assert_eq!(scalar[0].name, "properties");
        let mut r = at_items(&Default::default());
        r.fields = vec![FieldDef::new("when", FieldType::Date)];
        let err = r.accept_response(&serde_json::to_vec(&page(vec![feature(json!(1), json!({"when":""}))], None)).unwrap()).unwrap_err();
        assert!(err.to_string().contains("advertised JSON schema"));
        let mut o = VectorOpenOptions::default();
        o.oapif.ignore_schema = true;
        let mut r = at_items(&o);
        accept(&mut r, page(vec![feature(json!(1), json!({"when":""}))], None));
        let l = r.finish().unwrap().layers.remove(0);
        assert_eq!(l.features[0].get(&l.schema, "when").unwrap(), &FieldValue::Text(String::new()));
    }
    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn metadata_crs_values_are_not_local_definition_filenames() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("definition.prj");
        std::fs::write(&path, "EPSG:4326").unwrap();
        let path = path.to_str().unwrap();
        assert!(SpatialRef::parse(path).is_ok());
        assert!(SpatialRef::parse_literal(path).is_err());
        let mut c = collection("a");
        c["storageCrs"] = json!(path);
        let mut r = Reader::new("https://example.test/collections/a", &Default::default()).unwrap();
        assert!(r.accept_response(&serde_json::to_vec(&c).unwrap()).unwrap_err().to_string().contains("unsupported CRS"));
    }
    #[test]
    fn catalog_metadata_and_selected_reads_ignore_other_collection_crs_errors() {
        let mut bad = collection("bad");
        bad["storageCrs"] = json!("EPSG:999999999");
        let catalog = json!({"collections":[bad,collection("good")]});
        let mut metadata = Reader::metadata("https://example.test/collections", &Default::default()).unwrap();
        accept(&mut metadata, catalog.clone());
        assert_eq!(metadata.collections().len(), 2);
        assert!(metadata.collections()[0].crs.is_unknown());
        assert!(metadata.next_request().is_none());
        let mut o = VectorOpenOptions { layers: vec!["good".into()], ..Default::default() };
        let mut r = Reader::new("https://example.test/collections", &o).unwrap();
        accept(&mut r, catalog.clone());
        assert!(r.next_request().unwrap().url.contains("/good/items"));
        accept(&mut r, page(vec![feature(json!(1), json!({}))], None));
        assert_eq!(r.finish().unwrap().layers[0].name, "good");
        o.layers = vec!["bad".into()];
        let mut r = Reader::new("https://example.test/collections", &o).unwrap();
        assert!(r.accept_response(&serde_json::to_vec(&catalog).unwrap()).unwrap_err().to_string().contains("unsupported CRS"));
    }
    #[test]
    fn whole_float_schema_integers_are_checked_for_integrality_and_range() {
        for value in [2.0, i64::MIN as f64] {
            let mut r = at_items(&Default::default());
            r.fields = vec![FieldDef::new("v", FieldType::Integer)];
            accept(&mut r, page(vec![feature(json!(1), json!({"v":value}))], None));
            let l = r.finish().unwrap().layers.remove(0);
            assert_eq!(l.features[0].get(&l.schema, "v").unwrap(), &FieldValue::Integer(value as i64));
        }
        for value in [2.5, -(i64::MIN as f64)] {
            let mut r = at_items(&Default::default());
            r.fields = vec![FieldDef::new("v", FieldType::Integer)];
            assert!(r.accept_response(&serde_json::to_vec(&page(vec![feature(json!(1), json!({"v":value}))], None)).unwrap()).is_err());
        }
    }
    #[test]
    fn next_links_keep_requested_filters_and_accept_equivalent_bbox_numbers() {
        let mut o = VectorOpenOptions { spatial_filter: Some((1., 2., 3., 4.)), ..Default::default() };
        o.oapif.datetime = Some("2020".into());
        for changed in ["bbox=0,2,3,4", "datetime=2021", "bbox-crs=EPSG:3857"] {
            let mut r = at_items(&o);
            let p = page(vec![feature(json!(1), json!({}))], Some(&format!("?offset=1&{changed}")));
            assert!(r.accept_response(&serde_json::to_vec(&p).unwrap()).unwrap_err().to_string().contains("next page changes"));
        }
        let mut r = at_items(&o);
        accept(&mut r, page(vec![feature(json!(1), json!({}))], Some("?offset=1&bbox=1.0,2.0,3.0,4.0&datetime=2020")));
        accept(&mut r, page(vec![feature(json!(2), json!({}))], None));
        assert_eq!(r.finish().unwrap().layers[0].features.len(), 2);
    }
    #[test]
    fn next_links_and_redirects_cannot_add_or_drop_filters() {
        for added in ["bbox=0,0,1,1", "datetime=2021"] {
            let mut r = at_items(&Default::default());
            let p = page(vec![feature(json!(1), json!({}))], Some(&format!("?offset=1&{added}")));
            assert!(r.accept_response(&serde_json::to_vec(&p).unwrap()).unwrap_err().to_string().contains("next page adds"));
        }
        let mut o = VectorOpenOptions { spatial_filter: Some((1., 2., 3., 4.)), ..Default::default() };
        o.oapif.datetime = Some("2020".into());
        let page_one = serde_json::to_vec(&page(vec![feature(json!(1), json!({}))], None)).unwrap();
        let mut r = at_items(&o);
        let error = r.accept_response_from(&page_one, "https://example.test/collections/a/items?limit=1000").unwrap_err();
        assert!(error.to_string().contains("redirect changes the requested"), "{error}");
        let mut r = at_items(&o);
        let same = r.next_request().unwrap().url.replace("/collections/a/items", "/v2/collections/a/items");
        r.accept_response_from(&page_one, &same).unwrap();
        assert_eq!(r.finish().unwrap().layers[0].features.len(), 1);
    }
    #[test]
    fn items_link_skips_links_without_href() {
        let value = json!({"links":[{"rel":"items","type":"application/geo+json"},{"rel":"items","type":"application/geo+json","href":"/x/items"}]});
        assert_eq!(link(&value, "items", true), Some("/x/items"));
    }
    #[test]
    fn source_id_fields_survive_null_ids_and_schema_only_collisions() {
        for absent in [false, true] {
            let mut r = at_items(&Default::default());
            let mut missing = feature(Value::Null, json!({"id":"source-property"}));
            if absent {
                missing.as_object_mut().unwrap().remove("id");
            }
            accept(&mut r, page(vec![feature(json!("source-key"), json!({})), missing], None));
            let l = r.finish().unwrap().layers.remove(0);
            assert_eq!(l.features[1].get(&l.schema, "id").unwrap(), &FieldValue::Text("source-property".into()));
            assert_eq!(l.features[1].get(&l.schema, "_oapif_id").unwrap(), &FieldValue::Null);
            assert_eq!(l.features[0].get(&l.schema, "_oapif_id").unwrap(), &FieldValue::Text(json!("source-key").to_string()));
        }
        let mut r = at_items(&Default::default());
        r.fields = vec![FieldDef::new("id", FieldType::Integer)];
        accept(&mut r, page(vec![feature(json!("source-key"), json!({}))], None));
        let l = r.finish().unwrap().layers.remove(0);
        assert_eq!(l.features[0].get(&l.schema, "id").unwrap(), &FieldValue::Null);
        assert_eq!(l.schema.fields().iter().find(|f| f.name == "id").unwrap().field_type, FieldType::Integer);
    }
    #[test]
    fn synthetic_ids_preserve_nulls_and_flat_schemas_keep_nested_properties() {
        let mut r = at_items(&Default::default());
        r.fields = schema_fields(&json!({"properties":{
            "properties":{"type":"object","properties":{"nested":{"type":"integer"}}},
            "sibling":{"type":"number"},"missing":{"type":"integer"}
        }}))
        .unwrap();
        accept(
            &mut r,
            page(vec![feature(json!(-7), json!({"properties":{"nested":1},"sibling":2})), feature(Value::Null, json!({}))], None),
        );
        let l = r.finish().unwrap().layers.remove(0);
        assert_eq!(l.features[1].get(&l.schema, "_oapif_id").unwrap(), &FieldValue::Null);
        assert_eq!(l.features[0].get(&l.schema, "sibling").unwrap(), &FieldValue::Float(2.));
        assert!(l.schema.field_index("nested").is_none());
        assert_eq!(l.schema.fields().iter().find(|f| f.name == "missing").unwrap().field_type, FieldType::Integer);
    }
    #[test]
    fn axis_names_with_unicode_commas_and_escaped_quotes_are_safe() {
        assert_eq!(first_axis_direction(r#"GEOGCS["é",AXIS["north, ""quoted"" name",NORTH]]"#), Some("NORTH"));
        assert_eq!(first_axis_direction(r#"GEOGCS[é,axis["a, b",east]]"#), Some("east"));
        assert_eq!(first_axis_direction(r#"PROJCS["x",GEOGCS["y",AXIS["latitude",NORTH]],AXIS["east",EAST]]"#), Some("EAST"));
    }
    #[test]
    fn mixed_numeric_and_string_ids_remain_distinct_across_pages() {
        let mut r = at_items(&Default::default());
        accept(&mut r, page(vec![feature(json!(1), json!({}))], Some("?offset=1")));
        accept(&mut r, page(vec![feature(json!("1"), json!({}))], None));
        let l = r.finish().unwrap().layers.remove(0);
        for (f, expected) in l.features.iter().zip([json!(1), json!("1")]) {
            let FieldValue::Text(text) = f.get(&l.schema, "_oapif_id").unwrap() else { panic!() };
            assert_eq!(serde_json::from_str::<Value>(text).unwrap(), expected);
        }
    }
    #[test]
    fn authority_axes_bbox_temporal_filter_and_range() {
        let mut options =
            VectorOpenOptions { spatial_filter: Some((7., 51., 9., 53.)), skip_features: 1, max_features: Some(1), ..Default::default() };
        options.oapif.datetime = Some("2020-01-01/..".into());
        let mut r = Reader::new("https://example.test/collections/a", &options).unwrap();
        let mut c = collection("a");
        c["storageCrs"] = json!("http://www.opengis.net/def/crs/EPSG/0/4326");
        accept(&mut r, c);
        let url = &r.next_request().unwrap().url;
        assert!(url.contains("limit=2"));
        assert!(url.contains("bbox=51%2C7%2C53%2C9"));
        assert!(url.contains("datetime=2020-01-01%2F.."));
        let f = |id| json!({"type":"Feature","id":id,"properties":{},"geometry":{"type":"Point","coordinates":[52.,8.]}});
        accept(&mut r, page(vec![f(1), f(2)], Some("?offset=2")));
        assert!(r.next_request().is_none());
        let layer = r.finish().unwrap().layers.remove(0);
        assert_eq!(layer.features.len(), 1);
        assert_eq!(layer.features[0].fid, 2);
        let Some(crate::Geometry::Point(p)) = &layer.features[0].geometry else { panic!() };
        assert_eq!((p.x, p.y), (8., 52.));
    }
    #[test]
    fn metadata_lists_all_catalog_pages_without_reading_features() {
        let mut r = Reader::metadata("https://example.test/collections", &Default::default()).unwrap();
        accept(&mut r, json!({"collections":[collection("a")],"links":[{"rel":"next","href":"?offset=1"}]}));
        accept(&mut r, json!({"collections":[collection("b")]}));
        assert_eq!(r.collections().iter().map(|c| c.id.as_str()).collect::<Vec<_>>(), ["a", "b"]);
        assert!(r.next_request().is_none());
        assert!(r.finish().unwrap().layers.is_empty());
    }
    #[test]
    fn selection_and_empty_layers_do_not_fetch_items() {
        let o = VectorOpenOptions { layers: vec!["b".into()], max_features: Some(0), ..Default::default() };
        let mut r = Reader::new("https://example.test/collections", &o).unwrap();
        accept(&mut r, json!({"collections":[collection("a"),collection("b")]}));
        let ds = r.finish().unwrap();
        assert_eq!(ds.layers.len(), 1);
        assert_eq!(ds.layers[0].name, "b");
        assert!(ds.layers[0].features.is_empty());
    }
    #[test]
    fn paging_errors_and_remote_links_are_terminal() {
        let mut r = at_items(&Default::default());
        accept(&mut r, page(vec![feature(json!(1), json!({}))], Some("?offset=1")));
        assert!(r.accept_response(&serde_json::to_vec(&page(vec![feature(json!(1), json!({"changed":true}))], None)).unwrap()).is_err());
        let mut r = at_items(&Default::default());
        accept(&mut r, page(vec![], Some("?offset=1")));
        assert!(r.next_request().unwrap().url.contains("offset=1"));
        accept(&mut r, page(vec![feature(json!(1), json!({}))], None));
        assert_eq!(r.finish().unwrap().layers[0].features.len(), 1);
        let mut r = at_items(&Default::default());
        assert!(
            r.accept_response(&serde_json::to_vec(&page(vec![feature(json!(1), json!({}))], Some("https://other.test/items"))).unwrap())
                .is_err()
        );
        let mut r = at_items(&Default::default());
        let mut p = page(vec![feature(json!(1), json!({}))], None);
        p["numberMatched"] = json!(2);
        assert!(r.accept_response(&serde_json::to_vec(&p).unwrap()).is_err());
    }
    #[test]
    fn invalid_discovery_response_stops_after_one_fallback() {
        let mut r = Reader::new("https://example.test/", &Default::default()).unwrap();
        accept(&mut r, json!({"description":"landing without links"}));
        assert_eq!(r.next_request().unwrap().url, "https://example.test/collections");
        assert!(r.accept_response(br#"{"error":"not a collection"}"#).is_err());
        assert!(r.next_request().is_none());
    }
    #[test]
    fn limits_and_errors_never_echo_query_credentials() {
        let mut o = VectorOpenOptions::default();
        o.oapif.max_pages = 1;
        let mut r = Reader::new("https://example.test/?key=private", &o).unwrap();
        let e = r.accept_response(br#"{"links":[{"rel":"data","href":"/collections"}]}"#).unwrap_err();
        assert!(matches!(e, Error::ResourceLimit(_)));
        assert!(!e.to_string().contains("private"));
        let mut o = VectorOpenOptions::default();
        o.oapif.max_vector_bytes = 64;
        let mut r = Reader::new("https://example.test/", &o).unwrap();
        assert!(matches!(r.accept_response(br#"{"extra":"too big"}"#), Err(Error::ResourceLimit(_))));
        assert!(
            Reader::new("https://example.test/", &VectorOpenOptions { spatial_filter: Some((f64::NAN, 0., 1., 1.)), ..Default::default() })
                .is_err()
        );
    }
}
