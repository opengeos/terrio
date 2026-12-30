//! Object store operations beyond reading: listings with sizes and dates, the metadata of one
//! object, uploads, deletions and server-side copies, for [`crate::vsi`].
//!
//! Amazon S3 (and S3-compatible services) is listed, read and written with signed requests when
//! credentials are set. Google Cloud Storage is listed and read through its XML API (public
//! buckets). Azure Blob Storage is listed, read and written with the SAS token of the URL (or
//! anonymously for public containers). Plain HTTP servers are listed from their HTML directory
//! index, as GDAL's `/vsicurl/` lists them.

use super::{
    Client, Directory, HttpOptions, MAX_REDIRECTS, Remote, agent, echoes_redacted, quoted_reply, redact, resolve_redirect, transient,
};
use crate::s3::{self, Credentials, S3Object};
pub(crate) use crate::vsi::listing::ObjectEntry;
use crate::vsi::listing::{Api, MAX_PAGES, add_implied_directories, html_directory_url, parse_http_date};
use crate::{Error, Result};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

/// The largest object a single upload request may send: Amazon S3's limit of a `PUT`.
pub(crate) const MAX_SINGLE_UPLOAD: u64 = 5 << 30;

/// The metadata of one remote object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ObjectStat {
    /// The size in bytes, when the response headers provide it.
    pub size: Option<u64>,
    /// The last modification time, in seconds since the Unix epoch.
    pub modified: Option<i64>,
    /// The entity tag, without quotes.
    pub etag: Option<String>,
    /// The media type (`Content-Type`), lowercase, without parameters; `None` when the server
    /// sends none.
    pub content_type: Option<String>,
}

/// How `dir` is listed.
pub(crate) fn listing_api(dir: &Directory) -> Api {
    match dir {
        Directory::S3 { bucket, prefix } => {
            let prefix = if prefix.is_empty() { String::new() } else { format!("{}/", prefix.trim_end_matches('/')) };
            Api::S3 { bucket: bucket.clone(), prefix }
        }
        Directory::Url(url) => Api::for_url(url),
    }
}

/// Whether `dir` is in a store with a listing API (S3, Google Cloud Storage, Azure).
pub(crate) fn is_object_store(dir: &Directory) -> bool {
    listing_api(dir).is_object_store()
}

/// Capped read-only discovery retains its historical warn-and-partial behavior.
/// Mutation callers must use list_objects, which requires a complete listing.
pub(crate) fn list_objects_for_discovery(dir: &Directory, recursive: bool) -> Result<Option<Vec<ObjectEntry>>> {
    list_pages(dir, recursive, None, true)
}

/// Whether a directory of an object store holds anything: one listing request for one key.
/// `None` when the store cannot list.
pub(crate) fn has_entries(dir: &Directory) -> Result<Option<bool>> {
    Ok(list_pages(dir, false, Some(1), false)?.map(|l| !l.is_empty()))
}

/// [`list_objects`]; with `max`, only the first page, of at most `max` entries.
fn list_pages(dir: &Directory, recursive: bool, max: Option<u32>, allow_partial: bool) -> Result<Option<Vec<ObjectEntry>>> {
    list_pages_api(listing_api(dir), recursive, max, allow_partial)
}

/// The entries below a directory of an object store: one level down (objects and common prefixes),
/// or with `recursive` every object below it, with the "directories" their keys imply. `None`
/// when the store cannot list (a plain HTTP server), or refuses to (a bucket whose listing is not
/// public). Names are relative to the directory.
/// The API prefix is a raw object key, encoded only in the request query.
pub(crate) fn list_objects(api: &Api, recursive: bool) -> Result<Option<Vec<ObjectEntry>>> {
    list_pages_api(api.clone(), recursive, None, false)
}

fn list_pages_api(api: Api, recursive: bool, max: Option<u32>, allow_partial: bool) -> Result<Option<Vec<ObjectEntry>>> {
    if !api.is_object_store() {
        return Ok(None);
    }
    let mut out: Vec<ObjectEntry> = Vec::new();
    let mut index = Default::default();
    let mut token: Option<String> = None;
    for page in 0..MAX_PAGES {
        let body = match &api {
            Api::S3 { bucket, prefix } => {
                let remote = Remote::S3(S3Object { bucket: bucket.clone(), key: String::new() });
                let mut client = Client::new(&remote, HttpOptions::from_env());
                client.missing_ok = true;
                client.refused_ok = true;
                client.use_learned_region();
                client.query = format!("?{}", api.query_limited(token.as_deref(), recursive, max));
                client.url = format!("{}{}", client.url, client.query);
                let fetched = client.fetch_range_limited(None, Some(super::MAX_LISTING_PAGE_BYTES as usize))?;
                // A signed request refused: the credentials may not allow s3:ListBucket. Not
                // listable, rather than failing again.
                if fetched.status == 403 && client.s3.as_ref().is_some_and(|a| a.creds.is_some()) {
                    crate::warnings::warn(format!(
                        "S3: listing s3://{bucket}/{prefix} was refused (403): the credentials may not allow s3:ListBucket"
                    ));
                }
                if matches!(fetched.status, 403 | 404) {
                    return Ok(None);
                }
                fetched.data
            }
            _ => match list_get(
                &api.request_url_limited(token.as_deref(), recursive, max).expect("non-S3 listing APIs always provide a URL"),
            )? {
                Some(b) => b,
                None => return Ok(None),
            },
        };
        if !api.is_listing_page(&body) {
            // Read-only discovery and `has_entries` (stat) keep their historical answer, a store
            // that cannot list; a complete listing, which mutations rely on, fails instead.
            if allow_partial || max.is_some() {
                return Ok(None);
            }
            return Err(Error::InvalidData("not an XML object-store listing".into()));
        }
        let next = api.read_page(&body, &mut out, &mut index);
        if max.is_some() {
            if out.is_empty() && api.has_directory_marker(&body) {
                out.push(ObjectEntry { name: String::new(), dir: true, size: None, modified: None, etag: None });
            }
            break;
        }
        match next {
            Some(_) if page + 1 == MAX_PAGES && allow_partial => {
                crate::warnings::warn(format!("listing stopped after {MAX_PAGES} pages ({} entries)", out.len()));
                break;
            }
            Some(_) if page + 1 == MAX_PAGES => {
                return Err(Error::InvalidData(format!("object listing exceeds {MAX_PAGES} pages; refusing an incomplete operation")));
            }
            Some(t) => token = Some(t),
            None => break,
        }
    }
    if recursive {
        add_implied_directories(&mut out);
    }
    Ok(Some(out))
}

/// A listing page of an unsigned store: `None` when listing is refused or missing (403, 404), or
/// the server answers with something other than XML. A page over
/// [`MAX_LISTING_PAGE_BYTES`](super::MAX_LISTING_PAGE_BYTES) is an error.
pub(super) fn list_get(url: &str) -> Result<Option<Vec<u8>>> {
    let mut client = Client::new(&Remote::Url(url.to_string()), HttpOptions::from_env());
    client.missing_ok = true;
    let fetched = client.fetch_range_limited(None, Some(super::MAX_LISTING_PAGE_BYTES as usize))?;
    // Azure starts its XML with a byte order mark.
    let data = fetched.data.strip_prefix(b"\xEF\xBB\xBF").map(<[u8]>::to_vec).unwrap_or(fetched.data);
    if matches!(fetched.status, 403 | 404) || !data.trim_ascii_start().starts_with(b"<") {
        return Ok(None);
    }
    Ok(Some(data))
}

/// The entries of a plain HTTP server's directory, from its HTML index page (Apache, nginx and
/// similar autoindex pages). `None` when the page is not an index.
pub(crate) fn list_html(url: &str) -> Result<Option<Vec<ObjectEntry>>> {
    let api = Api::Html { url: url.to_string() };
    let mut client = Client::new(&Remote::Url(html_directory_url(url)), HttpOptions::from_env());
    client.missing_ok = true;
    let response = client.send_range(None)?;
    super::REQUESTS.fetch_add(1, Ordering::Relaxed);
    if !matches!(response.status().as_u16(), 200 | 206) {
        return Ok(None);
    }
    let content_type = response.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("").to_ascii_lowercase();
    if !content_type.is_empty() && !crate::vsi::listing::is_html_type(&content_type) {
        return Ok(None);
    }
    const MAX_HTML_BYTES: u64 = crate::vsi::RemoteLister::HTML_BODY_LIMIT as u64;
    let mut data = Vec::new();
    let mut reader = response.into_body().into_reader();
    // An untyped binary is not an HTML index; sniff a bounded prefix before buffering it.
    reader.by_ref().take(crate::vsi::RemoteLister::HTML_SNIFF_BYTES as u64).read_to_end(&mut data)?;
    if !crate::vsi::listing::looks_like_index(&data) {
        super::BYTES.fetch_add(data.len() as u64, Ordering::Relaxed);
        return Ok(None);
    }
    reader.take(MAX_HTML_BYTES + 1 - data.len() as u64).read_to_end(&mut data)?;
    super::BYTES.fetch_add(data.len() as u64, Ordering::Relaxed);
    if data.len() as u64 > MAX_HTML_BYTES {
        return Err(Error::InvalidData("HTTP directory index exceeds 4 MiB".into()));
    }
    if !String::from_utf8_lossy(&data).to_ascii_lowercase().contains("<a ") {
        return Ok(None);
    }
    let mut out = Vec::new();
    api.read_page(&data, &mut out, &mut Default::default());
    Ok(Some(out))
}

/// The size, date and entity tag of a remote object, from a one-byte range request; `None` when
/// it does not exist, or an unsigned request for it is answered 403.
pub(crate) fn stat(remote: &Remote) -> Result<Option<ObjectStat>> {
    stat_or_refused(remote, None)
}

/// [`stat`]; with a hint, any 403 is an error that ends with it.
pub(crate) fn stat_or_refused(remote: &Remote, refused: Option<&str>) -> Result<Option<ObjectStat>> {
    let mut client = Client::new(remote, HttpOptions::from_env());
    client.missing_ok = true;
    client.refused_ok = refused.is_some();
    client.use_learned_region();
    let response = client.send_range(Some("bytes=0-0".to_string()))?;
    let status = response.status().as_u16();
    let header = |n: &str| response.headers().get(n).and_then(|v| v.to_str().ok()).map(str::to_string);
    let modified = header("last-modified").and_then(|d| parse_http_date(&d));
    let etag = header("etag").map(|e| e.trim_matches('"').to_string());
    let content_type =
        header("content-type").map(|t| t.split(';').next().unwrap_or_default().trim().to_ascii_lowercase()).filter(|t| !t.is_empty());
    let total = header("content-range").and_then(|v| super::content_range_total(&v));
    let length = header("content-length").and_then(|v| v.trim().parse::<u64>().ok());
    super::REQUESTS.fetch_add(1, Ordering::Relaxed);
    if let (403, Some(hint)) = (status, refused) {
        return Err(super::status_error(&client.url, status, hint));
    }
    if matches!(status, 403 | 404) {
        return Ok(None);
    }
    // A server may ignore Range and send its entire object. For 200, the
    // headers are enough; do not consume a potentially huge response body.
    if matches!(status, 206 | 416) {
        let mut body = Vec::new();
        // Read to its end (one byte past the range, at most), so that the connection is reused.
        response.into_body().into_reader().take(2).read_to_end(&mut body)?;
        super::BYTES.fetch_add(body.len() as u64, Ordering::Relaxed);
    }
    let size = match status {
        206 => total,
        200 => length,
        204 => Some(0),
        // 416: a request starting at byte zero is past an empty object's end.
        416 => Some(total.unwrap_or(0)),
        _ => total,
    };
    Ok(Some(ObjectStat { size, modified, etag, content_type }))
}

/// What an upload sends.
pub(crate) enum Payload {
    /// Nothing (a `DELETE`, a server-side copy).
    Empty,
    /// The bytes of a local file, with their SHA-256 (hex) when it is already known.
    File(PathBuf, Option<String>),
    /// Bytes in memory.
    Bytes(Vec<u8>),
}

/// The largest file a signed upload reads into memory, to hash and send it from one read, when
/// its hash is not known. Larger files are sent with an unsigned payload over HTTPS (read once,
/// to send them), and over plain HTTP read once to hash them and again to send them.
const SIGNED_BUFFER_LIMIT: u64 = 8 << 20;

/// The `x-amz-content-sha256` of a SigV4 request whose body the signature does not cover.
const UNSIGNED_PAYLOAD: &str = "UNSIGNED-PAYLOAD";

#[cfg(test)]
thread_local! {
    /// Treats plain HTTP URLs as HTTPS in [`signs_payload`], so that tests can send unsigned
    /// payloads to a local server without TLS.
    static ASSUME_HTTPS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether `url` is sent over TLS.
fn is_https(url: &str) -> bool {
    #[cfg(test)]
    if ASSUME_HTTPS.with(|c| c.get()) {
        return true;
    }
    url.get(..8).is_some_and(|scheme| scheme.eq_ignore_ascii_case("https://"))
}

/// Whether a SigV4-signed request to `url` covers `payload` (prepared by
/// [`Payload::for_signing`]) with its SHA-256. A local file larger than [`SIGNED_BUFFER_LIMIT`]
/// whose hash is not known is sent over HTTPS with `UNSIGNED-PAYLOAD`, as the AWS SDKs send S3
/// uploads over HTTPS, so that it is read once: TLS protects the body in transit. Over plain
/// HTTP, the signature covers it.
fn signs_payload(url: &str, payload: &Payload) -> bool {
    !(matches!(payload, Payload::File(_, None)) && is_https(url))
}

#[cfg(test)]
thread_local! {
    /// The bytes of payload files read on this thread, other than to send them.
    static FILE_READS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Reads all of `reader`, counting the bytes in tests.
fn read_counted(mut reader: impl Read, out: &mut Vec<u8>) -> std::io::Result<usize> {
    let n = reader.read_to_end(out)?;
    #[cfg(test)]
    FILE_READS.with(|c| c.set(c.get() + n as u64));
    Ok(n)
}

impl Payload {
    fn len(&self) -> Result<u64> {
        Ok(match self {
            Payload::Empty => 0,
            Payload::File(p, _) => std::fs::metadata(p)?.len(),
            Payload::Bytes(b) => b.len() as u64,
        })
    }

    fn sha256(&self) -> Result<String> {
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        match self {
            Payload::Empty => {}
            Payload::Bytes(b) => h.update(b),
            Payload::File(_, Some(hash)) => return Ok(hash.clone()),
            Payload::File(p, None) => {
                let mut f = std::fs::File::open(p)?;
                let mut buf = Vec::with_capacity(1 << 16);
                loop {
                    buf.clear();
                    if read_counted((&mut f).take(1 << 16), &mut buf)? == 0 {
                        break;
                    }
                    h.update(&buf);
                }
            }
        }
        Ok(s3::hex(&h.finalize()))
    }

    /// A small file of a signed upload whose hash is not known, read into memory, so that it is
    /// hashed and sent from one read; other payloads as they are.
    fn for_signing(self) -> Result<Self> {
        let Payload::File(path, None) = &self else { return Ok(self) };
        if std::fs::metadata(path)?.len() > SIGNED_BUFFER_LIMIT {
            return Ok(self);
        }
        let mut bytes = Vec::new();
        read_counted(std::fs::File::open(path)?.take(SIGNED_BUFFER_LIMIT + 1), &mut bytes)?;
        // Grown since: hashed and sent from the file.
        if bytes.len() as u64 > SIGNED_BUFFER_LIMIT {
            return Ok(self);
        }
        Ok(Payload::Bytes(bytes))
    }
}

/// A writer that computes the SHA-256 of the bytes written through it, so that a file written for
/// a signed upload is not read again to hash it.
pub(crate) struct HashingWriter<W> {
    inner: W,
    hasher: sha2::Sha256,
}

impl<W: std::io::Write> HashingWriter<W> {
    pub(crate) fn new(inner: W) -> Self {
        use sha2::Digest;
        Self { inner, hasher: sha2::Sha256::new() }
    }

    /// The SHA-256 of what was written, in hex.
    pub(crate) fn finish(self) -> String {
        use sha2::Digest;
        s3::hex(&self.hasher.finalize())
    }
}

impl<W: std::io::Write> std::io::Write for HashingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        use sha2::Digest;
        let n = self.inner.write(buf)?;
        self.hasher.update(&buf[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// A file's size and modification time, to tell whether it changed while it was uploaded.
fn file_stamp(path: &Path) -> Result<(u64, Option<std::time::SystemTime>)> {
    let meta = std::fs::metadata(path)?;
    Ok((meta.len(), meta.modified().ok()))
}

/// A response to a write request.
struct Reply {
    status: u16,
    body: Vec<u8>,
    /// The entity tag, which completes an upload in parts.
    etag: Option<String>,
    /// The bucket's region, once another than the one asked was found.
    region: Option<String>,
    /// Where redirects led, which the body may repeat (see [`quoted_reply`]).
    redirected: Vec<String>,
}

/// The final statuses a write request returns rather than failing with.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Accept {
    /// 2xx.
    Success,
    /// 2xx, and 404 (a missing object).
    Missing,
    /// 2xx, and the statuses of a request the service does not implement (400, 405, 501).
    Unimplemented,
}

/// Sends a write request (`PUT`, `DELETE`, `POST`) for an object: S3 objects signed when
/// credentials are set (retried in the bucket's region when another was asked), Azure blobs with
/// the SAS token of their URL. Transient errors are retried; only same-origin write
/// redirects are followed. Bucket-region discovery uses the store’s own endpoint. Statuses
/// other than those `accept`ed are errors.
fn write_request(
    method: &str,
    remote: &Remote,
    query: &str,
    headers: &[(String, String)],
    payload: Payload,
    accept: Accept,
) -> Result<Reply> {
    write_request_named(method, remote, query, headers, payload, accept, &[])
}

/// [`write_request`] with extra request names (`named`) whose query may be echoed in a refusal.
fn write_request_named(
    method: &str,
    remote: &Remote,
    query: &str,
    headers: &[(String, String)],
    payload: Payload,
    accept: Accept,
    named: &[&str],
) -> Result<Reply> {
    let auth = match remote {
        Remote::S3(_) => (Credentials::from_env(), s3::region_from_env()),
        Remote::Url(_) => (None, None),
    };
    write_request_with(method, remote, query, headers, payload, accept, auth, named)
}

/// Drops cached entries for the original remote and any followed write-redirect destinations when
/// a write request exits, regardless of outcome.
struct ForgetOnDrop<'a> {
    remote: &'a Remote,
    destinations: Vec<String>,
}

impl Drop for ForgetOnDrop<'_> {
    fn drop(&mut self) {
        super::forget_object(self.remote);
        for url in self.destinations.drain(..) {
            super::forget_object(&Remote::Url(url));
        }
    }
}

/// [`write_request`] with the S3 credentials and region given, and what else the request names
/// (`named`: a batched deletion's keys), which a refusal's reply may repeat too. Whatever its
/// outcome, what the process-wide cache held of the object and any followed redirect destinations
/// is dropped ([`super::forget_object`]).
#[allow(clippy::too_many_arguments)]
fn write_request_with(
    method: &str,
    remote: &Remote,
    query: &str,
    headers: &[(String, String)],
    payload: Payload,
    accept: Accept,
    (creds, mut region): (Option<Credentials>, Option<String>),
    named: &[&str],
) -> Result<Reply> {
    let mut forget = ForgetOnDrop { remote, destinations: Vec::new() };
    let options = HttpOptions::from_env();
    let agent = agent(&options);
    let (raw_url, azure_bearer) = match remote {
        Remote::Url(u) => match u.strip_prefix(super::azure_bearer_prefix()) {
            Some(blob) => (Some(blob), true),
            None => (None, false),
        },
        Remote::S3(_) => (None, false),
    };
    let base_url = |region: Option<&str>| match remote {
        Remote::S3(o) => format!("{}{query}", o.url(region)),
        Remote::Url(u) => append_query(raw_url.unwrap_or(u.as_str()), query),
    };
    // A signed request's file whose hash is not known is read into memory when small. A larger one
    // is sent unsigned over HTTPS, and over plain HTTP read once to hash it and again to send it,
    // as docs/cli.md records. Region discovery and same-origin redirects keep the scheme, so the
    // choice holds for every attempt.
    let payload = if creds.is_some() { payload.for_signing()? } else { payload };
    let payload = &payload;
    let mut url = base_url(region.as_deref());
    // Each response is counted, with the body sent, for the URL asked: in the bucket's region once
    // it is known, and not where a redirect led.
    let (name, mut counted) = (super::stats_name_of(remote), url.clone());
    let payload_hash = match &creds {
        None => String::new(),
        Some(_) if signs_payload(&url, payload) => payload.sha256()?,
        Some(_) => UNSIGNED_PAYLOAD.to_string(),
    };
    let unsigned = payload_hash == UNSIGNED_PAYLOAD;
    let (mut attempt, mut redirects, mut discovered) = (0u32, 0u32, false);
    loop {
        // A signed payload hash also made the service refuse a file that changed while it was sent.
        // Without one, the file's size and modification time are compared before and after (best
        // effort: a same-size change within the timestamp resolution goes unnoticed). Each attempt
        // stamps the file and reads its length before sending it, so that a change between the two
        // is caught and a retry covers the file as it is then.
        let unsigned_file = match payload {
            Payload::File(path, _) if unsigned => Some((path, file_stamp(path)?)),
            _ => None,
        };
        // A file's length comes from the handle its body is read from, so the header and the body agree.
        let (length, mut file) = match payload {
            Payload::File(path, _) => {
                let f = std::fs::File::open(path)?;
                (f.metadata()?.len(), Some(f))
            }
            _ => (payload.len()?, None),
        };
        let mut builder = ureq::http::Request::builder().method(method).uri(&url);
        for (k, v) in headers {
            builder = builder.header(k.as_str(), v.as_str());
        }
        if azure_bearer
            && crate::vfs::azure_token_endpoint(&|k| crate::config::get(k)).is_some_and(|ep| {
                crate::vfs::url_origin(&url).is_some()
                    && crate::vfs::url_origin(&url) == crate::vfs::url_origin(&ep)
                    && url.starts_with(&format!("{ep}/"))
            })
        {
            let mut names = vec![url.clone(), format!("/vsicurl/{}", url.split('?').next().unwrap_or(&url))];
            let custom = crate::vfs::custom_azure_endpoint().map(|e| format!("{e}/"));
            let az_path = custom
                .as_deref()
                .and_then(|e| url.strip_prefix(e))
                .or_else(|| url.split_once(".blob.core.windows.net/").map(|(_, path)| path));
            if let Some(path) = az_path {
                names.push(format!("/vsiaz/{}", path.split('?').next().unwrap_or(path)));
            }
            if let Some(token) = names
                .iter()
                .find_map(|n| super::path_specific_option(n, "AZURE_STORAGE_ACCESS_TOKEN"))
                .or_else(|| crate::config::get("TERRIO_AZURE_ACCESS_TOKEN"))
                .or_else(|| crate::config::get("AZURE_STORAGE_ACCESS_TOKEN"))
            {
                if !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("x-ms-version")) {
                    builder = builder.header("x-ms-version", super::AZURE_X_MS_VERSION);
                }
                if !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("authorization")) {
                    builder = builder.header("Authorization", format!("Bearer {}", token.trim()));
                }
            }
        }
        if !matches!(payload, Payload::Empty) || method == "PUT" || method == "POST" {
            builder = builder.header("content-length", length.to_string());
        }
        let signed = matches!(remote, Remote::S3(_)) && creds.is_some();
        if let Some(c) = &creds {
            let signed_headers: Vec<(&str, &str)> = headers
                .iter()
                .filter(|(k, _)| k.to_ascii_lowercase().starts_with("x-amz-"))
                .map(|(k, v)| (k.as_str(), v.as_str()))
                .collect();
            for (k, v) in s3::sign_request(
                method,
                &url,
                &signed_headers,
                &payload_hash,
                c,
                region.as_deref().unwrap_or("us-east-1"),
                &s3::amz_date_now(),
            ) {
                builder = builder.header(k, v);
            }
        }
        let result = match payload {
            Payload::Empty => builder.body(()).map_err(|e| Error::Http(e.to_string())).map(|r| agent.run(r)),
            Payload::Bytes(b) => builder.body(b.as_slice()).map_err(|e| Error::Http(e.to_string())).map(|r| agent.run(r)),
            Payload::File(..) => {
                let f = file.take().expect("a file payload is opened above");
                builder.body(f).map_err(|e| Error::Http(e.to_string())).map(|r| agent.run(r))
            }
        }?;
        if options.log {
            match &result {
                Ok(r) => eprintln!(
                    "terrio: {method} {} ({length} bytes{}) -> {}",
                    redact(&url),
                    match (signed, unsigned) {
                        (true, true) => ", signed, unsigned payload",
                        (true, false) => ", signed",
                        _ => "",
                    },
                    r.status().as_u16()
                ),
                Err(e) => eprintln!("terrio: {method} {} -> {e}", redact(&url)),
            }
        }
        // A request that failed once it may have been sent is counted, as the reads count theirs,
        // with no bytes sent: how much of its body left is not known.
        if let Err(e) = &result
            && super::may_have_been_sent(e)
        {
            super::record_request(&counted, &name, 0, 0);
        }
        let response = match result {
            Ok(r) => r,
            // Not a request the enclosing parallel work cancelled: it would be sent after that work failed.
            Err(e) if attempt < options.max_retry && transient(&e) && !super::cancelled() => {
                super::sleep_unless_cancelled(options.retry_delay.saturating_mul(1 << attempt.min(16)));
                // Cancelled while backing off: the request is not sent again.
                if super::cancelled() {
                    return Err(super::http_error(&url, e));
                }
                attempt += 1;
                continue;
            }
            Err(e) => return Err(super::http_error(&url, e)),
        };
        let status = response.status().as_u16();
        let header = |n: &str| response.headers().get(n).and_then(|v| v.to_str().ok()).map(str::to_string);
        if matches!(remote, Remote::S3(_))
            && !discovered
            && matches!(status, 301 | 307 | 400)
            && let Some(r) = header("x-amz-bucket-region")
            && s3::usable_region(&r)
            && region.as_deref() != Some(r.as_str())
            && !super::cancelled()
        {
            discovered = true;
            region = Some(r);
            url = base_url(region.as_deref());
            counted = url.clone();
            continue;
        }
        if matches!(status, 307 | 308)
            && let Some(location) = header("location")
            && !super::cancelled()
        {
            redirects += 1;
            if redirects > MAX_REDIRECTS {
                return Err(Error::Http(format!("{}: too many redirects", redact(&url))));
            }
            let next = resolve_redirect(&url, &location);
            let origin = crate::vfs::url_origin(&url);
            if origin.is_none() || origin != crate::vfs::url_origin(&next) {
                return Err(Error::Http(format!("{}: refusing a cross-origin write redirect", redact(&url))));
            }
            forget.destinations.push(next.clone());
            url = next;
            continue;
        }
        if matches!(status, 429 | 500 | 502 | 503 | 504) && attempt < options.max_retry && !super::cancelled() {
            // A `Retry-After` is the least wait, as for a read; the backoff is never shorter.
            let wait = super::retry_asked(header("retry-after").as_deref()).max(options.retry_delay.saturating_mul(1 << attempt.min(16)));
            super::retry_warning(status, &url, wait, 0);
            super::sleep_unless_cancelled(wait);
            // Cancelled while backing off: this answer is the result, and the request is not sent again.
            if !super::cancelled() {
                super::record_discarded(&counted, &name, response, length);
                attempt += 1;
                continue;
            }
        }
        let etag = header("etag");
        let mut body = Vec::new();
        let read = response.into_body().into_reader().take(1 << 20).read_to_end(&mut body);
        super::record_request(&counted, &name, body.len() as u64, length);
        // Status diagnostics remain best-effort, but TLS protocol failures are never swallowed.
        if let Err(error) = read
            && super::is_tls_io(&error)
        {
            return Err(super::http_io_error(&url, error));
        }
        if (200..300).contains(&status)
            || (accept == Accept::Missing && status == 404)
            || (accept == Accept::Unimplemented && matches!(status, 400 | 405 | 501))
        {
            if (200..300).contains(&status)
                && let Some((path, before)) = &unsigned_file
                // A file removed or renamed since is reported as changed too.
                && file_stamp(path).ok().as_ref() != Some(before)
            {
                return Err(Error::Io(std::io::Error::other(format!(
                    "{}: changed while it was uploaded to {}; the object may not match it, upload it again",
                    path.display(),
                    redact(&url)
                ))));
            }
            return Ok(Reply { status, body, etag, region, redirected: forget.destinations.clone() });
        }
        let names = request_names(remote, &url, &forget.destinations, headers);
        let text = quoted_reply(&body, &names.iter().map(String::as_str).chain(named.iter().copied()).collect::<Vec<_>>());
        let hint = if matches!(remote, Remote::S3(_)) && creds.is_none() && status == 403 {
            " (no AWS credentials found: set AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY, or a profile)"
        } else {
            ""
        };
        return Err(Error::Http(format!("{method} {}: status {status}{hint}: {text}", redact(&url))));
    }
}

/// What a write request names, which its reply may repeat (see [`quoted_reply`]): its object's key,
/// its URL (including followed redirect destinations), and the object it copies
/// (`x-amz-copy-source`, percent-decoded).
fn request_names(remote: &Remote, url: &str, destinations: &[String], headers: &[(String, String)]) -> Vec<String> {
    let mut names = match remote {
        Remote::S3(object) => vec![object.key.clone(), url.to_string()],
        Remote::Url(u) => vec![u.clone(), url.to_string()],
    };
    names.extend(destinations.iter().cloned());
    let source = headers.iter().find(|(name, _)| name.eq_ignore_ascii_case("x-amz-copy-source"));
    names.extend(source.map(|(_, value)| crate::vsi::listing::percent_decoded(value)));
    names
}

/// A URL with query parameters added (before any SAS token's own).
fn append_query(url: &str, query: &str) -> String {
    let query = query.trim_start_matches('?');
    if query.is_empty() {
        return url.to_string();
    }
    if url.contains('?') { format!("{url}&{query}") } else { format!("{url}?{query}") }
}

/// Whether a remote can be written: S3 objects, and Azure blobs.
pub(crate) fn writable(remote: &Remote) -> Result<()> {
    match remote {
        Remote::S3(_) => Ok(()),
        Remote::Url(u) if is_azure(u) => Ok(()),
        Remote::Url(u) if host_of(u).eq_ignore_ascii_case("storage.googleapis.com") => Err(Error::Unsupported(format!(
            "{}: writing to Google Cloud Storage is not supported; use its S3-compatible API (s3:// with \
             AWS_S3_ENDPOINT=https://storage.googleapis.com and HMAC keys)",
            redact(u)
        ))),
        Remote::Url(u) => Err(Error::Unsupported(format!("{}: plain HTTP(S) locations are read only", redact(u)))),
    }
}

fn host_of(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    rest.split(['/', '?', '#']).next().unwrap_or(rest)
}

fn is_azure(url: &str) -> bool {
    let url = url.strip_prefix(super::azure_bearer_prefix()).unwrap_or(url);
    host_of(url).to_ascii_lowercase().ends_with(".blob.core.windows.net")
        || crate::vfs::custom_azure_endpoint().is_some_and(|ep| {
            crate::vfs::url_origin(url).is_some()
                && crate::vfs::url_origin(url) == crate::vfs::url_origin(&ep)
                && url.starts_with(&format!("{ep}/"))
        })
}

/// Uploads a local file (or bytes) to an object.
pub(crate) fn put(remote: &Remote, payload: Payload) -> Result<()> {
    put_if(remote, payload, false)
}

/// [`put`]; with `only_new`, the store refuses the upload when the object is there, whatever the
/// credentials may read. So does one sent again after a first that arrived but whose answer was lost.
pub(crate) fn put_if(remote: &Remote, payload: Payload, only_new: bool) -> Result<()> {
    writable(remote)?;
    let len = payload.len()?;
    if len > MAX_SINGLE_UPLOAD {
        return match &payload {
            Payload::File(path, _) => put_parts(remote, path, only_new, PART_SIZE),
            _ => Err(Error::Unsupported(format!("{len} bytes: uploads from memory larger than 5 GiB are not supported"))),
        };
    }
    let mut headers: Vec<(String, String)> = match remote {
        Remote::Url(_) => vec![("x-ms-blob-type".into(), "BlockBlob".into()), ("x-ms-version".into(), "2021-08-06".into())],
        Remote::S3(_) => Vec::new(),
    };
    if only_new {
        headers.push(("if-none-match".into(), "*".into()));
    }
    write_request("PUT", remote, "", &headers, payload, Accept::Success).map(drop).map_err(|e| exists_hint(e, only_new))
}

/// The error of an upload, which says so when the store refused to replace the object.
fn exists_hint(e: Error, only_new: bool) -> Error {
    // 412 from S3, 409 from Azure, or from S3 while another upload of the object is under way.
    if only_new && matches!(super::error_status(&e), Some(409 | 412)) {
        return Error::InvalidArgument(format!("{e}: the file exists: remove it first, or allow overwriting"));
    }
    e
}

/// The size of the parts of an upload, the last one apart: S3 takes 5 MiB at least, and some services want
/// parts of one size.
const PART_SIZE: u64 = 8 << 20;

/// The most parts of an upload to S3, whose parts are larger when the file needs it.
const MAX_PARTS: u64 = 10_000;

/// The parts sent at once, each held in memory: fewer when they would hold more than [`PARTS_HELD`]
/// bytes, and at least one.
const PARTS_AT_ONCE: u64 = 8;
const PARTS_HELD: u64 = 256 << 20;

/// How long the answer to a part that was sent is awaited once the upload has failed, or a fork or an
/// outer operation has cancelled it, so that its abort follows the part. A fork waits as long for the
/// parts in flight. A part answered later than this may be kept by the store after the abort.
const PART_ANSWER_GRACE: std::time::Duration = std::time::Duration::from_secs(10);

/// [`put_if`] of a local file, in parts sent at once when it is larger than two of them: a connection
/// to a store is slower than the network of a machine near it.
pub(crate) fn put_file(remote: &Remote, path: &Path, only_new: bool) -> Result<()> {
    if std::fs::metadata(path)?.len() <= 2 * PART_SIZE {
        return put_if(remote, file_payload(path), only_new);
    }
    match put_parts(remote, path, only_new, PART_SIZE) {
        // A store may take the file whole only: an Azure token that may only create blobs, a bucket whose
        // encryption key needs one more permission for parts, or a service that has no parts. A file that
        // one request cannot hold would be sent in parts again.
        // Not a cancelled upload, which would write the file after its cancellation.
        Err(e)
            if !super::cancelled()
                && matches!(super::error_status(&e), Some(400 | 403 | 405 | 501))
                && std::fs::metadata(path)?.len() <= MAX_SINGLE_UPLOAD =>
        {
            put_if(remote, file_payload(path), only_new)
        }
        sent => sent,
    }
}

/// Uploads a file in parts of `part_size` bytes at least (an S3 multipart upload, the blocks of an Azure
/// blob). The object is replaced once all have arrived, by the last request. An upload to S3 that
/// fails is aborted, since the parts of one left incomplete are kept, and billed; Azure drops them.
fn put_parts(remote: &Remote, path: &Path, only_new: bool, part_size: u64) -> Result<()> {
    writable(remote)?;
    let stamp = file_stamp(path)?;
    let len = stamp.0;
    let changed = || Error::Io(std::io::Error::other(format!("{}: changed while it was uploaded", path.display())));
    let cancelled = || Error::Io(std::io::Error::other("the upload in parts was cancelled"));
    let part_size = part_size.max(len.div_ceil(MAX_PARTS));
    let count = len.div_ceil(part_size);
    let s3 = matches!(remote, Remote::S3(_));
    let version = || if s3 { Vec::new() } else { vec![("x-ms-version".to_string(), "2021-08-06".to_string())] };
    let (mut upload, mut region) = (String::new(), None);
    if s3 {
        let reply = write_request("POST", remote, "?uploads", &[], Payload::Empty, Accept::Success)?;
        let text = String::from_utf8_lossy(&reply.body);
        let id = crate::vsi::listing::xml_elements(&text, "UploadId").first().map(|id| crate::vsi::listing::xml_unescape(id.trim()));
        let id = id.filter(|id| !id.is_empty()).ok_or_else(|| Error::Http("the store gave no id for an upload in parts".into()))?;
        (upload, region) = (format!("uploadId={}", s3::uri_encode(&id, true)), reply.region);
    }
    // In the region the first request found: a part is not sent to another one first.
    let request = |method: &str, query: &str, headers: &[(String, String)], payload: Payload, accept: Accept| {
        let auth = if s3 { (Credentials::from_env(), region.clone().or_else(s3::region_from_env)) } else { (None, None) };
        write_request_with(method, remote, query, headers, payload, accept, auth, &[])
    };
    // The blocks of all the uploads of an Azure blob are kept together, so the ids of each start with
    // bits of its own: no list names the block of another, whose file would be mixed with this one. The
    // process is hashed too, as a forked one has the keys of its parent. Hexadecimal digits, whose
    // base64 needs no escape, as many for each block.
    let own = std::hash::BuildHasher::hash_one(&std::collections::hash_map::RandomState::new(), std::process::id());
    let block = |number: u64| base64(format!("{own:016x}{number:011}").as_bytes());
    // Sends a part, and returns its entity tag, which S3 gives.
    let send = |index: u64| -> Result<Option<String>> {
        use std::io::{Seek, SeekFrom};
        // No part is started once an enclosing operation or a fork has cancelled the upload.
        if super::cancelled() {
            return Err(cancelled());
        }
        let (start, number) = (index * part_size, index + 1);
        let size = part_size.min(len - start);
        let mut bytes = Vec::with_capacity(size as usize);
        let mut file = std::fs::File::open(path)?;
        file.seek(SeekFrom::Start(start))?;
        if file.take(size).read_to_end(&mut bytes)? as u64 != size {
            return Err(changed());
        }
        let query = if s3 { format!("?partNumber={number}&{upload}") } else { format!("?comp=block&blockid={}", block(number)) };
        // Answered even when another part has failed, or a fork or an outer operation cancels the upload:
        // the workers stop taking parts then, but a part already sent is awaited for its answer, up to
        // PART_ANSWER_GRACE, before the abort. A store that answers later may still keep it.
        let put = || request("PUT", &query, &version(), Payload::Bytes(bytes), Accept::Success);
        let reply = super::answered_within(PART_ANSWER_GRACE, put)?;
        if s3 && reply.etag.is_none() {
            return Err(Error::Http("the store gave no entity tag for a part of an upload".into()));
        }
        Ok(reply.etag)
    };
    let complete = || -> Result<()> {
        let at_once = PARTS_AT_ONCE.min(PARTS_HELD / part_size).max(1);
        let tags = crate::par::map_waiting(count as usize, at_once as usize, |i| send(i as u64))?;
        if file_stamp(path)? != stamp {
            return Err(changed());
        }
        // Parts answered within their grace leave a cancelled upload complete: it is not put together.
        if super::cancelled() {
            return Err(cancelled());
        }
        let mut headers = version();
        if only_new {
            headers.push(("if-none-match".into(), "*".into()));
        }
        if !s3 {
            let blocks: String = (1..=count).map(|number| format!("<Latest>{}</Latest>", block(number))).collect();
            let list = format!("<?xml version=\"1.0\" encoding=\"utf-8\"?><BlockList>{blocks}</BlockList>");
            let put = || request("PUT", "?comp=blocklist", &headers, Payload::Bytes(list.into()), Accept::Success);
            return super::answered_within(PART_ANSWER_GRACE, put).map(drop);
        }
        let parts: String = (1..)
            .zip(tags.iter().flatten())
            .map(|(number, tag)| format!("<Part><PartNumber>{number}</PartNumber><ETag>{tag}</ETag></Part>"))
            .collect();
        let list = format!("<CompleteMultipartUpload xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">{parts}</CompleteMultipartUpload>");
        // Awaited, as the parts were: a completion cancelled in flight may still replace the object. One
        // answered later than PART_ANSWER_GRACE fails even when the store has replaced it.
        let post = || request("POST", &format!("?{upload}"), &headers, Payload::Bytes(list.into()), Accept::Success);
        let reply = super::answered_within(PART_ANSWER_GRACE, post)?;
        // S3 answers 200 before it has put the parts together, and an error may follow.
        let text = String::from_utf8_lossy(&reply.body);
        if !text.contains("<CompleteMultipartUploadResult") {
            let names = request_names(remote, "", &reply.redirected, &[]);
            let text = quoted_reply(&reply.body, &names.iter().map(String::as_str).collect::<Vec<_>>());
            return Err(Error::Http(format!("the store did not complete the upload in parts: {text}")));
        }
        Ok(())
    };
    complete().map_err(|e| {
        // Sent and awaited even when an enclosing operation or a fork has cancelled the upload, as its
        // parts were. A cancelled request is not retried by the request itself, so the abort is retried
        // here then, when the store answers it 429 or 5xx: a busy store would otherwise keep the parts.
        // Its attempts share one grace, so that a silent store holds a cancelled upload, or a fork, no longer.
        let abort = || {
            let until = std::time::Instant::now() + PART_ANSWER_GRACE;
            let left = || until.saturating_duration_since(std::time::Instant::now());
            let send = || super::answered_within(left(), || request("DELETE", &format!("?{upload}"), &[], Payload::Empty, Accept::Missing));
            let options = HttpOptions::from_env();
            let mut sent = send();
            for attempt in 0..options.max_retry {
                let delay = options.retry_delay.saturating_mul(1 << attempt.min(16));
                let retry = sent
                    .as_ref()
                    .is_err_and(|e| super::cancelled() && super::error_status(e).is_some_and(|s| matches!(s, 429 | 500..=504)));
                if !retry || delay >= left() {
                    break;
                }
                std::thread::sleep(delay);
                sent = send();
            }
            sent
        };
        if s3 && let Err(abort) = abort() {
            crate::warnings::warn(format!("the parts of a failed upload were not removed, and the store may bill them: {abort}"));
        }
        exists_hint(e, only_new)
    })
}

/// Deletes an object. A missing object is not an error.
pub(crate) fn delete(remote: &Remote) -> Result<()> {
    writable(remote)?;
    let headers: Vec<(String, String)> = match remote {
        Remote::Url(_) => vec![("x-ms-version".into(), "2021-08-06".into())],
        Remote::S3(_) => Vec::new(),
    };
    write_request("DELETE", remote, "", &headers, Payload::Empty, Accept::Missing)?;
    Ok(())
}

/// The most keys of one `DeleteObjects` request, S3's limit.
const MAX_DELETE_KEYS: usize = 1000;

/// Deletes objects of an S3 bucket, request after request in order (S3 does not define the order
/// of the keys within one request): up to 1000 keys per `DeleteObjects` request
/// (`POST ?delete`). A key XML cannot carry (a control character) is deleted with a request of its
/// own, between the batches before and after it, as is every key once the service answers that
/// it does not implement multi-object deletion (some S3-compatible services do not). Missing
/// objects are not errors; a key the service fails to delete is, after its batch. The `groups`
/// are deleted one after another: no request mixes keys of two groups, and a group starts once
/// the previous one is deleted.
pub(crate) fn delete_objects(bucket: &str, groups: &[&[String]]) -> Result<()> {
    let one = |key: &str| delete(&Remote::S3(S3Object { bucket: bucket.to_string(), key: key.to_string() }));
    let mut multi = true;
    // The pending keys, with their XML text.
    let mut batch: Vec<(&str, String)> = Vec::new();
    // Sends the pending batch; one request per key from the first refusal on, as before.
    let flush = |batch: &mut Vec<(&str, String)>, multi: &mut bool| -> Result<()> {
        if !batch.is_empty() && !(*multi && delete_batch(bucket, batch)?) {
            *multi = false;
            batch.iter().try_for_each(|(k, _)| one(k))?;
        }
        batch.clear();
        Ok(())
    };
    for group in groups {
        for key in group.iter() {
            if let Some(xml) = xml_key(key).filter(|_| multi) {
                batch.push((key, xml));
                if batch.len() == MAX_DELETE_KEYS {
                    flush(&mut batch, &mut multi)?;
                }
            } else {
                flush(&mut batch, &mut multi)?;
                one(key)?;
            }
        }
        flush(&mut batch, &mut multi)?;
    }
    Ok(())
}

/// One `DeleteObjects` request, in quiet mode (only failures are reported). `false` when the
/// service does not implement it: 405, 501 or a 400 whose code says so, or a success without a
/// `DeleteResult`. Other statuses (after retries) are errors.
fn delete_batch(bucket: &str, keys: &[(&str, String)]) -> Result<bool> {
    let mut xml = String::from(
        r#"<?xml version="1.0" encoding="UTF-8"?><Delete xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><Quiet>true</Quiet>"#,
    );
    for (_, key) in keys {
        xml += &format!("<Object><Key>{key}</Key></Object>");
    }
    xml += "</Delete>";
    let body = xml.into_bytes();
    let mut md5 = crate::vsi::md5::Md5::new();
    md5.update(&body);
    let headers = [("content-md5".to_string(), base64(&md5.finish())), ("content-type".to_string(), "application/xml".to_string())];
    let bucket_url = Remote::S3(S3Object { bucket: bucket.to_string(), key: String::new() });
    // The keys are in the request's body: its reply may repeat them too.
    let names: Vec<&str> = keys.iter().map(|(key, _)| *key).collect();
    let reply = write_request_named("POST", &bucket_url, "?delete", &headers, Payload::Bytes(body), Accept::Unimplemented, &names);
    for (key, _) in keys {
        super::forget_object(&Remote::S3(S3Object { bucket: bucket.to_string(), key: key.to_string() }));
    }
    let reply = reply?;
    // The reply may repeat where the request was redirected, too.
    let names: Vec<&str> = names.into_iter().chain(reply.redirected.iter().map(String::as_str)).collect();
    let text = String::from_utf8_lossy(&reply.body);
    let code = crate::vsi::listing::xml_elements(&text, "Code").first().map(|c| c.trim().to_string()).unwrap_or_default();
    let unimplemented = match reply.status {
        200..300 => !text.contains("<DeleteResult"),
        400 => matches!(code.as_str(), "NotImplemented" | "MethodNotAllowed"),
        // The only other statuses write_request returns for this request.
        405 | 501 => true,
        _ => false,
    };
    if unimplemented {
        if HttpOptions::from_env().log {
            eprintln!("terrio: DeleteObjects s3://{bucket} -> {} {code}: deleting one key per request", reply.status);
        }
        return Ok(false);
    }
    if !(200..300).contains(&reply.status) {
        let text = quoted_reply(&reply.body, &names);
        return Err(Error::Http(format!("POST s3://{bucket}/?delete: status {}: {text}", reply.status)));
    }
    // Missing keys are deleted already (some services report them). The reply is read up to a
    // size limit, so the count is a lower bound; the first key is always reported.
    let failed: Vec<(String, String)> = crate::vsi::listing::xml_elements(&text, "Error")
        .into_iter()
        .map(|e| {
            let field = |name: &str| crate::vsi::listing::xml_elements(e, name).first().map(|v| crate::vsi::listing::xml_unescape(v));
            (field("Key").unwrap_or_default(), format!("{}: {}", field("Code").unwrap_or_default(), field("Message").unwrap_or_default()))
        })
        .filter(|(_, error)| !error.starts_with("NoSuchKey:"))
        .collect();
    match failed.first() {
        None => Ok(true),
        Some((key, error)) => Err(Error::Http(format!(
            "DeleteObjects: at least {} key(s) not deleted, the first {}: {}",
            failed.len(),
            echoes_redacted(&crate::vsi::redact_diagnostic_location(&format!("s3://{bucket}/{key}")), &names),
            echoes_redacted(error.trim_end_matches(": "), &names)
        ))),
    }
}

/// A key as XML text, or `None` when XML 1.0 cannot carry it. Whitespace other than spaces is
/// written as character references, which XML parsers do not normalize.
fn xml_key(key: &str) -> Option<String> {
    let mut out = String::with_capacity(key.len());
    for c in key.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\t' | '\n' | '\r' => out.push_str(&format!("&#{};", c as u32)),
            c if (c as u32) < 0x20 || c == '\u{FFFE}' || c == '\u{FFFF}' => return None,
            c => out.push(c),
        }
    }
    Some(out)
}

/// Standard base64 with padding (for `Content-MD5`).
fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk.iter().enumerate().fold(0u32, |n, (i, &b)| n | u32::from(b) << (16 - 8 * i));
        for i in 0..4 {
            out.push(if i <= chunk.len() { ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' });
        }
    }
    out
}

/// Copies an S3 object to another key of the same service, server side (no bytes through this
/// process). Objects up to 5 GiB.
pub(crate) fn s3_copy(from: &S3Object, to: &S3Object, size: u64) -> Result<()> {
    if size > MAX_SINGLE_UPLOAD {
        return Err(Error::Unsupported(format!("{size} bytes: copies larger than 5 GiB (multipart copies) are not supported")));
    }
    let source = format!("/{}/{}", from.bucket, s3::uri_encode(&from.key, false));
    let reply =
        write_request("PUT", &Remote::S3(to.clone()), "", &[("x-amz-copy-source".into(), source)], Payload::Empty, Accept::Success)?;
    // S3 may answer 200 with an error in the body.
    let text = String::from_utf8_lossy(&reply.body);
    if reply.status == 200 && text.contains("<Error>") {
        let names: Vec<&str> =
            [to.key.as_str(), from.key.as_str()].into_iter().chain(reply.redirected.iter().map(String::as_str)).collect();
        let text = quoted_reply(&reply.body, &names);
        let to = crate::vsi::redact_diagnostic_location(&format!("s3://{}/{}", to.bucket, to.key)).into_owned();
        return Err(Error::Http(format!("copy to {to}: {text}")));
    }
    Ok(())
}

/// A local path's bytes as an upload.
pub(crate) fn file_payload(path: &Path) -> Payload {
    Payload::File(path.to_path_buf(), None)
}

/// A local path's bytes as an upload, with their SHA-256 (hex), computed as they were written.
pub(crate) fn hashed_file_payload(path: &Path, sha256: String) -> Payload {
    Payload::File(path.to_path_buf(), Some(sha256))
}

#[cfg(all(test, feature = "zarr"))]
mod part_tests {
    use super::*;
    use crate::drivers::zarr::remote_tests::with_bucket;

    const SIGNED: [(&str, &str); 3] = [("AWS_NO_SIGN_REQUEST", "NO"), ("AWS_ACCESS_KEY_ID", "key"), ("AWS_SECRET_ACCESS_KEY", "secret")];

    fn file(size: usize) -> tempfile::NamedTempFile {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), (0..size).map(|i| (i % 251) as u8).collect::<Vec<_>>()).unwrap();
        file
    }

    /// An S3 object, and an Azure blob of the same path, at the server the options name.
    fn remotes() -> [Remote; 2] {
        let endpoint = format!("http://{}", crate::config::get("AWS_S3_ENDPOINT").unwrap().trim_start_matches("http://"));
        let object = S3Object { bucket: "bucket".into(), key: "dir/a b.tif".into() };
        [Remote::S3(object), Remote::Url(format!("{endpoint}/bucket/dir/a%20b.tif"))]
    }

    /// Runs `f` with each remote, its requests signed or not, and the path of its object.
    fn each(f: impl Fn(&std::sync::Mutex<crate::drivers::zarr::remote_tests::Bucket>, &Remote)) {
        for (remote, options) in [(0, &SIGNED[..]), (0, &[]), (1, &[])] {
            with_bucket(|bucket| {
                let endpoint = crate::config::get("AWS_S3_ENDPOINT").unwrap();
                crate::config::with_options(options, || {
                    crate::config::with_options(&[("CPL_AZURE_ENDPOINT", &endpoint)], || f(bucket, &remotes()[remote]))
                });
            });
        }
    }

    const PATH: &str = "/bucket/dir/a%20b.tif";

    /// A file sent in parts is the object, whatever its size leaves for the last part, one part after a
    /// busy store (503) too. No part is left, and no other request is sent.
    #[test]
    fn a_file_sent_in_parts_is_the_object() {
        each(|bucket, remote| {
            for size in [1, 999, 1000, 1001, 20_000, 20_001] {
                let file = file(size);
                bucket.lock().unwrap().requests.clear();
                bucket.lock().unwrap().busy.insert(format!("{PATH}?partNumber=1&uploadId=id%2F1"));
                put_parts(remote, file.path(), false, 1000).unwrap();
                let mut b = bucket.lock().unwrap();
                assert_eq!(b.objects[PATH], std::fs::read(file.path()).unwrap(), "{size}");
                assert!(b.parts.is_empty());
                let (parts, retried) = (size.div_ceil(1000), usize::from(matches!(remote, Remote::S3(_))));
                // The first and last requests of S3, the last one of Azure.
                assert_eq!(b.requests.len(), parts + 2 * retried + 1, "{size}: {:?}", b.requests);
                b.busy.clear();
            }
        });
    }

    /// The blocks of two uploads of one Azure blob do not replace each other, and a third one, complete
    /// while they are there, is its own file.
    #[test]
    fn uploads_of_one_blob_at_once_are_not_mixed() {
        each(|bucket, remote| {
            if matches!(remote, Remote::S3(_)) {
                return;
            }
            bucket.lock().unwrap().objects.insert(PATH.into(), b"old".to_vec());
            for uploads in [1, 2] {
                // Stopped before the end, by an object that is there: the blocks stay.
                put_parts(remote, file(20_001).path(), true, 1000).unwrap_err();
                let b = bucket.lock().unwrap();
                assert_eq!(b.parts[PATH].len(), uploads * 21);
                // A blob takes ids of one length only.
                assert!(b.parts[PATH].keys().all(|id| id.len() == 36 && id.bytes().all(|c| c.is_ascii_alphanumeric())));
            }
            let third = file(15_000);
            put_parts(remote, third.path(), false, 1000).unwrap();
            assert_eq!(bucket.lock().unwrap().objects[PATH], std::fs::read(third.path()).unwrap());
        });
    }

    /// A large file is sent whole when the store refuses its parts, or to start an upload in parts. An
    /// object is kept when the file is refused whole too, or when it is there and only new ones are written.
    #[test]
    fn a_file_whose_parts_are_refused_is_sent_whole() {
        each(|bucket, remote| {
            let file = file(2 * PART_SIZE as usize + 1);
            let queries: &[&str] = if matches!(remote, Remote::S3(_)) { &["uploads", "partNumber="] } else { &["comp=block&blockid="] };
            for query in queries {
                for refusal in ["400 Bad Request", "403 Forbidden", "405 Method Not Allowed", "501 Not Implemented"] {
                    {
                        let mut b = bucket.lock().unwrap();
                        b.objects.clear();
                        (b.refused, b.refusal) = ([format!("{PATH}?{query}")].into(), Some(refusal));
                    }
                    put_file(remote, file.path(), true).unwrap();
                    let b = bucket.lock().unwrap();
                    assert!(b.objects[PATH] == std::fs::read(file.path()).unwrap(), "{query}: {refusal}");
                    assert!(b.parts.is_empty(), "{query}: {refusal}");
                }
                bucket.lock().unwrap().objects.insert(PATH.into(), b"old".to_vec());
                let error = put_file(remote, file.path(), true).unwrap_err().to_string();
                assert!(error.contains("allow overwriting"), "{error}");
                bucket.lock().unwrap().refused.insert(PATH.into());
                assert!(put_file(remote, file.path(), false).unwrap_err().to_string().contains("501"));
                assert_eq!(bucket.lock().unwrap().objects[PATH], b"old");
            }
        });
    }

    /// An upload cancelled while its last part is being received, which is answered within its grace,
    /// is not put together: the object is kept, and no part is left in S3.
    #[test]
    fn an_upload_cancelled_after_its_last_part_is_sent_is_not_completed() {
        each(|bucket, remote| {
            let file = file(1000);
            {
                let mut b = bucket.lock().unwrap();
                b.objects.insert(PATH.into(), b"old".to_vec());
                b.upload_time = std::time::Duration::from_millis(300);
            }
            let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let finished = std::sync::atomic::AtomicBool::new(false);
            let put = std::thread::scope(|scope| {
                scope.spawn(|| {
                    // Once the part is being received, until the upload returns.
                    while bucket.lock().unwrap().uploads.0 == 0 && !finished.load(std::sync::atomic::Ordering::SeqCst) {
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    flag.store(true, std::sync::atomic::Ordering::SeqCst);
                });
                let _scope = crate::http::ReadCancellation::capture_with(flag.clone()).enter();
                let put = put_parts(remote, file.path(), false, 1000);
                finished.store(true, std::sync::atomic::Ordering::SeqCst);
                put
            });
            let error = put.unwrap_err().to_string();
            assert!(error.contains("cancelled"), "{error}");
            let b = bucket.lock().unwrap();
            assert_eq!(b.objects[PATH], b"old");
            assert!(!matches!(remote, Remote::S3(_)) || b.parts.is_empty(), "{:?}", b.requests);
        });
    }

    /// An upload cancelled while its completion is being received reports what the store did: it
    /// succeeds when the object was replaced, and fails when it was not (on S3 too, whose abort may
    /// arrive first and leave the completion no upload).
    #[test]
    fn an_upload_cancelled_while_it_is_completed_reports_the_outcome() {
        each(|bucket, remote| {
            let file = file(1000);
            {
                let mut b = bucket.lock().unwrap();
                b.objects.insert(PATH.into(), b"old".to_vec());
                b.upload_time = std::time::Duration::from_millis(300);
            }
            let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let finished = std::sync::atomic::AtomicBool::new(false);
            let wait = |done: &dyn Fn(&crate::drivers::zarr::remote_tests::Bucket) -> bool| {
                while !done(&bucket.lock().unwrap()) && !finished.load(std::sync::atomic::Ordering::SeqCst) {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
            };
            let put = std::thread::scope(|scope| {
                scope.spawn(|| {
                    // The part answered, then the completion being received.
                    wait(&|b| b.requests.iter().any(|(_, target)| target.contains("partNumber=") || target.contains("blockid=")));
                    wait(&|b| b.uploads.0 > 0);
                    flag.store(true, std::sync::atomic::Ordering::SeqCst);
                });
                let _scope = crate::http::ReadCancellation::capture_with(flag.clone()).enter();
                let put = put_parts(remote, file.path(), false, 1000);
                finished.store(true, std::sync::atomic::Ordering::SeqCst);
                put
            });
            // A completion the client gave up on would be done by now.
            std::thread::sleep(std::time::Duration::from_millis(600));
            let replaced = bucket.lock().unwrap().objects[PATH] != b"old";
            assert_eq!(put.is_ok(), replaced, "{:?}", put.err());
            assert!(!matches!(remote, Remote::S3(_)) || bucket.lock().unwrap().parts.is_empty());
        });
    }

    /// A file that one request cannot hold is not sent again when its parts are refused.
    #[test]
    fn a_file_over_the_single_limit_is_sent_once() {
        each(|bucket, remote| {
            let file = tempfile::NamedTempFile::new().unwrap();
            file.as_file().set_len(MAX_SINGLE_UPLOAD + 1).unwrap();
            let s3 = matches!(remote, Remote::S3(_));
            let query = if s3 { "partNumber=" } else { "comp=block&blockid=" };
            {
                let mut b = bucket.lock().unwrap();
                (b.refused, b.refusal) = ([format!("{PATH}?{query}")].into(), None);
                b.requests.clear();
            }
            put_file(remote, file.path(), false).unwrap_err();
            let b = bucket.lock().unwrap();
            // One upload: one start on S3, and on Azure blocks of one prefix, the upload's own.
            let uploads = if s3 {
                b.requests.iter().filter(|(_, target)| target.ends_with("?uploads")).count()
            } else {
                let ids = b.requests.iter().filter_map(|(_, target)| target.split_once("blockid=")).map(|(_, id)| &id[..20]);
                ids.collect::<std::collections::HashSet<_>>().len()
            };
            assert_eq!(uploads, 1, "{:?}", b.requests);
        });
    }

    /// An upload in parts that fails keeps the object: a part that is refused, a file that is there
    /// and only new ones are written, and an error after the status. No part is left in S3, not even
    /// one that was being sent when another was refused, and that the store took after the refusal,
    /// nor when an enclosing operation had cancelled the upload. A part answered 503 after the refusal
    /// is not sent again.
    #[test]
    fn a_failed_upload_in_parts_keeps_the_object() {
        each(|bucket, remote| {
            let file = file(20_001);
            let s3 = matches!(remote, Remote::S3(_));
            let part = if s3 { "partNumber=7" } else { "comp=block&blockid=" };
            let busy = format!("{PATH}?partNumber=3&uploadId=id%2F1");
            for case in ["refused", "cancelled", "exists", "incomplete"] {
                if case == "incomplete" && !s3 {
                    continue;
                }
                let refused = case == "refused";
                {
                    let mut b = bucket.lock().unwrap();
                    b.objects.insert(PATH.into(), b"old".to_vec());
                    b.refused = refused.then(|| format!("{PATH}?{part}")).into_iter().collect();
                    b.incomplete = case == "incomplete";
                    // The other parts sent with the refused one arrive after its refusal, one of them busy.
                    b.upload_time = std::time::Duration::from_millis(if refused {
                        300
                    } else if case == "cancelled" {
                        100
                    } else {
                        0
                    });
                    // A busy store answers the abort of a cancelled upload 503 once.
                    b.busy = match case {
                        "refused" => [busy.clone()].into(),
                        "cancelled" => [format!("{PATH}?uploadId=id%2F1")].into(),
                        _ => Default::default(),
                    };
                    b.requests.clear();
                }
                // Cancelled by an enclosing operation once the upload has started and its first parts are sent.
                let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                let finished = std::sync::atomic::AtomicBool::new(false);
                let error = std::thread::scope(|scope| {
                    if case == "cancelled" {
                        scope.spawn(|| {
                            let started = |b: &crate::drivers::zarr::remote_tests::Bucket| {
                                b.requests.iter().any(|(_, target)| target.contains("partNumber=") || target.contains("blockid="))
                            };
                            // Until the upload returns, should it fail before any part.
                            while !started(&bucket.lock().unwrap()) && !finished.load(std::sync::atomic::Ordering::SeqCst) {
                                std::thread::sleep(std::time::Duration::from_millis(5));
                            }
                            flag.store(true, std::sync::atomic::Ordering::SeqCst);
                        });
                    }
                    // On this thread, which has the options that name the store.
                    let _scope = crate::http::ReadCancellation::capture_with(flag.clone()).enter();
                    let put = crate::warnings::capture(|| put_parts(remote, file.path(), case == "exists", 1000));
                    finished.store(true, std::sync::atomic::Ordering::SeqCst);
                    put
                });
                let (error, warnings) = (error.0.unwrap_err().to_string(), error.1);
                // The abort is answered, the enclosing cancellation notwithstanding.
                assert!(!warnings.iter().any(|w| w.contains("not removed")), "{case}: {warnings:?}");
                let expected = match case {
                    "refused" => "403",
                    "cancelled" => "cancelled",
                    "exists" => "allow overwriting",
                    _ => "InternalError",
                };
                assert!(error.contains(expected), "{case}: {error}");
                // A part the client gave up on would arrive by now.
                let time = bucket.lock().unwrap().upload_time;
                std::thread::sleep(time * 2);
                let b = bucket.lock().unwrap();
                assert_eq!(b.objects[PATH], b"old", "{case}");
                assert!(!s3 || b.parts.is_empty(), "{case}: {:?}", b.requests);
                if s3 && case == "refused" {
                    assert_eq!(b.requests.iter().filter(|(_, target)| *target == busy).count(), 1, "{:?}", b.requests);
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::io::{BufRead, BufReader, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    fn reply(mut stream: TcpStream, status: u16, location: &str) -> Vec<u8> {
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let mut length = 0;
        loop {
            line.clear();
            reader.read_line(&mut line).unwrap();
            if line.trim().is_empty() {
                break;
            }
            if let Some((key, value)) = line.split_once(':')
                && key.eq_ignore_ascii_case("content-length")
            {
                length = value.trim().parse().unwrap();
            }
        }
        let mut body = vec![0; length];
        reader.read_exact(&mut body).unwrap();
        write!(stream, "HTTP/1.1 {status} Test\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
        body
    }

    /// Answers one request with 200: its request line's path, its headers (names in lower case)
    /// and its body.
    fn signed_reply(stream: TcpStream) -> (String, Vec<(String, String)>, Vec<u8>) {
        answer_with(stream, "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
    }

    /// Answers one request with `response`: its request line's path, its headers (names in lower
    /// case) and its body.
    fn answer_with(mut stream: TcpStream, response: &str) -> (String, Vec<(String, String)>, Vec<u8>) {
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let (mut length, mut headers, mut line) = (0, Vec::new(), String::new());
        reader.read_line(&mut line).unwrap();
        let path = line.split(' ').nth(1).unwrap().to_string();
        line.clear();
        while reader.read_line(&mut line).unwrap() > 2 {
            if let Some((key, value)) = line.split_once(':') {
                let (key, value) = (key.trim().to_ascii_lowercase(), value.trim().to_string());
                if key == "content-length" {
                    length = value.parse().unwrap();
                }
                headers.push((key, value));
            }
            line.clear();
        }
        let mut body = vec![0; length];
        reader.read_exact(&mut body).unwrap();
        stream.write_all(response.as_bytes()).unwrap();
        (path, headers, body)
    }

    /// A write to an S3-compatible endpoint (`AWS_S3_ENDPOINT`) follows the region its server names,
    /// as a read does: such servers name their regions freely (`RegionOne`, `my_region`), and the
    /// write is signed again for it.
    #[test]
    fn a_write_to_an_s3_endpoint_follows_the_region_its_server_names() {
        let creds = Credentials { access_key_id: "TESTKEY".into(), secret_access_key: "secret".into(), session_token: None };
        for region in ["fr-par", "RegionOne", "my_region"] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let endpoint = format!("http://{}", listener.local_addr().unwrap());
            let named =
                format!("HTTP/1.1 400 Bad Request\r\nx-amz-bucket-region: {region}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            let server = std::thread::spawn(move || {
                let first = answer_with(listener.accept().unwrap().0, &named);
                (first, signed_reply(listener.accept().unwrap().0))
            });
            let remote = Remote::S3(S3Object { bucket: "bucket".into(), key: "key".into() });
            let options = [("AWS_S3_ENDPOINT", endpoint.as_str()), ("AWS_VIRTUAL_HOSTING", "FALSE"), ("AWS_HTTPS", "NO")];
            let sent = crate::config::with_options(&options, || {
                write_request_with("PUT", &remote, "", &[], Payload::Bytes(vec![7; 10]), Accept::Success, (Some(creds.clone()), None), &[])
            });
            assert!(sent.as_ref().is_ok(), "{region}: {:?}", sent.err());
            let (_, (_, headers, body)) = server.join().unwrap();
            let authorization = headers.iter().find(|(k, _)| k == "authorization").map(|(_, v)| v.clone()).unwrap();
            assert!(authorization.contains(&format!("/{region}/s3/aws4_request")), "{region}: {authorization}");
            assert_eq!(body, vec![7; 10], "{region}");
        }
    }

    /// A write whose parallel work is cancelled is still answered within the grace it is given, and
    /// fails at its end when the answer takes longer. It is sent once either way.
    #[test]
    fn a_cancelled_write_is_answered_within_its_grace() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        for (delay, answered) in [(Duration::from_millis(300), true), (Duration::from_secs(8), false)] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let remote = Remote::Url(format!("http://{}/a", listener.local_addr().unwrap()));
            let sent = Arc::new(AtomicUsize::new(0));
            let counted = sent.clone();
            std::thread::spawn(move || {
                for stream in listener.incoming().flatten() {
                    counted.fetch_add(1, Ordering::SeqCst);
                    std::thread::spawn(move || {
                        std::thread::sleep(delay);
                        reply(stream, 200, "")
                    });
                }
            });
            let _scope = crate::http::ReadCancellation::capture_with(Arc::new(AtomicBool::new(true))).enter();
            let started = std::time::Instant::now();
            let options = [("GDAL_HTTP_MAX_RETRY", "2"), ("GDAL_HTTP_RETRY_DELAY", "0")];
            let written = crate::config::with_options(&options, || {
                crate::http::answered_within(Duration::from_secs(2), || {
                    write_request_with("PUT", &remote, "", &[], Payload::Bytes(vec![7; 10]), Accept::Success, (None, None), &[])
                })
            });
            assert_eq!(written.is_ok(), answered, "{delay:?}: {:?}", written.err());
            assert!(started.elapsed() < Duration::from_secs(5), "{delay:?}: waited {:?}", started.elapsed());
            assert_eq!(sent.load(Ordering::SeqCst), 1, "{delay:?}");
        }
    }

    /// A write answered 429 or 503 with a `Retry-After` is sent again no sooner than it asks (a number
    /// of seconds), as a read is, even when the backoff itself is zero.
    #[test]
    fn a_write_waits_for_the_retry_after_of_a_throttled_answer() {
        for (status, asked) in [(503, "1"), (429, "1"), (503, "-")] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let remote = Remote::Url(format!("http://{}/a", listener.local_addr().unwrap()));
            let arrivals = Arc::new(Mutex::new(Vec::new()));
            let seen = arrivals.clone();
            std::thread::spawn(move || {
                for mut stream in listener.incoming().flatten() {
                    let mut seen = seen.lock().unwrap();
                    seen.push(std::time::Instant::now());
                    if seen.len() > 1 {
                        reply(stream, 200, "");
                        continue;
                    }
                    let retry_after = if asked == "-" { String::new() } else { format!("Retry-After: {asked}\r\n") };
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut line = String::new();
                    let mut body_length = 0;
                    while reader.read_line(&mut line).unwrap() > 2 {
                        if let Some((name, value)) = line.split_once(':')
                            && name.eq_ignore_ascii_case("content-length")
                        {
                            body_length = value.trim().parse().unwrap();
                        }
                        line.clear();
                    }
                    // The body is read before the answer: closing a connection with it unread can reset the
                    // connection, and the client would then send the request again as a transport failure,
                    // with no wait, instead of as the throttled answer it was sent.
                    std::io::copy(&mut reader.by_ref().take(body_length), &mut std::io::sink()).unwrap();
                    write!(stream, "HTTP/1.1 {status} Test\r\n{retry_after}Content-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
                }
            });
            let options = [("GDAL_HTTP_MAX_RETRY", "1"), ("GDAL_HTTP_RETRY_DELAY", "0")];
            let written = crate::config::with_options(&options, || {
                write_request_with("PUT", &remote, "", &[], Payload::Bytes(vec![7; 10]), Accept::Success, (None, None), &[])
            });
            written.unwrap();
            let arrivals = arrivals.lock().unwrap();
            assert_eq!(arrivals.len(), 2, "{status} {asked}");
            let gap = arrivals[1] - arrivals[0];
            if asked == "-" {
                assert!(gap < Duration::from_millis(900), "{status}: no Retry-After, waited {gap:?}");
            } else {
                assert!(gap >= Duration::from_millis(900), "{status} Retry-After {asked}: waited {gap:?}");
            }
        }
    }

    /// A write answered 503, or whose connection closes unanswered, is not sent again when its work is
    /// cancelled while it backs off: the answer, or the error, is its result, as soon as it is cancelled.
    #[test]
    fn a_write_cancelled_while_it_backs_off_is_not_sent_again() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        for answered in [true, false] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let remote = Remote::Url(format!("http://{}/a", listener.local_addr().unwrap()));
            let sent = Arc::new(AtomicUsize::new(0));
            let counted = sent.clone();
            std::thread::spawn(move || {
                for stream in listener.incoming().flatten() {
                    counted.fetch_add(1, Ordering::SeqCst);
                    if answered {
                        reply(stream, 503, "");
                    } else {
                        let mut line = String::new();
                        BufReader::new(stream).read_line(&mut line).unwrap();
                    }
                }
            });
            let flag = Arc::new(AtomicBool::new(false));
            let _scope = crate::http::ReadCancellation::capture_with(flag.clone()).enter();
            let cancel = std::thread::spawn({
                let (flag, sent) = (flag.clone(), sent.clone());
                move || {
                    while sent.load(Ordering::SeqCst) == 0 {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    std::thread::sleep(Duration::from_millis(200));
                    flag.store(true, Ordering::SeqCst);
                }
            });
            // A delay longer than any grace: the cancellation ends it.
            let options = [("GDAL_HTTP_MAX_RETRY", "3"), ("GDAL_HTTP_RETRY_DELAY", "30")];
            let started = std::time::Instant::now();
            let written = crate::config::with_options(&options, || {
                write_request_with("PUT", &remote, "", &[], Payload::Bytes(vec![7; 10]), Accept::Success, (None, None), &[])
            });
            cancel.join().unwrap();
            let error = written.err().map(|e| e.to_string()).unwrap_or_default();
            assert!(!answered || error.contains("503"), "{error}");
            assert_eq!(sent.load(Ordering::SeqCst), 1, "answered: {answered}: {error}");
            assert!(started.elapsed() < Duration::from_secs(5), "answered: {answered}: waited {:?}", started.elapsed());
        }
    }

    /// A fork during writes that are sent and stalled waits for them as long as their grace, and no
    /// longer: the writes then fail as cancelled.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_fork_waits_for_sent_writes_within_their_grace_only() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        crate::par::alone(45, || {
            // The fork protocol, registered before the writes.
            crate::par::map_waiting(2, 2, Ok).unwrap();
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let remote = Remote::Url(format!("http://{}/a", listener.local_addr().unwrap()));
            let sent = Arc::new(AtomicUsize::new(0));
            let counted = sent.clone();
            std::thread::spawn(move || {
                for stream in listener.incoming().flatten() {
                    counted.fetch_add(1, Ordering::SeqCst);
                    std::thread::spawn(move || {
                        std::thread::sleep(Duration::from_secs(30));
                        reply(stream, 200, "")
                    });
                }
            });
            let writing = std::thread::spawn(move || {
                crate::par::map_waiting(2, 2, |_| {
                    crate::http::answered_within(Duration::from_secs(2), || {
                        write_request_with("PUT", &remote, "", &[], Payload::Bytes(vec![7; 10]), Accept::Success, (None, None), &[])
                    })
                })
            });
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while sent.load(Ordering::SeqCst) < 2 && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            let started = std::time::Instant::now();
            let exit = crate::par::in_child(10, || true);
            let waited = started.elapsed();
            let written = writing.join().unwrap();
            assert!(waited >= Duration::from_millis(1500) && waited < Duration::from_secs(8), "the fork waited {waited:?}");
            assert!(written.is_err_and(|e| e.to_string().contains("cancelled")));
            assert_eq!(sent.load(Ordering::SeqCst), 2, "a cancelled write is not sent again");
            exit == Some(0)
        });
    }

    #[test]
    fn signed_file_uploads_read_the_file_once_when_they_can() {
        // Writes forget what the process-wide cache holds (and move its document epoch): not while a
        // test that relies on the cache runs.
        let _cache = crate::http::cache_eviction_test_guard();
        use sha2::{Digest, Sha256};
        let tmp = tempfile::tempdir().unwrap();
        let creds = Credentials { access_key_id: "TESTKEY".into(), secret_access_key: "secret".into(), session_token: None };
        let limit = SIGNED_BUFFER_LIMIT as usize;
        // (size, hash known, over HTTPS, bytes read besides sending the file, payload signed): a
        // small file is read into memory once and sent from there; a larger one is read to hash
        // it, then sent, over plain HTTP, and only sent, unsigned, over HTTPS; a file hashed as it
        // was written is only sent, signed.
        for (size, known, https, reads, signed) in [
            (100_000, false, false, 100_000, true),
            (100_000, false, true, 100_000, true),
            (limit, false, true, limit, true),
            (limit + 1, false, false, limit + 1, true),
            (limit + 1, false, true, 0, false),
            (100_000, true, false, 0, true),
            (limit + 1, true, true, 0, true),
        ] {
            let case = format!("{size} bytes, hash known: {known}, HTTPS: {https}");
            let path = tmp.path().join(format!("upload-{size}-{known}-{https}"));
            let data: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
            std::fs::write(&path, &data).unwrap();
            let sha256 = s3::hex(&Sha256::digest(&data));
            let payload = if known { hashed_file_payload(&path, sha256.clone()) } else { file_payload(&path) };
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let remote = Remote::Url(format!("http://{}/bucket/key", listener.local_addr().unwrap()));
            let server = std::thread::spawn(move || signed_reply(listener.accept().unwrap().0));
            FILE_READS.with(|c| c.set(0));
            ASSUME_HTTPS.with(|c| c.set(https));
            let sent = write_request_with("PUT", &remote, "", &[], payload, Accept::Success, (Some(creds.clone()), None), &[]);
            ASSUME_HTTPS.with(|c| c.set(false));
            sent.unwrap();
            let (target, headers, body) = server.join().unwrap();
            assert_eq!(FILE_READS.with(|c| c.get()), reads as u64, "{case}");
            assert!(body == data, "{case}");
            let header = |name: &str| headers.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone()).unwrap();
            let content_sha256 = header("x-amz-content-sha256");
            assert_eq!(content_sha256, if signed { sha256.as_str() } else { UNSIGNED_PAYLOAD }, "{case}");
            // The canonical request has the same payload hash as the header: recomputed from the
            // headers received, the signature is the one sent.
            let authorization = header("authorization");
            let signed_names = authorization.split("SignedHeaders=").nth(1).unwrap().split(',').next().unwrap();
            assert!(signed_names.split(';').any(|n| n == "x-amz-content-sha256"), "{case}: {authorization}");
            let signed_headers: Vec<(String, String)> = signed_names.split(';').map(|n| (n.to_string(), header(n))).collect();
            let (path, query) = target.split_once('?').unwrap_or((&target, ""));
            let expected =
                s3::authorization("PUT", path, query, &signed_headers, &content_sha256, &creds, "us-east-1", "s3", &header("x-amz-date"));
            assert_eq!(authorization, expected, "{case}");
        }
    }

    #[test]
    fn unsigned_uploads_fail_when_the_file_changes_while_it_is_sent() {
        // Writes forget what the process-wide cache holds (and move its document epoch): not while a
        // test that relies on the cache runs.
        let _cache = crate::http::cache_eviction_test_guard();
        let tmp = tempfile::tempdir().unwrap();
        let creds = Credentials { access_key_id: "TESTKEY".into(), secret_access_key: "secret".into(), session_token: None };
        let path = tmp.path().join("growing");
        std::fs::write(&path, vec![7u8; SIGNED_BUFFER_LIMIT as usize + 1]).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let remote = Remote::Url(format!("http://{}/bucket/key", listener.local_addr().unwrap()));
        let appended = path.clone();
        // The file grows after its body is received, before the service answers.
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let (mut length, mut line) = (0, String::new());
            while reader.read_line(&mut line).unwrap() > 2 {
                if let Some((key, value)) = line.split_once(':')
                    && key.eq_ignore_ascii_case("content-length")
                {
                    length = value.trim().parse().unwrap();
                }
                line.clear();
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            std::fs::OpenOptions::new().append(true).open(&appended).unwrap().write_all(b"more").unwrap();
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
        });
        ASSUME_HTTPS.with(|c| c.set(true));
        let sent = write_request_with("PUT", &remote, "", &[], file_payload(&path), Accept::Success, (Some(creds), None), &[]);
        ASSUME_HTTPS.with(|c| c.set(false));
        server.join().unwrap();
        let Err(err) = sent else { panic!("an upload of a file that changed succeeded") };
        assert!(err.to_string().contains("changed while it was uploaded"), "{err}");
    }

    #[test]
    fn unsigned_uploads_fail_when_the_file_is_removed_while_it_is_sent() {
        // Writes forget what the process-wide cache holds (and move its document epoch): not while a
        // test that relies on the cache runs.
        let _cache = crate::http::cache_eviction_test_guard();
        let tmp = tempfile::tempdir().unwrap();
        let creds = Credentials { access_key_id: "TESTKEY".into(), secret_access_key: "secret".into(), session_token: None };
        let path = tmp.path().join("removed");
        std::fs::write(&path, vec![7u8; SIGNED_BUFFER_LIMIT as usize + 1]).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let remote = Remote::Url(format!("http://{}/bucket/key", listener.local_addr().unwrap()));
        let removed = path.clone();
        // The file is removed after its body is received, before the service answers 200.
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let (mut length, mut line) = (0, String::new());
            while reader.read_line(&mut line).unwrap() > 2 {
                if let Some((key, value)) = line.split_once(':')
                    && key.eq_ignore_ascii_case("content-length")
                {
                    length = value.trim().parse().unwrap();
                }
                line.clear();
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            std::fs::remove_file(&removed).unwrap();
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
        });
        ASSUME_HTTPS.with(|c| c.set(true));
        let sent = write_request_with("PUT", &remote, "", &[], file_payload(&path), Accept::Success, (Some(creds), None), &[]);
        ASSUME_HTTPS.with(|c| c.set(false));
        server.join().unwrap();
        let Err(err) = sent else { panic!("an upload of a file that was removed succeeded") };
        assert!(err.to_string().contains("changed while it was uploaded"), "{err}");
    }

    #[test]
    fn unsigned_uploads_send_the_whole_file_again_when_retried_or_redirected() {
        // Writes forget what the process-wide cache holds (and move its document epoch): not while a
        // test that relies on the cache runs.
        let _cache = crate::http::cache_eviction_test_guard();
        let tmp = tempfile::tempdir().unwrap();
        let creds = Credentials { access_key_id: "TESTKEY".into(), secret_access_key: "secret".into(), session_token: None };
        let path = tmp.path().join("resent");
        let data: Vec<u8> = (0..SIGNED_BUFFER_LIMIT + 1).map(|i| (i % 251) as u8).collect();
        std::fs::write(&path, &data).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let remote = Remote::Url(format!("http://{}/bucket/key", listener.local_addr().unwrap()));
        // A transient error, then a same-origin redirect, then the success: each one sends the file.
        let server = std::thread::spawn(move || {
            [(503, ""), (307, "/other"), (200, "")].map(|(status, location)| reply(listener.accept().unwrap().0, status, location))
        });
        ASSUME_HTTPS.with(|c| c.set(true));
        let sent = write_request_with("PUT", &remote, "", &[], file_payload(&path), Accept::Success, (Some(creds), None), &[]);
        ASSUME_HTTPS.with(|c| c.set(false));
        let bodies = server.join().unwrap();
        sent.unwrap();
        assert!(bodies.iter().all(|body| *body == data), "every attempt sends the whole file");
    }

    #[test]
    fn unsigned_retries_send_the_file_as_it_is_then() {
        // Writes forget what the process-wide cache holds (and move its document epoch): not while a
        // test that relies on the cache runs.
        let _cache = crate::http::cache_eviction_test_guard();
        let tmp = tempfile::tempdir().unwrap();
        let creds = Credentials { access_key_id: "TESTKEY".into(), secret_access_key: "secret".into(), session_token: None };
        let path = tmp.path().join("edited");
        let original = vec![7u8; SIGNED_BUFFER_LIMIT as usize + 1];
        std::fs::write(&path, &original).unwrap();
        let edited = vec![9u8; SIGNED_BUFFER_LIMIT as usize + 5];
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let remote = Remote::Url(format!("http://{}/bucket/key", listener.local_addr().unwrap()));
        let edit = path.clone();
        let replacement = edited.clone();
        // The file is rewritten, longer, after the first attempt's body is received and before its
        // 503, so the retry sends the new contents with their length.
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let (mut length, mut line) = (0, String::new());
            while reader.read_line(&mut line).unwrap() > 2 {
                if let Some((key, value)) = line.split_once(':')
                    && key.eq_ignore_ascii_case("content-length")
                {
                    length = value.trim().parse().unwrap();
                }
                line.clear();
            }
            let mut first = vec![0; length];
            reader.read_exact(&mut first).unwrap();
            std::fs::write(&edit, &replacement).unwrap();
            write!(stream, "HTTP/1.1 503 Test\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
            (first, reply(listener.accept().unwrap().0, 200, ""))
        });
        ASSUME_HTTPS.with(|c| c.set(true));
        let sent = write_request_with("PUT", &remote, "", &[], file_payload(&path), Accept::Success, (Some(creds), None), &[]);
        ASSUME_HTTPS.with(|c| c.set(false));
        let (first, second) = server.join().unwrap();
        assert!(first == original, "the first attempt sends the file as it was");
        sent.unwrap();
        assert!(second == edited, "the retry sends the file as it is then");
    }

    #[test]
    fn only_https_uploads_of_large_unhashed_files_leave_the_payload_unsigned() {
        // Writes forget what the process-wide cache holds (and move its document epoch): not while a
        // test that relies on the cache runs.
        let _cache = crate::http::cache_eviction_test_guard();
        let file = file_payload(Path::new("large"));
        assert!(!signs_payload("https://bucket.s3.amazonaws.com/key", &file));
        assert!(!signs_payload("HTTPS://bucket.s3.amazonaws.com/key", &file));
        assert!(signs_payload("http://localhost:9000/bucket/key", &file));
        // In memory (small files), hashed as written, or empty: signed over HTTPS too.
        for payload in [Payload::Bytes(vec![1; 10]), hashed_file_payload(Path::new("large"), "00".into()), Payload::Empty] {
            assert!(signs_payload("https://bucket.s3.amazonaws.com/key", &payload));
        }
    }

    #[test]
    fn delete_requests_escape_keys_and_encode_their_digest() {
        // Writes forget what the process-wide cache holds (and move its document epoch): not while a
        // test that relies on the cache runs.
        let _cache = crate::http::cache_eviction_test_guard();
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
        // The MD5 of "hello\n", as `openssl md5 -binary | base64` prints it.
        let mut md5 = crate::vsi::md5::Md5::new();
        md5.update(b"hello\n");
        assert_eq!(base64(&md5.finish()), "sZRqySSS0jR8YjW00mERhA==");
        assert_eq!(xml_key("a&b<c>d\"e'f g\th\ni\rj").unwrap(), "a&amp;b&lt;c&gt;d\"e'f g&#9;h&#10;i&#13;j");
        assert_eq!(xml_key("ctl\u{1}"), None);
        assert_eq!(xml_key("\u{FFFF}"), None);
    }

    #[test]
    fn server_side_copies_refuse_objects_over_the_single_request_limit() {
        // Writes forget what the process-wide cache holds (and move its document epoch): not while a
        // test that relies on the cache runs.
        let _cache = crate::http::cache_eviction_test_guard();
        // Refused before any request is sent: no server is needed.
        let object = S3Object { bucket: "b".into(), key: "k".into() };
        let err = s3_copy(&object, &object, MAX_SINGLE_UPLOAD + 1).unwrap_err();
        assert!(err.to_string().contains("5 GiB"), "{err}");
    }

    /// Catches the copy and the batched deletion of an object whose key holds a `?` naming it
    /// (`s3://bucket/key`) with what follows the `?`, when the service refuses them.
    #[test]
    fn copy_and_delete_errors_name_a_key_without_what_follows_its_query() {
        let key = "dem.tif?X-Amz-Signature=FAKE";
        let error = |body: &str| body.as_bytes().to_vec();
        let (base, _) = crate::http::test_routes(vec![
            ("/bucket/dem.tif%3FX-Amz-Signature%3DFAKE".into(), 200, Vec::new(), error("<Error><Code>InternalError</Code></Error>")),
            (
                "/bucket/".into(),
                200,
                Vec::new(),
                error(&format!(
                    "<DeleteResult><Error><Key>{key}</Key><Code>AccessDenied</Code><Message>Denied</Message></Error></DeleteResult>"
                )),
            ),
        ]);
        let scope = |k: &str, v: &str| (k.to_string(), Some(v.to_string()));
        crate::config::push_scope(HashMap::from([
            scope("AWS_S3_ENDPOINT", base.trim_start_matches("http://")),
            scope("AWS_HTTPS", "NO"),
            scope("AWS_VIRTUAL_HOSTING", "FALSE"),
            scope("AWS_NO_SIGN_REQUEST", "YES"),
        ]));
        let object = |key: &str| S3Object { bucket: "bucket".into(), key: key.into() };
        let copied = s3_copy(&object("src.tif"), &object(key), 4).unwrap_err().to_string();
        let deleted = delete_objects("bucket", &[&[key.to_string()]]).unwrap_err().to_string();
        crate::config::pop_scope();
        assert!(copied.contains("copy to s3://bucket/dem.tif?<redacted>: ") && !copied.contains("FAKE"), "{copied}");
        assert!(deleted.contains("the first s3://bucket/dem.tif?<redacted>: ") && !deleted.contains("FAKE"), "{deleted}");
    }

    /// Catches a refused write, copy or batched deletion quoting a reply that repeats what follows
    /// the `?` of the keys or the URL the request names (the target, the copy's source, the
    /// deletion's keys): the quote shows each up to its `?`, and the service's code and message.
    /// A batched deletion's refusal (400, 403, and 503 after a retry) repeats its key across the
    /// excerpt's 300th byte: no part of what follows the `?` is left at the excerpt's end. A copy,
    /// a batched deletion (refused, or with a key not deleted) and an upload in parts redirected
    /// (307) to a URL with a query, whose replies repeat it, are quoted without it.
    #[test]
    fn refusals_quote_a_reply_without_what_follows_the_query_of_the_names_it_repeats() {
        let route = |path: &str, status: u16, body: &str| (path.to_string(), status, Vec::new(), body.as_bytes().to_vec());
        let moved = |path: &str, to: &str| (path.to_string(), 307, vec![("location".to_string(), to.to_string())], Vec::new());
        let deleted = "del.tif?X-Amz-Signature=FAKE-TOKEN";
        // The reply, whose 300th byte ends the key's `FAKE`, and what the error quotes of it.
        let refusal = |code: &str| {
            let head = format!("<Error><Code>{code}</Code><Message>");
            let pad = ".".repeat(300 - head.len() - deleted.find("FAKE").unwrap() - 4);
            (format!("{head}{pad}{deleted}</Message></Error>"), format!("<Code>{code}</Code><Message>{pad}del.tif?<redacted></Message>"))
        };
        let (base, requests) = crate::http::test_routes(vec![
            route(
                "/bucket/put.tif%3FX-Amz-Algorithm%3DAWS4%26X-Amz-Signature%3DFAKE-TOKEN",
                403,
                "<Error><Code>AccessDenied</Code><Message>Access Denied.</Message>\
                 <Key>put.tif?X-Amz-Algorithm=AWS4&amp;X-Amz-Signature=FAKE-TOKEN</Key>\
                 <Resource>/bucket/put.tif%3FX-Amz-Algorithm%3DAWS4%26X-Amz-Signature%3DFAKE-TOKEN</Resource></Error>",
            ),
            route(
                "/c/b.tif",
                403,
                "<Error><Code>AuthenticationFailed</Code><Message>/c/b.tif?sv=2024&amp;sig=FAKE-TOKEN</Message></Error>",
            ),
            route(
                "/bucket/copy.tif%3FX-Amz-Signature%3DFAKE-TOKEN",
                200,
                "<Error><Code>InternalError</Code><Key>copy.tif?X-Amz-Signature=FAKE-TOKEN</Key>\
                 <CopySource>/bucket/src.tif?X-Amz-Signature=FAKE-TOKEN</CopySource></Error>",
            ),
            route("/bucket/plain.tif", 404, "<Error><Code>NoSuchKey</Code><Key>src.tif?X-Amz-Signature=FAKE-TOKEN</Key></Error>"),
            route(
                "/bucket/",
                200,
                &format!(
                    "<DeleteResult><Error><Key>{deleted}</Key><Code>AccessDenied</Code><Message>Denied {deleted}</Message></Error></DeleteResult>"
                ),
            ),
            route("/b400/", 400, &refusal("InvalidRequest").0),
            route("/b403/", 403, &refusal("AccessDenied").0),
            route("/b503/", 503, &refusal("SlowDown").0),
            moved("/bucket/moved.tif", "/bucket/moved-to.tif?X-Amz-Signature=FAKE-TOKEN"),
            route(
                "/bucket/moved-to.tif",
                200,
                "<Error><Code>InternalError</Code><Resource>/bucket/moved-to.tif?X-Amz-Signature=FAKE-TOKEN</Resource></Error>",
            ),
            moved("/bmoved/", "/bmoved-to/?delete&X-Amz-Signature=FAKE-TOKEN"),
            route(
                "/bmoved-to/",
                400,
                "<Error><Code>InvalidRequest</Code><Resource>/bmoved-to/?delete&amp;X-Amz-Signature=FAKE-TOKEN</Resource></Error>",
            ),
            moved("/bkeys/", "/bkeys-to/?delete&X-Amz-Signature=FAKE-TOKEN"),
            route(
                "/bkeys-to/",
                200,
                "<DeleteResult><Error><Key>plain.tif</Key><Code>AccessDenied</Code>\
                 <Message>Denied /bkeys-to/?delete&amp;X-Amz-Signature=FAKE-TOKEN</Message></Error></DeleteResult>",
            ),
            moved("/bkeys-enc/", "/bkeys-enc-to/%3Fdelete%26X-Amz-Signature%3DFAKE-TOKEN"),
            route(
                "/bkeys-enc-to/%3Fdelete%26X-Amz-Signature%3DFAKE-TOKEN",
                200,
                "<DeleteResult><Error><Key>/bkeys-enc-to/%3Fdelete%26X-Amz-Signature%3DFAKE-TOKEN</Key><Code>AccessDenied</Code>\
                 <Message>Denied /bkeys-enc-to/%3Fdelete%26X-Amz-Signature%3DFAKE-TOKEN</Message></Error></DeleteResult>",
            ),
            moved("/bucket/parts.tif", "/bucket/parts-to.tif?X-Amz-Signature=FAKE-TOKEN"),
            // Answers each request of the upload: its start (with an id), its parts and its end.
            (
                "/bucket/parts-to.tif".into(),
                200,
                vec![("etag".to_string(), "\"1\"".to_string())],
                b"<UploadId>1</UploadId><Resource>/bucket/parts-to.tif?X-Amz-Signature=FAKE-TOKEN</Resource>".to_vec(),
            ),
        ]);
        let scope = |k: &str, v: &str| (k.to_string(), Some(v.to_string()));
        crate::config::push_scope(HashMap::from([
            scope("AWS_S3_ENDPOINT", base.trim_start_matches("http://")),
            scope("AWS_HTTPS", "NO"),
            scope("AWS_VIRTUAL_HOSTING", "FALSE"),
            scope("AWS_NO_SIGN_REQUEST", "YES"),
            scope("TERRIO_HTTP_MAX_RETRY", "1"),
            scope("TERRIO_HTTP_RETRY_DELAY", "0"),
        ]));
        let object = |key: &str| S3Object { bucket: "bucket".into(), key: key.into() };
        let source = object("src.tif?X-Amz-Signature=FAKE-TOKEN");
        let parts = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(parts.path(), [1u8; 1001]).unwrap();
        let errors = [
            put(&Remote::S3(object("put.tif?X-Amz-Algorithm=AWS4&X-Amz-Signature=FAKE-TOKEN")), Payload::Bytes(vec![1])).unwrap_err(),
            write_request("PUT", &Remote::Url(format!("{base}/c/b.tif?sv=2024&sig=FAKE-TOKEN")), "", &[], Payload::Empty, Accept::Success)
                .err()
                .unwrap(),
            s3_copy(&source, &object("copy.tif?X-Amz-Signature=FAKE-TOKEN"), 4).unwrap_err(),
            s3_copy(&source, &object("plain.tif"), 4).unwrap_err(),
            delete_objects("bucket", &[&[deleted.to_string()]]).unwrap_err(),
            delete_objects("b400", &[&[deleted.to_string()]]).unwrap_err(),
            delete_objects("b403", &[&[deleted.to_string()]]).unwrap_err(),
            delete_objects("b503", &[&[deleted.to_string()]]).unwrap_err(),
            s3_copy(&object("src.tif"), &object("moved.tif"), 4).unwrap_err(),
            delete_objects("bmoved", &[&["plain.tif".to_string()]]).unwrap_err(),
            delete_objects("bkeys", &[&["plain.tif".to_string()]]).unwrap_err(),
            delete_objects("bkeys-enc", &[&["plain.tif".to_string()]]).unwrap_err(),
            put_parts(&Remote::S3(object("parts.tif")), parts.path(), false, 1000).unwrap_err(),
        ]
        .map(|e| e.to_string());
        crate::config::pop_scope();
        for (error, quoted) in errors.iter().zip([
            "<Code>AccessDenied</Code><Message>Access Denied.</Message><Key>put.tif?<redacted></Key><Resource>/bucket/put.tif%3F<redacted></Resource>".into(),
            "<Code>AuthenticationFailed</Code><Message>/c/b.tif?<redacted></Message>".into(),
            "<Code>InternalError</Code><Key>copy.tif?<redacted></Key><CopySource>/bucket/src.tif?<redacted></CopySource>".into(),
            "<Code>NoSuchKey</Code><Key>src.tif?<redacted></Key>".into(),
            "AccessDenied: Denied del.tif?<redacted>".into(),
            refusal("InvalidRequest").1,
            refusal("AccessDenied").1,
            refusal("SlowDown").1,
            "<Code>InternalError</Code><Resource>/bucket/moved-to.tif?<redacted></Resource>".into(),
            "<Code>InvalidRequest</Code><Resource>/bmoved-to/?<redacted></Resource>".into(),
            "AccessDenied: Denied /bkeys-to/?<redacted>".into(),
            "the first s3://bkeys-enc//bkeys-enc-to/%3F<redacted>: AccessDenied: Denied /bkeys-enc-to/%3F<redacted>".into(),
            "<UploadId>1</UploadId><Resource>/bucket/parts-to.tif?<redacted></Resource>".into(),
        ]) {
            assert!(error.contains(&quoted) && !error.contains("FAKE"), "{error}");
        }
        let sent = requests.lock().unwrap().iter().filter(|(line, _)| line.starts_with("POST /b503/?delete ")).count();
        assert_eq!(sent, 2, "the refused deletion is retried once");
    }

    #[test]
    fn stat_uses_200_headers_without_waiting_for_the_body() {
        // Writes forget what the process-wide cache holds (and move its document epoch): not while a
        // test that relies on the cache runs.
        let _cache = crate::http::cache_eviction_test_guard();
        use std::sync::mpsc;
        for size in [Some(8 * 1024 * 1024), None] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let remote = Remote::Url(format!("http://{}/object", listener.local_addr().unwrap()));
            let (ready, headers_ready) = mpsc::channel();
            let (release, close_body) = mpsc::channel();
            let server = std::thread::spawn(move || {
                let mut stream = listener.accept().unwrap().0;
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if line.trim().is_empty() {
                        break;
                    }
                }
                let length = size.map(|n| format!("Content-Length: {n}\r\n")).unwrap_or_default();
                write!(stream, "HTTP/1.1 200 OK\r\n{length}Connection: close\r\n\r\n").unwrap();
                ready.send(()).unwrap();
                let _ = close_body.recv_timeout(Duration::from_secs(10));
                // No body or EOF is available until the caller has received stat's result.
            });
            let (result, received) = mpsc::channel();
            let request = std::thread::spawn(move || {
                let _ = result.send(stat(&remote));
            });
            headers_ready.recv_timeout(Duration::from_secs(5)).unwrap();
            let metadata = received.recv_timeout(Duration::from_secs(3));
            let _ = release.send(());
            server.join().unwrap();
            request.join().unwrap();
            assert_eq!(metadata.expect("stat must not wait for body/EOF").unwrap().unwrap().size, size.map(|n| n as u64));
        }
    }

    #[test]
    fn uploads_refuse_cross_origin_redirects_without_sending_the_payload() {
        // Writes forget what the process-wide cache holds (and move its document epoch): not while a
        // test that relies on the cache runs.
        let _cache = crate::http::cache_eviction_test_guard();
        for status in [307, 308] {
            let target = TcpListener::bind("127.0.0.1:0").unwrap();
            target.set_nonblocking(true).unwrap();
            let destination = format!("http://{}/other", target.local_addr().unwrap());
            let (stop, stopped) = std::sync::mpsc::channel();
            let destination_thread = std::thread::spawn(move || {
                loop {
                    match target.accept() {
                        Ok((stream, _)) => return Some(reply(stream, 200, "")),
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                        Err(e) => panic!("{e}"),
                    }
                    if stopped.recv_timeout(Duration::from_millis(5)).is_ok() {
                        return None;
                    }
                }
            });
            let source = TcpListener::bind("127.0.0.1:0").unwrap();
            let remote = Remote::Url(format!("http://{}/upload", source.local_addr().unwrap()));
            let source_thread = std::thread::spawn(move || reply(source.accept().unwrap().0, status, &destination));
            let payload = b"upload body".to_vec();
            let result = write_request("PUT", &remote, "", &[], Payload::Bytes(payload.clone()), Accept::Success);
            let _ = stop.send(());
            assert_eq!(source_thread.join().unwrap(), payload);
            assert!(destination_thread.join().unwrap().is_none(), "redirect target must receive no request or payload");
            assert!(result.err().expect("cross-origin redirect must fail").to_string().contains("cross-origin write redirect"));
        }
    }

    #[test]
    fn a_page_that_is_not_a_listing_fails_only_complete_listings() {
        // Writes forget what the process-wide cache holds (and move its document epoch): not while a
        // test that relies on the cache runs.
        let _cache = crate::http::cache_eviction_test_guard();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}/bucket", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            for _ in 0..3 {
                let mut stream = listener.accept().unwrap().0;
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap() > 2 {
                    line.clear();
                }
                let body = "<html><body>Not a bucket</body></html>";
                write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            }
        });
        let api = Api::Url { base, prefix: "dir/".into() };
        // Discovery (Zarr children) and stat (`has_entries`): not listable, as before.
        assert!(list_pages_api(api.clone(), false, None, true).unwrap().is_none());
        assert!(list_pages_api(api.clone(), false, Some(1), false).unwrap().is_none());
        // A complete listing for a mutation refuses to read the page as an empty prefix.
        let err = list_pages_api(api, false, None, false).unwrap_err();
        assert!(err.to_string().contains("not an XML object-store listing"), "{err}");
        server.join().unwrap();
    }

    /// A write is counted with the body it sends, in total, per host and per file (named for the URL
    /// asked, its query left out): once for each response but a redirect, so an upload retried after
    /// a 503 counts its body twice, and the same-origin redirect after it is not counted.
    #[test]
    fn a_write_is_counted_with_the_body_it_sends() {
        // Writes forget what the process-wide cache holds (and move its document epoch): not while a
        // test that relies on the cache runs.
        let _cache = crate::http::cache_eviction_test_guard();
        let _serial = crate::http::stats_test_guard();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let host = listener.local_addr().unwrap().to_string();
        let remote = Remote::Url(format!("http://{host}/stats/upload.bin?sig=secret"));
        let server = std::thread::spawn(move || {
            [(503, ""), (307, "/stats/moved.bin"), (200, "")].map(|(status, to)| reply(listener.accept().unwrap().0, status, to))
        });
        let payload = vec![7u8; 1000];
        write_request("PUT", &remote, "", &[], Payload::Bytes(payload.clone()), Accept::Success).unwrap();
        assert_eq!(server.join().unwrap(), [payload.clone(), payload.clone(), payload]);
        let expected = Some(crate::http::FetchStats { requests: 2, bytes: 0, sent_bytes: 2000 });
        let by_host = crate::http::fetch_stats_by_host().into_iter().find(|(h, _)| *h == host).map(|(_, s)| s);
        assert_eq!(by_host, expected, "per host");
        let name = format!("/vsicurl/http://{host}/stats/upload.bin");
        let by_file = crate::http::fetch_stats_by_file().into_iter().find(|(n, _)| *n == name).map(|(_, s)| s);
        assert_eq!(by_file, expected, "per file");
    }

    /// The tunnels a [`serve_connect_proxy`] proxy saw: target, method and body length.
    type Tunnels = Arc<Mutex<Vec<(String, String, usize)>>>;

    /// A loopback HTTP proxy standing in for Amazon's endpoints: it handles both `CONNECT` tunnels
    /// and forwarded plain-HTTP requests (absolute-form, as ureq 3.6.1+ sends per RFC 9112 section
    /// 3.2.2), reads the request with its body, records the target (`host:port`), the method and
    /// the body's length, and answers `answer(target)`, a whole response. No name is resolved and
    /// the machine is not left.
    fn serve_connect_proxy(answer: impl Fn(&str) -> String + Send + 'static) -> (String, Tunnels) {
        fn head(reader: &mut impl BufRead) -> Vec<String> {
            let mut lines = Vec::new();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                    return lines;
                }
                lines.push(line.trim().to_string());
            }
        }
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy = format!("http://{}", listener.local_addr().unwrap());
        let seen: Tunnels = Arc::default();
        let record = seen.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let first = head(&mut reader);
                let mut parts = first.first().map(String::as_str).unwrap_or("").split_whitespace();
                let first_method = parts.next().unwrap_or("");
                let raw_target = parts.next().unwrap_or("");
                let (target, request) = if first_method == "CONNECT" {
                    let _ = stream.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n");
                    (raw_target.to_string(), head(&mut reader))
                } else {
                    let target = raw_target
                        .parse::<ureq::http::Uri>()
                        .ok()
                        .and_then(|uri| {
                            let host = uri.host()?;
                            let port = uri.port_u16().unwrap_or(if uri.scheme_str() == Some("https") { 443 } else { 80 });
                            Some(format!("{host}:{port}"))
                        })
                        .unwrap_or_else(|| raw_target.to_string());
                    (target, first)
                };
                let method = request.first().and_then(|l| l.split_whitespace().next()).unwrap_or("").to_string();
                let length = request
                    .iter()
                    .find_map(|l| l.split_once(':').filter(|(k, _)| k.eq_ignore_ascii_case("content-length")))
                    .and_then(|(_, v)| v.trim().parse().ok())
                    .unwrap_or(0);
                let mut body = vec![0; length];
                let _ = reader.read_exact(&mut body);
                record.lock().unwrap().push((target.clone(), method, length));
                let _ = stream.write_all(answer(&target).as_bytes());
            }
        });
        (proxy, seen)
    }

    /// An S3 write is counted for the URL asked in the bucket's region once a response names it.
    /// Through a proxy (`HTTP_PROXY`, set for a child process only), Amazon's global endpoint answers
    /// an upload with 301 and the bucket's region, and the upload is sent again to the regional
    /// endpoint: the host counted is the regional one, with the body once, as the 301 is not counted.
    #[test]
    fn an_s3_write_is_counted_for_its_regional_endpoint() {
        // Writes forget what the process-wide cache holds (and move its document epoch): not while a
        // test that relies on the cache runs.
        let _cache = crate::http::cache_eviction_test_guard();
        const CHILD: &str = "TERRIO_TEST_S3_WRITE_REGION";
        let (bucket, key) = ("sent-bytes-region", "stats/upload.bin");
        let (global, regional) = (format!("{bucket}.s3.amazonaws.com"), format!("{bucket}.s3.eu-west-1.amazonaws.com"));
        if std::env::var_os(CHILD).is_none() {
            let global_target = format!("{global}:80");
            let (proxy, seen) = serve_connect_proxy(move |target| {
                if target == global_target {
                    "HTTP/1.1 301 Moved Permanently\r\nx-amz-bucket-region: eu-west-1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .to_string()
                } else {
                    "HTTP/1.1 200 OK\r\nETag: \"0\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
                }
            });
            // The proxy variable reaches only the child, which runs this test alone, so no other
            // test's requests go through the proxy.
            let module = module_path!().split_once("::").unwrap().1;
            let name = format!("{module}::{}", stringify!(an_s3_write_is_counted_for_its_regional_endpoint));
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command.args(["--exact", &name]).env(CHILD, "1");
            // Removed before `HTTP_PROXY` is set: on Windows the names are one variable whatever their case.
            for key in ["ALL_PROXY", "all_proxy", "HTTPS_PROXY", "https_proxy", "http_proxy", "NO_PROXY", "no_proxy"] {
                command.env_remove(key);
            }
            command.env("HTTP_PROXY", &proxy);
            let output = command.output().unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(output.status.success() && stdout.contains("1 passed"), "{stdout}{}", String::from_utf8_lossy(&output.stderr));
            let expected = [(format!("{global}:80"), "PUT".to_string(), 1000), (format!("{regional}:80"), "PUT".to_string(), 1000)];
            assert_eq!(*seen.lock().unwrap(), expected);
            return;
        }
        let remote = Remote::S3(S3Object { bucket: bucket.into(), key: key.into() });
        crate::config::push_scope(HashMap::from([
            ("AWS_HTTPS".to_string(), Some("NO".to_string())),
            ("AWS_S3_ENDPOINT".to_string(), None),
            ("AWS_VIRTUAL_HOSTING".to_string(), None),
        ]));
        let written = write_request_with("PUT", &remote, "", &[], Payload::Bytes(vec![7u8; 1000]), Accept::Success, (None, None), &[]);
        crate::config::pop_scope();
        written.unwrap();
        let expected = Some(crate::http::FetchStats { requests: 1, bytes: 0, sent_bytes: 1000 });
        let by_host = |host: &str| crate::http::fetch_stats_by_host().into_iter().find(|(h, _)| h == host).map(|(_, s)| s);
        assert_eq!((by_host(&regional), by_host(&global)), (expected, None), "per host: {regional}, then {global}");
        let name = format!("/vsis3/{bucket}/{key}");
        let by_file = crate::http::fetch_stats_by_file().into_iter().find(|(n, _)| *n == name).map(|(_, s)| s);
        assert_eq!(by_file, expected, "per file");
    }

    #[test]
    fn an_upload_whose_connection_closes_unanswered_is_counted() {
        // Writes forget what the process-wide cache holds (and move its document epoch): not while a
        // test that relies on the cache runs.
        let _cache = crate::http::cache_eviction_test_guard();
        // The server reads the PUT and its body, then closes: the request counts, with nothing
        // sent or received, as how much of a failed request's body left is not known.
        let _serial = crate::http::stats_test_guard();
        let (base, served) = crate::http::tests::serve_raw(b"");
        let url = format!("{base}/w/a.bin");
        crate::config::with_options(&[("GDAL_HTTP_MAX_RETRY", "0")], || {
            assert!(write_request("PUT", &Remote::Url(url.clone()), "", &[], Payload::Bytes(vec![7; 32]), Accept::Success).is_err());
        });
        assert_eq!(served.load(Ordering::SeqCst), 1);
        let name = format!("/vsicurl/{url}");
        let stats =
            crate::http::fetch_stats_by_file().into_iter().find(|(n, _)| n == &name).map(|(_, s)| (s.requests, s.bytes, s.sent_bytes));
        assert_eq!(stats, Some((1, 0, 0)));
    }

    #[test]
    fn writes_drop_what_the_cache_holds_of_the_object() {
        let _serial = crate::http::cache_test_guard();
        let (base, seen) = crate::http::test_routes(vec![("/w/zarr.json".into(), 200, Vec::new(), b"{}".to_vec())]);
        let document = Remote::Url(format!("{base}/w/zarr.json"));
        let missing = Remote::Url(format!("{base}/w/.zmetadata"));
        let read = || {
            let fetcher = crate::http::ObjectFetcher::new();
            (fetcher.get_document(&document).unwrap(), fetcher.get_document(&missing).unwrap())
        };
        read();
        read();
        assert_eq!(seen.lock().unwrap().len(), 2);
        // Written with another query string (a signed URL), and written where nothing was: both
        // documents are requested again, as GDAL forgets what it kept of a file it writes.
        let signed = Remote::Url(format!("{base}/w/zarr.json?sig=1"));
        write_request("PUT", &signed, "", &[], Payload::Bytes(b"{}".to_vec()), Accept::Success).unwrap();
        let _ = write_request("PUT", &missing, "", &[], Payload::Bytes(b"{}".to_vec()), Accept::Success);
        assert_eq!(seen.lock().unwrap().len(), 4);
        assert_eq!(read(), (Some(b"{}".to_vec()), None));
        assert_eq!(seen.lock().unwrap().len(), 6);
    }

    #[test]
    fn writes_drop_followed_redirect_destinations_even_on_failure() {
        let _serial = crate::http::cache_test_guard();
        let (base, seen) = crate::http::test_routes(vec![
            ("/container/zarr.json".into(), 200, Vec::new(), b"{}".to_vec()),
            ("/container/alias".into(), 307, vec![("Location".into(), "/container/zarr.json".into())], Vec::new()),
            ("/container/fail.json".into(), 200, Vec::new(), b"{}".to_vec()),
            ("/container/fail-alias".into(), 307, vec![("Location".into(), "/container/fail.json".into())], Vec::new()),
        ]);
        let target = Remote::Url(format!("{base}/container/zarr.json"));
        let alias = Remote::Url(format!("{base}/container/alias"));
        let fetcher = crate::http::ObjectFetcher::new();
        // Warm cache for the redirect target.
        assert_eq!(fetcher.get_document(&target).unwrap().as_deref(), Some(&b"{}"[..]));
        assert_eq!(fetcher.get_document(&target).unwrap().as_deref(), Some(&b"{}"[..]));
        assert_eq!(seen.lock().unwrap().len(), 1);
        // PUT to the alias redirects 307 -> /container/zarr.json (200); target must be forgotten.
        write_request("PUT", &alias, "", &[], Payload::Bytes(b"{}".to_vec()), Accept::Success).unwrap();
        assert_eq!(seen.lock().unwrap().len(), 3);
        assert_eq!(fetcher.get_document(&target).unwrap().as_deref(), Some(&b"{}"[..]));
        assert_eq!(seen.lock().unwrap().len(), 4);

        // Now verify a write that fails after following a 307 redirect still invalidates the target.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let fail_base = format!("http://{}", listener.local_addr().unwrap());
        let fail_target = Remote::Url(format!("{fail_base}/container/fail.json"));
        let fail_alias = Remote::Url(format!("{fail_base}/container/fail-alias"));
        let server = std::thread::spawn(move || {
            // 1. Initial GET /container/fail.json -> 200 (cached)
            let mut s1 = listener.accept().unwrap().0;
            let mut buf = [0u8; 4096];
            let _ = std::io::Read::read(&mut s1, &mut buf);
            std::io::Write::write_all(&mut s1, b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}").unwrap();
            // 2. PUT /container/fail-alias -> 307 /container/fail.json
            let _ = reply(listener.accept().unwrap().0, 307, "/container/fail.json");
            // 3. PUT /container/fail.json -> 409 Conflict (fails after following redirect)
            let _ = reply(listener.accept().unwrap().0, 409, "");
            // 4. Subsequent GET /container/fail.json must hit the server again (not served from cache)
            let mut s4 = listener.accept().unwrap().0;
            let _ = std::io::Read::read(&mut s4, &mut buf);
            std::io::Write::write_all(&mut s4, b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: close\r\n\r\n{\"v\":2}").unwrap();
        });
        assert_eq!(fetcher.get_document(&fail_target).unwrap().as_deref(), Some(&b"{}"[..]));
        assert_eq!(fetcher.get_document(&fail_target).unwrap().as_deref(), Some(&b"{}"[..]));
        assert!(write_request("PUT", &fail_alias, "", &[], Payload::Bytes(b"{}".to_vec()), Accept::Success).is_err());
        assert_eq!(fetcher.get_document(&fail_target).unwrap().as_deref(), Some(&b"{\"v\":2}"[..]));
        server.join().unwrap();
    }

    #[test]
    fn uploads_follow_same_origin_redirects() {
        // Writes forget what the process-wide cache holds (and move its document epoch): not while a
        // test that relies on the cache runs.
        let _cache = crate::http::cache_eviction_test_guard();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let remote = Remote::Url(format!("http://{}/upload", listener.local_addr().unwrap()));
        let server = std::thread::spawn(move || {
            let first = reply(listener.accept().unwrap().0, 307, "/other");
            let second = reply(listener.accept().unwrap().0, 200, "");
            (first, second)
        });
        let payload = b"upload body".to_vec();
        write_request("PUT", &remote, "", &[], Payload::Bytes(payload.clone()), Accept::Success).unwrap();
        assert_eq!(server.join().unwrap(), (payload.clone(), payload));
    }

    #[test]
    fn azure_bearer_writes_honor_endpoint_origin_and_path_specific_token() {
        // Writes forget what the process-wide cache holds (and move its document epoch): not while a
        // test that relies on the cache runs.
        let _cache = crate::http::cache_eviction_test_guard();
        let capture_headers = |listener: TcpListener| {
            std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut lines = Vec::new();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                        break;
                    }
                    lines.push(line.trim().to_string());
                }
                let length = lines
                    .iter()
                    .find_map(|l| l.split_once(':').filter(|(k, _)| k.eq_ignore_ascii_case("content-length")))
                    .and_then(|(_, v)| v.trim().parse().ok())
                    .unwrap_or(0);
                let mut body = vec![0; length];
                let _ = reader.read_exact(&mut body);
                let _ = stream.write_all(b"HTTP/1.1 201 Created\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                lines
            })
        };

        let good_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let good_endpoint = format!("http://{}", good_listener.local_addr().unwrap());
        let good_server = capture_headers(good_listener);

        let other_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let other_endpoint = format!("http://{}", other_listener.local_addr().unwrap());
        let other_server = capture_headers(other_listener);

        let prefix = crate::http::azure_bearer_prefix();
        crate::http::set_path_specific_option("/vsiaz/path-container/", "AZURE_STORAGE_ACCESS_TOKEN", Some("path-tok"));
        crate::config::push_scope(HashMap::from([
            ("CPL_AZURE_ENDPOINT".to_string(), Some(good_endpoint.clone())),
            ("AZURE_STORAGE_ACCESS_TOKEN".to_string(), Some("global-tok".to_string())),
            ("TERRIO_AZURE_ACCESS_TOKEN".to_string(), None),
        ]));

        // Write to configured Azure endpoint with a path-specific token sends Bearer + x-ms-version.
        let good_remote = Remote::Url(format!("{prefix}{good_endpoint}/path-container/blob.tif"));
        write_request("PUT", &good_remote, "", &[], Payload::Bytes(b"hi".to_vec()), Accept::Success).unwrap();

        // Write to a different origin does NOT send the Azure bearer token.
        let other_remote = Remote::Url(format!("{prefix}{other_endpoint}/path-container/blob.tif"));
        write_request("PUT", &other_remote, "", &[], Payload::Bytes(b"hi".to_vec()), Accept::Success).unwrap();

        crate::config::pop_scope();
        crate::http::set_path_specific_option("/vsiaz/path-container/", "AZURE_STORAGE_ACCESS_TOKEN", None);

        let good_headers = good_server.join().unwrap();
        assert!(good_headers.iter().any(|h| h.eq_ignore_ascii_case("authorization: Bearer path-tok")), "{good_headers:?}");
        assert!(good_headers.iter().any(|h| h.to_ascii_lowercase().starts_with("x-ms-version:")), "{good_headers:?}");

        let other_headers = other_server.join().unwrap();
        assert!(!other_headers.iter().any(|h| h.to_ascii_lowercase().starts_with("authorization:")), "{other_headers:?}");
    }
}
