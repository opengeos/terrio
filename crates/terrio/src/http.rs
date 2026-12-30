// Written to match the behavior of:
//   GDAL v3.13.3:
//     port/cpl_vsil_curl.cpp, port/cpl_http.cpp
// No code is translated from these sources.

//! Reading remote files in place, over HTTP(S) range requests.
//!
//! [`RangeReader`] reads a remote file through `Read` and `Seek` and fetches only the blocks that
//! are read, keeping them in a cache. Adjacent missing blocks are fetched in one request, and
//! [`RangeReader::prefetch`] fetches many ranges (such as the tiles of a window) in as few requests
//! as it can. Servers that ignore range requests get the whole file downloaded once. Requests that
//! fail with a transient error (a connection error, or status 429, 500, 502, 503 or 504) are
//! retried; redirects are followed; S3 objects are signed when credentials are configured (see
//! [`crate::s3`]).
//!
//! The first request of a file asks for its first 16,384 bytes, GDAL's first read
//! (`CPL_VSIL_CURL_CHUNK_SIZE`'s default in `port/cpl_vsil_curl.cpp`): a file that no driver
//! recognises costs no more than that. What requests return is also kept process-wide, as GDAL's
//! `/vsicurl/` cache keeps it, so that a file opened again is read without requests as far as its
//! cached bytes go (see [`clear_cache`]).
//!
//! Configuration, from environment variables (the GDAL equivalent is read when the terrio one is
//! not set):
//!
//! | Variable | GDAL equivalent | Default |
//! |---|---|---|
//! | `TERRIO_HTTP_TIMEOUT` (seconds, per request) | `GDAL_HTTP_TIMEOUT` | none |
//! | `TERRIO_HTTP_CONNECTTIMEOUT` (seconds) | `GDAL_HTTP_CONNECTTIMEOUT` | 30 |
//! | `TERRIO_HTTP_MAX_RETRY` | `GDAL_HTTP_MAX_RETRY` | 3 |
//! | `TERRIO_HTTP_RETRY_DELAY` (seconds, doubled at each retry) | `GDAL_HTTP_RETRY_DELAY` | 0.5 |
//! | `TERRIO_HTTP_BLOCK_SIZE` (bytes) | `CPL_VSIL_CURL_CHUNK_SIZE` | 65536 |
//! | `TERRIO_HTTP_CACHE_SIZE` (bytes): the block cache of each open file, and the process-wide cache | `CPL_VSIL_CURL_CACHE_SIZE` | 67108864; in a process that can use less than 1 GiB (a cgroup's memory limit) the open files share an eighth of that memory, and the process-wide cache has a quarter of that again |
//! | `TERRIO_HTTP_USERAGENT` | `GDAL_HTTP_USERAGENT` | `terrio/VERSION` |
//! | `TERRIO_HTTP_CAINFO` (PEM bundle added to Mozilla roots) | `GDAL_HTTP_CAINFO` | none |
//! | `TERRIO_HTTP_UNSAFESSL=YES`: do not verify TLS certificates or hostnames (curl's `CURLOPT_SSL_VERIFYPEER=0` and `CURLOPT_SSL_VERIFYHOST=0`, which GDAL sets for it); takes precedence over a CA bundle, and its connections and cached bytes never share a pool or cache entry with verified ones | `GDAL_HTTP_UNSAFESSL` | off |
//! | `TERRIO_HTTP_MULTIRANGE`: `PARALLEL` requests the byte runs of one read up to 8 at once (more when there are more runs and the file's fastest response took 4 ms or more, 24 over that in the whole process); `SERIAL` one after another; `SINGLE_GET` (one multipart request in GDAL, not supported) as `SERIAL`; any other value is `PARALLEL` | `GDAL_HTTP_MULTIRANGE` | `PARALLEL`; unset (or another value), a remote GeoParquet file's runs are not split into pieces (each is one request) while the file's fastest response took 150 ms or more |
//! | `TERRIO_HTTP_LOG=YES`: print each request, and each new process-wide connection pool, to standard error | `CPL_CURL_VERBOSE` | off |
//! | `TERRIO_JSON_MAX_SIZE` (bytes, `K`, `M` or `G` suffixes): the largest JSON document fetched whole | `CPL_JSON_MAX_SIZE` | 100 MB |
//!
//! Bodies fetched whole are capped: JSON documents (STAC, a search page) at `CPL_JSON_MAX_SIZE`,
//! as GDAL's `CPLJSONDocument::Load` caps them (without the option, a larger `.json` or `.geojson`
//! file that starts as a JSON object and shows no STAC is opened from a temporary copy instead); a
//! page of an object store's listing at `MAX_LISTING_PAGE_BYTES`; a STAC signing token at
//! `MAX_TOKEN_BYTES`. A body over its cap is an error, read no further than the cap.

use crate::s3::{self, Credentials, S3Object};
use crate::{Error, Result};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::io::{self, Read, Seek, SeekFrom};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use ureq::unversioned::transport::{Buffers, ConnectionDetails, Connector, NextTimeout, Transport};

pub(crate) mod store;
mod tls;

/// The request slots each run of a fetch may split into, from the runs' lengths. When there are
/// at most `slots` runs, each run gets one slot and the other slots are shared by length. When
/// there are more, all the slots are shared by length, and a run whose share is 0 is still
/// fetched in one piece. A share by length is the floor of the run's part of the slots; the slots
/// left over go to the runs with the largest remainders. The shares sum to at most `slots`.
fn slot_shares(lens: &[u64], slots: u64) -> Vec<u64> {
    let total = lens.iter().sum::<u64>().max(1);
    let runs = lens.len() as u64;
    let (base, spare) = if runs <= slots { (1, slots - runs) } else { (0, slots) };
    let mut shares: Vec<u64> = lens.iter().map(|len| base + len * spare / total).collect();
    let mut by_remainder: Vec<usize> = (0..lens.len()).collect();
    by_remainder.sort_by_key(|&i| std::cmp::Reverse(lens[i] * spare % total));
    for &i in by_remainder.iter().take(slots.saturating_sub(shares.iter().sum()) as usize) {
        shares[i] += 1;
    }
    shares
}

/// Splits the run of blocks `start..=end` into at most `pieces` requests of near-equal length,
/// `(first, last)` block each. `blocks` (sorted; none for equal pieces) are the blocks wanted: a
/// run joined over holes between them is cut at the hole nearest each equal cut, within a
/// quarter of a piece of it, and that hole's blocks are left out; a cut without a hole that near
/// falls where an equal split puts it. A cut is skipped rather than leave a piece empty, so no
/// more requests are made than equal pieces would make, and no block is fetched that they would
/// not fetch.
fn split_span(blocks: &[u64], start: u64, end: u64, pieces: u64) -> Vec<(u64, u64)> {
    let len = end - start + 1;
    let pieces = pieces.min(len);
    if pieces <= 1 {
        return vec![(start, end)];
    }
    let (size, longer) = (len / pieces, len % pieces);
    let from = blocks.partition_point(|&b| b < start);
    let to = blocks.partition_point(|&b| b <= end);
    let holes: Vec<(u64, u64)> = blocks[from..to].windows(2).filter(|w| w[1] - w[0] > 1).map(|w| (w[0] + 1, w[1] - 1)).collect();
    let (mut out, mut first, mut h) = (Vec::with_capacity(pieces as usize), start, 0);
    for k in 1..pieces {
        // where an equal split starts piece `k`: the first `longer` pieces take one block more
        let cut = start + k * size + k.min(longer);
        let dist = |&(a, b): &(u64, u64)| if cut < a { a - cut } else { cut.saturating_sub(b + 1) };
        // The holes after the current piece's first block: their distance to the cut falls, then
        // rises past it, so the scan stops at the first that is farther than the one before.
        let mut best = None;
        for (i, hole) in holes.iter().enumerate().skip(h).filter(|(_, hole)| hole.0 > first) {
            let d = dist(hole);
            if best.is_some_and(|(_, bd)| d > bd) {
                break;
            }
            best = Some((i, d));
        }
        match best.filter(|&(_, d)| 4 * d < size) {
            Some((i, _)) => {
                out.push((first, holes[i].0 - 1));
                first = holes[i].1 + 1;
                h = i + 1;
            }
            None if cut > first => {
                out.push((first, cut - 1));
                first = cut;
            }
            None => {}
        }
    }
    out.push((first, end));
    out
}

/// Redirects followed before giving up.
const MAX_REDIRECTS: u32 = 10;

/// The option that keeps the requests of a read on the origin of its URL: any value but `YES`
/// (`TRUE`, `ON`, `1`), the default, refuses a redirect to another origin
/// ([`Redirects::for_reads`]).
pub(crate) const FOLLOW_CROSS_ORIGIN: &str = "TERRIO_HTTP_FOLLOW_CROSS_ORIGIN";

/// The bytes the first request of a remote file asks for: GDAL's `/vsicurl/` chunk
/// (`CPL_VSIL_CURL_CHUNK_SIZE`, 16,384 by default), which is what GDAL reads of a file before its
/// drivers decide whether they recognise it (GDAL refuses a 64 MiB file
/// of noise named `.tif` after 16,384 bytes).
pub(crate) const FIRST_READ: u64 = 16_384;

/// The most bytes one page of an object store's listing may hold. A page lists at most 1,000
/// entries on Amazon S3 and Google Cloud Storage (`max-keys`) and 5,000 on Azure Blob Storage
/// (`maxresults`), each named in at most 1,024 bytes: with every character of the name escaped
/// in XML (6 bytes, `&quot;`) and its properties (about 1.5 KB on Azure), the largest page a
/// compliant store can send is about 38 MB. GDAL reads listing pages without a cap; this one is
/// above any compliant page and bounds what a server can make a listing buffer.
pub(crate) const MAX_LISTING_PAGE_BYTES: u64 = 64 << 20;

/// The most bytes of a STAC signing service's SAS token response: a JSON object of two members
/// (`msft:expiry` and `token`), 400 to 402 bytes for the three public containers measured on
/// 2026-10-24.
pub(crate) const MAX_TOKEN_BYTES: u64 = 64 << 10;

/// GDAL's default `CPL_JSON_MAX_SIZE` ("100MB", 1024-based: `port/cpl_json.cpp`).
const JSON_MAX_SIZE_DEFAULT: u64 = 100 << 20;

/// The most bytes set aside for the body of a whole file before it arrives, whatever length the
/// server declares.
const BODY_RESERVED: u64 = 64 << 20;

/// The largest JSON document fetched whole: `TERRIO_JSON_MAX_SIZE`, else `CPL_JSON_MAX_SIZE`, as
/// GDAL parses it (a number of bytes with an optional `K`, `M` or `G` suffix, 1024-based), else
/// 100 MB, GDAL's default for the JSON files `CPLJSONDocument::Load` reads. An unreadable or zero
/// value is the default.
pub(crate) fn json_max_size() -> u64 {
    json_max_size_set().unwrap_or(JSON_MAX_SIZE_DEFAULT)
}

/// The limit of [`json_max_size`] that an option sets, `None` when it is the default.
pub(crate) fn json_max_size_set() -> Option<u64> {
    crate::config::get_any(&["TERRIO_JSON_MAX_SIZE", "CPL_JSON_MAX_SIZE"])
        .and_then(|v| crate::block_cache::parse_byte_size(&v))
        .filter(|n| *n > 0)
}

/// Settings of HTTP requests.
#[derive(Debug, Clone)]
pub struct HttpOptions {
    /// The time limit of a request, body included.
    pub timeout: Option<Duration>,
    /// The time limit to connect.
    pub connect_timeout: Duration,
    /// How many times a request that failed with a transient error is retried.
    pub max_retry: u32,
    /// The wait before the first retry; it doubles at each retry.
    pub retry_delay: Duration,
    /// The size of the blocks fetched and cached, in bytes.
    pub block_size: u64,
    /// The size of the block cache of each file, in bytes.
    pub cache_size: u64,
    /// The `User-Agent` header.
    pub user_agent: String,
    /// An additional PEM CA bundle, supplementing the compiled Mozilla roots.
    /// Loaded when a connection pool is built; a changed path creates a new pool.
    pub ca_bundle: Option<std::path::PathBuf>,
    /// Do not verify TLS certificates or hostnames (`TERRIO_HTTP_UNSAFESSL=YES` /
    /// `GDAL_HTTP_UNSAFESSL`, which GDAL 3.13.3 turns into curl's `CURLOPT_SSL_VERIFYPEER=0` and
    /// `CURLOPT_SSL_VERIFYHOST=0`). Takes precedence over [`Self::ca_bundle`]; its connections
    /// and cached bytes never share a pool or cache entry with verified ones.
    pub unsafe_ssl: bool,
    /// Print each request to standard error.
    pub log: bool,
    /// The bytes a remote file's first request fetches (`GDAL_INGESTED_BYTES_AT_OPEN`), when more
    /// than a block: enough for a whole GeoTIFF header in one request.
    pub ingested_bytes_at_open: Option<u64>,
    /// Whether the separate byte runs of one prefetch (the tiles of a window) are fetched in
    /// parallel, as `GDAL_HTTP_MULTIRANGE=PARALLEL` (GDAL's default) fetches a multi-range read;
    /// otherwise one after another.
    pub parallel_ranges: bool,
}

impl Default for HttpOptions {
    fn default() -> Self {
        Self {
            timeout: None,
            connect_timeout: Duration::from_secs(30),
            max_retry: 3,
            retry_delay: Duration::from_millis(500),
            block_size: 64 * 1024,
            cache_size: 64 * 1024 * 1024,
            user_agent: format!("terrio/{}", crate::VERSION),
            ca_bundle: None,
            unsafe_ssl: false,
            log: false,
            ingested_bytes_at_open: None,
            parallel_ranges: true,
        }
    }
}

impl HttpOptions {
    /// The options set by environment variables (see the [module documentation](self)).
    pub fn from_env() -> Self {
        let d = Self::default();
        let var = |terrio: &str, gdal: &str| crate::config::get_any(&[terrio, gdal]).map(|v| v.trim().to_string());
        let secs = |v: String| {
            v.parse::<f64>()
                .ok()
                .and_then(|s| Duration::try_from_secs_f64(s).ok())
                // ureq adds configured durations to Instant when computing request deadlines.
                .filter(|d| std::time::Instant::now().checked_add(*d).is_some())
        };
        Self {
            timeout: var("TERRIO_HTTP_TIMEOUT", "GDAL_HTTP_TIMEOUT").and_then(secs).filter(|t| !t.is_zero()),
            connect_timeout: var("TERRIO_HTTP_CONNECTTIMEOUT", "GDAL_HTTP_CONNECTTIMEOUT").and_then(secs).unwrap_or(d.connect_timeout),
            max_retry: var("TERRIO_HTTP_MAX_RETRY", "GDAL_HTTP_MAX_RETRY").and_then(|v| v.parse().ok()).unwrap_or(d.max_retry),
            retry_delay: var("TERRIO_HTTP_RETRY_DELAY", "GDAL_HTTP_RETRY_DELAY").and_then(secs).unwrap_or(d.retry_delay),
            block_size: var("TERRIO_HTTP_BLOCK_SIZE", "CPL_VSIL_CURL_CHUNK_SIZE")
                .and_then(|v| v.parse().ok())
                .filter(|b| *b >= 1024)
                .unwrap_or(d.block_size),
            cache_size: var("TERRIO_HTTP_CACHE_SIZE", "CPL_VSIL_CURL_CACHE_SIZE").and_then(|v| v.parse().ok()).unwrap_or(d.cache_size),
            user_agent: var("TERRIO_HTTP_USERAGENT", "GDAL_HTTP_USERAGENT").unwrap_or(d.user_agent),
            ca_bundle: crate::config::get_any(&["TERRIO_HTTP_CAINFO", "GDAL_HTTP_CAINFO"]).map(Into::into),
            unsafe_ssl: var("TERRIO_HTTP_UNSAFESSL", "GDAL_HTTP_UNSAFESSL").is_some_and(|v| crate::config::is_yes(&v)),
            log: var("TERRIO_HTTP_LOG", "CPL_CURL_VERBOSE").is_some_and(|v| crate::config::is_yes(&v)),
            // At most 64 MiB: a header, not a download.
            ingested_bytes_at_open: var("TERRIO_INGESTED_BYTES_AT_OPEN", "GDAL_INGESTED_BYTES_AT_OPEN")
                .and_then(|v| v.parse::<u64>().ok())
                .filter(|n| *n > 0)
                .map(|n| n.min(64 << 20)),
            // As GDAL v3.13.3 reads it (`VSICurlHandle::ReadMultiRange`, port/cpl_vsil_curl.cpp):
            // SERIAL is one request at a time, any value but SINGLE_GET parallel. GDAL's SINGLE_GET
            // asks for every range in one multipart request, which terrio does not parse: it is
            // taken as SERIAL.
            parallel_ranges: Self::multirange().unwrap_or(true),
        }
    }

    /// The `TERRIO_HTTP_MULTIRANGE` (or `GDAL_HTTP_MULTIRANGE`) choice, [`Self::parallel_ranges`]:
    /// `Some(true)` for `PARALLEL`, `Some(false)` for `SERIAL` or `SINGLE_GET`, any case. `None`
    /// unset or any other value, which [`Self::from_env`] takes as `PARALLEL`.
    pub(crate) fn multirange() -> Option<bool> {
        let value = crate::config::get_any(&["TERRIO_HTTP_MULTIRANGE", "GDAL_HTTP_MULTIRANGE"])?;
        match value.trim().to_ascii_uppercase().as_str() {
            "PARALLEL" => Some(true),
            "SERIAL" | "SINGLE_GET" => Some(false),
            _ => None,
        }
    }
}

/// A remote file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Remote {
    /// An HTTP(S) URL.
    Url(String),
    /// An object in Amazon S3 (or an S3-compatible service), signed when credentials are set.
    S3(S3Object),
}

/// The requests and bytes fetched over HTTP by this process.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FetchStats {
    /// The number of requests that returned data.
    pub requests: u64,
    /// The number of body bytes received.
    pub bytes: u64,
    /// The number of body bytes sent: those of uploads (`PUT`) and of other requests that carry a
    /// body (`POST`).
    pub sent_bytes: u64,
}

static REQUESTS: AtomicU64 = AtomicU64::new(0);
static BYTES: AtomicU64 = AtomicU64::new(0);
static SENT_BYTES: AtomicU64 = AtomicU64::new(0);
/// Requests and bytes per host, for [`fetch_stats_by_host`].
static HOST_STATS: Mutex<BTreeMap<String, FetchStats>> = Mutex::new(BTreeMap::new());
/// Requests and bytes per file, for [`fetch_stats_by_file`].
static FILE_STATS: Mutex<BTreeMap<String, FetchStats>> = Mutex::new(BTreeMap::new());

/// A statistics map ([`HOST_STATS`] or [`FILE_STATS`]), also after a panic elsewhere poisoned its
/// lock: counting goes on, as the allow-list's lock does, rather than stopping silently.
fn stats(map: &Mutex<BTreeMap<String, FetchStats>>) -> std::sync::MutexGuard<'_, BTreeMap<String, FetchStats>> {
    crate::par::fork_safe();
    map.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The requests made over HTTP by this process so far, and the bytes received and sent. A request
/// that failed after it may have reached the server (abandoned by a stopped read, timed out or
/// reset, or its body cut short) is counted with the bytes it received, and no bytes sent unless
/// it was answered; one whose host did not resolve, or that could not connect (refused,
/// unreachable or not permitted) is not. Counted as possibly sent: a whole-request timeout
/// wherever it fired, connecting included; a protocol error, which may come before sending; a
/// pooled connection the server had already closed. A TLS failure is not counted, though one
/// after the handshake follows a request sent.
pub fn fetch_stats() -> FetchStats {
    FetchStats {
        requests: REQUESTS.load(Ordering::Relaxed),
        bytes: BYTES.load(Ordering::Relaxed),
        sent_bytes: SENT_BYTES.load(Ordering::Relaxed),
    }
}

/// The requests made, and bytes received and sent, per host: the host of the URL that was asked for (as GDAL's
/// network statistics name the file asked for), not of where a redirect led.
pub fn fetch_stats_by_host() -> Vec<(String, FetchStats)> {
    stats(&HOST_STATS).iter().map(|(k, v)| (k.clone(), *v)).collect()
}

/// The requests made, and bytes received and sent, per file, named as GDAL's network statistics name the
/// files they report (`VSINetworkStatsGetAsSerializedJSON`): `/vsiaz/container/blob` for an
/// `az://` blob read with a bearer token, `/vsis3/bucket/key` for an S3 object, else
/// `/vsicurl/<url>`. Query strings (SAS tokens, signatures) are left out.
pub fn fetch_stats_by_file() -> Vec<(String, FetchStats)> {
    stats(&FILE_STATS).iter().map(|(k, v)| (k.clone(), *v)).collect()
}

/// Serializes the tests that check the process-wide statistics ([`fetch_stats`] and those by host
/// and by file) against the one that resets them, in this module and in [`store`].
#[cfg(test)]
pub(crate) fn stats_test_guard() -> std::sync::MutexGuard<'static, ()> {
    static SERIAL: Mutex<()> = Mutex::new(());
    SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Resets the counters of [`fetch_stats`], [`fetch_stats_by_host`] and [`fetch_stats_by_file`]
/// (as GDAL's `VSINetworkStatsReset`).
pub fn reset_fetch_stats() {
    REQUESTS.store(0, Ordering::Relaxed);
    BYTES.store(0, Ordering::Relaxed);
    SENT_BYTES.store(0, Ordering::Relaxed);
    for map in [&HOST_STATS, &FILE_STATS] {
        stats(map).clear();
    }
}

/// Counts a response that is not passed on (an error, or one retried), as GDAL's network
/// statistics count it: a request, and the bytes of its body, read up to 1 MiB and dropped. The
/// request sent `sent` bytes of body.
fn record_discarded(url: &str, name: &str, response: ureq::http::Response<ureq::Body>, sent: u64) {
    let mut body = Vec::new();
    let _ = response.into_body().into_reader().take(1 << 20).read_to_end(&mut body);
    record_request(url, name, body.len() as u64, sent);
}

/// Whether a request that failed with `e` may have reached the server: an error of sending it or
/// of its response, not one raised before it was sent (an invalid URL or header) nor a failure to
/// resolve its host, to connect (refused or unreachable) or to set up TLS (mostly the handshake's).
fn may_have_been_sent(e: &ureq::Error) -> bool {
    match e {
        _ if is_tls_error(e) => false,
        // a whole-request timeout counts wherever it fired: ureq does not say in which phase
        ureq::Error::Timeout(t) => !matches!(t, ureq::Timeout::Resolve | ureq::Timeout::Connect),
        // a lookup that failed, the kinds ureq gives a connect that every address of the host
        // refused or could not route, and a connect the system did not permit (a connect that
        // timed out is `Timeout::Connect`)
        ureq::Error::Io(err) => {
            !is_lookup_failure(err)
                && !matches!(
                    err.kind(),
                    io::ErrorKind::PermissionDenied
                        | io::ErrorKind::ConnectionRefused
                        | io::ErrorKind::HostUnreachable
                        | io::ErrorKind::NetworkUnreachable
                        | io::ErrorKind::NetworkDown
                        | io::ErrorKind::AddrNotAvailable
                )
        }
        ureq::Error::Protocol(_)
        | ureq::Error::LargeResponseHeader(..)
        | ureq::Error::BodyExceedsLimit(_)
        | ureq::Error::Decompress(..)
        | ureq::Error::BodyStalled => true,
        _ => false,
    }
}

/// Whether `err` is a failed host lookup: ureq passes on the system resolver's error as is, std's
/// "failed to lookup address information" (`getaddrinfo`), or Windows' `WSAHOST_NOT_FOUND`,
/// `WSATRY_AGAIN` and `WSANO_DATA`.
fn is_lookup_failure(err: &io::Error) -> bool {
    err.to_string().starts_with("failed to lookup address information")
        || (cfg!(windows) && matches!(err.raw_os_error(), Some(11001 | 11002 | 11004)))
}

/// Counts a response that returned `bytes` of body for a request to `url`, for the file `name`
/// (see [`fetch_stats_by_file`]).
fn record_fetch(url: &str, name: &str, bytes: u64) {
    record_request(url, name, bytes, 0);
}

/// Counts a request to `url`, for the file `name` (see [`fetch_stats_by_file`]), that sent `sent`
/// bytes of body and was answered with `received` bytes of body.
fn record_request(url: &str, name: &str, received: u64, sent: u64) {
    REQUESTS.fetch_add(1, Ordering::Relaxed);
    BYTES.fetch_add(received, Ordering::Relaxed);
    SENT_BYTES.fetch_add(sent, Ordering::Relaxed);
    for (map, key) in [(&HOST_STATS, host_of(url)), (&FILE_STATS, name)] {
        let mut m = stats(map);
        let s = m.entry(key.to_string()).or_default();
        s.requests += 1;
        s.bytes += received;
        s.sent_bytes += sent;
    }
}

/// The name [`fetch_stats_by_file`] counts a request to `remote` under, as a client names the file
/// it reads: `/vsis3/bucket/key` for an S3 object, else `/vsicurl/<url>` without its query string.
fn stats_name_of(remote: &Remote) -> String {
    match remote {
        Remote::S3(o) => format!("/vsis3/{}/{}", o.bucket, o.key),
        Remote::Url(u) => format!("/vsicurl/{}", u.split('?').next().unwrap_or(u)),
    }
}

/// The `x-ms-version` GDAL sends to Azure Blob Storage (`X_MS_VERSION` in GDAL's `cpl_azure.h`).
const AZURE_X_MS_VERSION: &str = "2019-12-12";

/// Marks the URL of an `az://` (or `/vsiaz/`) blob whose requests carry an Azure bearer token
/// (`AZURE_STORAGE_ACCESS_TOKEN`). It is stripped before any request: [`crate::vfs`] adds it so that
/// tokens go to `az://` blobs only, as GDAL sends them for `/vsiaz/` and never for `/vsicurl/`.
///
/// It holds 128 bits drawn once per process, so that no dataset name from outside can carry it
/// (with a fixed `azure+`, `azure+https://attacker.example/a.tif` would receive
/// the token). The token also goes only to the configured endpoint
/// ([`crate::vfs::azure_token_endpoint`]), whatever the URL says.
pub(crate) fn azure_bearer_prefix() -> &'static str {
    static PREFIX: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    PREFIX.get_or_init(|| {
        use std::hash::{BuildHasher, Hasher};
        // `RandomState` keys SipHash with bits from the operating system's generator.
        let bits: String = (0..2u64)
            .map(|i| {
                let mut h = std::collections::hash_map::RandomState::new().build_hasher();
                h.write_u64(i);
                format!("{:016x}", h.finish())
            })
            .collect();
        format!("azure+{bits}+")
    })
}

/// Options bound to path prefixes, as GDAL's `VSISetPathSpecificOption`: prefix, then option name
/// (upper case), then value.
static PATH_OPTIONS: RwLock<BTreeMap<String, BTreeMap<String, String>>> = RwLock::new(BTreeMap::new());

/// Sets the option `key` for the files whose names start with `prefix`, or unsets it when `value`
/// is `None`: GDAL's `VSISetPathSpecificOption`. Requests read `GDAL_HTTP_HEADERS` (and, for
/// `az://` blobs, `AZURE_STORAGE_ACCESS_TOKEN`) this way, so a credential can be bound to one host:
/// a prefix matches a request's URL as given (`https://host/...`) or in its GDAL virtual file
/// system names (`/vsicurl/https://host/...`, `/vsis3/bucket/key`, `/vsiaz/container/blob`).
pub fn set_path_specific_option(prefix: &str, key: &str, value: Option<&str>) {
    let mut map = path_options_write();
    let key = key.to_ascii_uppercase();
    match value {
        Some(v) => {
            map.entry(prefix.to_string()).or_default().insert(key, v.to_string());
        }
        None => {
            if let Some(options) = map.get_mut(prefix) {
                options.remove(&key);
                if options.is_empty() {
                    map.remove(prefix);
                }
            }
        }
    }
}

/// Removes the options set with [`set_path_specific_option`] for `prefix`, or for every prefix:
/// GDAL's `VSIClearPathSpecificOptions`.
pub fn clear_path_specific_options(prefix: Option<&str>) {
    let mut map = path_options_write();
    match prefix {
        Some(p) => {
            map.remove(p);
        }
        None => map.clear(),
    }
}

/// The value of `key` for the file named `path`, from [`set_path_specific_option`]: as GDAL's
/// `VSIGetPathSpecificOption`, the prefixes are tried in reverse lexical order (so a longer prefix
/// comes before a prefix of it) and the first that `path` starts with and that sets `key` wins.
pub fn path_specific_option(path: &str, key: &str) -> Option<String> {
    let map = path_options_read();
    let key = key.to_ascii_uppercase();
    map.iter().rev().filter(|(prefix, _)| path.starts_with(prefix.as_str())).find_map(|(_, o)| o.get(&key).cloned())
}

/// Whether an Azure bearer token is configured, in the environment, the calling thread's options
/// or a path-specific option.
pub(crate) fn azure_token_configured() -> bool {
    crate::config::get_any(&["TERRIO_AZURE_ACCESS_TOKEN", "AZURE_STORAGE_ACCESS_TOKEN"]).is_some()
        || path_options_read().values().any(|o| o.contains_key("AZURE_STORAGE_ACCESS_TOKEN"))
}

/// The header lines of a `GDAL_HTTP_HEADERS` value, as GDAL splits them (`cpl_http.cpp`): at each
/// `\r\n` when the value has one, else at commas outside double quotes, where a backslash escapes
/// the next character and the quotes are removed. Each line is `Name: value`; lines that are not,
/// or whose name or value is not a valid header (a line break, say), are dropped.
pub fn parse_header_lines(value: &str) -> Vec<(String, String)> {
    let lines: Vec<String> = if value.contains("\r\n") {
        value.split("\r\n").map(str::to_string).collect()
    } else {
        let mut out = Vec::new();
        let mut cur = String::new();
        let mut quoted = false;
        let mut chars = value.chars();
        while let Some(c) = chars.next() {
            match c {
                '"' => quoted = !quoted,
                '\\' if quoted => {
                    if let Some(n) = chars.next() {
                        cur.push(n);
                    }
                }
                ',' if !quoted => out.push(std::mem::take(&mut cur)),
                _ => cur.push(c),
            }
        }
        out.push(cur);
        out
    };
    lines
        .iter()
        .filter_map(|line| {
            let (name, value) = line.split_once(':')?;
            let (name, value) = (name.trim(), value.trim());
            let valid = !name.is_empty()
                && ureq::http::HeaderName::from_bytes(name.as_bytes()).is_ok()
                && ureq::http::HeaderValue::from_str(value).is_ok();
            valid.then(|| (name.to_string(), value.to_string()))
        })
        .collect()
}

/// `scheme://host[:port]` of a URL.
fn origin(url: &str) -> &str {
    let rest_at = url.find("://").map_or(0, |i| i + 3);
    let end = url[rest_at..].find(['/', '?', '#']).map_or(url.len(), |i| rest_at + i);
    &url[..end]
}

/// Origin equality with a cheap exact fast path and URL-normalized host/default ports.
fn same_response_origin(left: &str, right: &str) -> bool {
    origin(left) == origin(right)
        || (crate::vfs::url_origin(left).is_some() && crate::vfs::url_origin(left) == crate::vfs::url_origin(right))
}

/// The host (and port) of a URL.
fn host_of(url: &str) -> &str {
    let o = origin(url);
    o.find("://").map_or(o, |i| &o[i + 3..])
}

/// A response that returned data.
struct Fetched {
    /// The HTTP status: 200 (the whole file), 206 (a range) or 416 (the range starts past the end).
    status: u16,
    /// The file's length, from `Content-Range` (or the body's length when the status is 200).
    total_len: Option<u64>,
    /// The `Content-Range` header, for the error of a 206 response that gives no file length.
    content_range: Option<String>,
    /// The response's validator ([`validator_of`]).
    validator: Option<String>,
    data: Vec<u8>,
}

/// The validator of a response, which changes when the file does: its `ETag` as sent, else its
/// `Last-Modified` date after [`DATE_VALIDATOR`], so that the header a validator came from, not
/// its spelling, gives its kind (an unquoted `ETag` is still an entity tag).
fn validator_of(headers: &ureq::http::HeaderMap) -> Option<String> {
    let header = |name: &str| headers.get(name).and_then(|v| v.to_str().ok()).map(str::trim).filter(|v| !v.is_empty());
    header("etag").map(str::to_owned).or_else(|| header("last-modified").map(|date| format!("{DATE_VALIDATOR}{date}")))
}

/// What a validator taken from `Last-Modified` starts with ([`validator_of`]).
const DATE_VALIDATOR: &str = "Last-Modified: ";

/// Whether a response to a range request from the file's origin, with `status` and `validator`,
/// shows that the file no longer has the validator `expected` its open saw. A whole file (200) in
/// answer to `If-Range` (sent when `expected` is a strong `ETag`) means so (RFC 9110) unless it
/// carries that tag, compared weakly (a server that ignores ranges, and may weaken the tag of a
/// whole file); one with no validator, or with a date, is a change. Any other 200 or 206 shows a
/// change when its validator differs from `expected` ([`validators_differ`]).
fn shows_change(expected: Option<&str>, status: u16, validator: Option<&str>) -> bool {
    let if_range = expected.filter(|e| is_strong_tag(e));
    match (status, if_range) {
        (200, Some(sent)) => !validator.is_some_and(|v| is_entity_tag(v) && v.trim_start_matches("W/") == sent),
        (200 | 206, _) => validators_differ(expected, validator),
        _ => false,
    }
}

/// Whether a validator came from `ETag` rather than `Last-Modified` ([`validator_of`]): the one
/// place the two kinds are told apart.
fn is_entity_tag(validator: &str) -> bool {
    !validator.starts_with(DATE_VALIDATOR)
}

/// Whether a validator is a strong `ETag`, which `If-Range` may carry (RFC 9110: not a weak tag,
/// nor a date, whose strength the client cannot tell).
fn is_strong_tag(validator: &str) -> bool {
    is_entity_tag(validator) && validator.starts_with('"')
}

/// Whether two validators name different versions of a file: both known, of the same kind, and
/// not the same. Two entity tags are compared weakly (RFC 9110: `W/"x"` matches `"x"`), two
/// `Last-Modified` dates as written; an entity tag and a date (a server or proxy that sends one
/// on some responses and the other on others) cannot be compared, and do not differ.
fn validators_differ(a: Option<&str>, b: Option<&str>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) if is_entity_tag(a) && is_entity_tag(b) => a.trim_start_matches("W/") != b.trim_start_matches("W/"),
        (Some(a), Some(b)) if !is_entity_tag(a) && !is_entity_tag(b) => a != b,
        _ => false,
    }
}

/// The error of a read of a file whose server answered with another validator than the one its
/// open saw (see [`ObjectFetcher::expect_validator`]). It stays an HTTP error, as the bindings and
/// the GDAL fallback classify it; [`ObjectFetcher::changed`] tells a caller that it happened.
fn file_changed(url: &str) -> Error {
    Error::Http(format!("{}: the file changed on its server since it was opened; open it again to read the new version", redact(url)))
}

/// Makes requests for one remote file: signing, redirects, region discovery and retries.
#[derive(Clone)]
struct Client {
    agent: ureq::Agent,
    /// The process `agent` was made in (see [`agent_in`]).
    pid: u32,
    options: HttpOptions,
    remote: Remote,
    /// The URL requests go to (after S3 region discovery or a redirect).
    url: String,
    /// The final response location, kept separately so redirect auth stays tied to `url`.
    response_url: String,
    /// Every URL requests were sent to: the first, each S3 region's URL and each redirect target.
    /// A document read in flight is not stored if one of them was written meanwhile.
    visited: Vec<String>,
    asset_policy: Option<crate::stac::AssetReadPolicy>,
    /// Redirect history for a caller-selected document. This observes its transport only;
    /// nested asset consent remains governed by `asset_policy`.
    document_observer: Option<crate::stac::AssetReadPolicy>,
    /// Shared by parallel requests and retained with cached bytes, including A -> B -> A chains.
    crossed_origin: Arc<AtomicBool>,
    /// A query added to an S3 object's URL (`?list-type=2&...` for a listing), or empty.
    query: String,
    s3: Option<S3Auth>,
    /// Whether a missing object (status 404, or 403 as anonymous S3 requests get for missing
    /// keys) is an answer rather than an error.
    missing_ok: bool,
    refused_ok: bool,
    service_errors: bool,
    /// The most bytes any response body may hold (see
    /// [`Client::fetch_range`]); `None`: as many as it holds.
    body_cap: Option<u64>,
    /// Whether the file is an `az://` blob whose requests carry an Azure bearer token.
    azure: bool,
    /// The options the creating thread had set for itself (see [`crate::config`]): requests may be
    /// sent from other threads, which do not have them.
    config: crate::config::ThreadOptions,
    /// The headers every request for the file carries ([`Client::resolve_headers`]), resolved
    /// once, when the client is created, as GDAL's `/vsicurl/` handle reads its options when it is
    /// created: an option changed later (a path-specific header, a token) does not change what an
    /// open file sends, so its cache key ([`Client::cache_key`]) always names the credentials its
    /// bytes were fetched with.
    headers: Vec<(String, String)>,
    /// Whether the file's URL is on the endpoint an Azure token may be sent to, resolved with
    /// `headers` (see [`Client::resolve_on_azure_endpoint`]).
    on_azure_endpoint: bool,
    /// Where the requests' redirects may lead.
    redirects: Redirects,
    /// Set when the requests of this copy of the client are no longer wanted (a parallel
    /// prefetch's other run failed): no further request or retry is sent, and a retry's wait ends.
    cancel: Option<Arc<AtomicBool>>,
    /// The validator the file's range responses must have ([`validator_of`]): a range request to
    /// the file's own origin carries it in `If-Range` when it is a strong `ETag`, so that a server
    /// whose file no longer has it answers with the whole file (200) rather than a range of
    /// another version, and a response from that origin with another validator is refused before
    /// its body is read (see [`ObjectFetcher::expect_validator`]).
    expected_validator: Option<String>,
    /// Set when a response showed another validator than [`Client::expected_validator`].
    changed: bool,
    /// A header (`If-Match`, `If-Unmodified-Since`) that the server answers with 412 when the file is
    /// no longer the one it names.
    unchanged: Option<(&'static str, String)>,
    /// The shortest time to a response's headers, in microseconds, of any request for the
    /// client's URL ([`fastest_response`]): a round trip and the server's time, plus connection
    /// setup on a new connection (see [`RangeReader::unsplit_from`]). `u64::MAX` until a response
    /// came.
    fastest: Arc<AtomicU64>,
}

/// The shortest time to a response's headers for `url` ([`Client::fastest`]), shared by the
/// process's clients of that URL, its query string and fragment left out: a file opened again,
/// signed again or not, starts with what its earlier opens measured, and no signature is kept.
/// Up to [`FASTEST_URLS`] URLs are kept: past that, the URL first opened longest ago is dropped,
/// however often it was opened since.
fn fastest_response(url: &str) -> Arc<AtomicU64> {
    let url = url.split(['?', '#']).next().unwrap_or(url);
    let mut guard = fastest_by_url();
    let (by_url, order) = &mut *guard;
    if let Some(fastest) = by_url.get(url) {
        return fastest.clone();
    }
    if order.len() >= FASTEST_URLS
        && let Some(oldest) = order.pop_front()
    {
        by_url.remove(&oldest);
    }
    order.push_back(url.to_string());
    by_url.entry(url.to_string()).or_insert_with(|| Arc::new(AtomicU64::new(u64::MAX))).clone()
}

/// The times of [`fastest_response`] by URL, and the URLs in the order first opened.
type FastestByUrl = (BTreeMap<String, Arc<AtomicU64>>, VecDeque<String>);
static FASTEST_BY_URL: Mutex<FastestByUrl> = Mutex::new((BTreeMap::new(), VecDeque::new()));

/// [`FASTEST_BY_URL`], also after a panic elsewhere poisoned its lock; held across a fork as the
/// other locks of this module are (see [`hold_for_fork`]).
fn fastest_by_url() -> std::sync::MutexGuard<'static, FastestByUrl> {
    crate::par::fork_safe();
    FASTEST_BY_URL.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// How many URLs [`fastest_response`] keeps a round trip for.
const FASTEST_URLS: usize = 1024;

/// Where a request's redirects may lead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Redirects {
    /// Anywhere, as GDAL follows them (the file's headers and credentials go only to the origin
    /// asked).
    Any,
    /// Only to the origin of the URL asked: for a request a document chose (a STAC link), which
    /// was checked to lead to that origin. A redirect to another origin is refused before
    /// anything is sent there.
    SameOrigin,
    /// Only to the origin of the URL asked, as [`Redirects::SameOrigin`]: for a read under
    /// `TERRIO_HTTP_FOLLOW_CROSS_ORIGIN=NO`, whose refusal names that option.
    SameOriginRead,
}

impl Redirects {
    /// Whether a request for `asked` may be redirected to `to`.
    fn allow(self, asked: &str, to: &str) -> bool {
        self == Redirects::Any || (crate::vfs::url_origin(to).is_some() && crate::vfs::url_origin(to) == crate::vfs::url_origin(asked))
    }

    /// Where the redirects of a read may lead, as the calling thread's options set
    /// `TERRIO_HTTP_FOLLOW_CROSS_ORIGIN` (see [`Redirects::for_reads_with`]).
    pub(crate) fn for_reads() -> Self {
        Self::for_reads_with(crate::config::get)
    }

    /// Where the redirects of a read may lead, `TERRIO_HTTP_FOLLOW_CROSS_ORIGIN` read with `get`:
    /// anywhere when it is not set, empty or blank, or set to `YES` (`TRUE`, `ON`, `1`); to the
    /// origin of the URL asked for any other value, so that a misspelt `NO` keeps reads on their
    /// origin too.
    pub(crate) fn for_reads_with(get: impl Fn(&str) -> Option<String>) -> Self {
        match get(FOLLOW_CROSS_ORIGIN) {
            Some(v) if !v.trim().is_empty() && !crate::config::is_yes(v.trim()) => Redirects::SameOriginRead,
            _ => Redirects::Any,
        }
    }
}

/// The error of a redirect that [`Redirects::allow`] refuses under `policy`: it names the origin it
/// led to, not the URL (which may hold a signature), and the option that refused it.
fn redirect_refused(policy: Redirects, asked: &str, to: &str) -> Error {
    let to = crate::vfs::url_origin(to).map_or_else(|| "?".to_string(), |(scheme, host)| format!("{scheme}://{host}"));
    let why = match policy {
        Redirects::SameOriginRead => format!("reads stay on the origin they were given ({FOLLOW_CROSS_ORIGIN} is not YES)"),
        Redirects::Any | Redirects::SameOrigin => {
            "a link a document chose is read from its own origin only (TERRIO_STAC_FOLLOW_CROSS_ORIGIN=YES follows it)".to_string()
        }
    };
    Error::Http(format!("{}: a redirect to another origin ({to}) was not followed: {why}", redact(asked)))
}

#[derive(Clone)]
struct S3Auth {
    creds: Option<Credentials>,
    region: Option<String>,
    /// Whether the region was learned from the server (and so is not retried).
    discovered: bool,
}

impl Client {
    fn new(remote: &Remote, options: HttpOptions) -> Self {
        let agent = agent(&options);
        Self::with_agent(remote, options, agent)
    }

    /// A client sending its requests through `agent` (whose connections it shares).
    fn with_agent(remote: &Remote, options: HttpOptions, agent: ureq::Agent) -> Self {
        let auth = matches!(remote, Remote::S3(_)).then(|| (Credentials::from_env(), s3::region_from_env()));
        Self::with_auth(remote, options, agent, auth, crate::config::ThreadOptions::capture())
    }

    /// A client with S3 credentials and region already resolved (`auth`, for S3 objects), under
    /// `config`, the options its creating thread had set for itself. The headers and credentials
    /// its requests carry are resolved here, once ([`Client::headers`]).
    fn with_auth(
        remote: &Remote,
        options: HttpOptions,
        agent: ureq::Agent,
        auth: Option<(Option<Credentials>, Option<String>)>,
        config: crate::config::ThreadOptions,
    ) -> Self {
        let (url, s3, azure) = match remote {
            Remote::Url(u) => match u.strip_prefix(azure_bearer_prefix()) {
                Some(blob) => (blob.to_string(), None, true),
                None => (u.clone(), None, false),
            },
            Remote::S3(o) => {
                let (creds, region) = auth.unwrap_or_else(|| (Credentials::from_env(), s3::region_from_env()));
                (o.url(region.as_deref()), Some(S3Auth { creds, region, discovered: false }), false)
            }
        };
        let fastest = fastest_response(&url);
        let mut client = Self {
            agent,
            pid: std::process::id(),
            options,
            remote: remote.clone(),
            response_url: url.clone(),
            visited: Vec::new(),
            asset_policy: crate::stac::AssetReadPolicy::current(),
            document_observer: crate::stac::AssetReadPolicy::document_observer(),
            crossed_origin: Default::default(),
            url,
            query: String::new(),
            s3,
            missing_ok: false,
            refused_ok: false,
            service_errors: false,
            body_cap: None,
            azure,
            config,
            headers: Vec::new(),
            on_azure_endpoint: false,
            redirects: Redirects::Any,
            cancel: None,
            expected_validator: None,
            changed: false,
            unchanged: None,
            fastest,
        };
        client.on_azure_endpoint = client.azure && client.resolve_on_azure_endpoint();
        client.headers = client.resolve_headers();
        // A request without a policy of its own (a listing, a service's answer, an object fetched
        // whole) follows redirects as a read under the creating thread's options does.
        client.redirects = Redirects::for_reads_with(|k| client.option(&[k]));
        client
    }

    fn check_asset_request(&mut self, url: &str) -> Result<()> {
        if self.asset_policy.is_none() {
            self.asset_policy = crate::stac::AssetReadPolicy::current();
        }
        if let Some(policy) = &self.asset_policy {
            let headers = origin(url) == origin(&self.url) && !self.headers.is_empty();
            let signed = url == self.url && self.s3.as_ref().is_some_and(|auth| auth.creds.is_some());
            let query = url == self.url && policy.has_ambient_query(url);
            policy.check_client(url, headers || signed || query, matches!(self.remote, Remote::S3(_)) || self.azure)?;
        }
        Ok(())
    }

    fn check_cached_consent(&mut self) -> Result<()> {
        if self.asset_policy.is_none() {
            self.check_asset_request(&self.url.clone())?;
        }
        self.asset_policy.as_ref().map_or(Ok(()), crate::stac::AssetReadPolicy::check_consent)
    }

    fn observe_response(&self, response: &str) {
        if crate::vfs::url_origin(&self.url) != crate::vfs::url_origin(response) {
            self.crossed_origin.store(true, Ordering::Relaxed);
        }
        if let Some(policy) = &self.asset_policy {
            policy.observe_response(&self.url, response);
        }
        if let Some(policy) = &self.document_observer {
            policy.observe_response(&self.url, response);
        }
    }

    fn restore_redirect_history(&self, crossed_origin: bool) {
        if crossed_origin {
            self.crossed_origin.store(true, Ordering::Relaxed);
            for policy in self.asset_policy.iter().chain(self.document_observer.iter()) {
                policy.observe_cross_origin();
            }
        }
    }

    /// The first of `keys` set for this file's requests: by the creating thread's options, else by
    /// the process's options or the environment. Read only while the client is created (by the
    /// creating thread), see [`Client::headers`].
    fn option(&self, keys: &[&str]) -> Option<String> {
        self.config.get_any(keys)
    }

    /// The names of the file for path-specific options: its URL, and its GDAL virtual file system
    /// names.
    fn path_names(&self) -> Vec<String> {
        let mut names = vec![self.url.clone(), format!("/vsicurl/{}", self.url)];
        if let Remote::S3(o) = &self.remote {
            names.push(format!("/vsis3/{}/{}", o.bucket, o.key));
        }
        if self.azure {
            // The blob's path after its endpoint: a custom one (`CPL_AZURE_ENDPOINT`), or Azure's.
            let custom = crate::vfs::custom_azure_endpoint().map(|e| format!("{e}/"));
            let path = custom
                .as_deref()
                .and_then(|e| self.url.strip_prefix(e))
                .or_else(|| self.url.split_once(".blob.core.windows.net/").map(|(_, path)| path));
            if let Some(path) = path {
                names.push(format!("/vsiaz/{}", path.split('?').next().unwrap_or(path)));
            }
        }
        names
    }

    /// The file's name in the network statistics (see [`fetch_stats_by_file`]): its `/vsiaz/` or
    /// `/vsis3/` name when it has one, else its `/vsicurl/` name, without a query string.
    fn stats_name(&self) -> String {
        let names = self.path_names();
        let name = names.iter().find(|n| n.starts_with("/vsiaz/") || n.starts_with("/vsis3/")).unwrap_or(&names[1]);
        name.split('?').next().unwrap_or(name).to_string()
    }

    /// The headers configured for this file's requests: `GDAL_HTTP_HEADERS` (path-specific first,
    /// as GDAL reads it) and, for an `az://` blob, the Azure bearer token with GDAL's `x-ms-version`.
    /// Resolved once, when the client is created: see [`Client::headers`].
    fn resolve_headers(&self) -> Vec<(String, String)> {
        let names = self.path_names();
        let by_path = |key: &str| names.iter().find_map(|n| path_specific_option(n, key));
        let mut headers = by_path("GDAL_HTTP_HEADERS")
            .or_else(|| self.option(&["TERRIO_HTTP_HEADERS", "GDAL_HTTP_HEADERS"]))
            .map(|v| parse_header_lines(&v))
            .unwrap_or_default();
        if self.azure
            && self.on_azure_endpoint
            && let Some(token) =
                by_path("AZURE_STORAGE_ACCESS_TOKEN").or_else(|| self.option(&["TERRIO_AZURE_ACCESS_TOKEN", "AZURE_STORAGE_ACCESS_TOKEN"]))
        {
            headers.retain(|(k, _)| !k.eq_ignore_ascii_case("authorization") && !k.eq_ignore_ascii_case("x-ms-version"));
            headers.push(("x-ms-version".to_string(), AZURE_X_MS_VERSION.to_string()));
            headers.push(("Authorization".to_string(), format!("Bearer {}", token.trim())));
        }
        headers.retain(|(k, v)| ureq::http::HeaderName::from_bytes(k.as_bytes()).is_ok() && ureq::http::HeaderValue::from_str(v).is_ok());
        headers
    }

    /// Whether the file's URL is on the endpoint an Azure token may be sent to: the configured
    /// one ([`crate::vfs::azure_token_endpoint`]), under this file's options, by origin and path.
    /// Resolved once, when the client is created ([`Client::on_azure_endpoint`]).
    fn resolve_on_azure_endpoint(&self) -> bool {
        let get = |k: &str| self.option(&[k]);
        crate::vfs::azure_token_endpoint(&get).is_some_and(|endpoint| {
            crate::vfs::url_origin(&self.url).is_some()
                && crate::vfs::url_origin(&self.url) == crate::vfs::url_origin(&endpoint)
                && self.url.starts_with(&format!("{endpoint}/"))
        })
    }

    /// Sends this S3 object's requests to the region an earlier request learned for its bucket
    /// ([`S3_REGIONS`]), where its redirects may go. The region is taken as a configured one is:
    /// a bucket that has moved since names its new region, which is followed once and kept.
    /// Returns the region taken.
    fn use_learned_region(&mut self) -> Option<String> {
        let Remote::S3(object) = &self.remote else { return None };
        let region = learned_region(object)?;
        let next = object.url(Some(&region));
        if !self.redirects.allow(&self.url, &next) {
            return None;
        }
        let auth = self.s3.as_mut()?;
        auth.region = Some(region.clone());
        self.response_url.clone_from(&next);
        self.url = next;
        Some(region)
    }

    /// The file's key in the process-wide cache ([`FILE_CACHE`]): its URL, and a digest of the
    /// headers and credentials its requests carry (resolved when the client was created, as every
    /// request sends them), of where its redirects may lead and of its TLS settings, so that bytes
    /// fetched with a credential are returned only to opens that would send the same one (GDAL
    /// keys its cache by name alone), bytes a redirect brought from another origin only to opens
    /// that would follow it, and bytes fetched without certificate verification only to opens
    /// that would not verify either.
    fn cache_key(&self) -> String {
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        h.update(
            format!("{:?}\n{}\n{:?}\n{:?}\n{}\n", self.remote, self.azure, self.redirects, self.options.ca_bundle, self.options.unsafe_ssl)
                .as_bytes(),
        );
        for (k, v) in &self.headers {
            h.update(format!("{}: {v}\n", k.to_ascii_lowercase()).as_bytes());
        }
        if let Some(S3Auth { creds: Some(c), .. }) = &self.s3 {
            h.update(format!("{}\n{}\n{:?}\n", c.access_key_id, c.secret_access_key, c.session_token).as_bytes());
        }
        let digest: String = h.finalize().iter().take(16).map(|b| format!("{b:02x}")).collect();
        // An S3 object under its URL at the bucket's default endpoint, whichever region its
        // requests go to: the region learned or discovered on the way does not change its key.
        // What is cached under it is still taken only by a client whose responses come from the
        // same origin (`FileCache::document`, `Shared::load_cached_block`); another refetches it.
        match &self.remote {
            Remote::S3(object) => format!("{} {digest}", object.url(None)),
            Remote::Url(_) => format!("{} {digest}", self.url),
        }
    }

    /// Sends a `GET` with a `Range` header value (`bytes=0-99`, `bytes=-16`), if any. With
    /// `missing_ok`, a missing object's response (404, or 403 to an unsigned request) is returned
    /// too; with `refused_ok`, any 403.
    fn send_range(&mut self, range_header: Option<String>) -> Result<ureq::http::Response<ureq::Body>> {
        // An Azure-marked blob goes only to the configured endpoint, with or without its token.
        if self.azure && !self.on_azure_endpoint {
            return Err(Error::InvalidArgument(format!(
                "{}: an Azure blob is read only from the configured endpoint (AZURE_STORAGE_ACCOUNT, \
                 AZURE_STORAGE_CONNECTION_STRING or CPL_AZURE_ENDPOINT)",
                redact(&self.url)
            )));
        }
        let started = Instant::now();
        let mut url = self.url.clone();
        let mut redirects = 0;
        let mut attempt = 0;
        loop {
            self.check_cancelled()?;
            self.check_asset_request(&url)?;
            if !self.visited.contains(&url) {
                self.visited.push(url.clone());
            }
            let mut req = agent_in(self.pid, &self.agent, || own_agent(&self.options)).get(&url);
            if let Some(r) = &range_header {
                req = req.header("Range", r);
                // A weak `ETag` is never sent in `If-Range` (RFC 9110), nor a date (whose strength
                // the client cannot tell), nor a validator to another origin, which has its own.
                if let Some(tag) = self.expected_validator.as_ref().filter(|v| is_strong_tag(v))
                    && origin(&url) == origin(&self.url)
                {
                    req = req.header("If-Range", tag);
                }
            }
            // Configured headers and tokens go only to the origin that was asked for: a redirect to
            // another host does not get them, as it does not get the S3 signature below. They are
            // the ones resolved when the client was created, whatever the options are now.
            if origin(&url) == origin(&self.url) {
                for (k, v) in &self.headers {
                    req = req.header(k, v);
                }
            }
            if let Some((k, v)) = &self.unchanged {
                req = req.header(*k, v);
            }
            // Only the object's own URL is signed, not where a redirect leads.
            let mut signed = false;
            if let Some(S3Auth { creds: Some(creds), region, .. }) = &self.s3
                && url == self.url
            {
                signed = true;
                let signed: Vec<(&str, &str)> = range_header.iter().map(|r| ("range", r.as_str())).collect();
                let region = region.as_deref().unwrap_or("us-east-1");
                for (k, v) in s3::sign_get(&url, &signed, creds, region, &s3::amz_date_now()) {
                    req = req.header(k, v);
                }
            }
            let sent = Instant::now();
            let result = req.call();
            if result.is_ok() {
                self.fastest.fetch_min(sent.elapsed().as_micros().try_into().unwrap_or(u64::MAX), Ordering::Relaxed);
            }
            let status = result.as_ref().map(|r| r.status().as_u16()).ok();
            if self.options.log {
                let range = range_header.as_deref().unwrap_or("whole file");
                let signed = if signed { ", signed" } else { "" };
                match &result {
                    Ok(r) => {
                        eprintln!(
                            "terrio: GET {} ({range}{signed}) -> {} in {} ms",
                            redact(&url),
                            r.status().as_u16(),
                            started.elapsed().as_millis()
                        )
                    }
                    Err(e) => eprintln!("terrio: GET {} ({range}{signed}) -> {e}", redact(&url)),
                }
            }
            // A request that failed once it may have reached the server, abandoned (cancelled) or
            // not answered, is counted too, with no body received.
            if let Err(e) = &result
                && may_have_been_sent(e)
            {
                record_fetch(&self.url, &self.stats_name(), 0);
            }
            let response = match result {
                Ok(r) => r,
                Err(e) if attempt < self.options.max_retry && transient(&e) => {
                    self.check_cancelled()?;
                    retry_warning(0, &self.url, self.options.retry_delay, attempt);
                    self.backoff(&mut attempt, Duration::ZERO)?;
                    continue;
                }
                Err(e) => return Err(http_error(&url, e)),
            };
            let status = status.unwrap_or_default();
            let header = |name: &str| response.headers().get(name).and_then(|v| v.to_str().ok()).map(str::to_string);
            // An S3 bucket in another region than the one asked: retry there.
            if let (Remote::S3(object), Some(auth)) = (&self.remote, self.s3.as_mut())
                && !auth.discovered
                && matches!(status, 301 | 307 | 400)
                && let Some(region) = header("x-amz-bucket-region")
                && auth.region.as_deref() != Some(region.as_str())
            {
                // The region may become part of the host: only a region name is taken, checked
                // before anything is sent.
                if !s3::usable_region(&region) {
                    record_discarded(&self.url, &self.stats_name(), response, 0);
                    let shown: String = region.chars().take(64).collect();
                    return Err(Error::Http(format!(
                        "{}: status {status} names the bucket's region {shown:?}, which is not a region name: not followed",
                        redact(&url)
                    )));
                }
                let next = format!("{}{}", object.url(Some(&region)), self.query);
                if !self.redirects.allow(&self.url, &next) {
                    return Err(redirect_refused(self.redirects, &self.url, &next));
                }
                learn_region(object, &region);
                auth.discovered = true;
                auth.region = Some(region);
                self.url = next;
                url = self.url.clone();
                continue;
            }
            if (300..400).contains(&status)
                && let Some(location) = header("location")
            {
                redirects += 1;
                if redirects > MAX_REDIRECTS {
                    return Err(Error::Http(format!("{}: too many redirects", redact(&self.url))));
                }
                let to = resolve_redirect(&url, &location);
                // Checked before anything is sent there.
                if !self.redirects.allow(&self.url, &to) {
                    return Err(redirect_refused(self.redirects, &self.url, &to));
                }
                self.observe_response(&to);
                url = to;
                continue;
            }
            self.observe_response(&url);
            self.response_url = url.clone();
            match status {
                200 | 206 | 416 => return Ok(response),
                404 if self.missing_ok => return Ok(response),
                412 if self.unchanged.is_some() => {
                    record_discarded(&self.url, &self.stats_name(), response, 0);
                    return Err(Error::Http(format!("{}: the file changed since the dataset that points to it was written", redact(&url))));
                }
                // S3 (and GCS) answer anonymous requests for missing keys with 403; a signed
                // request's 403 is a denied one (expired or insufficient credentials).
                403 if self.missing_ok && !signed => return Ok(response),
                // A refused signed request, returned to a caller that handles it.
                403 if self.refused_ok => return Ok(response),
                429 | 500 | 502 | 503 | 504 if attempt < self.options.max_retry => {
                    // A `Retry-After` (at most a minute) is the least wait; the backoff is never shorter.
                    let asked = retry_asked(header("retry-after").as_deref());
                    record_discarded(&self.url, &self.stats_name(), response, 0);
                    self.check_cancelled()?;
                    let wait = asked.max(self.options.retry_delay.saturating_mul(1 << attempt.min(16)));
                    retry_warning(status, &self.url, wait, 0);
                    self.backoff(&mut attempt, asked)?
                }
                400..=599 if self.service_errors => return Ok(response),
                _ => {
                    record_discarded(&self.url, &self.stats_name(), response, 0);
                    let hint = match (&self.s3, status) {
                        (Some(S3Auth { creds: None, .. }), 403) => {
                            " (no AWS credentials found: set AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY, or a profile)"
                        }
                        _ => "",
                    };
                    return Err(status_error(&url, status, hint));
                }
            }
        }
    }

    /// Waits before a retry, for longer at each `attempt` and at least `asked` (a server's
    /// `Retry-After`). The wait ends early, with an error, when the client's requests are
    /// cancelled (see [`Client::cancel`]).
    fn backoff(&self, attempt: &mut u32, asked: Duration) -> Result<()> {
        let delay = self.options.retry_delay.saturating_mul(1 << (*attempt).min(16)).max(asked);
        if self.cancel.is_some() || CANCEL_READS.with_borrow(|flags| !flags.is_empty()) {
            let until = Instant::now() + delay;
            while let Some(left) = until.checked_duration_since(Instant::now()).filter(|left| !left.is_zero()) {
                if self.check_cancelled().is_err() {
                    break;
                }
                std::thread::sleep(left.min(Duration::from_millis(20)));
            }
        } else {
            std::thread::sleep(delay);
        }
        self.check_cancelled()?;
        *attempt += 1;
        Ok(())
    }

    /// An error once the client's requests are cancelled (see [`Client::cancel`]).
    fn check_cancelled(&self) -> Result<()> {
        if self.cancel.as_ref().is_some_and(|flag| flag.load(Ordering::SeqCst))
            || CANCEL_READS.with_borrow(|flags| flags.iter().any(|flag| flag.load(Ordering::SeqCst)))
        {
            Err(Error::Http(format!("{}: request cancelled", redact(&self.url))))
        } else {
            Ok(())
        }
    }

    /// Takes the state `copy`, a copy of this client, has after its requests: its response URL
    /// and what it learned. An S3 region this client discovered after the copy was made stays,
    /// with the URL it gives (the region is part of the host), as the copy's requests did not
    /// discover it.
    fn adopt(&mut self, mut copy: Client) {
        let discovered = |c: &Client| c.s3.as_ref().is_some_and(|a| a.discovered);
        if discovered(self) && !discovered(&copy) {
            copy.s3 = self.s3.clone();
            copy.url = self.url.clone();
        }
        copy.cancel = None;
        *self = copy;
    }

    /// Fetches the inclusive byte range `range` (or the whole file), retrying when the transfer
    /// breaks off.
    fn fetch(&mut self, range: Option<(u64, u64)>) -> Result<Fetched> {
        self.fetch_range(range.map(|(a, b)| format!("bytes={a}-{b}")))
    }

    /// Fetches with a `Range` header value, if any: see [`Client::send_range`].
    ///
    /// The body of a `bytes=first-last` request is read only as far as the range justifies: a 206
    /// carries the range asked, and a server that ignores the range (200, no `Content-Range`) is
    /// refused unless the range starts the file and the file is at most ten times the range, as
    /// GDAL refuses it (`VSICurlHandleWriteFunc`: "Range downloading not supported by this
    /// server!"). A server cannot make a range read buffer an unbounded response.
    /// [`Client::body_cap`], when set, also bounds responses with or without a range.
    fn fetch_range(&mut self, range: Option<String>) -> Result<Fetched> {
        self.fetch_range_limited(range, None)
    }

    /// [`Client::fetch_range`], a body read without range capped at `page_cap` bytes too (an
    /// object store's listing page). [`Client::body_cap`] also bounds range responses.
    pub(crate) fn fetch_range_limited(&mut self, range: Option<String>, page_cap: Option<usize>) -> Result<Fetched> {
        let mut attempt = 0;
        loop {
            let response = self.send_range(range.clone())?;
            let status = response.status().as_u16();
            let header = |name: &str| response.headers().get(name).and_then(|v| v.to_str().ok()).map(str::to_owned);
            let content_range_header = header("content-range");
            let content_range = content_range_header.as_deref().and_then(content_range_total);
            let declared = header("content-length").and_then(|v| v.trim().parse::<u64>().ok());
            let validator = validator_of(response.headers());
            // A range answered from the file's origin in a way that shows the file changed
            // ([`shows_change`]). Checked before a whole file is refused as a server that ignores
            // ranges, and its body is not read. Another origin's validators are its own, and its
            // requests carry no `If-Range`.
            if range.is_some()
                && origin(&self.response_url) == origin(&self.url)
                && shows_change(self.expected_validator.as_deref(), status, validator.as_deref())
            {
                record_fetch(&self.url, &self.stats_name(), 0);
                self.changed = true;
                return Err(file_changed(&self.url));
            }
            let limit = match explicit_range(range.as_deref()) {
                Some((_, len)) if status == 206 => Some(len),
                Some((first, len)) if status == 200 && content_range.is_none() => {
                    if first != 0 || declared.is_some_and(|n| n > len.saturating_mul(10)) {
                        // Not read: a request with no body received.
                        record_fetch(&self.url, &self.stats_name(), 0);
                        return Err(Error::Http(format!("{}: range downloading not supported by this server", redact(&self.url))));
                    }
                    Some(len.saturating_mul(10))
                }
                _ => None,
            };
            // A whole body over its cap is refused before it is read when its length is declared
            // (as GDAL's `MAX_FILE_SIZE` refuses it, `CURLOPT_MAXFILESIZE`), else once the cap is
            // passed.
            let page_cap = page_cap.filter(|_| range.is_none()).map(|n| n as u64);
            let cap = match (self.body_cap, page_cap) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };
            if let Some(cap) = cap
                && (declared.is_some_and(|n| n > cap) || content_range.is_some_and(|n| n > cap))
            {
                // Not read: a request with no body received.
                record_fetch(&self.url, &self.stats_name(), 0);
                return Err(over_cap(&self.url, cap));
            }
            // A response is read into a buffer of its declared length (at most the range asked for,
            // or `BODY_RESERVED` of a whole file): grown by doubling, the buffers of large responses
            // left freed memory that a long read kept.
            let expected = match (status, limit, declared) {
                (206, Some(n), Some(declared)) => n.min(declared),
                (200, None, Some(declared)) => declared.min(BODY_RESERVED),
                _ => 0,
            };
            let expected = usize::try_from(expected).unwrap_or(0);
            #[cfg(feature = "zarr")]
            let mut data = crate::drivers::zarr::spare_near(expected).unwrap_or_default();
            #[cfg(not(feature = "zarr"))]
            let mut data = Vec::new();
            // a failed reservation leaves the buffer to grow as the body arrives
            let _ = data.try_reserve_exact(expected);
            let reader = response.into_body().into_reader();
            let read_limit = match (limit, cap) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };
            let read = match read_limit {
                Some(limit) => reader.take(limit.saturating_add(1)).read_to_end(&mut data),
                None => { reader }.read_to_end(&mut data),
            };
            // Counted whatever the read's outcome, with the bytes received: a body that failed or
            // was abandoned part way too.
            record_fetch(&self.url, &self.stats_name(), data.len() as u64);
            match read {
                Ok(_) => {}
                Err(ref e) if !is_tls_io(e) && attempt < self.options.max_retry => {
                    self.check_cancelled()?;
                    retry_warning(status, &self.url, self.options.retry_delay, attempt);
                    self.backoff(&mut attempt, Duration::ZERO)?;
                    continue;
                }
                Err(e) => return Err(http_io_error(&self.url, e)),
            }
            if limit.is_some_and(|limit| data.len() as u64 > limit) {
                return Err(Error::Http(format!("{}: the response is larger than the range asked", redact(&self.url))));
            }
            if let Some(cap) = cap
                && data.len() as u64 > cap
            {
                return Err(over_cap(&self.url, cap));
            }
            if self.options.log {
                eprintln!("terrio:   received {} bytes", data.len());
            }
            let total_len = if status == 200 { Some(data.len() as u64) } else { content_range };
            return Ok(Fetched { status, total_len, content_range: content_range_header, validator, data });
        }
    }

    /// Writes the inclusive byte range `first..=last` of the file to `out`, from one request
    /// whose body is streamed, not held: a 206 must carry exactly that range. A server that
    /// ignores the range is refused unless the range is the whole file from its start and the
    /// body is that long. Returns the bytes written.
    fn stream_range(&mut self, first: u64, last: u64, expected_validator: Option<&str>, out: &mut dyn io::Write) -> Result<u64> {
        let range = format!("bytes={first}-{last}");
        let want = last - first + 1;
        let prev_validator = std::mem::replace(&mut self.expected_validator, expected_validator.map(str::to_owned));
        let sent = self.send_range(Some(range));
        self.expected_validator = prev_validator;
        let response = sent?;
        let status = response.status().as_u16();
        let validator = validator_of(response.headers());
        if origin(&self.response_url) == origin(&self.url) && shows_change(expected_validator, status, validator.as_deref()) {
            record_fetch(&self.url, &self.stats_name(), 0);
            self.changed = true;
            return Err(file_changed(&self.url));
        }
        let has_content_range = response.headers().get("content-range").is_some();
        if status != 206 && !(status == 200 && first == 0 && !has_content_range) {
            record_fetch(&self.url, &self.stats_name(), 0);
            return Err(Error::Http(format!(
                "{}: bytes {first}-{last}: range downloading not supported by this server (status {status})",
                redact(&self.url)
            )));
        }
        let mut body = response.into_body().into_reader().take(want.saturating_add(1));
        let n = io::copy(&mut body, out);
        // the bytes received, also when the copy failed part way
        record_fetch(&self.url, &self.stats_name(), want.saturating_add(1) - body.limit());
        let n = n.map_err(|e| http_io_error(&self.url, e))?;
        if self.options.log {
            eprintln!("terrio:   received {n} bytes");
        }
        if n != want {
            return Err(Error::Http(format!("{}: bytes {first}-{last}: {n} bytes received", redact(&self.url))));
        }
        Ok(n)
    }
}

/// Whether an open would send configured headers or S3 credentials, without making a request.
/// All custom headers are conservatively treated as credentials (API keys need not use a
/// standard header name). This uses the same path-specific options and credential profiles as
/// the actual client.
pub(crate) fn uses_configured_credentials(remote: &Remote) -> bool {
    let client = Client::new(remote, HttpOptions::from_env());
    if !client.headers.is_empty() || client.s3.as_ref().is_some_and(|auth| auth.creds.is_some()) {
        return true;
    }
    // A template cannot match a concrete path-specific prefix yet. Treat any overlapping
    // fixed prefix as potentially credentialed, then check the concrete tile again at open.
    client.path_names().iter().any(|name| {
        name.split_once('{').is_some_and(|(fixed, _)| {
            path_options_read().iter().any(|(prefix, options)| {
                (fixed.starts_with(prefix) || prefix.starts_with(fixed))
                    && (options.get("GDAL_HTTP_HEADERS").is_some_and(|v| !v.trim().is_empty())
                        || (client.azure && options.get("AZURE_STORAGE_ACCESS_TOKEN").is_some_and(|v| !v.trim().is_empty())))
            })
        })
    })
}

/// The error of a body over its cap.
pub(crate) fn over_cap(url: &str, cap: u64) -> Error {
    over_cap_with_hint(url, cap, None)
}

/// The error of a body over its cap, followed by advice on avoiding it when there is some.
///
/// Args:
///     url: The request URL, redacted in the message.
///     cap: The largest accepted body in bytes.
///     hint: Advice appended to the message, if any.
///
/// Returns:
///     An [`Error::Http`] describing the oversized response.
pub(crate) fn over_cap_with_hint(url: &str, cap: u64, hint: Option<&str>) -> Error {
    let message = format!("{}: the response is larger than the {cap} bytes allowed", redact(url));
    Error::Http(match hint {
        Some(hint) => format!("{message}; {hint}"),
        None => message,
    })
}

/// Whether `error` is [`over_cap`]'s.
pub(crate) fn is_over_cap(error: &Error) -> bool {
    matches!(error, Error::Http(message) if message.ends_with(" bytes allowed"))
}

thread_local! {
    /// The agent shared by the requests of the operation in progress on this thread (see
    /// [`AgentScope`]), with the settings it was built with and the process it was built in.
    static SHARED_AGENT: std::cell::RefCell<(u32, Option<ScopeAgent>)> = const { std::cell::RefCell::new((0, None)) };
}

/// The settings an agent is built with. `unsafe_ssl` is part of them, so a pool of unverified
/// connections is never shared with a verified one.
type AgentSettings = (Option<Duration>, Duration, String, Option<std::path::PathBuf>, bool);

fn agent_settings(options: &HttpOptions) -> AgentSettings {
    (options.timeout, options.connect_timeout, options.user_agent.clone(), options.ca_bundle.clone(), options.unsafe_ssl)
}

/// An [`AgentScope`]'s agent, its settings and the id of the process it was built in.
type ScopeAgent = (AgentSettings, ureq::Agent, u32);

/// Ends the life of a scope's agent: dropped in the process it was built in, leaked in a forked
/// child, where its idle connections are the parent's sockets, which the child must neither use
/// nor close.
fn release(agent: Option<ScopeAgent>) {
    if let Some(a) = agent.filter(|a| a.2 != std::process::id()) {
        std::mem::forget(a);
    }
}

/// While alive, the requests made on this thread share one agent, and so its connections (and
/// TLS sessions): a recursive upload, deletion or listing opens one connection per host rather
/// than one per request. Scopes nest; the agent is dropped when the outermost one ends (leaked in
/// a forked child that inherited the scope: see [`release`]).
pub(crate) struct AgentScope(());

impl AgentScope {
    pub(crate) fn new() -> Self {
        SHARED_AGENT.with(|shared| shared.borrow_mut().0 += 1);
        Self(())
    }
}

impl Drop for AgentScope {
    fn drop(&mut self) {
        SHARED_AGENT.with(|shared| {
            let mut shared = shared.borrow_mut();
            shared.0 = shared.0.saturating_sub(1);
            if shared.0 == 0 {
                release(shared.1.take());
            }
        });
    }
}

/// Outside any [`AgentScope`], the agent of the whole process: opening and reading remote files
/// from many threads reuses connections (and TLS sessions) rather than opening one per file.
static PROCESS_AGENT: std::sync::Mutex<Option<ProcessAgent>> = std::sync::Mutex::new(None);

/// [`PROCESS_AGENT`]: the agent, the settings and proxy variables it was built with (`ureq`
/// reads `ALL_PROXY`, `HTTPS_PROXY`, `HTTP_PROXY` and `NO_PROXY` when an agent is built), and
/// the process it was built in.
struct ProcessAgent {
    pid: u32,
    settings: AgentSettings,
    proxy: Vec<Option<std::ffi::OsString>>,
    agent: ureq::Agent,
}

/// The proxy variables `ureq` reads, in both cases.
fn proxy_env() -> Vec<Option<std::ffi::OsString>> {
    ["ALL_PROXY", "all_proxy", "HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy", "NO_PROXY", "no_proxy"]
        .iter()
        .map(std::env::var_os)
        .collect()
}

/// The process's agent for `settings`, rebuilt when they or the proxy variables change. In a
/// forked child (another process id), the parent's agent is leaked, not dropped: its idle
/// connections are the parent's sockets, which the child must neither use nor close.
fn process_agent(settings: AgentSettings, options: &HttpOptions) -> ureq::Agent {
    crate::par::fork_safe();
    cached_agent(&PROCESS_AGENT, std::process::id(), proxy_env(), settings, || {
        if options.log {
            eprintln!("terrio: new HTTP connection pool (first use, or settings, proxy variables or process changed)");
        }
        new_agent(options)
    })
}

/// [`process_agent`] with its cache, process id, proxy variables and agent builder given.
fn cached_agent(
    slot: &std::sync::Mutex<Option<ProcessAgent>>,
    pid: u32,
    proxy: Vec<Option<std::ffi::OsString>>,
    settings: AgentSettings,
    build: impl FnOnce() -> ureq::Agent,
) -> ureq::Agent {
    let mut cached = slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    match &*cached {
        Some(p) if p.pid == pid && p.settings == settings && p.proxy == proxy => return p.agent.clone(),
        Some(p) if p.pid != pid => std::mem::forget(cached.take()),
        _ => {}
    }
    cached.insert(ProcessAgent { pid, settings, proxy, agent: build() }).agent.clone()
}

/// `agent`, made in process `pid`, in this process: in a forked child, `here` (the child's own
/// agent, [`own_agent`]) instead, since `agent`'s idle connections are the parent's sockets, which
/// the parent and every client sharing its pool may still use.
fn agent_in(pid: u32, agent: &ureq::Agent, here: impl FnOnce() -> ureq::Agent) -> ureq::Agent {
    if pid == std::process::id() { agent.clone() } else { here() }
}

/// The process's agent for `options`, whatever [`AgentScope`] the thread is in: the agent a client
/// made before a fork sends its requests with in the child.
fn own_agent(options: &HttpOptions) -> ureq::Agent {
    process_agent(agent_settings(options), options)
}

/// The agent requests are sent with: no automatic redirects (followed by [`Client`], which
/// signs only the first request), no compression. Within an [`AgentScope`], the scope's agent
/// when its settings and process are the same, otherwise a new one the scope keeps (in a child
/// forked inside a scope, the parent's agent is leaked: see [`release`]); outside any scope, the
/// process's ([`process_agent`]).
fn agent(options: &HttpOptions) -> ureq::Agent {
    let settings = agent_settings(options);
    SHARED_AGENT.with(|shared| {
        let mut shared = shared.borrow_mut();
        if shared.0 == 0 {
            return process_agent(settings, options);
        }
        let pid = std::process::id();
        match &shared.1 {
            Some((s, agent, made_in)) if *s == settings && *made_in == pid => agent.clone(),
            _ => {
                release(shared.1.take());
                let agent = new_agent(options);
                shared.1 = Some((settings, agent.clone(), pid));
                agent
            }
        }
    })
}

fn new_agent(options: &HttpOptions) -> ureq::Agent {
    new_agent_with(options, tls::crypto_provider())
}

/// [`new_agent`] with its TLS cryptography given: `rustls-graviola` without a C compiler where
/// the CPU supports it, otherwise `ring` (see [`tls::crypto_provider`]). Without one, HTTPS
/// requests fail with the reason before connecting, and plain HTTP works.
fn new_agent_with(options: &HttpOptions, provider: tls::Provider) -> ureq::Agent {
    let mut tls_config = ureq::tls::TlsConfig::builder().provider(ureq::tls::TlsProvider::Rustls);
    if let Ok(provider) = &provider {
        tls_config = tls_config.unversioned_rustls_crypto_provider(provider.clone());
    }
    let config = ureq::Agent::config_builder()
        .tls_config(tls_config.build())
        .http_status_as_error(false)
        .max_redirects(0)
        .accept_encoding("identity")
        .user_agent(options.user_agent.as_str())
        .timeout_global(options.timeout)
        .timeout_connect(Some(options.connect_timeout))
        // A fixed idle pool sized for parallel reads (ureq keeps 3 per host by default); it could
        // follow the thread count if 64 proves too few or too many.
        .max_idle_connections(64)
        .max_idle_connections_per_host(64)
        .build();
    if options.unsafe_ssl {
        // Warn once per process: the switch is easy to leave on by accident.
        static WARNED: std::sync::OnceLock<()> = std::sync::OnceLock::new();
        WARNED.get_or_init(|| {
            eprintln!("terrio: TERRIO_HTTP_UNSAFESSL is set: HTTPS certificates and hostnames are NOT verified");
        });
        return tls::without_verification(config, provider);
    }
    if let Some(path) = &options.ca_bundle {
        return tls::with_bundle(config, path, provider);
    }
    tls::with_default_roots(config, provider.err())
}

/// Wraps each connection in [`Http10Close`], after TLS, where it sees the responses in plain text.
#[derive(Debug)]
struct Http10CloseConnector;

impl<In: Transport> Connector<In> for Http10CloseConnector {
    type Out = Http10Close;

    fn connect(&self, _: &ConnectionDetails, chained: Option<In>) -> std::result::Result<Option<Http10Close>, ureq::Error> {
        Ok(chained.map(|inner| Http10Close { inner: inner.boxed(), response_head: false, closing: false }))
    }
}

/// A connection that is not reused after an HTTP/1.0 response without the `keep-alive`
/// connection option, which, as RFC 9112 section 9.3 says, means "the connection will close after
/// the current response". ureq (ureq-proto 0.6.5) closes it only after `Connection: close` or a
/// close-delimited body, so it would pool such a connection and send a later request on it once
/// the server had closed it, failing with "Peer disconnected" (issue #632).
#[derive(Debug)]
struct Http10Close {
    inner: Box<dyn Transport>,
    /// A request was sent and its final response head has not been seen whole yet.
    response_head: bool,
    /// The connection is not to be reused.
    closing: bool,
}

impl Transport for Http10Close {
    fn buffers(&mut self) -> &mut dyn Buffers {
        self.inner.buffers()
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> std::result::Result<(), ureq::Error> {
        self.response_head = true;
        self.inner.transmit_output(amount, timeout)
    }

    fn await_input(&mut self, timeout: NextTimeout) -> std::result::Result<bool, ureq::Error> {
        let flags = CANCEL_READS.with_borrow(Clone::clone);
        let progress = if flags.is_empty() { self.inner.await_input(timeout)? } else { self.await_input_unless(&flags, timeout)? };
        // ureq consumes a response's head only once it is whole, so the input holds it from its
        // start until then.
        if self.response_head
            && let Some(close) = closes_after(self.inner.buffers().input())
        {
            self.response_head = false;
            self.closing |= close;
        }
        Ok(progress)
    }

    fn is_open(&mut self) -> bool {
        !self.closing && self.inner.is_open()
    }

    fn is_tls(&self) -> bool {
        self.inner.is_tls()
    }
}

type ReadCancelFlags = Arc<[Arc<AtomicBool>]>;

thread_local! {
    /// A response is abandoned when any enclosing parallel read fails. Cloning the shared
    /// slice on each transport wait does not allocate or clone each flag separately.
    static CANCEL_READS: std::cell::RefCell<ReadCancelFlags> = std::cell::RefCell::new(Arc::from([]));
    /// The grace of [`answered_within`], and when a wait first saw its request cancelled.
    static CANCEL_GRACE: std::cell::Cell<Option<CancelGrace>> = const { std::cell::Cell::new(None) };
}

type CancelGrace = (Duration, Option<Instant>);

/// Cancellation inherited by nested waiting work and range requests. Flags stay on the stack
/// only for the operation's scope, including on the calling thread and during unwinding.
#[derive(Clone)]
pub(crate) struct ReadCancellation(ReadCancelFlags);

impl ReadCancellation {
    pub(crate) fn capture_with(flag: Arc<AtomicBool>) -> Self {
        let mut flags = CANCEL_READS.with_borrow(|flags| flags.to_vec());
        flags.push(flag);
        Self(flags.into())
    }

    /// The calling thread's cancellation, for work it hands to other threads; `None` outside any.
    pub(crate) fn current() -> Option<Self> {
        CANCEL_READS.with_borrow(|flags| (!flags.is_empty()).then(|| Self(flags.clone())))
    }

    pub(crate) fn enter(&self) -> ReadCancellationScope {
        let stop = self.0.last().expect("capture_with pushes a flag").clone();
        ReadCancellationScope { previous: Some(CANCEL_READS.replace(self.0.clone())), stop }
    }
}

/// Runs `f` with its responses awaited for `grace` more once the enclosing parallel work cancels
/// them, a fork or an outer read included: a request that was sent is answered, unless its answer
/// takes longer, before `f` goes on. For writes whose effect must be known, such as a part of an
/// upload that an abort removes afterwards, since a store may keep a part that arrives after the abort.
pub(crate) fn answered_within<R>(grace: Duration, f: impl FnOnce() -> R) -> R {
    struct Restore(Option<CancelGrace>);
    impl Drop for Restore {
        fn drop(&mut self) {
            CANCEL_GRACE.set(self.0);
        }
    }
    let _restore = Restore(CANCEL_GRACE.replace(Some((grace, None))));
    f()
}

/// Whether the enclosing parallel work of the calling thread has been cancelled.
pub(crate) fn cancelled() -> bool {
    CANCEL_READS.with_borrow(|flags| flags.iter().any(|flag| flag.load(Ordering::SeqCst)))
}

/// Sleeps for `delay`, or until the enclosing parallel work of the calling thread is cancelled.
pub(crate) fn sleep_unless_cancelled(delay: Duration) {
    let until = Instant::now() + delay;
    while let Some(left) = until.checked_duration_since(Instant::now()).filter(|left| !left.is_zero()) {
        if cancelled() {
            return;
        }
        std::thread::sleep(left.min(Duration::from_millis(20)));
    }
}

/// Whether a cancelled response is still awaited: within the grace of [`answered_within`], counted
/// from the first wait that saw the cancellation.
fn within_cancel_grace() -> bool {
    CANCEL_GRACE.with(|grace| {
        let Some((length, seen)) = grace.get() else { return false };
        let seen = seen.unwrap_or_else(Instant::now);
        grace.set(Some((length, Some(seen))));
        seen.elapsed() < length
    })
}

pub(crate) struct ReadCancellationScope {
    previous: Option<ReadCancelFlags>,
    stop: Arc<AtomicBool>,
}

impl Drop for ReadCancellationScope {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.stop.store(true, Ordering::SeqCst);
        }
        if let Some(previous) = self.previous.take() {
            CANCEL_READS.set(previous);
        }
    }
}

/// How soon a wait for a response notices that its request was cancelled.
const CANCEL_POLL: Duration = Duration::from_millis(50);

impl Http10Close {
    /// Waits for input as [`Transport::await_input`] does, in slices of [`CANCEL_POLL`], and
    /// fails once `cancel` is set, or within [`answered_within`] once its grace has passed since: a
    /// stalled response does not hold a cancelled request. The connection is then not reused.
    fn await_input_unless(&mut self, cancel: &[Arc<AtomicBool>], timeout: NextTimeout) -> std::result::Result<bool, ureq::Error> {
        let started = Instant::now();
        // the whole wait's budget, the per-read timeout included, which each slice would restart
        let whole = timeout.for_read();
        loop {
            if cancel.iter().any(|flag| flag.load(Ordering::SeqCst)) && !within_cancel_grace() {
                self.closing = true;
                return Err(ureq::Error::Io(io::Error::other("request cancelled")));
            }
            let left = whole.after.saturating_sub(started.elapsed());
            let slice = left.min(CANCEL_POLL);
            let sliced = NextTimeout { after: slice.into(), per_read: None, ..whole };
            match self.inner.await_input(sliced) {
                Err(ureq::Error::Timeout(_)) if slice < left => continue,
                result => return result,
            }
        }
    }
}

/// Whether the connection closes after the response whose head starts `input`: an HTTP/1.0
/// response without a `Connection` header naming `keep-alive`. Informational heads are skipped;
/// `None` until the final head is whole.
fn closes_after(mut input: &[u8]) -> Option<bool> {
    loop {
        let crlf = input.windows(4).position(|w| w == b"\r\n\r\n").map(|at| (at, 4));
        let lf = input.windows(2).position(|w| w == b"\n\n").map(|at| (at, 2));
        let (end, delimiter) = crlf.into_iter().chain(lf).min_by_key(|(at, _)| *at)?;
        let head = String::from_utf8_lossy(&input[..end]);
        let mut lines = head.lines();
        let mut status = lines.next()?.split_ascii_whitespace();
        let version = status.next()?;
        let code: u16 = status.next()?.parse().ok()?;
        // ureq consumes informational heads before the final one. Inspect every head already
        // buffered here too: no further await_input is needed when the final head arrived with it.
        if (100..200).contains(&code) && code != 101 {
            input = &input[end + delimiter..];
            continue;
        }
        if version != "HTTP/1.0" {
            return Some(false);
        }
        let keep_alive = lines.filter_map(|line| line.split_once(':')).any(|(name, value)| {
            name.trim().eq_ignore_ascii_case("connection") && value.split(',').any(|o| o.trim().eq_ignore_ascii_case("keep-alive"))
        });
        return Some(!keep_alive);
    }
}

/// The part of an object to fetch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ByteRange {
    /// The whole object.
    Whole,
    /// `length` bytes from `offset`.
    At(u64, u64),
    /// The last `n` bytes.
    Suffix(u64),
}

/// Fetches many small objects (such as the chunks of a Zarr store) through one pool of
/// connections, from any number of threads. An S3 bucket's region, once learned, is reused.
pub(crate) struct ObjectFetcher {
    agent: ureq::Agent,
    /// The process `agent` was made in (see [`agent_in`]).
    pid: u32,
    options: HttpOptions,
    region: Mutex<Option<String>>,
    /// Whether [`S3_REGIONS`] was looked up for a region an earlier open learned (once a fetcher).
    learned_looked_up: AtomicBool,
    /// S3 credentials and region from the environment, read once rather than for every object.
    auth: (Option<Credentials>, Option<String>),
    /// The creating thread's options (see [`crate::config`]): objects are fetched from any thread.
    config: crate::config::ThreadOptions,
    /// Whether a response it fetched came from another origin than the URL asked (a redirect).
    crossed_origin: AtomicBool,
    /// The process-wide cache's key of the file whose requests must carry the same settings
    /// ([`ObjectFetcher::expect_key`]), and whether a fetch's did not.
    expected_key: std::sync::OnceLock<String>,
    /// The actual key stored in the process-wide cache (differs from `expected_key` for
    /// `/vsisubfile/` slices), evicted alongside `expected_key` on change.
    evict_key: std::sync::OnceLock<String>,
    other_key: AtomicBool,
    /// The validator of the file's open ([`ObjectFetcher::expect_validator`]), and whether a
    /// response showed another.
    expected_validator: std::sync::OnceLock<String>,
    changed: AtomicBool,
    /// Whether a 403 is an error ([`ObjectFetcher::of_written_objects`]) rather than a missing object.
    denied_is_error: bool,
}

impl ObjectFetcher {
    /// A fetcher with the options and S3 credentials from the environment.
    pub(crate) fn new() -> Self {
        let options = HttpOptions::from_env();
        let auth = (Credentials::from_env(), s3::region_from_env());
        Self {
            agent: agent(&options),
            pid: std::process::id(),
            options,
            region: Mutex::new(None),
            learned_looked_up: AtomicBool::new(false),
            crossed_origin: AtomicBool::new(false),
            expected_key: std::sync::OnceLock::new(),
            evict_key: std::sync::OnceLock::new(),
            other_key: AtomicBool::new(false),
            expected_validator: std::sync::OnceLock::new(),
            changed: AtomicBool::new(false),
            denied_is_error: false,
            auth,
            config: crate::config::ThreadOptions::capture(),
        }
    }

    /// Whether a response came from another origin than the URL asked (a redirect).
    #[cfg(feature = "zarr")]
    pub(crate) fn crossed_origin(&self) -> bool {
        self.crossed_origin.load(Ordering::Relaxed)
    }

    /// The fetcher of objects known to exist, that this process wrote or a manifest lists: a 403 is then an
    /// error (an Azure token may allow writing and listing but not reading), where a public store answers it
    /// for a missing object.
    pub(crate) fn of_written_objects() -> Self {
        Self { denied_is_error: true, ..Self::new() }
    }

    /// Whether every response this fetcher fetched came from the URL's origin, and with the
    /// credentials, headers and TLS settings of the key given to [`ObjectFetcher::expect_key`]
    /// (path-specific options are read anew for each fetch, and may have changed): what it
    /// fetched may then be shared with the other readers of that key.
    #[cfg(feature = "grib")]
    pub(crate) fn fetched_as_expected(&self) -> bool {
        !self.crossed_origin.load(Ordering::Relaxed) && !self.other_key.load(Ordering::Relaxed) && !self.changed()
    }

    /// Sets the validator of the file as its open saw it ([`RangeReader::validator`]); one set
    /// already is kept. Each range request to the file's origin then carries it in `If-Range` when
    /// it is a strong `ETag`, and a response from that origin showing another validator of the
    /// same kind (a whole file in answer to `If-Range`, or a range with another `ETag` or
    /// `Last-Modified` date) fails with [`file_changed`], rather than return bytes of another
    /// version of the file than the one its open read. The process-wide cache's entry of the key
    /// given to [`ObjectFetcher::expect_key`] is dropped then, so that the next open reads the new
    /// version. Responses a redirect brought from another origin are not compared: their
    /// validators are that origin's.
    #[cfg(feature = "grib")]
    pub(crate) fn expect_validator(&self, validator: String) {
        let _ = self.expected_validator.set(validator);
    }

    /// Whether a response showed that the file changed since its open
    /// ([`ObjectFetcher::expect_validator`]).
    #[cfg(feature = "grib")]
    pub(crate) fn changed(&self) -> bool {
        self.changed.load(Ordering::Relaxed)
    }

    /// Records that the file changed since its open ([`ObjectFetcher::changed`]), and drops its
    /// entry in the process-wide cache. Returns the error a read of the change fails with.
    pub(crate) fn record_change<S: AsRef<str>>(&self, remote: &Remote, url: &str, response_urls: &[S]) -> Error {
        self.changed.store(true, Ordering::Relaxed);
        let mut cache = file_cache();
        let keys: Vec<String> = [self.expected_key.get(), self.evict_key.get()].into_iter().flatten().cloned().collect();
        for key in &keys {
            cache.forget(key);
        }
        // The reads in flight of this file under any key (another query string, credentials or S3
        // region), at the URL it was requested from, and at every response URL where a change was
        // observed or that answered after redirects.
        let (object, fetched_from) = (written_matcher(remote), written_matcher(&Remote::Url(url.to_string())));
        let mut answered_from = Vec::new();
        for response_url in response_urls {
            let response_url = response_url.as_ref();
            if response_url != url && !response_url.is_empty() {
                answered_from.push(written_matcher(&Remote::Url(response_url.to_string())));
            }
        }
        let hashes: Vec<u64> = keys.iter().map(|key| key_hash(key)).collect();
        cache.record_forgotten(Box::new(move |k| {
            hashes.contains(&key_hash(k)) || object(k) || fetched_from(k) || answered_from.iter().any(|m| m(k))
        }));
        drop(cache);
        file_changed(url)
    }

    /// Sets the process-wide cache's key that each fetch's settings are compared with (see
    /// [`ObjectFetcher::fetched_as_expected`]); a key set already is kept.
    #[cfg(feature = "grib")]
    pub(crate) fn expect_key(&self, key: String) {
        let _ = self.expected_key.set(key);
    }

    /// Sets the exact process-wide cache key to evict on [`ObjectFetcher::record_change`] (for
    /// `/vsisubfile/` slices whose cache key includes the byte range suffix); a key set already is
    /// kept.
    #[cfg(feature = "grib")]
    pub(crate) fn expect_evict_key(&self, key: String) {
        let _ = self.evict_key.set(key);
    }

    /// Fetches an object, or part of it. `None` when the object does not exist (status 404, or
    /// 403 as S3 answers anonymous requests for missing keys; a signed request's 403 is an error).
    ///
    /// Readers that ask for the same range of an object at once, whatever their fetcher (the
    /// threads of a read, or readers of one file, reading windows that share a chunk), send one
    /// request between them, except under a STAC asset read policy, whose consent each read checks,
    /// and for a fetcher that expects a validator or a cache key, or reads objects it wrote.
    pub(crate) fn get(&self, remote: &Remote, range: ByteRange) -> Result<Option<Vec<u8>>> {
        // Not shared: under a STAC asset read policy (its consent is checked by each read), nor by a
        // fetcher that expects a validator or a cache key (a response of another version, or sent
        // under other settings, must fail its read or be known to it: its open decides), nor by a
        // fetcher of written objects (a 403 is an error for it alone).
        if crate::stac::AssetReadPolicy::current().is_some()
            || self.expected_validator.get().is_some()
            || self.expected_key.get().is_some()
            || self.denied_is_error
        {
            return self.get_as(remote, range, FetchKind::Object);
        }
        // One client names the request and sends it; build the cache key inside `self.scoped` so
        // per-dataset S3 endpoint options (AWS_S3_ENDPOINT) are reflected in the sharing key.
        let (client, id) = self.scoped(|| {
            let client = self.client(remote);
            let id = (client.cache_key(), format!("{range:?} {}", client.options.user_agent));
            (client, id)
        });
        share_object_read(id, self.options.timeout.unwrap_or(WAIT_IN_FLIGHT), || {
            self.scoped(|| self.get_with_client(client, remote, range, FetchKind::Object))
        })
    }

    /// [`ObjectFetcher::get`] of a small metadata document (a Zarr store's `zarr.json` or
    /// `.zmetadata`), whole, through the process-wide cache of remote files ([`FILE_CACHE`]): a
    /// document an earlier open of the store fetched, or found missing, is returned without a
    /// request, as GDAL 3.13.3's `/vsicurl/` returns the properties it kept of a file, until
    /// [`clear_cache`] or the cache's budget drops it. It is cached under the key of any other
    /// read of the URL ([`Client::cache_key`]: with the credentials, headers and TLS settings its
    /// request carries), and not at all under a STAC asset read policy, or when a response came
    /// from another origin than the URL's. A 403 counts as missing only for a request that sends
    /// no credentials, as an anonymous request to an object store is refused for a missing key.
    pub(crate) fn get_document(&self, remote: &Remote) -> Result<Option<Vec<u8>>> {
        self.get_as(remote, ByteRange::Whole, FetchKind::Document)
    }

    /// Forgets what [`ObjectFetcher::get_document`] kept of a document (one whose body turned out
    /// not to be what it is read as, a truncated JSON document or an error page sent with 200):
    /// the next read requests it again.
    pub(crate) fn forget_document(&self, remote: &Remote) {
        self.scoped(|| {
            let key = self.client(remote).cache_key();
            let mut cache = file_cache();
            cache.forget(&key);
            let (object, key) = (written_matcher(remote), key_hash(&key));
            cache.record_forgotten(Box::new(move |k| key_hash(k) == key || object(k)));
        });
    }

    /// Runs `read` with the creating thread's options (and the STAC consent of this thread).
    fn scoped<T>(&self, read: impl FnOnce() -> T) -> T {
        // A blocking leaf: resolve endpoint and header options from the fetcher's creator,
        // never from an unrelated task suspended on this pool worker.
        let mut options = self.config.clone();
        // Consent belongs to this read, while credentials and endpoints belong to the
        // fetcher's creator. A redirect can make a previously exempt asset credentialed.
        if crate::stac::AssetReadPolicy::current().is_some() {
            let key = "TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS";
            options.insert(key.into(), crate::config::get(key));
        }
        crate::config::with_thread_options(options, read)
    }

    fn get_as(&self, remote: &Remote, range: ByteRange, kind: FetchKind) -> Result<Option<Vec<u8>>> {
        self.scoped(|| self.get_with_options(remote, range, kind))
    }

    /// A part of an object, with a request of its own: an error when the object is no longer the one the
    /// header `unchanged` names.
    pub(crate) fn get_unchanged(
        &self,
        remote: &Remote,
        range: ByteRange,
        unchanged: Option<(&'static str, String)>,
    ) -> Result<Option<Vec<u8>>> {
        self.scoped(|| {
            let mut client = self.client(remote);
            client.unchanged = unchanged;
            self.get_with_client(client, remote, range, FetchKind::Object)
        })
    }

    /// The client of a request for `remote`, as the fetcher's settings make it.
    fn client(&self, remote: &Remote) -> Client {
        // A region already learned is the client's from the start (its URL is the regional one).
        let known = self.region.lock().ok().and_then(|r| r.clone());
        let auth = (self.auth.0.clone(), known.clone().or_else(|| self.auth.1.clone()));
        let agent = agent_in(self.pid, &self.agent, || own_agent(&self.options));
        let mut client = Client::with_auth(remote, self.options.clone(), agent, Some(auth), self.config.clone());
        client.missing_ok = true;
        if let (Remote::S3(_), Some(auth), Some(_)) = (remote, client.s3.as_mut(), &known) {
            auth.discovered = true;
        }
        // A region an earlier open learned for the bucket, where this client's redirects may go:
        // looked up by the fetcher's first client, and kept as the fetcher's own.
        if known.is_none()
            && matches!(remote, Remote::S3(_))
            && !self.learned_looked_up.swap(true, Ordering::Relaxed)
            && let Some(region) = client.use_learned_region()
            && let Ok(mut learned) = self.region.lock()
        {
            *learned = Some(region);
        }
        client
    }

    fn get_with_options(&self, remote: &Remote, range: ByteRange, kind: FetchKind) -> Result<Option<Vec<u8>>> {
        self.get_with_client(self.client(remote), remote, range, kind)
    }

    /// [`ObjectFetcher::get_with_options`] with the client that sends the request.
    fn get_with_client(&self, mut client: Client, remote: &Remote, range: ByteRange, kind: FetchKind) -> Result<Option<Vec<u8>>> {
        let header = match range {
            ByteRange::Whole => None,
            ByteRange::At(_, 0) | ByteRange::Suffix(0) => return Ok(Some(Vec::new())),
            ByteRange::At(offset, len) => {
                let last = offset.checked_add(len - 1).ok_or_else(|| Error::Http(format!("bytes {offset}+{len}: out of range")))?;
                Some(format!("bytes={offset}-{last}"))
            }
            ByteRange::Suffix(n) => Some(format!("bytes=-{n}")),
        };
        if self.expected_key.get().is_some_and(|key| *key != client.cache_key()) {
            self.other_key.store(true, Ordering::Relaxed);
        }
        client.expected_validator = self.expected_validator.get().cloned();
        // A cache of size 0 keeps no document, found or missing. Capture the invalidation epoch
        // under the cache lock before fetching so an overlapping write, delete or `clear_cache`
        // cannot be undone when this response lands.
        let shared = if kind == FetchKind::Document && self.options.cache_size > 0 && crate::stac::AssetReadPolicy::current().is_none() {
            let key = client.cache_key();
            let cache = file_cache();
            if let Some(hit) = cache.document(&key, &client.url) {
                return Ok(hit.map(|bytes| bytes.to_vec()));
            }
            Some((key, cache.document_epoch, cache.writes))
        } else {
            None
        };
        let known_region = client.s3.as_ref().is_some_and(|auth| auth.discovered);
        let fetched = client.fetch_range(header);
        if client.crossed_origin.load(Ordering::Relaxed) {
            self.crossed_origin.store(true, Ordering::Relaxed);
        }
        if client.changed {
            return Err(self.record_change(remote, &client.url, &[client.response_url.as_str()]));
        }
        let fetched = fetched?;
        if let Some((key, epoch, writes)) = &shared
            && !client.crossed_origin.load(Ordering::Relaxed)
        {
            // Decided before the lock is taken, from the settings the key was made of.
            let anonymous = client.headers.is_empty() && !client.s3.as_ref().is_some_and(|auth| auth.creds.is_some());
            // Copy eligible responses outside the global cache lock, and skip oversized bodies
            // before allocating a cache copy that `FileCache::store` would immediately discard.
            let whole: Option<Arc<[u8]>> =
                (fetched.status == 200 && fetched.data.len() as u64 <= self.options.cache_size).then(|| fetched.data.as_slice().into());
            let mut cache = file_cache();
            if cache.document_epoch == *epoch && !cache.read_written_since(*writes, key, &client.visited) {
                match fetched.status {
                    200 => {
                        if let Some(data) = whole {
                            let source = (key.as_str(), client.response_url.as_str(), false, fetched.validator.as_deref());
                            cache.store(source, fetched.data.len() as u64, Slot::Whole, data, self.options.cache_size);
                        }
                    }
                    404 => cache.store_missing(key),
                    403 if anonymous => cache.store_missing(key),
                    _ => {}
                }
            }
        }
        // A region this request learned (not one the client started with).
        if !known_region
            && let Some(S3Auth { region: Some(r), discovered: true, .. }) = &client.s3
            && let Ok(mut known) = self.region.lock()
        {
            *known = Some(r.clone());
        }
        match (fetched.status, range) {
            (403, _) if self.denied_is_error => Err(status_error(&client.url, 403, " (the credentials must allow reading too)")),
            (403 | 404, _) => Ok(None),
            (200 | 206, ByteRange::Whole) => Ok(Some(fetched.data)),
            // A server that ignores ranges sends the whole object: cut the part asked.
            (200, ByteRange::At(offset, len)) => {
                let past = || Error::Http(format!("{}: bytes {offset}+{len} past the end", redact(&client.url)));
                let start = usize::try_from(offset).map_err(|_| past())?;
                let end = offset.checked_add(len).and_then(|e| usize::try_from(e).ok()).ok_or_else(past)?;
                Ok(Some(fetched.data.get(start..end).ok_or_else(past)?.to_vec()))
            }
            (200, ByteRange::Suffix(n)) => {
                let d = fetched.data;
                Ok(Some(d[d.len().saturating_sub(n as usize)..].to_vec()))
            }
            (206, _) => Ok(Some(fetched.data)),
            (status, _) => Err(Error::Http(format!("{}: unexpected status {status}", redact(&client.url)))),
        }
    }
}

/// Whether [`ObjectFetcher::get_as`] reads raw object data or a cacheable metadata document.
#[derive(Clone, Copy, PartialEq, Eq)]
enum FetchKind {
    Object,
    Document,
}

/// Whether retry warnings are recorded (see [`record_retry_warnings`]).
static RETRY_WARNINGS_ON: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// The retry warnings recorded and not taken yet, at most [`RETRY_WARNINGS_MAX`].
static RETRY_WARNINGS: Mutex<Vec<String>> = Mutex::new(Vec::new());
const RETRY_WARNINGS_MAX: usize = 1000;

/// [`RETRY_WARNINGS`], also after a panic elsewhere poisoned its lock; held across a fork as the
/// other locks of this module are (see [`hold_for_fork`]).
fn retry_warnings() -> std::sync::MutexGuard<'static, Vec<String>> {
    crate::par::fork_safe();
    RETRY_WARNINGS.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Starts (`true`) or stops recording a warning for each request retried, worded as GDAL's
/// (`HTTP error code: 0 - URL. Retrying again in 0.5 secs`, code 0 for a connection error), for a
/// binding to pass on as GDAL's are passed on (rasterio logs them). Stopping drops those not taken.
pub fn record_retry_warnings(on: bool) {
    RETRY_WARNINGS_ON.store(on, Ordering::Relaxed);
    if !on {
        retry_warnings().clear();
    }
}

/// The retry warnings recorded since the last call, oldest first; none unless recording.
pub fn take_retry_warnings() -> Vec<String> {
    if !RETRY_WARNINGS_ON.load(Ordering::Relaxed) {
        return Vec::new();
    }
    std::mem::take(&mut *retry_warnings())
}

/// Records GDAL's warning for a retry of `url` (redacted) after `code`, an HTTP status or 0 for a
/// connection error (`CPLError(CE_Warning, CPLE_AppDefined, "HTTP error code: %d - %s. Retrying
/// again in %.1f secs")`), with the delay slept before it: `delay` doubled `attempt` times.
fn retry_warning(code: u16, url: &str, delay: Duration, attempt: u32) {
    if !RETRY_WARNINGS_ON.load(Ordering::Relaxed) {
        return;
    }
    let secs = delay.saturating_mul(1 << attempt.min(16)).as_secs_f64();
    let message = format!("HTTP error code: {code} - {}. Retrying again in {secs:.1} secs", redact(url));
    let mut warnings = retry_warnings();
    if warnings.len() < RETRY_WARNINGS_MAX {
        warnings.push(message);
    }
}

/// The error of a request answered with an unaccepted `status`: `<url>: status <n><hint>`.
fn status_error(url: &str, status: u16, hint: &str) -> Error {
    Error::Http(format!("{}: status {status}{hint}", redact(url)))
}

/// The HTTP status a request's error reports (see [`status_error`]); `None` for any other error.
pub(crate) fn error_status(error: &Error) -> Option<u16> {
    let Error::Http(message) = error else { return None };
    let (_, status) = message.rsplit_once(": status ")?;
    status.split(|c: char| !c.is_ascii_digit()).next()?.parse().ok()
}

/// Whether a request error is worth retrying.
fn transient(e: &ureq::Error) -> bool {
    !is_tls_error(e)
        && !is_cancelled_error(e)
        && matches!(e, ureq::Error::Io(_) | ureq::Error::Timeout(_) | ureq::Error::ConnectionFailed | ureq::Error::Protocol(_))
}

/// Whether a ureq error represents a request cancelled by enclosing work.
fn is_cancelled_error(e: &ureq::Error) -> bool {
    matches!(e, ureq::Error::Io(io) if io.kind() == io::ErrorKind::Other && io.to_string() == "request cancelled")
}

/// Whether a ureq error is a TLS failure: `ureq::Error::Tls` itself, or an I/O error whose source
/// chain holds a `rustls::Error`. ureq 3.5.2 wraps handshake and TLS alert failures that way
/// (observed: a refused self-signed certificate arrives as `Error::Io` carrying
/// `rustls::Error::InvalidCertificate`).
fn is_tls_error(e: &ureq::Error) -> bool {
    match e {
        ureq::Error::Tls(_) | ureq::Error::Rustls(_) => true,
        ureq::Error::Io(io) => is_tls_io(io),
        _ => false,
    }
}

/// Finds rustls failures in both I/O payloads and ordinary error source chains.
fn is_tls_io(io: &io::Error) -> bool {
    error_in::<rustls::Error>(io).is_some()
}

/// The `T` in an I/O payload or an ordinary error source chain, if any.
fn error_in<'a, T: std::error::Error + 'static>(io: &'a (dyn std::error::Error + 'static)) -> Option<&'a T> {
    let mut source: Option<&dyn std::error::Error> = Some(io);
    while let Some(error) = source {
        if let Some(found) = error.downcast_ref::<T>() {
            return Some(found);
        }
        source = error
            .downcast_ref::<io::Error>()
            .and_then(io::Error::get_ref)
            .map(|inner| inner as &dyn std::error::Error)
            .or_else(|| error.source());
    }
    None
}

/// The `T` of a ureq error's I/O error or rustls error, if any (see [`is_tls_error`]).
fn ureq_error_source<T: std::error::Error + 'static>(e: &ureq::Error) -> Option<&T> {
    match e {
        ureq::Error::Rustls(error) => error_in(error),
        ureq::Error::Io(io) => error_in(io),
        _ => None,
    }
}

/// `message`, followed by why the handshake with a legacy server failed and what to do (see
/// [`tls::legacy_hint`] and [`tls::HandshakeInterrupted`]) when `error` is such a failure.
fn with_legacy_hint(message: String, error: &(dyn std::error::Error + 'static)) -> String {
    let hint = match error_in::<rustls::Error>(error) {
        Some(rustls) => tls::legacy_hint(rustls),
        None => error_in::<tls::HandshakeInterrupted>(error).map(|_| tls::interrupted_hint()),
    };
    match hint {
        Some(hint) => format!("{message} ({hint})"),
        None => message,
    }
}

/// Preserves TLS failures during streamed response-body reads, with a redacted locator.
fn http_io_error(url: &str, error: io::Error) -> Error {
    let message = format!("{}: {error}", redact(url));
    if is_tls_io(&error) { Error::Tls(with_legacy_hint(message, &error)) } else { Error::Http(message) }
}

/// A ureq request error as a terrio error: a TLS failure keeps its own [`Error::Tls`] variant, so
/// callers can tell a certificate or handshake failure from another HTTP failure. A handshake that
/// failed as those of legacy servers do (TLS 1.0 or 1.1, CBC cipher suites, SHA-1 signatures, small
/// RSA keys) says so, and what to do. A connection the server closed during the handshake is a
/// TLS failure too, after its retries.
pub(crate) fn http_error(url: &str, e: ureq::Error) -> Error {
    let message = format!("{}: {e}", redact(url));
    let interrupted = ureq_error_source::<tls::HandshakeInterrupted>(&e).is_some();
    if (is_tls_error(&e) || interrupted) && valid_tls_hostname(url) {
        let hint = match &e {
            ureq::Error::Rustls(error) => with_legacy_hint(message, error),
            ureq::Error::Io(io) => with_legacy_hint(message, io),
            _ => message,
        };
        Error::Tls(hint)
    } else {
        Error::Http(message)
    }
}

/// Checks URL host syntax, independently of certificate name verification.
fn valid_tls_hostname(url: &str) -> bool {
    url.parse::<ureq::http::Uri>().is_ok_and(|uri| {
        let Some(host) = uri.host() else { return false };
        let host = host.strip_prefix('[').and_then(|value| value.strip_suffix(']')).unwrap_or(host);
        rustls::pki_types::ServerName::try_from(host.to_owned()).is_ok()
    })
}

/// The absolute URL a `Location` header points to.
fn resolve_redirect(from: &str, location: &str) -> String {
    let has_scheme = location.split_once("://").is_some_and(|(s, _)| {
        let mut bytes = s.bytes();
        bytes.next().is_some_and(|b| b.is_ascii_alphabetic()) && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
    });
    if has_scheme {
        return location.to_string();
    }
    let (scheme, rest) = from.split_once("://").unwrap_or(("https", from));
    if location.starts_with("//") {
        return format!("{scheme}:{location}");
    }
    let host = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    if location.starts_with('/') {
        format!("{scheme}://{host}{location}")
    } else if location.starts_with('?') {
        let path = from.split(['?', '#']).next().unwrap_or(from);
        format!("{path}{location}")
    } else {
        let base = from.split(['?', '#']).next().unwrap_or(from);
        if base.split_once("://").is_some_and(|(_, r)| !r.contains('/')) {
            format!("{base}/{location}")
        } else {
            format!("{}/{location}", base.rsplit_once('/').map_or(base, |(b, _)| b))
        }
    }
}

/// A URL for messages: without its query when the query holds a signature (such as an Azure SAS
/// token or a presigned URL's), and without what follows a `?` or `#` held percent-encoded in its
/// path (`%3F`, `%23`), as the request for an object key holding one sends it: the key is shown
/// up to there, as its name is (`s3://bucket/key?<redacted>`).
fn redact(url: &str) -> std::borrow::Cow<'_, str> {
    let url = crate::vsi::listing::redact_url(url);
    let encoded =
        url.as_bytes().windows(3).position(|w| w[0] == b'%' && (w[1..].eq_ignore_ascii_case(b"3F") || w[1..].eq_ignore_ascii_case(b"23")));
    match encoded {
        Some(at) => format!("{}<redacted>", &url[..at + 3]).into(),
        None => url,
    }
}

/// The bytes of a reply that [`excerpt`] draws from, beyond twice the longest echo it looks for, as
/// long as XML references can make that echo ([`crate::vsi::listing::MAX_XML_REFERENCE`] bytes for
/// each of its own).
const MAX_QUOTE_SCAN: usize = 64 << 10;
/// The most bytes of a reply that [`excerpt`] reads, whatever the length of the names: its memory
/// is a small multiple of this.
const MAX_QUOTE_READ: usize = 1 << 20;
/// The most work [`excerpt`] does on a reply: what it looks for, times the bytes it looks in.
const MAX_QUOTE_WORK: usize = 1 << 27;

/// A service's reply quoted in an error: its first 300 bytes, with the request's own `names` shown
/// as [`echoes_redacted`] shows them, however long the reply and its echoes (see [`excerpt`]).
fn quoted_reply(body: &[u8], names: &[&str]) -> String {
    excerpt(body, names, 300).trim().to_string()
}

/// The first 4096 bytes of `text`, a service's reply, without what follows the `?` or `#` of the
/// request's own `names` (an object key, which may hold one, or a URL, whose query may hold a
/// signature) wherever the reply repeats them: each echo, raw, XML-escaped (with entities or
/// character references, `&quot;`, `&#34;`, `&#x22;`), percent-decoded or percent-encoded, is shown
/// up to its `?` or `#` (`<Key>dem.tif?<redacted></Key>`), as terrio names such an object. A
/// parameter value long enough to be a credential (8 bytes or more) is redacted wherever else the
/// reply repeats it, however it escapes the parameters around it. Echoes are found in `text` both
/// as written and as XML reads it ([`xml_view`]), and those that overlap are redacted as one,
/// whatever the order of `names`.
fn echoes_redacted(text: &str, names: &[&str]) -> String {
    excerpt(text.as_bytes(), names, 4096)
}

/// The first `limit` bytes of `body`, redacted as [`echoes_redacted`] says. Echoes are redacted
/// before the excerpt is cut, over as much of the reply as the excerpt draws from and the longest
/// echo spans, so that an echo across the excerpt's end is not left in part. A service chooses its
/// reply, and names too (a redirect's query), so the work is bounded: no more than
/// [`MAX_QUOTE_SCAN`] bytes and two echoes, as long as XML references can make them, are read of the
/// reply, the excerpt ending early where they do not settle it, and a reply that would take more
/// than [`MAX_QUOTE_READ`] bytes or [`MAX_QUOTE_WORK`] is not quoted.
fn excerpt(body: &[u8], names: &[&str], limit: usize) -> String {
    let needles = echo_needles(names);
    let longest = needles.iter().map(|(_, needle)| needle.len()).max().unwrap_or(0);
    // An echo written with XML references spans up to MAX_XML_REFERENCE bytes for each of its
    // needle's.
    let longest_escaped = longest.saturating_mul(crate::vsi::listing::MAX_XML_REFERENCE);
    let read = &body[..body.len().min(longest_escaped.saturating_mul(2).saturating_add(MAX_QUOTE_SCAN))];
    if read.len() > MAX_QUOTE_READ || needles.len().saturating_mul(read.len()) > MAX_QUOTE_WORK {
        return "<redacted>".into();
    }
    let text = String::from_utf8_lossy(read);
    let boundary = |at: usize| (0..=at.min(text.len())).rev().find(|&i| text.is_char_boundary(i)).unwrap_or(0);
    let mut window = 4096;
    loop {
        let end = boundary(window);
        let mut spans = echo_spans(&text[..end], &needles);
        let (excerpt, consumed) = redacted(&text[..end], &spans, limit);
        let echo = if text[..end].contains('&') { longest_escaped } else { longest };
        // Each echo that starts in what the excerpt was read from ends within the window.
        if (end == text.len() && read.len() == body.len()) || consumed.saturating_add(echo) <= end {
            return excerpt;
        }
        if end == text.len() {
            // An echo that starts after `settled` may run past what was read: only the text before
            // it, and the echoes that start there, are shown.
            let settled = boundary(end.saturating_sub(echo));
            spans.retain(|&(start, _)| start < settled);
            let stop = spans.last().map_or(settled, |&(_, last)| last.max(settled));
            return redacted(&text[..stop], &spans, limit).0;
        }
        window *= 2;
    }
}

/// What [`echoes_redacted`] looks for, in ASCII lowercase, each with the length of the separator
/// shown before its `<redacted>`.
fn echo_needles(names: &[&str]) -> Vec<(usize, String)> {
    const MIN_VALUE_NEEDLE: usize = 8;
    // Push both the lowercased spelling (matching a raw reply or one that XML-escaped a name
    // already holding a reference) and its XML-decoded view (matching a reply where references in
    // the name are decoded). Standalone value needles (`separator == 0`) must stay at least 8
    // bytes after percent- or XML-decoding so short decoded forms cannot alter unrelated text.
    fn push_needle(needles: &mut Vec<(usize, String)>, separator: usize, form: String) {
        let decoded = form.contains('&').then(|| xml_view(&form)).filter(|(_, referenced)| *referenced).map(|(view, _)| view);
        let raw = form.to_ascii_lowercase();
        if separator > 0 || raw.len() >= MIN_VALUE_NEEDLE {
            needles.push((separator, raw));
        }
        if let Some(decoded) = decoded
            && (separator > 0 || decoded.len() >= MIN_VALUE_NEEDLE)
        {
            needles.push((separator, decoded));
        }
    }
    fn push_value(needles: &mut Vec<(usize, String)>, value: &str) {
        if value.len() < MIN_VALUE_NEEDLE {
            return;
        }
        for form in [
            value.to_string(),
            crate::vsi::listing::percent_decoded(value),
            crate::vsi::listing::uri_encode(value, false),
            crate::vsi::listing::uri_encode(value, true),
        ] {
            push_needle(needles, 0, form);
        }
    }

    fn push_separators(needles: &mut Vec<(usize, String)>, name: &str) {
        for pos in private_separators(name).into_iter().flatten() {
            let (separator, private) = (&name[pos..=pos], &name[pos + 1..]);
            if private.is_empty() {
                continue;
            }
            let encoded = if separator == "?" { "%3F" } else { "%23" };
            let decoded = crate::vsi::listing::percent_decoded(private);
            let sent = crate::vsi::listing::uri_encode(private, false);
            let sent_slashes = crate::vsi::listing::uri_encode(private, true);
            for (separator, form) in [(separator, private), (separator, &decoded), (encoded, &sent), (encoded, &sent_slashes)] {
                push_needle(needles, separator.len(), format!("{separator}{form}"));
            }
            for value in private.split(['&', ';']).map(|p| p.split_once('=').map_or(p, |(_, v)| v)) {
                push_value(needles, value);
            }
            if private.contains('&') {
                let (private_view, referenced) = xml_view(private);
                if referenced {
                    for value in private_view.split(['&', ';']).map(|p| p.split_once('=').map_or(p, |(_, v)| v)) {
                        push_value(needles, value);
                    }
                    for value in split_params_preserving_refs(private).into_iter().map(|p| p.split_once('=').map_or(p, |(_, v)| v)) {
                        push_value(needles, value);
                    }
                }
            }
        }
    }

    let mut needles = Vec::new();
    for name in names {
        push_separators(&mut needles, name);
        // A URL (such as a redirect destination) may carry `?` or `#` percent-encoded in its path
        // before any literal query or fragment, which [`redact`] redacts too.
        let prefix = match private_separators(name) {
            [Some(first), None]
                if name.as_bytes()[first] == b'#'
                    && first > 0
                    && name.as_bytes()[first - 1] == b'&'
                    && reply_xml_reference(&name[first - 1..]).is_some() =>
            {
                name
            }
            [_, Some(second)] => &name[..second],
            [Some(first), None] => &name[..first],
            [None, _] => name,
        };
        let encoded_sep = prefix
            .as_bytes()
            .windows(3)
            .position(|w| w[0] == b'%' && (w[1..].eq_ignore_ascii_case(b"3F") || w[1..].eq_ignore_ascii_case(b"23")));
        if let Some(at) = encoded_sep {
            if at + 3 < prefix.len() {
                push_needle(&mut needles, 3, prefix[at..].to_string());
            }
            let decoded = crate::vsi::listing::percent_decoded(prefix);
            push_separators(&mut needles, &decoded);
        }
    }
    needles.sort_unstable();
    needles.dedup();
    needles
}

/// The byte offset of the first `?` or `#` in `name` (keeping the raw `#` redaction consistent
/// with [`crate::vsi::listing::redact_url`]) and, when that first `#` belongs to a numeric
/// character reference (such as `report&#39;s.tif?note=FAKE`), the first `?` or `#` after any
/// such references so replies that decode the reference or escape the query still redact what
/// follows `?`. Scanning past reference-internal `#` positions yields at most two offsets per
/// name.
fn private_separators(name: &str) -> [Option<usize>; 2] {
    let Some(first) = name.find(['?', '#']) else { return [None, None] };
    let mut at = first;
    while name.as_bytes()[at] == b'#'
        && at > 0
        && name.as_bytes()[at - 1] == b'&'
        && let Some((_, length)) = reply_xml_reference(&name[at - 1..])
    {
        let next = at - 1 + length;
        let Some(after) = name[next..].find(['?', '#']).map(|i| next + i) else {
            return [Some(first), None];
        };
        at = after;
    }
    [Some(first), (at != first).then_some(at)]
}

/// Splits `s` on `&` and `;` outside recognized XML/HTML references (`&#38;`, `&#45;`, `&quot;`),
/// so a reference inside a parameter value does not fragment it.
fn split_params_preserving_refs(s: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let bytes = s.as_bytes();
    let (mut start, mut i) = (0, 0);
    while i < bytes.len() {
        match bytes[i] {
            b'&' => {
                if let Some((_, length)) = reply_xml_reference(&s[i..]) {
                    i += length;
                } else {
                    parts.push(&s[start..i]);
                    i += 1;
                    start = i;
                }
            }
            b';' => {
                parts.push(&s[start..i]);
                i += 1;
                start = i;
            }
            _ => i += 1,
        }
    }
    parts.push(&s[start..]);
    parts
}

/// Where `text` holds the `needles`, ASCII case aside, either as written or as XML reads it
/// ([`xml_view`]): each occurrence from the end of its separator to its own end, in order, those
/// that overlap or touch merged.
fn echo_spans(text: &str, needles: &[(usize, String)]) -> Vec<(usize, usize)> {
    let lower = text.to_ascii_lowercase();
    let mut spans = find_spans(&lower, needles);
    if text.contains('&') {
        let (view, referenced) = xml_view(text);
        if referenced {
            let mut view_spans = find_spans(&view, needles);
            view_to_text(text, view_spans.iter_mut().flat_map(|(start, end)| [start, end]));
            spans.extend(view_spans);
        }
    }
    merge_spans(spans)
}

/// All occurrences of `needles` in `haystack`, each from the end of its separator to its own end,
/// in order, those that overlap or touch merged. Each needle takes time linear in the haystack's
/// length (Knuth, Morris and Pratt's search), and all of them one `usize` per haystack byte, also
/// when a needle occurs at every byte, over itself.
fn find_spans(haystack: &str, needles: &[(usize, String)]) -> Vec<(usize, usize)> {
    let haystack = haystack.as_bytes();
    // The end of the longest span that starts at each byte, 0 where none does.
    let mut ends = vec![0; haystack.len()];
    // The length of the longest proper prefix of the needle that ends each of its prefixes.
    let mut borders: Vec<usize> = Vec::new();
    for (separator, needle) in needles {
        let needle = needle.as_bytes();
        if needle.len() > haystack.len() || needle.len() <= *separator {
            continue;
        }
        borders.clear();
        borders.push(0);
        let mut matched = 0;
        for &byte in &needle[1..] {
            while matched > 0 && needle[matched] != byte {
                matched = borders[matched - 1];
            }
            matched += usize::from(needle[matched] == byte);
            borders.push(matched);
        }
        matched = 0;
        for (at, &byte) in haystack.iter().enumerate() {
            while matched > 0 && needle[matched] != byte {
                matched = borders[matched - 1];
            }
            matched += usize::from(needle[matched] == byte);
            if matched == needle.len() {
                let start = at + 1 - needle.len() + separator;
                ends[start] = ends[start].max(at + 1);
                matched = borders[matched - 1];
            }
        }
    }
    let mut spans: Vec<(usize, usize)> = Vec::new();
    for (start, end) in ends.into_iter().enumerate().filter(|&(_, end)| end > 0) {
        match spans.last_mut() {
            Some(last) if start <= last.1 => last.1 = last.1.max(end),
            _ => spans.push((start, end)),
        }
    }
    spans
}

/// `spans` sorted and with overlapping or touching spans merged.
fn merge_spans(mut spans: Vec<(usize, usize)>) -> Vec<(usize, usize)> {
    spans.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(spans.len());
    for (start, end) in spans {
        match merged.last_mut() {
            Some(last) if start <= last.1 => last.1 = last.1.max(end),
            _ => merged.push((start, end)),
        }
    }
    merged
}

/// The character that the XML or HTML entity or numeric reference starting `text` stands for, and
/// its length in bytes. Recognizes ASCII case variants of the predefined named entities (`&QUOT;`,
/// `&AMP;`) in addition to [`crate::vsi::listing::xml_reference`], so HTML error pages are matched
/// without relaxing `vsi::listing`'s case-sensitive XML decoding.
fn reply_xml_reference(text: &str) -> Option<(char, usize)> {
    if let Some(decoded) = crate::vsi::listing::xml_reference(text) {
        return Some(decoded);
    }
    let rest = text.strip_prefix('&')?;
    let end = rest.bytes().take(5).position(|b| b == b';')?;
    let name = &rest[..end];
    let c = if name.eq_ignore_ascii_case("lt") {
        '<'
    } else if name.eq_ignore_ascii_case("gt") {
        '>'
    } else if name.eq_ignore_ascii_case("quot") {
        '"'
    } else if name.eq_ignore_ascii_case("apos") {
        '\''
    } else if name.eq_ignore_ascii_case("amp") {
        '&'
    } else {
        return None;
    };
    Some((c, end + 2))
}

/// `text` as XML/HTML reads it, each of its references (`&quot;`, `&QUOT;`, `&#34;`, `&#x22;`)
/// replaced by its character ([`reply_xml_reference`]), in ASCII lowercase; and whether it held
/// one.
fn xml_view(text: &str) -> (String, bool) {
    let mut view = String::with_capacity(text.len());
    let (mut rest, mut referenced) = (text, false);
    while let Some(at) = rest.find('&') {
        view.push_str(&rest[..at]);
        let reference = reply_xml_reference(&rest[at..]);
        referenced |= reference.is_some();
        let (c, length) = reference.unwrap_or(('&', 1));
        view.push(c);
        rest = &rest[at + length..];
    }
    view.push_str(rest);
    view.make_ascii_lowercase();
    (view, referenced)
}

/// Moves `offsets` of [`xml_view`]`(text)`, which must be in non-decreasing order, to the offsets
/// of `text` they read from.
fn view_to_text<'a>(text: &str, offsets: impl Iterator<Item = &'a mut usize>) {
    let mut offsets = offsets.peekable();
    // How many bytes more `text` holds than its view, up to the next reference.
    let (mut shift, mut from) = (0, 0);
    while let Some(at) = text[from..].find('&').map(|i| from + i) {
        from = at + 1;
        let Some((c, length)) = reply_xml_reference(&text[at..]) else { continue };
        while let Some(offset) = offsets.next_if(|offset| **offset <= at - shift) {
            *offset += shift;
        }
        shift += length - c.len_utf8();
        from = at + length;
    }
    offsets.for_each(|offset| *offset += shift);
}

/// `text` with each of its `spans` (in order, apart) shown as `<redacted>`, cut to `limit` bytes on
/// a character boundary; with the length of `text` read to write it.
fn redacted(text: &str, spans: &[(usize, usize)], limit: usize) -> (String, usize) {
    const MARKER: &str = "<redacted>";
    let (mut out, mut read) = (String::new(), 0);
    for &(start, end) in spans {
        if out.len().saturating_add(start - read) >= limit {
            break;
        }
        if out.len().saturating_add(start - read).saturating_add(MARKER.len()) > limit {
            out.push_str(&text[read..start]);
            return (out, start);
        }
        out.push_str(&text[read..start]);
        out.push_str(MARKER);
        read = end;
    }
    let mut cut = read.saturating_add(limit.saturating_sub(out.len())).min(text.len());
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    out.push_str(&text[read..cut]);
    (out, cut)
}

/// The first byte and the length of a `bytes=first-last` range.
fn explicit_range(range: Option<&str>) -> Option<(u64, u64)> {
    let (a, b) = range?.strip_prefix("bytes=")?.split_once('-')?;
    let (a, b) = (a.parse::<u64>().ok()?, b.parse::<u64>().ok()?);
    (b >= a).then(|| (a, b - a + 1))
}

/// The total length in a `Content-Range` header (`bytes 0-99/1234` or `bytes */1234`).
fn content_range_total(v: &str) -> Option<u64> {
    v.rsplit_once('/')?.1.trim().parse().ok()
}

/// Why a 206 response gives no file length, for its error: its `Content-Range` gives `*` (a
/// length the server does not know) or none that can be read, or it has no `Content-Range`.
fn no_total_length(content_range: Option<&str>) -> &'static str {
    match content_range.map(|v| v.rsplit_once('/').map(|(_, total)| total.trim())) {
        None => "no Content-Range in a 206 response",
        Some(Some("*")) => "Content-Range gives no total length (`*`)",
        Some(_) => "Content-Range gives no readable total length",
    }
}

/// Downloads a remote file to a local path: see [`download_checked`], with no check.
pub(crate) fn download(remote: &Remote, path: &std::path::Path) -> Result<()> {
    download_checked(remote, path, &|_, _| Ok(()))
}

/// Downloads a remote file to a local path, by range, as GDAL's `/vsicurl/` reads one: its first
/// bytes as a [`RangeReader`] reads them (from the process-wide cache, or one request of
/// [`FIRST_READ`] bytes), which `check` sees before anything more is requested, with the file's
/// length that request gave (`Content-Range`'s), then the rest in one request streamed to the
/// file. A server that ignores ranges is refused at the first request for a file more than ten
/// times its range, as GDAL refuses it ("Range downloading not supported by this server!"), and a
/// smaller file is taken from that request's body.
pub(crate) fn download_checked(remote: &Remote, path: &std::path::Path, check: &FileHeaderCheck<'_>) -> Result<()> {
    download_checked_without(remote, path, check, |_| Ok(0..0))
}

/// [`download_checked`], leaving out the bytes `skip` names once `check` passed, read from the
/// file through the reader it is given (the first bytes are not fetched again): the copy keeps
/// the file's length and offsets, those bytes a hole of zeros (sparse where the file system
/// allows), and the bytes after them come in one request.
pub(crate) fn download_checked_without(
    remote: &Remote,
    path: &std::path::Path,
    check: &FileHeaderCheck<'_>,
    skip: impl FnOnce(&mut RangeReader) -> Result<std::ops::Range<u64>>,
) -> Result<()> {
    let reader = RangeReader::open(remote)?;
    {
        let mut s = reader.lock()?;
        let head = s.head(FIRST_READ)?;
        check(&head, s.len)?;
    }
    let gap = skip(&mut reader.clone())?;
    if gap.start > gap.end || gap.end > reader.len {
        return Err(Error::InvalidData(format!("bytes {}..{} to skip are not in a {}-byte file", gap.start, gap.end, reader.len)));
    }
    let mut s = reader.lock()?;
    let mut file = std::fs::File::create(path)?;
    io::Write::write_all(&mut file, &s.head(gap.start)?)?;
    file.set_len(gap.end)?;
    file.seek(SeekFrom::Start(gap.end))?;
    s.copy_from(gap.end, &mut file)
}

/// The first `n` bytes of a remote file (fewer when it is shorter), read as a [`RangeReader`]
/// reads them: from the process-wide cache, or by range.
pub(crate) fn head(remote: &Remote, n: u64) -> Result<Vec<u8>> {
    Ok(head_and_len(remote, n)?.0)
}

/// [`head`], with the file's length.
pub(crate) fn head_and_len(remote: &Remote, n: u64) -> Result<(Vec<u8>, u64)> {
    let reader = RangeReader::open(remote)?;
    let mut s = reader.lock()?;
    Ok((s.head(n)?, s.len))
}

/// The first `n` bytes of a remote `/vsisubfile/` byte range and its effective length,
/// read through a subfile [`RangeReader`] so the bytes stay in the process-wide cache.
pub(crate) fn subfile_head_and_len(remote: &Remote, offset: u64, length: Option<u64>, n: u64) -> Result<(Vec<u8>, u64)> {
    let reader = RangeReader::open_subfile(remote, offset, length, HttpOptions::from_env())?;
    let mut s = reader.lock()?;
    Ok((s.head(n)?, s.len))
}

/// Streams a remote `/vsisubfile/` byte range into `out`, never requesting bytes outside
/// `[offset, offset + length)`.
pub(crate) fn download_subfile_to(remote: &Remote, offset: u64, length: Option<u64>, out: &mut dyn crate::vsi::Sink) -> Result<u64> {
    let single = length.filter(|&len| len > 0 && len <= SUBFILE_SINGLE_READ);
    let reader =
        RangeReader::open_subfile_with_first_read(remote, offset, length, HttpOptions::from_env(), Redirects::for_reads(), None, single)?;
    let mut s = reader.lock()?;
    out.expect(s.len)?;
    let mut counted = CountingWriter { inner: out, bytes: 0 };
    s.copy_to(&mut counted)?;
    Ok(counted.bytes)
}

/// Subfiles up to this size with a known length are fetched in a single range request when
/// opened for reading whole or as a single GRIB message.
pub(crate) const SUBFILE_SINGLE_READ: u64 = 1 << 20;

/// The first `maximum` bytes of a remote file (fewer when it is shorter) and its length, for format
/// identification (`inspection::identify`): read as [`head_and_len`] reads them, through a
/// [`RangeReader`], so from the process-wide cache or by range (one request of [`FIRST_READ`] bytes
/// for a prefix of that size, which a later open of the file finds in the cache). A server that
/// ignores ranges is refused at that request for a file more than ten times its range, as GDAL
/// refuses it ("Range downloading not supported by this server!"), and a smaller file is taken from
/// its body. The length is known from the first response, so it is always `Some`.
pub(crate) fn read_prefix(remote: &Remote, maximum: usize) -> Result<(Vec<u8>, Option<u64>)> {
    let (head, len) = head_and_len(remote, maximum as u64)?;
    Ok((head, Some(len)))
}

/// Streams a remote file into `out`, read by range as [`download_checked`] reads it (from the
/// process-wide cache, or by range; a server that ignores ranges is refused for a file more than
/// ten times the first request): `out` is told the file's length, which the first response gave,
/// before anything more is requested. Returns the bytes written.
pub(crate) fn download_to(remote: &Remote, out: &mut dyn crate::vsi::Sink) -> Result<u64> {
    let reader = RangeReader::open(remote)?;
    let mut s = reader.lock()?;
    out.expect(s.len)?;
    let mut counted = CountingWriter { inner: out, bytes: 0 };
    s.copy_to(&mut counted)?;
    Ok(counted.bytes)
}

/// A writer that counts the bytes written through it.
struct CountingWriter<'a> {
    inner: &'a mut dyn io::Write,
    bytes: u64,
}
impl io::Write for CountingWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.bytes = self.bytes.saturating_add(n as u64);
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Run one sequential archive pass against a streamed response, without range reads.
pub(crate) fn with_reader<T>(remote: &Remote, read: impl FnOnce(&mut dyn Read) -> Result<T>) -> Result<T> {
    with_reader_status(remote, false, |_, reader| read(reader))
}

/// Streams a protocol response, optionally returning HTTP error bodies so a service
/// can decode its structured exception. The caller must cap all body reads and
/// treat a non-success status as an error even when its body is not recognized.
pub(crate) fn with_reader_status<T>(
    remote: &Remote,
    service_errors: bool,
    read: impl FnOnce(u16, &mut dyn Read) -> Result<T>,
) -> Result<T> {
    let mut client = Client::new(remote, HttpOptions::from_env());
    client.service_errors = service_errors;
    client.use_learned_region();
    let response = client.send_range(None)?;
    let status = response.status().as_u16();
    let mut reader = MeasuredReader { inner: response.into_body().into_reader(), bytes: 0 };
    let result = read(status, &mut reader);
    record_fetch(&client.url, &client.stats_name(), reader.bytes);
    if client.options.log {
        eprintln!("terrio:   received {} bytes", reader.bytes);
    }
    result
}

struct MeasuredReader<R> {
    inner: R,
    bytes: u64,
}
impl<R: Read> Read for MeasuredReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.bytes = self.bytes.saturating_add(n as u64);
        Ok(n)
    }
}

/// Fetches a whole remote document into memory (a STAC API response, for instance), with one
/// request and no range, capped at [`json_max_size`].
pub(crate) fn get(remote: &Remote) -> Result<Vec<u8>> {
    get_capped(remote, json_max_size())
}

/// [`get`] with a cap of `cap` bytes.
pub(crate) fn get_capped(remote: &Remote, cap: u64) -> Result<Vec<u8>> {
    get_capped_following(remote, cap, Redirects::for_reads())
}

/// [`get_capped`], its redirects followed as `redirects` allows.
pub(crate) fn get_capped_following(remote: &Remote, cap: u64, redirects: Redirects) -> Result<Vec<u8>> {
    get_capped_response(remote, cap, redirects).map(|response| response.body)
}

pub(crate) fn get_capped_response(remote: &Remote, cap: u64, redirects: Redirects) -> Result<JsonResponse> {
    let mut client = Client::new(remote, HttpOptions::from_env());
    client.body_cap = Some(cap);
    client.redirects = redirects;
    client.use_learned_region();
    let body = client.fetch(None)?.data;
    Ok(JsonResponse { body, url: client.response_url })
}

/// Reads a whole remote file (a STAC item, a GeoJSON document) into memory by range, as
/// [`download_checked`] reads it, capped at [`json_max_size`]: a file over the cap is refused
/// once its length is known, before its body is fetched. Its redirects are followed as
/// `redirects` allows.
pub(crate) fn get_file(remote: &Remote, redirects: Redirects) -> Result<Vec<u8>> {
    get_file_response(remote, redirects).map(|response| response.body)
}

pub(crate) fn get_file_response(remote: &Remote, redirects: Redirects) -> Result<JsonResponse> {
    get_file_response_checked(remote, json_max_size(), redirects, None)
}

/// Checks a file's first bytes and total length before its remaining body is fetched.
type FileHeaderCheck<'a> = dyn Fn(&[u8], u64) -> Result<()> + 'a;

/// A bounded file read with an optional check before fetching the remaining body.
pub(crate) fn get_file_response_checked(
    remote: &Remote,
    cap: u64,
    redirects: Redirects,
    check: Option<&FileHeaderCheck<'_>>,
) -> Result<JsonResponse> {
    let reader = RangeReader::open_following_capped(remote, HttpOptions::from_env(), redirects, Some(cap))?;
    let mut s = reader.lock()?;
    if s.len > cap {
        return Err(over_cap(&s.client.url, cap));
    }
    if let Some(check) = check {
        let head = s.head(FIRST_READ)?;
        check(&head, s.len)?;
    }
    let refuse_mixed = |mixed| {
        if mixed { Err(Error::InvalidArgument("remote document bytes came from different response origins".into())) } else { Ok(()) }
    };
    refuse_mixed(s.mixed_origins)?;
    let mut out = Vec::new();
    s.copy_to(&mut out)?;
    refuse_mixed(s.mixed_origins)?;
    Ok(JsonResponse { body: out, url: s.client.response_url.clone() })
}

/// A "directory" of an object store: the objects below a prefix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Directory {
    /// A prefix of an S3 bucket (`a/b`, without a trailing slash; empty for the bucket's root),
    /// listed with signed requests when credentials are set.
    S3 { bucket: String, prefix: String },
    /// An HTTP(S) URL of a directory in a store that lists objects: Amazon S3
    /// (`bucket.s3.amazonaws.com`), Google Cloud Storage (`storage.googleapis.com/bucket`) or
    /// Azure Blob Storage (`account.blob.core.windows.net/container`, with a SAS token in its
    /// query).
    Url(String),
}

/// The names of the "subdirectories" of a directory of an object store (the common prefixes of
/// its keys, one level down), as GDAL's `VSIReadDir` lists them on `/vsis3/`, `/vsigs/` and
/// `/vsiaz/`. `None` when the store cannot list (a plain HTTP server), or refuses to (a bucket
/// whose listing is not public).
pub(crate) fn list_subdirectories(dir: &Directory) -> Result<Option<Vec<String>>> {
    let Some(entries) = store::list_objects_for_discovery(dir, false)? else { return Ok(None) };
    let mut out: Vec<String> = entries.into_iter().filter(|e| e.dir).map(|e| e.name).collect();
    out.sort();
    out.dedup();
    Ok(Some(out))
}

/// The wait a `Retry-After` header value asks for, at most a minute; zero without one.
pub(crate) fn retry_asked(v: Option<&str>) -> Duration {
    v.and_then(retry_after_seconds).map_or(Duration::ZERO, |s| Duration::from_secs(s.min(60)))
}

/// The seconds a `Retry-After` header asks to wait: a number of seconds, or an HTTP date
/// (`Sun, 06 Nov 1994 08:49:37 GMT`) from now. `None` for a date past or a value unreadable.
fn retry_after_seconds(v: &str) -> Option<u64> {
    let v = v.trim();
    if let Ok(secs) = v.parse::<u64>() {
        return Some(secs);
    }
    // IMF-fixdate: day name, day, month, year, time, GMT.
    let f: Vec<&str> = v.split_whitespace().collect();
    let [_, day, month, year, time, "GMT"] = f[..] else { return None };
    let months = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let m = months.iter().position(|x| x.eq_ignore_ascii_case(month))? as i64 + 1;
    let (d, y): (i64, i64) = (day.parse().ok()?, year.parse().ok()?);
    let t: Vec<i64> = time.split(':').map(|x| x.parse().ok()).collect::<Option<_>>()?;
    let [h, mi, sec] = t[..] else { return None };
    seconds_until_utc(y, m, d, h, mi, sec)
}

/// The seconds from now to a UTC date and time; `None` when it is past.
pub(crate) fn seconds_until_utc(y: i64, m: i64, d: i64, h: i64, mi: i64, s: i64) -> Option<u64> {
    let at = crate::civil_time::checked_unix_seconds(y, m, d, h, mi, s)?;
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok()?.as_secs() as i64;
    u64::try_from(at - now).ok()
}

/// Fetches a whole remote file with extra request headers (an API key, for instance), following
/// redirects as `redirects` allows and retrying transient errors.
#[cfg(test)]
pub(crate) fn get_with_headers(url: &str, headers: &[(String, String)], redirects: Redirects) -> Result<Vec<u8>> {
    get_with_headers_capped(url, headers, json_max_size(), redirects)
}

/// [`get_with_headers`] with a cap of `cap` bytes on the body.
pub(crate) fn get_with_headers_capped(url: &str, headers: &[(String, String)], cap: u64, redirects: Redirects) -> Result<Vec<u8>> {
    if headers.is_empty() {
        return get_capped_following(&Remote::Url(url.to_string()), cap, redirects);
    }
    request("GET", url, None, headers, cap, redirects)
}

/// A bounded response body and the effective URL after same-origin redirects.
pub(crate) struct JsonResponse {
    pub body: Vec<u8>,
    pub url: String,
}

/// A bounded JSON response and its effective same-origin URL, for relative service links.
pub(crate) fn get_json_response(url: &str, accept: &str, cap: u64) -> Result<JsonResponse> {
    request_response("GET", url, None, &[("Accept".into(), accept.into())], cap.min(json_max_size()), Redirects::SameOrigin)
}

/// Sends a `GET` or a `POST` (of a JSON `body`) with extra `headers`, and returns the response's
/// body: redirects followed as `redirects` allows (for a `POST`, only those keeping the method,
/// 307 and 308), each checked before anything is sent to where it leads, the extra headers
/// dropped when a redirect leads to another origin (they may hold keys), and transient errors and
/// statuses (429, 500, 502, 503, 504) retried. A body over `cap` bytes is an error, read no
/// further than the cap.
fn request(method: &str, url: &str, body: Option<&[u8]>, headers: &[(String, String)], cap: u64, policy: Redirects) -> Result<Vec<u8>> {
    request_response(method, url, body, headers, cap, policy).map(|response| response.body)
}

pub(crate) fn request_response(
    method: &str,
    url: &str,
    body: Option<&[u8]>,
    headers: &[(String, String)],
    cap: u64,
    policy: Redirects,
) -> Result<JsonResponse> {
    let options = HttpOptions::from_env();
    let agent = agent(&options);
    let first_origin = crate::vfs::url_origin(url);
    let asked = url;
    // Each response is counted for the URL asked, with the body sent.
    let (name, sent) = (stats_name_of(&Remote::Url(asked.to_string())), body.map_or(0, |b| b.len() as u64));
    let mut url = url.to_string();
    // Where redirects led, which the reply to the last one may repeat too.
    let mut hops = Vec::new();
    let (mut redirects, mut attempt) = (0, 0);
    loop {
        if cancelled() {
            return Err(Error::Http(format!("{}: request cancelled", redact(&url))));
        }
        let extra: &[(String, String)] = if crate::vfs::url_origin(&url) == first_origin { headers } else { &[] };
        let accept = extra
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case("accept"))
            .map_or("application/geo+json, application/json", |(_, value)| value.as_str());
        let result = match body {
            Some(body) => {
                let mut req = agent.post(&url).header("Content-Type", "application/json").header("Accept", accept);
                for (k, v) in extra.iter().filter(|(key, _)| !key.eq_ignore_ascii_case("accept")) {
                    req = req.header(k, v);
                }
                req.send(body)
            }
            None => {
                let mut req = agent.get(&url).header("Accept", accept);
                for (k, v) in extra.iter().filter(|(key, _)| !key.eq_ignore_ascii_case("accept")) {
                    req = req.header(k, v);
                }
                req.call()
            }
        };
        if options.log {
            match &result {
                Ok(r) => eprintln!("terrio: {method} {} -> {}", redact(&url), r.status().as_u16()),
                Err(e) => eprintln!("terrio: {method} {} -> {e}", redact(&url)),
            }
        }
        // As [`Client::send_range`] counts it: a request that failed once it may have been sent,
        // with no bytes sent, as how much of its body left is not known.
        if let Err(e) = &result
            && may_have_been_sent(e)
        {
            record_request(asked, &name, 0, 0);
        }
        let response = match result {
            Ok(r) => r,
            // Not a request the enclosing parallel work cancelled: it would be sent after that work failed.
            Err(e) if attempt < options.max_retry && transient(&e) && !cancelled() => {
                retry_warning(0, &url, options.retry_delay, attempt);
                sleep_unless_cancelled(options.retry_delay.saturating_mul(1 << attempt.min(16)));
                // Cancelled while backing off: the request is not sent again.
                if cancelled() {
                    return Err(http_error(&url, e));
                }
                attempt += 1;
                continue;
            }
            Err(e) => return Err(http_error(&url, e)),
        };
        let status = response.status().as_u16();
        // A POST follows only 307 and 308, which keep the method and body.
        let follows = if body.is_some() { matches!(status, 307 | 308) } else { matches!(status, 301..=303 | 307 | 308) };
        if follows
            && !cancelled()
            && let Some(location) = response.headers().get("location").and_then(|v| v.to_str().ok())
        {
            redirects += 1;
            if redirects > MAX_REDIRECTS {
                return Err(Error::Http(format!("{}: too many redirects", redact(&url))));
            }
            let to = resolve_redirect(&url, location);
            if !policy.allow(asked, &to) {
                return Err(redirect_refused(policy, asked, &to));
            }
            hops.push(to.clone());
            url = to;
            continue;
        }
        if body.is_some() && matches!(status, 301..=303) {
            let to = response.headers().get("location").and_then(|v| v.to_str().ok()).unwrap_or("?");
            return Err(Error::Http(format!(
                "{}: status {status}, a redirect to {} that would turn the POST into a GET: not followed",
                redact(&url),
                redact(to)
            )));
        }
        if matches!(status, 429 | 500 | 502 | 503 | 504) && attempt < options.max_retry && !cancelled() {
            // A `Retry-After` (at most a minute) is the least wait; the backoff is never shorter.
            let asked_wait = retry_asked(response.headers().get("retry-after").and_then(|v| v.to_str().ok()));
            let delay = asked_wait.max(options.retry_delay.saturating_mul(1 << attempt.min(16)));
            retry_warning(status, &url, delay, 0);
            sleep_unless_cancelled(delay);
            // Cancelled while backing off: this answer is the result, and the request is not sent again.
            if !cancelled() {
                record_discarded(asked, &name, response, sent);
                attempt += 1;
                continue;
            }
        }
        let mut data = Vec::new();
        let read = response.into_body().into_reader().take(cap.saturating_add(1)).read_to_end(&mut data);
        // counted with the bytes received, also when the body failed part way
        record_request(asked, &name, data.len() as u64, sent);
        read.map_err(|e| http_io_error(&url, e))?;
        if data.len() as u64 > cap {
            return Err(over_cap(&url, cap));
        }
        if !(200..300).contains(&status) {
            // `url` is the URL asked, or the last one a redirect led to.
            let names: Vec<&str> = std::iter::once(asked).chain(hops.iter().map(String::as_str)).collect();
            let text = quoted_reply(&data, &names);
            return Err(Error::Http(format!("{}: status {status}: {text}", redact(&url))));
        }
        return Ok(JsonResponse { body: data, url });
    }
}

/// GDAL's `/vsicurl/` cache: what remote files' requests returned (their lengths, first bytes and
/// blocks), kept process-wide so that a file opened again is read without requests as far as its
/// cached bytes go, as GDAL keeps file properties and regions until `VSICurlClearCache` (see
/// [`clear_cache`]). GDAL keys its cache by the file's name alone; an entry here is also keyed by
/// the headers and credentials its requests carried ([`Client::cache_key`]), so bytes fetched
/// with a credential are never returned to an open that would not send it. The oldest entries are
/// dropped beyond `TERRIO_HTTP_CACHE_SIZE` bytes.
static FILE_CACHE: Mutex<FileCache> = Mutex::new(FileCache::new());

/// [`FILE_CACHE`], also after a panic elsewhere poisoned its lock.
fn file_cache() -> std::sync::MutexGuard<'static, FileCache> {
    crate::par::fork_safe();
    FILE_CACHE.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The blocks requests are fetching now, by file key, as (block size, block): a reader of a file
/// waits for those another reader of it is fetching and takes them from the process-wide cache,
/// rather than requesting them again (as several readers of one file's tiles, each reading part
/// of them, do). The registry names the process that filled it: a forked child empties it of its
/// parent's requests, which it does not have.
static IN_FLIGHT: Mutex<InFlight> = Mutex::new(InFlight { pid: 0, files: BTreeMap::new() });

/// How long a reader with no timeout of its own waits for another reader's request before it
/// requests the bytes itself.
const WAIT_IN_FLIGHT: Duration = Duration::from_secs(30);

/// Signalled when blocks leave [`IN_FLIGHT`].
static IN_FLIGHT_DONE: std::sync::Condvar = std::sync::Condvar::new();

struct InFlight {
    pid: u32,
    files: BTreeMap<String, BTreeSet<(u64, u64)>>,
}

/// [`IN_FLIGHT`], emptied first in a process that did not fill it (a forked child).
fn in_flight() -> std::sync::MutexGuard<'static, InFlight> {
    crate::par::fork_safe();
    let mut guard = IN_FLIGHT.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    guard.reset_if_forked();
    guard
}

impl InFlight {
    fn reset_if_forked(&mut self) {
        let pid = std::process::id();
        if self.pid != pid {
            self.pid = pid;
            self.files.clear();
        }
    }

    fn fetching(&self, key: &str, block_size: u64, block: u64) -> bool {
        self.files.get(key).is_some_and(|blocks| blocks.contains(&(block_size, block)))
    }
}

/// Takes `blocks` of the file out of [`IN_FLIGHT`] (as they land in the cache, or when their
/// fetch ends) and wakes the readers waiting for them.
fn release_in_flight(key: &str, block_size: u64, blocks: impl IntoIterator<Item = u64>) {
    let mut flight = in_flight();
    let Some(fetching) = flight.files.get_mut(key) else { return };
    let before = fetching.len();
    for b in blocks {
        fetching.remove(&(block_size, b));
    }
    let released = fetching.len() != before;
    if fetching.is_empty() {
        flight.files.remove(key);
    }
    drop(flight);
    if released {
        IN_FLIGHT_DONE.notify_all();
    }
}

/// Waits until none of `blocks` of the file is being fetched, for `wait` at most, until a fork
/// begins (so that the fork does not wait for it; the reader then requests the bytes itself, as
/// it would have without the other reader), or until the read is cancelled (an error).
fn wait_in_flight(key: &str, block_size: u64, blocks: &[u64], wait: Duration) -> io::Result<()> {
    // A wait too long for the clock to reach has no end.
    let until = Instant::now().checked_add(wait);
    let cancel = CANCEL_READS.with_borrow(Clone::clone);
    let mut flight = in_flight();
    while blocks.iter().any(|&b| flight.fetching(key, block_size, b)) {
        if cancel.iter().any(|flag| flag.load(Ordering::SeqCst)) {
            return Err(io::Error::other("request cancelled"));
        }
        if crate::par::fork_pending() {
            break;
        }
        let left = match until {
            Some(until) => match until.checked_duration_since(Instant::now()).filter(|left| !left.is_zero()) {
                Some(left) => left.min(CANCEL_POLL),
                None => break,
            },
            None => CANCEL_POLL,
        };
        flight = IN_FLIGHT_DONE.wait_timeout(flight, left).unwrap_or_else(std::sync::PoisonError::into_inner).0;
        flight.reset_if_forked();
    }
    Ok(())
}

/// Blocks a reader claimed in [`IN_FLIGHT`] while it fetches them; those still there leave it
/// when the claim drops, on success, failure or panic, and the readers waiting for them go on.
struct Claim {
    key: String,
    block_size: u64,
    blocks: Vec<u64>,
}

impl Claim {
    /// Claims those of `blocks` no other reader of the file is fetching. Returns the claim and
    /// the blocks other readers are fetching.
    #[cfg(test)]
    fn take(key: &str, block_size: u64, blocks: &[u64]) -> (Self, Vec<u64>) {
        let mut flight = in_flight();
        let fetching = flight.files.entry(key.to_string()).or_default();
        let (mine, others) = blocks.iter().partition(|&&b| fetching.insert((block_size, b)));
        if fetching.is_empty() {
            flight.files.remove(key);
        }
        (Self { key: key.to_string(), block_size, blocks: mine }, others)
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        if !self.blocks.is_empty() {
            release_in_flight(&self.key, self.block_size, self.blocks.iter().copied());
        }
    }
}

/// What the readers of one object range wait for ([`share_object_read`]).
enum ObjectRead {
    Pending,
    /// The request failed, or its thread panicked, or every reader has taken the object: a reader
    /// that finds it so requests the object itself.
    Failed,
    /// The object, `None` when it is missing, and how many of the readers (the request's and
    /// those waiting for it) have yet to take it: the last takes the bytes themselves when no other
    /// reader still copies them, so that readers hold no more buffers than without sharing.
    Done {
        object: Option<Arc<Vec<u8>>>,
        left: usize,
    },
}

/// An object read in flight, and the readers waiting for it.
struct ObjectFlight {
    read: Mutex<ObjectRead>,
    done: std::sync::Condvar,
}

/// The object reads in flight ([`ObjectFetcher::get`]), by the object's URL, the settings of its
/// request and its range: a reader that asks for the same range while one is requesting it (the
/// threads of a read of a Zarr array, or the readers of one file, reading windows that share a
/// chunk) waits for that request rather than send its own. Nothing is kept once the request is
/// answered. The registry names the process that filled it: a forked child empties it.
static OBJECT_FLIGHTS: Mutex<ObjectFlights> = Mutex::new(ObjectFlights { pid: 0, reads: BTreeMap::new() });

struct ObjectFlights {
    pid: u32,
    /// By the request's cache key ([`Client::cache_key`]) and, as its settings go, the range and
    /// the User-Agent.
    reads: BTreeMap<(String, String), Arc<ObjectFlight>>,
}

/// [`OBJECT_FLIGHTS`], emptied first in a process that did not fill it (a forked child).
fn object_flights() -> std::sync::MutexGuard<'static, ObjectFlights> {
    crate::par::fork_safe();
    let mut guard = OBJECT_FLIGHTS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let pid = std::process::id();
    if guard.pid != pid {
        guard.pid = pid;
        guard.reads.clear();
    }
    guard
}

impl ObjectFlight {
    /// Takes the object from a read that is done: `None` when it is not (any more).
    fn take(read: &mut ObjectRead) -> Option<Option<Arc<Vec<u8>>>> {
        let ObjectRead::Done { object, left } = read else { return None };
        let mine = object.clone();
        *left = left.saturating_sub(1);
        if *left == 0 {
            *read = ObjectRead::Failed;
        }
        Some(mine)
    }

    /// The bytes of an object taken ([`ObjectFlight::take`]): the buffer itself for the last
    /// reader that holds it, else a copy.
    fn owned(object: Option<Arc<Vec<u8>>>) -> Option<Vec<u8>> {
        object.map(|bytes| Arc::try_unwrap(bytes).unwrap_or_else(|shared| shared.as_ref().clone()))
    }

    /// The object once the request in flight is answered: `None` when it failed, after `limit`
    /// (the reader's timeout, or [`WAIT_IN_FLIGHT`] without one), when a fork begins or when the
    /// read is cancelled, so that the reader requests the object itself, as it would have without
    /// the other reader.
    fn wait(&self, limit: Duration) -> Option<Option<Vec<u8>>> {
        let until = Instant::now().checked_add(limit);
        let cancel = CANCEL_READS.with_borrow(Clone::clone);
        let mut read = self.read.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            if let ObjectRead::Done { .. } = &*read {
                // Copied under the lock: the readers take their copies one at a time, so that
                // not all of them hold a large object at once besides what they decode of it.
                let object = Self::take(&mut read)?;
                return Some(Self::owned(object));
            }
            if matches!(*read, ObjectRead::Failed) || cancel.iter().any(|flag| flag.load(Ordering::SeqCst)) || crate::par::fork_pending() {
                return None;
            }
            let left = match until {
                Some(until) => until.checked_duration_since(Instant::now()).filter(|left| !left.is_zero())?.min(CANCEL_POLL),
                None => CANCEL_POLL,
            };
            read = self.done.wait_timeout(read, left).unwrap_or_else(std::sync::PoisonError::into_inner).0;
        }
    }
}

/// The request of an object range that [`OBJECT_FLIGHTS`] lists; it leaves the list when it
/// drops, on success, failure or panic, and the readers waiting for it go on.
struct ObjectLead {
    id: (String, String),
    flight: Arc<ObjectFlight>,
}

impl ObjectLead {
    /// Takes the request out of the list, gives the readers waiting for it the object if it was
    /// read (shared, not copied, unless a reader waits), and returns the result.
    fn finish(self, result: Result<Option<Vec<u8>>>) -> Result<Option<Vec<u8>>> {
        let waiting = {
            let mut flights = object_flights();
            if flights.reads.get(&self.id).is_some_and(|f| Arc::ptr_eq(f, &self.flight)) {
                flights.reads.remove(&self.id);
            }
            Arc::strong_count(&self.flight) - 1
        };
        let object = match result {
            Ok(object) if waiting > 0 => object,
            result => return result,
        };
        let shared = object.map(Arc::new);
        let mut read = self.flight.read.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        *read = ObjectRead::Done { object: shared, left: waiting + 1 };
        self.flight.done.notify_all();
        // The request's own reader copies first, as the waiting readers do after it (see
        // [`ObjectFlight::wait`]).
        let mine = ObjectFlight::take(&mut read);
        Ok(ObjectFlight::owned(mine.flatten()))
    }
}

impl Drop for ObjectLead {
    fn drop(&mut self) {
        {
            let mut flights = object_flights();
            if flights.reads.get(&self.id).is_some_and(|f| Arc::ptr_eq(f, &self.flight)) {
                flights.reads.remove(&self.id);
            }
        }
        let mut read = self.flight.read.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if matches!(*read, ObjectRead::Pending) {
            *read = ObjectRead::Failed;
        }
        drop(read);
        self.flight.done.notify_all();
    }
}

/// Reads the object range `id` with `fetch`, or takes what another reader's request for it, in
/// flight now, returns, waiting `limit` at most.
fn share_object_read(id: (String, String), limit: Duration, fetch: impl FnOnce() -> Result<Option<Vec<u8>>>) -> Result<Option<Vec<u8>>> {
    let (flight, waiting) = {
        let mut flights = object_flights();
        match flights.reads.get(&id).cloned() {
            Some(flight) => (flight, true),
            None => {
                let flight = Arc::new(ObjectFlight { read: Mutex::new(ObjectRead::Pending), done: std::sync::Condvar::new() });
                flights.reads.insert(id.clone(), flight.clone());
                (flight, false)
            }
        }
    };
    if waiting {
        let object = flight.wait(limit);
        // A reader that gives up holds no reference to the flight while it requests the object
        // itself: the request in flight would count it as waiting and keep its object for it.
        drop(flight);
        return match object {
            Some(object) => Ok(object),
            None => fetch(),
        };
    }
    let lead = ObjectLead { id, flight };
    let result = fetch();
    lead.finish(result)
}

/// Whether a test holds [`cache_test_guard`]: the process-wide cache then drops nothing.
#[cfg(test)]
static EVICTION_HELD: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The guard of the tests whose request counts rely on the process-wide cache (a file read by
/// one open and again by the next, as an identification read and the open after it are): it
/// serializes them against each other and against the test that clears the cache, and holds the
/// cache's eviction while they run. Other tests' readers have budgets as small as 64 KiB, and a
/// storing reader's budget bounds the whole cache, so their stores would evict the entries these
/// tests rely on.
#[cfg(test)]
pub(crate) fn cache_test_guard() -> CacheTestGuard {
    let serial = CACHE_TEST_SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    EVICTION_HELD.store(true, Ordering::SeqCst);
    CacheTestGuard { _serial: serial }
}

/// Serializes the holders of [`cache_test_guard`] and of [`cache_eviction_test_guard`].
#[cfg(test)]
static CACHE_TEST_SERIAL: Mutex<()> = Mutex::new(());

/// The guard of the tests that rely on the process-wide cache dropping blocks (a block read
/// again once evicted is fetched again): it keeps them from running while a
/// [`cache_test_guard`] holds the cache's eviction, without holding it itself.
#[cfg(test)]
pub(crate) fn cache_eviction_test_guard() -> std::sync::MutexGuard<'static, ()> {
    CACHE_TEST_SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// See [`cache_test_guard`].
#[cfg(test)]
pub(crate) struct CacheTestGuard {
    _serial: std::sync::MutexGuard<'static, ()>,
}

#[cfg(test)]
impl Drop for CacheTestGuard {
    fn drop(&mut self) {
        // Before the serializing lock is released (fields drop after this).
        EVICTION_HELD.store(false, Ordering::SeqCst);
    }
}

/// Holds this module's process-wide locks (the cache of remote files, the requests in flight,
/// the request statistics, the path-specific options, the retry warnings, the process's agent,
/// the S3 regions, the round trips by URL and the files of a memory limit's budget) across a fork, for [`crate::par`]: the forking thread takes them before the process is
/// copied and lets them go after, so that the child never starts with one held by a thread it
/// does not have.
#[cfg(unix)]
pub(crate) fn hold_for_fork(held: &mut Vec<Box<dyn std::any::Any>>) {
    held.push(Box::new(file_cache()));
    held.push(Box::new(in_flight()));
    held.push(Box::new(object_flights()));
    held.push(Box::new(stats(&HOST_STATS)));
    held.push(Box::new(stats(&FILE_STATS)));
    held.push(Box::new(path_options_write()));
    held.push(Box::new(retry_warnings()));
    held.push(Box::new(PROCESS_AGENT.lock().unwrap_or_else(std::sync::PoisonError::into_inner)));
    held.push(Box::new(s3_regions()));
    held.push(Box::new(fastest_by_url()));
    held.push(Box::new(budget_files()));
}

/// [`PATH_OPTIONS`] to change, also after a panic elsewhere poisoned its lock.
fn path_options_write() -> std::sync::RwLockWriteGuard<'static, BTreeMap<String, BTreeMap<String, String>>> {
    crate::par::fork_safe();
    PATH_OPTIONS.write().unwrap_or_else(|e| e.into_inner())
}

/// [`PATH_OPTIONS`] to read, also after a panic elsewhere poisoned its lock.
fn path_options_read() -> std::sync::RwLockReadGuard<'static, BTreeMap<String, BTreeMap<String, String>>> {
    crate::par::fork_safe();
    PATH_OPTIONS.read().unwrap_or_else(|e| e.into_inner())
}

/// Empties the process-wide cache of remote files (GDAL's `VSICurlClearCache`): files opened after
/// it are requested again, and a GRIB file's readers opened after it share none of the bands its
/// readers opened before it decoded.
pub fn clear_cache() {
    s3_regions().clear();
    object_flights().reads.clear();
    let mut cache = file_cache();
    cache.files.clear();
    cache.missing.clear();
    cache.order.clear();
    cache.written.clear();
    cache.bytes = 0;
    cache.document_epoch = cache.document_epoch.wrapping_add(1);
    CACHE_GENERATION.fetch_add(1, Ordering::Relaxed);
}

/// Drops what the process-wide cache holds of an object terrio writes or deletes, under every key
/// it was read with (any query string, credentials or bucket region), as GDAL 3.13.3 forgets its
/// cached properties of a file it writes: a Zarr store's metadata documents are requested again.
/// For S3 objects, matches the bucket as either the virtual-host prefix (`{bucket}.`) or the path
/// segment (`/{bucket}/{key}`) so custom endpoints and regions are covered without over-evicting
/// unrelated hosts.
pub(crate) fn forget_object(remote: &Remote) {
    let written = written_matcher(remote);
    let mut cache = file_cache();
    let keys: Vec<String> = cache.files.keys().filter(|key| written(key)).cloned().collect();
    for key in keys {
        cache.forget(&key);
    }
    cache.missing.retain(|key| !written(key));
    cache.record_forgotten(written);
}

/// Whether a key of the process-wide cache is one of `remote`, the object written: see
/// [`forget_object`].
fn written_matcher(remote: &Remote) -> WrittenMatcher {
    // Only what is compared is kept (the matchers outlive the write): never a URL's query string,
    // which may hold a signature.
    match remote {
        Remote::Url(u) => {
            let u = u.strip_prefix(azure_bearer_prefix()).unwrap_or(u);
            let written = u.split('?').next().unwrap_or(u).to_string();
            Box::new(move |key: &str| key_url(key) == written)
        }
        Remote::S3(o) => {
            let bucket = o.bucket.clone();
            let encoded_key = crate::s3::uri_encode(&o.key, false);
            let encoded_bucket = if crate::s3::valid_bucket(&o.bucket) {
                std::borrow::Cow::Borrowed(o.bucket.as_str())
            } else {
                std::borrow::Cow::Owned(crate::s3::uri_encode(&o.bucket, true))
            };
            let (s3_tail, s3_path_tail) = (format!("/{encoded_key}"), format!("/{encoded_bucket}/{encoded_key}"));
            Box::new(move |key: &str| {
                let url = key_url(key);
                let Some((_, rest)) = url.split_once("://") else { return false };
                let Some(slash) = rest.find('/') else { return false };
                let (authority, path) = (&rest[..slash], &rest[slash..]);
                let virtual_hosted = authority.len() > bucket.len()
                    && authority.get(..bucket.len()).is_some_and(|b| b.eq_ignore_ascii_case(&bucket))
                    && authority.as_bytes()[bucket.len()] == b'.'
                    && path.ends_with(&s3_tail);
                virtual_hosted || path.ends_with(&s3_path_tail)
            })
        }
    }
}

/// A cache key as the matchers of forgotten objects keep it: hashed, since its URL's query string
/// may hold a signature. Two keys with one hash only keep a read in flight out of the cache.
fn key_hash(key: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    key.hash(&mut h);
    h.finish()
}

/// A cache key's (or a URL's) URL without its settings digest and query string.
fn key_url(key: &str) -> &str {
    let url = key.rsplit_once(' ').map_or(key, |(url, _)| url);
    url.split('?').next().unwrap_or(url)
}

/// See [`written_matcher`].
type WrittenMatcher = Box<dyn Fn(&str) -> bool + Send>;

/// The most objects forgotten that [`FileCache`] remembers for the document reads in flight: a
/// read that started before the oldest remembered one is not stored.
const WRITES_MAX: usize = 256;

/// The regions of S3 buckets learned from their endpoints' redirects (`x-amz-bucket-region`) by
/// the reads of this module, by the bucket's URL at the default endpoint ([`s3_bucket_key`]): a
/// later [`ObjectFetcher`] (remote Zarr stores, STAC objects), [`RangeReader`] (single files),
/// whole read, stat or listing of the bucket sends its requests to the regional endpoint from the
/// first ([`Client::use_learned_region`]), as GDAL 3.13.3 keeps the regions it learned
/// (`VSIS3UpdateParams`) until `VSICurlClearCache` ([`clear_cache`]). Writes and deletes
/// ([`store`]) discover a bucket's region on their own, and neither use nor record these.
static S3_REGIONS: Mutex<BTreeMap<String, String>> = Mutex::new(BTreeMap::new());

/// The key of a bucket in [`S3_REGIONS`]: its URL at the endpoint and in the style the options set.
fn s3_bucket_key(object: &S3Object) -> String {
    S3Object { bucket: object.bucket.clone(), key: String::new() }.url(None)
}

/// [`S3_REGIONS`], also after a panic elsewhere poisoned its lock; held across a fork as the other
/// locks of this module are (see [`hold_for_fork`]).
fn s3_regions() -> std::sync::MutexGuard<'static, BTreeMap<String, String>> {
    crate::par::fork_safe();
    S3_REGIONS.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn learned_region(object: &S3Object) -> Option<String> {
    let key = s3_bucket_key(object);
    s3_regions().get(&key).cloned()
}

fn learn_region(object: &S3Object, region: &str) {
    let key = s3_bucket_key(object);
    s3_regions().insert(key, region.to_string());
}

/// How many times [`clear_cache`] ran: part of the key under which the readers of a remote file
/// share what they decode, so that a file opened after it never shares with one opened before.
static CACHE_GENERATION: AtomicU64 = AtomicU64::new(0);

/// The most documents the process-wide cache remembers as missing.
const MISSING_MAX: usize = 1024;

/// What the process-wide cache holds of one file.
#[derive(Default)]
struct CachedFile {
    len: u64,
    /// Cached metadata keeps the origin that supplied its bytes, not just the requested URL.
    response_url: String,
    /// Any retained part crossed origins, even when the final URL returned to the requested one.
    crossed_origin: bool,
    /// The validator of the responses its parts came from ([`validator_of`]), when they had one.
    validator: Option<String>,
    /// The whole file, from a server that ignored a range.
    whole: Option<Arc<[u8]>>,
    /// The file's first bytes, from a first request shorter than a block.
    prefix: Option<Arc<[u8]>>,
    /// Blocks, by block size and index.
    blocks: HashMap<(u64, u64), Arc<[u8]>>,
}

/// Where bytes stored in the process-wide cache came from: the file's cache key, the response's
/// URL, whether it crossed origins, and its validator.
type CacheSource<'a> = (&'a str, &'a str, bool, Option<&'a str>);

/// A part of a cached file.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Slot {
    Whole,
    Prefix,
    Block(u64, u64),
}

struct FileCache {
    files: BTreeMap<String, CachedFile>,
    /// The keys of documents a server answered as missing ([`ObjectFetcher::get_document`]),
    /// oldest first, at most [`MISSING_MAX`]: GDAL 3.13.3 keeps a file's non-existence as well.
    missing: VecDeque<String>,
    /// The parts stored, oldest first, for eviction.
    order: VecDeque<(String, Slot)>,
    bytes: u64,
    /// Bumped on every invalidation of the whole cache ([`clear_cache`]) under the cache lock, so
    /// an in-flight document read that started before it never populates the cache with stale
    /// bytes or misses after it.
    document_epoch: u64,
    /// The number of objects forgotten ([`FileCache::record_forgotten`]: written, changed or found
    /// unreadable), and the keys of the last [`WRITES_MAX`] of them by number: an in-flight
    /// document read is not stored if one forgotten since it started is its own, so that what
    /// happens to other objects does not keep it out of the cache.
    writes: u64,
    written: VecDeque<(u64, WrittenMatcher)>,
}

impl FileCache {
    const fn new() -> Self {
        Self {
            files: BTreeMap::new(),
            missing: VecDeque::new(),
            order: VecDeque::new(),
            bytes: 0,
            document_epoch: 0,
            writes: 0,
            written: VecDeque::new(),
        }
    }

    /// Remembers the keys of an object forgotten ([`forget_object`],
    /// [`ObjectFetcher::forget_document`], [`ObjectFetcher::record_change`]), for the document
    /// reads in flight.
    fn record_forgotten(&mut self, written: WrittenMatcher) {
        // A read that starts after it does not join the request in flight for the object.
        object_flights().reads.retain(|(key, _), _| !written(key));
        self.writes += 1;
        self.written.push_back((self.writes, written));
        if self.written.len() > WRITES_MAX {
            self.written.pop_front();
        }
    }

    /// Whether a document read that started at `since` is of an object written since: its key's,
    /// or that of a URL its requests went to (the S3 region's URL, each redirect's target).
    fn read_written_since(&self, since: u64, key: &str, visited: &[String]) -> bool {
        self.written_since(since, key) || visited.iter().any(|url| self.written_since(since, url))
    }

    /// Whether the object of `key` may have been written since [`FileCache::writes`] was
    /// `since`: one remembered as written since then is its own, or some written since then are
    /// no longer remembered.
    fn written_since(&self, since: u64, key: &str) -> bool {
        if self.writes == since {
            return false;
        }
        self.written.front().is_none_or(|(n, _)| *n > since + 1) || self.written.iter().any(|(n, written)| *n > since && written(key))
    }

    /// What the cache holds of a metadata document at `url`, for [`ObjectFetcher::get_document`]:
    /// `Some(None)` for one found missing, `Some(Some(bytes))` for one fetched whole, from the
    /// URL's own origin.
    fn document(&self, key: &str, url: &str) -> Option<Option<Arc<[u8]>>> {
        if self.missing.iter().any(|k| k == key) {
            return Some(None);
        }
        let file = self.files.get(key)?;
        let whole = file.whole.as_ref()?;
        (!file.crossed_origin && same_response_origin(&file.response_url, url)).then(|| Some(whole.clone()))
    }

    /// Records that the file answered as missing: whatever the cache held of it is of a version
    /// that no longer exists.
    fn store_missing(&mut self, key: &str) {
        self.forget(key);
        self.missing.push_back(key.to_string());
        if self.missing.len() > MISSING_MAX {
            self.missing.pop_front();
        }
    }

    fn forget(&mut self, key: &str) {
        self.missing.retain(|k| k != key);
        if let Some(old) = self.files.remove(key) {
            let bytes = old.whole.iter().chain(old.prefix.iter()).map(|data| data.len() as u64).sum::<u64>()
                + old.blocks.values().map(|data| data.len() as u64).sum::<u64>();
            self.bytes = self.bytes.saturating_sub(bytes);
        }
        self.order.retain(|(old, _)| old != key);
    }

    /// Stores bytes with their cache key, effective response URL and validator, then drops parts
    /// beyond `budget` bytes. A part larger than the budget is not kept. Bytes stored with another
    /// validator than the parts held (another one, one where they had none, or none where they had
    /// one) replace them all, so that the parts of a file never come from responses with different
    /// validators. This is stricter than [`validators_differ`]: a part dropped is only fetched
    /// again, but a server that sends a validator on some responses and none on others makes each
    /// such switch drop the parts held.
    fn store(&mut self, source: CacheSource<'_>, len: u64, slot: Slot, data: Arc<[u8]>, budget: u64) {
        let (key, response_url, crossed_origin, validator) = source;
        if data.len() as u64 > budget {
            return;
        }
        if self
            .files
            .get(key)
            .is_some_and(|file| !same_response_origin(&file.response_url, response_url) || file.validator.as_deref() != validator)
        {
            self.forget(key);
        }
        self.missing.retain(|k| k != key);
        let file = self.files.entry(key.to_string()).or_default();
        file.len = len;
        file.response_url = response_url.to_string();
        file.crossed_origin |= crossed_origin;
        file.validator = validator.map(str::to_owned);
        let old = match slot {
            Slot::Whole => file.whole.replace(data.clone()),
            Slot::Prefix => file.prefix.replace(data.clone()),
            Slot::Block(bs, i) => file.blocks.insert((bs, i), data.clone()),
        };
        match old {
            Some(old) => self.bytes = self.bytes.saturating_sub(old.len() as u64),
            None => self.order.push_back((key.to_string(), slot)),
        }
        self.bytes += data.len() as u64;
        #[cfg(test)]
        if EVICTION_HELD.load(Ordering::SeqCst) {
            return;
        }
        while self.bytes > budget
            && let Some((key, slot)) = self.order.pop_front()
        {
            let Some(file) = self.files.get_mut(&key) else { continue };
            let removed = match slot {
                Slot::Whole => file.whole.take(),
                Slot::Prefix => file.prefix.take(),
                Slot::Block(bs, i) => file.blocks.remove(&(bs, i)),
            };
            self.bytes = self.bytes.saturating_sub(removed.map_or(0, |d| d.len() as u64));
            if file.whole.is_none() && file.prefix.is_none() && file.blocks.is_empty() {
                self.files.remove(&key);
            }
        }
    }
}

/// A remote file read in place: `Read` and `Seek` over HTTP range requests, with a block cache.
///
/// Clones share the cache and connection, each with its own position.
#[derive(Clone)]
pub struct RangeReader {
    shared: Arc<Mutex<Shared>>,
    len: u64,
    pos: u64,
}

impl std::fmt::Debug for RangeReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RangeReader").field("len", &self.len).field("pos", &self.pos).finish_non_exhaustive()
    }
}

/// The requests a parallel fetch has in flight at once, and the pieces its long runs are split
/// into; a fetch of more runs takes some of [`EXTRA_RUNS`] too.
// ponytail: a thread per request slot, spawned per fetch; a pool of request threads if spawning
// ever shows next to a request's latency
const PARALLEL_RUNS: usize = 8;

/// The requests that the fetches of more than [`PARALLEL_RUNS`] runs (a window of a band-separate
/// image: the rows of tiles of each band) have in flight beyond those, all fetches of the process
/// together: many readers at once already fill the link, and each request holds a connection.
const EXTRA_RUNS: usize = 24;

/// The shortest time to a response's headers for the file's URL ([`Client::fastest`]) from which
/// a fetch takes some of [`EXTRA_RUNS`]: below it, starting their threads costs more than the
/// round trips they save.
const EXTRA_RUNS_FROM: Duration = Duration::from_millis(4);

/// How many of [`EXTRA_RUNS`] are taken.
static EXTRA_TAKEN: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Some of [`EXTRA_RUNS`], given back when dropped.
struct ExtraRuns(usize);

impl ExtraRuns {
    /// Takes `wanted` of them, or as many as are left.
    fn take(wanted: usize) -> Self {
        let mut taken = EXTRA_TAKEN.load(Ordering::SeqCst);
        loop {
            let got = wanted.min(EXTRA_RUNS - taken);
            match EXTRA_TAKEN.compare_exchange_weak(taken, taken + got, Ordering::SeqCst, Ordering::SeqCst) {
                Ok(_) => return Self(got),
                Err(now) => taken = now,
            }
        }
    }

    /// Gives back those beyond `most`.
    fn keep(&mut self, most: usize) {
        if self.0 > most {
            EXTRA_TAKEN.fetch_sub(self.0 - most, Ordering::SeqCst);
            self.0 = most;
        }
    }
}

impl Drop for ExtraRuns {
    fn drop(&mut self) {
        EXTRA_TAKEN.fetch_sub(self.0, Ordering::SeqCst);
    }
}

/// The least each piece of a run holds when the run is split into requests fetched in parallel
/// (see [`Shared::fetch_blocks`]), so that a run shorter than twice this stays one request:
/// smaller pieces would cost more in requests than they save in transfer.
const SPLIT_RUN_BYTES: u64 = 1 << 20;

/// A run of consecutive blocks that one request fetches (see [`Shared::fetch_blocks`]).
struct Run {
    /// The run's first block.
    start: u64,
    /// How many of the run's first bytes the file's first bytes (`Shared::prefix`) hold: copied
    /// from there when the run is stored, so that no run holds a copy before.
    held: usize,
    /// The first byte to request, past `last` when `held` covers the run.
    from: u64,
    /// The run's last byte.
    last: u64,
}

impl Run {
    /// Whether the run needs a request: its held bytes do not cover it.
    fn requests(&self) -> bool {
        self.from <= self.last
    }
}

/// The requests of a parallel fetch the threads take in order, at most `places` in flight,
/// until the fetch stops them (see [`Shared::fetch_runs_in_parallel`]).
struct RequestWindow {
    state: Mutex<WindowState>,
    changed: std::sync::Condvar,
    /// Set when the fetch stops: no request is taken, and the clients' retries end.
    cancel: Arc<AtomicBool>,
}

/// Where a [`RequestWindow`] is.
struct WindowState {
    /// The index of the next request to take.
    next: usize,
    /// How many more requests may be taken before one in flight is answered.
    places: usize,
    /// Set once a request failed or a whole file came back: no other is taken, and those in
    /// flight go on.
    closed: bool,
}

/// Stops a [`RequestWindow`] when the thread holding it panics.
struct StopOnPanic<'a>(&'a RequestWindow);

impl Drop for StopOnPanic<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.stop();
        }
    }
}

impl RequestWindow {
    fn new(places: usize) -> Self {
        Self {
            state: Mutex::new(WindowState { next: 0, places, closed: false }),
            changed: std::sync::Condvar::new(),
            cancel: Arc::new(AtomicBool::new(false)),
        }
    }

    /// The next of `requests` once the window has a place for it, or `None` when they are all
    /// taken or the fetch stopped.
    fn take<T: Copy>(&self, requests: &[T]) -> Option<T> {
        let mut state = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            if self.cancel.load(Ordering::SeqCst) || state.closed || state.next >= requests.len() {
                return None;
            }
            if state.places > 0 {
                state.places -= 1;
                state.next += 1;
                return Some(requests[state.next - 1]);
            }
            state = self.changed.wait(state).unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }

    /// Gives back the place of a request answered with its range, or takes no other request
    /// after one that was not: a failure, or a whole file, ends the fetch once stored.
    fn answered(&self, with_range: bool) {
        let mut state = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if with_range {
            state.places += 1;
        } else {
            state.closed = true;
        }
        drop(state);
        self.changed.notify_all();
    }

    /// Lets `more` requests be in flight too.
    fn widen(&self, more: usize) {
        self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner).places += more;
        self.changed.notify_all();
    }

    /// Stops the fetch: no other request is taken, and the retries of those in flight end.
    fn stop(&self) {
        let _state = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        self.cancel.store(true, Ordering::SeqCst);
        self.changed.notify_all();
    }

    fn stop_on_panic(&self) -> StopOnPanic<'_> {
        StopOnPanic(self)
    }
}

/// The bytes of file blocks a process that can use `usable` bytes holds in the caches of its open
/// remote files, shared by them ([`Shared::cache_blocks`], [`Shared::reclaim`]): an eighth of
/// `usable` when that is under 1 GiB (a memory limit, a cgroup's), and a quarter of that for the
/// process-wide cache. Each open file caches up to 64 MiB, so without a limit on all of them 8
/// threads reading ranges of a file larger than its cache held 100 MiB more than one thread did,
/// killing a read under 256 MiB. `None` when memory is no limit.
fn block_budget(usable: Option<u64>) -> Option<u64> {
    usable.filter(|&m| m < 1 << 30).map(|m| m / 8)
}

/// How many remote files are open: the bound [`Shared::cache_blocks`] clamps the files read at
/// once ([`BUDGET_AT_ONCE`]) to.
static OPEN_FILES: AtomicUsize = AtomicUsize::new(0);

/// How a remote file opened under a memory limit uses the limit's block budget, for the
/// budget's other files ([`Shared::reclaim`]): when it was last read and how many blocks it holds.
#[derive(Default)]
struct BudgetUse {
    /// The [`BUDGET_TICK`] of the file's last read.
    last: AtomicU64,
    /// The bytes of the blocks the file held when its last read ended (or when others took some
    /// back): bytes, as files opened with other options cache blocks of other sizes.
    held: AtomicU64,
    /// Whether the file is being read now.
    busy: AtomicBool,
}

/// The files open under a memory limit, each with how it uses the limit's block budget: the
/// files [`Shared::reclaim`] takes blocks back from, least recently read first. A closed file's
/// entry goes at the next file's open, or at a reclaim that takes blocks back.
static BUDGET_FILES: Mutex<Vec<BudgetFile>> = Mutex::new(Vec::new());

/// A file of [`BUDGET_FILES`]: how it uses the budget, and the file while it is open.
type BudgetFile = (Arc<BudgetUse>, std::sync::Weak<Mutex<Shared>>);

/// Counts the reads of files open under a memory limit, so that [`BudgetUse::last`] orders them.
static BUDGET_TICK: AtomicU64 = AtomicU64::new(0);

/// The bytes of the blocks all the files open under a memory limit held when their last reads
/// ended.
static BUDGET_HELD: AtomicU64 = AtomicU64::new(0);

/// How many files open under a memory limit are being read now.
static BUDGET_BUSY: AtomicUsize = AtomicUsize::new(0);

/// The most files open under a memory limit read at once since one was opened with none open:
/// the readers a limit's budget is shared by (on threads that decode as well as fetch), however
/// many more files are open and idle.
static BUDGET_AT_ONCE: AtomicUsize = AtomicUsize::new(0);

/// In a child of `fork`, where only the forking thread is left: the reads of the parent's other
/// threads never end there, so none counts as busy, nor as read at once. Only atomics and the
/// registry's lock, which the fork held and let go ([`hold_for_fork`]), so that it is free.
#[cfg(unix)]
pub(crate) fn budget_after_fork() {
    BUDGET_BUSY.store(0, Ordering::Relaxed);
    BUDGET_AT_ONCE.store(0, Ordering::Relaxed);
    let files = match BUDGET_FILES.try_lock() {
        Ok(files) => Some(files),
        Err(std::sync::TryLockError::Poisoned(poisoned)) => Some(poisoned.into_inner()),
        Err(std::sync::TryLockError::WouldBlock) => None,
    };
    if let Some(files) = files {
        for (usage, _) in files.iter() {
            usage.busy.store(false, Ordering::Relaxed);
        }
    }
}

/// [`BUDGET_FILES`], also after a panic elsewhere poisoned its lock.
fn budget_files() -> std::sync::MutexGuard<'static, Vec<BudgetFile>> {
    crate::par::fork_safe();
    BUDGET_FILES.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// A remote file being read: its reader's lock and, for a file open under a memory limit, its
/// place in the limit's budget ([`BudgetUse`]), updated as the read ends.
struct SharedGuard<'a> {
    guard: std::sync::MutexGuard<'a, Shared>,
}

impl<'a> SharedGuard<'a> {
    fn new(guard: std::sync::MutexGuard<'a, Shared>) -> Self {
        if let Some(usage) = &guard.budget_use {
            usage.last.store(BUDGET_TICK.fetch_add(1, Ordering::Relaxed), Ordering::Relaxed);
            usage.busy.store(true, Ordering::Relaxed);
            let busy = BUDGET_BUSY.fetch_add(1, Ordering::Relaxed) + 1;
            BUDGET_AT_ONCE.fetch_max(busy, Ordering::Relaxed);
        }
        Self { guard }
    }
}

impl std::ops::Deref for SharedGuard<'_> {
    type Target = Shared;
    fn deref(&self) -> &Shared {
        &self.guard
    }
}

impl std::ops::DerefMut for SharedGuard<'_> {
    fn deref_mut(&mut self) -> &mut Shared {
        &mut self.guard
    }
}

impl Drop for SharedGuard<'_> {
    fn drop(&mut self) {
        let Some(usage) = self.guard.budget_use.clone() else { return };
        self.guard.count_held();
        self.guard.reclaim();
        usage.busy.store(false, Ordering::Relaxed);
        // Saturating: a child of `fork` starts with none busy ([`budget_after_fork`]).
        let mut busy = BUDGET_BUSY.load(Ordering::Relaxed);
        while busy > 0 {
            match BUDGET_BUSY.compare_exchange_weak(busy, busy - 1, Ordering::Relaxed, Ordering::Relaxed) {
                Ok(_) => break,
                Err(now) => busy = now,
            }
        }
    }
}

struct Shared {
    client: Client,
    /// The file's key in the process-wide cache.
    key: String,
    /// Byte offset of this view inside the underlying remote object (0 for a whole file).
    base_offset: u64,
    /// Whether this reader views a bounded `/vsisubfile/` slice rather than the whole object.
    is_subfile: bool,
    /// How many times [`clear_cache`] had run when the reader was opened.
    generation: u64,
    len: u64,
    block_size: u64,
    max_blocks: usize,
    /// Under a memory limit, the blocks of the limit's budget ([`block_budget`]), which the files
    /// read at once share ([`Shared::cache_blocks`]).
    memory_blocks: Option<u64>,
    /// Under a memory limit, the bytes of the budget, which the open files' caches hold together
    /// once a read has stored its blocks ([`Shared::reclaim`]).
    memory_bytes: Option<u64>,
    /// The size of the process-wide cache.
    shared_budget: u64,
    /// Under a memory limit, how this file uses the limit's budget, for the other files
    /// ([`BudgetUse`]).
    budget_use: Option<Arc<BudgetUse>>,
    /// The blocks this reader claimed in [`IN_FLIGHT`] for the fetch under way (sorted): those
    /// it stores leave the registry; a gap block another reader claimed stays that reader's.
    claimed: Vec<u64>,
    blocks: HashMap<u64, Arc<[u8]>>,
    /// Cached blocks, oldest first, for eviction.
    order: VecDeque<u64>,
    /// The whole file, when the server ignores range requests.
    whole: Option<Arc<[u8]>>,
    /// The file's first bytes, when the first request was shorter than a block.
    prefix: Option<Arc<[u8]>>,
    /// The blocks the last prefetch asked for, sorted: fetched a batch at a time
    /// ([`Shared::fetch_planned`]), the next batch when a read reaches one not cached. A deque, so
    /// that taking batches from its front does not shift the rest.
    plan: VecDeque<u64>,
    /// Whether the last prefetch's reader reads nothing outside its ranges
    /// ([`RangeReader::prefetch_only`]): its runs, split into pieces fetched in parallel, are cut
    /// at the blocks between the ranges rather than at equal lengths ([`split_span`]).
    plan_only: bool,
    /// The round trip from which the file's runs are each fetched whole rather than split into
    /// pieces fetched together ([`RangeReader::unsplit_from`]); `None`: as
    /// [`HttpOptions::parallel_ranges`] says.
    unsplit_from: Option<Duration>,
    /// Whether the last prefetch's blocks, fetched and already cached, fit in the cache together.
    prefetch_fits: bool,
    response_origin: Option<String>,
    mixed_origins: bool,
    /// The file's validator as the open saw it ([`validator_of`]): from its first response, or
    /// from the process-wide cache when that held its first bytes.
    validator: Option<String>,
    /// The validator of the last response, which the bytes stored from it are cached with.
    response_validator: Option<String>,
    /// Set once a response showed another validator than the open's: the file changed.
    changed: bool,
    /// Distinct response URLs where a validator change was detected (retained even if a later
    /// range request in the same read redirects elsewhere).
    changed_urls: Vec<String>,
}

impl RangeReader {
    /// Opens a remote file with the options from the environment, fetching its first bytes.
    pub fn open(remote: &Remote) -> Result<Self> {
        Self::open_with(remote, HttpOptions::from_env())
    }

    /// Opens a remote file, fetching its first bytes: `FIRST_READ` of them (a block, when
    /// blocks are smaller), or `ingested_bytes_at_open` in whole blocks. A file whose first bytes
    /// the process-wide cache holds is opened without a request; of whole blocks of first bytes,
    /// only those the cache no longer holds are requested.
    pub fn open_with(remote: &Remote, options: HttpOptions) -> Result<Self> {
        Self::open_following(remote, options, Redirects::for_reads())
    }

    /// [`RangeReader::open_with`], every request's redirects followed as `redirects` allows.
    pub(crate) fn open_following(remote: &Remote, options: HttpOptions, redirects: Redirects) -> Result<Self> {
        Self::open_following_capped(remote, options, redirects, None)
    }

    /// Opens a `/vsisubfile/` byte range of a remote object, requesting only bytes within
    /// `[offset, offset + length)` (or `[offset, EOF)` when `length` is `None`; `Some(0)` is an
    /// empty slice).
    pub fn open_subfile(remote: &Remote, offset: u64, length: Option<u64>, options: HttpOptions) -> Result<Self> {
        Self::open_subfile_with_first_read(remote, offset, length, options, Redirects::for_reads(), None, None)
    }

    /// A document read whose cap applies to the initial response and subsequent range bodies.
    fn open_following_capped(remote: &Remote, options: HttpOptions, redirects: Redirects, cap: Option<u64>) -> Result<Self> {
        Self::open_subfile_with_first_read(remote, 0, None, options, redirects, cap, None)
    }

    /// Opens a whole file (`offset == 0, length == None`) or a `/vsisubfile/` byte range.
    /// When `first_read_override` is set, the initial range request asks for that many bytes
    /// (clamped to `length` and `cap`) so small bounded subfiles complete in one request.
    pub(crate) fn open_subfile_with_first_read(
        remote: &Remote,
        offset: u64,
        length: Option<u64>,
        options: HttpOptions,
        redirects: Redirects,
        cap: Option<u64>,
        first_read_override: Option<u64>,
    ) -> Result<Self> {
        // Before any byte is read (see `RangeReader::sharing_key`).
        let generation = CACHE_GENERATION.load(Ordering::Relaxed);
        let limit = length;
        let is_subfile = offset > 0 || limit.is_some();
        let block_size = options.block_size.max(1);
        let max_blocks = (options.cache_size / block_size).max(16) as usize;
        let budget = block_budget(crate::usable_memory());
        let shared_budget = budget.map_or(options.cache_size, |b| options.cache_size.min(b / 4));
        let memory_blocks = budget.map(|b| b / block_size);
        // GDAL_INGESTED_BYTES_AT_OPEN: a whole header in the first request, in whole blocks.
        let mut first_len = first_read_override.map_or_else(
            || options.ingested_bytes_at_open.map_or(FIRST_READ.min(block_size), |n| n.max(block_size).div_ceil(block_size) * block_size),
            |n| n.max(1).min((max_blocks as u64).saturating_mul(block_size)),
        );
        if let Some(limit) = limit {
            first_len = first_len.min(limit.max(1));
        }
        let first_len = cap.map_or(first_len, |cap| first_len.min(cap.max(1)));
        let mut client = Client::new(remote, options);
        client.redirects = redirects;
        client.body_cap = cap;
        client.use_learned_region();
        client.check_asset_request(&client.url.clone())?;
        let file_key = client.cache_key();
        let key = if is_subfile {
            match limit {
                Some(len) => format!("{file_key}\nsubfile:{offset}:{len}"),
                None => format!("{file_key}\nsubfile:{offset}:eof"),
            }
        } else {
            file_key
        };
        OPEN_FILES.fetch_add(1, Ordering::Relaxed);
        let mut shared = Shared {
            client,
            key,
            base_offset: offset,
            is_subfile,
            len: 0,
            block_size,
            max_blocks,
            memory_blocks,
            memory_bytes: budget,
            shared_budget,
            budget_use: memory_blocks.map(|_| Arc::default()),
            claimed: Vec::new(),
            blocks: HashMap::new(),
            order: VecDeque::new(),
            whole: None,
            prefix: None,
            plan: VecDeque::new(),
            plan_only: false,
            unsplit_from: None,
            prefetch_fits: false,
            response_origin: None,
            mixed_origins: false,
            validator: None,
            response_validator: None,
            changed: false,
            changed_urls: Vec::new(),
            generation,
        };
        if limit == Some(0) {
            shared.len = 0;
            shared.whole = Some(Arc::from(&[][..]));
        } else if let Some(missing) = shared.load_cached(first_len) {
            // The blocks of the first bytes that the process-wide cache no longer holds, each run
            // of them in one request.
            shared.fetch_blocks(&missing, 0, false)?;
            // First bytes from the cache with another validator than a response's (one where they
            // had none, or none where they had one) may be of another version: compared exactly,
            // as the cache compares them, and dropped from the cache.
            if !shared.changed && shared.validator != shared.response_validator {
                shared.changed = true;
                file_cache().forget(&shared.key);
            }
        } else {
            let range_end =
                offset.checked_add(first_len - 1).ok_or_else(|| Error::InvalidArgument("subfile byte range overflows u64".into()))?;
            let first = shared.client.fetch(Some((offset, range_end)))?;
            shared.observe_source();
            shared.observe_validator(first.validator.clone());
            match first.status {
                206 => {
                    let total_len = first.total_len.ok_or_else(|| {
                        Error::Http(format!("{}: {}", redact(&shared.client.url), no_total_length(first.content_range.as_deref())))
                    })?;
                    if offset > total_len {
                        return Err(Error::InvalidArgument(format!(
                            "subfile offset {offset} is past the end of '{}' ({total_len} bytes)",
                            redact(&shared.client.url)
                        )));
                    }
                    let avail = total_len - offset;
                    shared.len = limit.map_or(avail, |len| len.min(avail));
                    let mut data = first.data;
                    if data.len() as u64 > shared.len {
                        data.truncate(shared.len as usize);
                    }
                    if shared.len == 0 {
                        shared.store_whole(Arc::from(&[][..]));
                    } else if data.len() as u64 >= shared.len.min(block_size) {
                        shared.store(0, data, true);
                    } else {
                        shared.store_prefix(data.into());
                    }
                }
                200 => {
                    let total_len = first.data.len() as u64;
                    if offset > total_len {
                        return Err(Error::InvalidArgument(format!(
                            "subfile offset {offset} is past the end of '{}' ({total_len} bytes)",
                            redact(&shared.client.url)
                        )));
                    }
                    let avail = total_len - offset;
                    shared.len = limit.map_or(avail, |len| len.min(avail));
                    let data: Arc<[u8]> = if offset == 0 && shared.len == total_len {
                        first.data.into()
                    } else {
                        first.data[offset as usize..(offset + shared.len) as usize].into()
                    };
                    shared.store_whole(data);
                }
                // The range starts past the end: an empty file (at offset 0 or exact EOF), or an
                // out-of-bounds subfile offset.
                status => {
                    if offset > 0 {
                        if first.total_len == Some(offset) {
                            shared.len = 0;
                        } else if let Some(total_len) = first.total_len {
                            return Err(Error::InvalidArgument(format!(
                                "subfile offset {offset} is past the end of '{}' ({total_len} bytes)",
                                redact(&shared.client.url)
                            )));
                        } else {
                            return Err(Error::Http(format!(
                                "{}: subfile offset {offset} is past the end of the file (status {status})",
                                redact(&shared.client.url)
                            )));
                        }
                    } else {
                        shared.len = first.total_len.unwrap_or(0);
                    }
                }
            }
        }
        if shared.client.crossed_origin.load(Ordering::Relaxed) {
            shared.client.check_asset_request(&shared.client.url.clone())?;
        }
        if shared.validator.is_none() {
            shared.validator = shared.response_validator.clone();
        }
        let budget_use = shared.budget_use.clone();
        // The blocks of its first read, fetched or taken from the process-wide cache.
        if budget_use.is_some() {
            shared.count_held();
        }
        let len = shared.len;
        let shared = Arc::new(Mutex::new(shared));
        if let Some(usage) = budget_use {
            let mut files = budget_files();
            if files.iter().all(|(_, file)| file.strong_count() == 0) {
                // The first file of a new set: how many were read at once is counted again.
                BUDGET_AT_ONCE.store(0, Ordering::Relaxed);
            }
            files.retain(|(_, file)| file.strong_count() > 0);
            files.push((usage, Arc::downgrade(&shared)));
            drop(files);
            // The blocks of its first read, over the budget with the others', are taken back from
            // them now, as a read's are (a look, not a read: the file is not marked read).
            shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner).reclaim();
        }
        Ok(Self { len, shared, pos: 0 })
    }

    /// The file's length in bytes.
    pub fn len(&self) -> u64 {
        self.len
    }

    /// Whether the file is empty.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The key under which the open readers of this file share what they decode from it (GRIB
    /// bands, see [`crate::block_cache::Handle::of_remote`]): its key in the process-wide cache
    /// (its URL, and a digest of the credentials, headers, redirects and TLS settings of its
    /// requests), the number of [`clear_cache`] calls before it was opened, and the file's
    /// validator as the open saw it ([`RangeReader::validator`]; empty when the server sent none).
    /// `None` for a reader that may not share them ([`RangeReader::may_share`]), and for one that
    /// a [`clear_cache`] overlapped between its open and this call: its bytes may be older than the
    /// clear. The key is taken once, when the reader is opened: readers opened before a clear keep
    /// sharing with one another after it, and share nothing with readers opened after it, nor with
    /// readers that saw another version of the file.
    #[cfg(feature = "grib")]
    pub(crate) fn sharing_key(&self) -> Option<String> {
        let s = self.peek().ok()?;
        let cleared = CACHE_GENERATION.load(Ordering::Relaxed) != s.generation;
        (Self::shares(&s) && !cleared).then(|| format!("{}\n{}\n{}", s.key, s.generation, s.validator.as_deref().unwrap_or_default()))
    }

    /// The file's validator as the open saw it: the `ETag`, else the `Last-Modified` date, of its
    /// first response (or of the response the process-wide cache took its first bytes from).
    /// `None` when the server sent neither.
    #[cfg(feature = "grib")]
    pub(crate) fn validator(&self) -> Option<String> {
        self.peek().ok().and_then(|s| s.validator.clone())
    }

    /// Whether a response this reader received, at open or since, showed another validator than
    /// its open's ([`RangeReader::validator`]): the file changed on its server, and the bytes it
    /// holds may come from two versions.
    pub(crate) fn changed(&self) -> bool {
        self.peek().is_ok_and(|s| s.changed)
    }

    /// The underlying remote object's key in the process-wide cache: its URL, and a digest of the
    /// credentials, headers, redirects and TLS settings of its requests (without any subfile suffix,
    /// matching [`ObjectFetcher::expect_key`]).
    #[cfg(feature = "grib")]
    pub(crate) fn cache_key(&self) -> Option<String> {
        self.peek().ok().map(|s| s.client.cache_key())
    }

    /// The exact key under which this reader's bytes are stored in the process-wide cache
    /// (including any `/vsisubfile/` byte-range suffix), for [`ObjectFetcher::expect_evict_key`].
    #[cfg(feature = "grib")]
    pub(crate) fn slice_cache_key(&self) -> Option<String> {
        self.peek().ok().map(|s| s.key.clone())
    }

    /// Whether this reader may share what it decodes with the other readers of its file: not once
    /// it reads under a STAC asset read policy, whose consent each of its reads checks, nor once
    /// its responses crossed origins or showed another validator than its open's. Each can happen
    /// after it was opened.
    #[cfg(feature = "grib")]
    pub(crate) fn may_share(&self) -> bool {
        self.peek().is_ok_and(|s| Self::shares(&s))
    }

    #[cfg(feature = "grib")]
    fn shares(s: &Shared) -> bool {
        s.client.asset_policy.is_none() && !s.mixed_origins && !s.changed && !s.client.crossed_origin.load(Ordering::Relaxed)
    }

    /// The consent check a read of this file's cached bytes runs (a STAC asset read policy in
    /// force on the calling thread is adopted, as such a read adopts it), for a read of what was
    /// decoded from them.
    #[cfg(any(feature = "grib", feature = "hdf4"))]
    pub(crate) fn check_consent(&self) -> Result<()> {
        self.peek()?.client.check_cached_consent()
    }

    /// The URL requests go to.
    pub fn url(&self) -> String {
        self.peek().map(|s| s.client.url.clone()).unwrap_or_default()
    }

    /// The response URLs where a validator change was detected (plus the reader's last response
    /// URL after redirects or S3 region discovery, when distinct).
    #[cfg(any(feature = "grib", test))]
    pub(crate) fn changed_urls(&self) -> Vec<String> {
        self.peek()
            .map(|s| {
                let mut urls = s.changed_urls.clone();
                if !s.client.response_url.is_empty() && !urls.contains(&s.client.response_url) {
                    urls.push(s.client.response_url.clone());
                }
                urls
            })
            .unwrap_or_default()
    }

    /// The most blocks a prefetch plans (64 GiB of the default 64 KiB blocks; the ordered set
    /// holding them takes a few times their 8 MiB of indices). Past it, the plan keeps the first
    /// distinct blocks in the order of the ranges given, and the others are fetched as reads
    /// reach them.
    const MAX_PLANNED_BLOCKS: usize = 1 << 20;

    /// Fetches the blocks covering the byte ranges `(offset, length)` that are not cached yet, in as
    /// few requests as it can: runs of missing blocks separated by at most two cached blocks are
    /// fetched together. A plan whose requests (gaps included) fit in the cache beside the cached
    /// blocks the ranges cover is fetched at once, wherever its blocks are in the file, the oldest
    /// blocks the ranges do not cover dropped to make room; a larger one is fetched in batches of
    /// half the cache, the first now and the next ones as reads reach them, so that no block is
    /// evicted before it is read and then fetched again.
    pub fn prefetch(&self, ranges: &[(u64, u64)]) -> io::Result<()> {
        self.prefetch_with(ranges, false)
    }

    /// As [`RangeReader::prefetch`], for a reader that does not read the bytes between `ranges`,
    /// such as the column chunks of a Parquet read: a run its requests join over blocks between
    /// the ranges and split into pieces fetched in parallel is cut at those blocks, and they are
    /// not requested, where an equal split would fetch them for later reads ([`split_span`]); a
    /// later read of them requests them then. It sends no more requests than `prefetch`. Without
    /// parallel range requests ([`HttpOptions::parallel_ranges`]) runs are not split, and it
    /// fetches what `prefetch` does.
    pub(crate) fn prefetch_only(&self, ranges: &[(u64, u64)]) -> io::Result<()> {
        self.prefetch_with(ranges, true)
    }

    fn prefetch_with(&self, ranges: &[(u64, u64)], only: bool) -> io::Result<()> {
        let mut s = self.lock()?;
        if s.whole.is_some() {
            return Ok(());
        }
        s.evict();
        let bs = s.block_size;
        let blocks = ranges
            .iter()
            .filter(|(off, len)| *len > 0 && *off < s.len)
            // Lengths come from file metadata (a TIFF's byte counts), so the end saturates.
            .filter(|(off, len)| s.prefix.as_ref().is_none_or(|p| off.saturating_add(*len) > p.len() as u64))
            .flat_map(|(off, len)| *off / bs..=(off.saturating_add(*len).min(s.len) - 1) / bs)
            .filter(|b| !s.blocks.contains_key(b));
        // A prefetch only saves requests; the plan stays bounded whatever the ranges and the
        // file's length (a byte count past a huge file's end would list every block to its end).
        // Distinct blocks count toward the bound; blocks past it are fetched as reads reach them.
        // The walk over the ranges is bounded too, duplicates included (four times the bound), so
        // that many ranges over the same bytes cannot stall the reader; past it they only lose
        // the prefetch, not data.
        let mut planned = std::collections::BTreeSet::new();
        for b in blocks.take(4 * Self::MAX_PLANNED_BLOCKS) {
            if planned.len() >= Self::MAX_PLANNED_BLOCKS {
                break;
            }
            planned.insert(b);
        }
        let wanted: Vec<u64> = planned.into_iter().collect();
        // A prefetch of cached blocks keeps the plan of an earlier one that is still being read.
        if wanted.is_empty() {
            s.prefetch_fits = true;
            return Ok(());
        }
        s.prefetch_fits = s.make_room(&wanted, ranges);
        s.plan = wanted.into();
        s.plan_only = only;
        let budget = s.fit_budget();
        s.fetch_planned(0, budget)
    }

    /// Whether the last prefetch fetched all it planned in one batch, none left for reads to
    /// reach, its blocks and the cached ones its ranges cover fitting in the cache together:
    /// reads of its ranges, from any clone, then send no request while its blocks stay in
    /// the process-wide block cache (a concurrent read of another file can evict some, which are
    /// then fetched again). The state is shared by every clone, so another clone's prefetch
    /// between a read's own prefetch and this call decides the answer; a read that then decodes
    /// on the workers without its blocks fetches the missing ones itself, so only its request
    /// count, not its values, depends on that.
    pub(crate) fn prefetched_whole(&self) -> bool {
        self.peek().is_ok_and(|s| s.plan.is_empty() && s.prefetch_fits)
    }

    /// Fetches each of the file's runs whole, in one request, rather than split into pieces
    /// fetched together ([`HttpOptions::parallel_ranges`]), while the shortest time to a
    /// response's headers for the file's URL (a round trip and the server's time on an open
    /// connection) is `round_trip` or more; separate runs are still requested together. It is
    /// checked before each fetch; before a response came, and over a faster link, runs are split
    /// as the options say.
    pub(crate) fn unsplit_from(&self, round_trip: Duration) {
        if let Ok(mut s) = self.peek() {
            s.unsplit_from = Some(round_trip);
        }
    }

    /// Whether the byte at `offset` is in this reader's cache, so that reading it sends no
    /// request.
    pub(crate) fn is_cached(&self, offset: u64) -> bool {
        self.peek().is_ok_and(|s| {
            s.whole.is_some()
                || s.prefix.as_ref().is_some_and(|p| offset < p.len() as u64)
                || s.blocks.contains_key(&(offset / s.block_size))
        })
    }

    /// Streams the whole reader (or subfile slice) into `out` in as few requests as possible.
    pub(crate) fn copy_to(&self, out: &mut dyn io::Write) -> Result<()> {
        self.lock()?.copy_to(out)
    }

    /// Streams the reader from byte `from` to its end into `out`: the bytes held from there, then
    /// the rest in one request.
    pub(crate) fn copy_from(&self, from: u64, out: &mut dyn io::Write) -> Result<()> {
        self.lock()?.copy_from(from, out)
    }

    /// The reader's state for a read: under a memory limit, the read counts toward the files read
    /// at once and as the file's last read ([`SharedGuard`]).
    fn lock(&self) -> io::Result<SharedGuard<'_>> {
        self.peek().map(SharedGuard::new)
    }

    /// The reader's state for a look at it that reads nothing (its URL, validator, plan or cached
    /// bytes): it counts as no read of the file.
    fn peek(&self) -> io::Result<std::sync::MutexGuard<'_, Shared>> {
        self.shared.lock().map_err(|_| io::Error::other("the HTTP block cache is poisoned"))
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        OPEN_FILES.fetch_sub(1, Ordering::Relaxed);
        if let Some(usage) = &self.budget_use {
            BUDGET_HELD.fetch_sub(usage.held.swap(0, Ordering::Relaxed), Ordering::Relaxed);
        }
    }
}

/// The blocks of `bs` bytes that `ranges` (offset, length) cover, as sorted, separate (first, last)
/// spans, for [`in_spans`]: a prefetch may have thousands of ranges and the cache thousands of blocks,
/// too many pairs to compare.
fn block_spans(ranges: &[(u64, u64)], bs: u64) -> Vec<(u64, u64)> {
    let mut spans: Vec<(u64, u64)> =
        ranges.iter().filter(|r| r.1 > 0).map(|&(off, len)| (off / bs, (off.saturating_add(len) - 1) / bs)).collect();
    spans.sort_unstable();
    spans.dedup_by(|next, kept| {
        let joins = next.0 <= kept.1;
        if joins {
            kept.1 = kept.1.max(next.1);
        }
        joins
    });
    spans
}

/// Whether block `b` is in one of the `spans` of [`block_spans`].
fn in_spans(spans: &[(u64, u64)], b: u64) -> bool {
    spans[..spans.partition_point(|s| s.0 <= b)].last().is_some_and(|s| b <= s.1)
}

impl Shared {
    /// The blocks this reader's cache holds at most: its size, or under a memory limit its share
    /// of the open files' budget when that is less (never under 16 blocks), shared by the files
    /// read at once ([`BUDGET_AT_ONCE`]), not by all those open: the others give their blocks back
    /// as it reads ([`Shared::reclaim`]). A file read alone has the whole budget (a scan of a large
    /// file reads best with a large cache), as long as no files were read at once since the first
    /// of the open ones was opened: the count is the most read at once until all of them close.
    /// With others read at once each is counted twice but the
    /// first, as readers on other threads decode as well as fetch, so that together they cache
    /// less as they are more (all of it for one, half of it for many).
    fn cache_blocks(&self) -> usize {
        let open = OPEN_FILES.load(Ordering::Relaxed).max(1);
        let at_once = BUDGET_AT_ONCE.load(Ordering::Relaxed).clamp(1, open) as u64;
        let share = self.memory_blocks.map_or(usize::MAX, |b| (b / (2 * at_once - 1)).max(16) as usize);
        self.max_blocks.min(share)
    }

    /// Takes the bytes of the blocks this file holds into the count of its memory limit's budget.
    fn count_held(&self) {
        if let Some(usage) = &self.budget_use {
            let held = self.blocks.len() as u64 * self.block_size;
            let was = usage.held.swap(held, Ordering::Relaxed);
            if held >= was {
                BUDGET_HELD.fetch_add(held - was, Ordering::Relaxed);
            } else {
                BUDGET_HELD.fetch_sub(was - held, Ordering::Relaxed);
            }
        }
    }

    /// Under a memory limit, counts the blocks this file holds as it stores them and takes the
    /// excess over the budget back from the others ([`Shared::reclaim`]), during a read and not
    /// only once it ends, so that a read of many blocks does not hold them besides the others'.
    fn charge(&mut self) {
        if self.budget_use.is_some() {
            self.count_held();
            self.reclaim();
        }
    }

    /// Drops this file's oldest blocks until they make `bytes` (or it holds none) for another file
    /// of its memory limit's budget.
    fn give_back(&mut self, bytes: u64) {
        let mut dropped = 0;
        while dropped < bytes
            && let Some(old) = self.order.pop_front()
        {
            if self.blocks.remove(&old).is_some() {
                dropped += self.block_size;
            }
        }
        self.count_held();
    }

    /// Under a memory limit, once a read (an open's too) leaves the open files holding more blocks than
    /// the limit's budget, takes the excess back from the files read least recently, oldest blocks
    /// first, so that the files being read cache their share however many more are open (a stack
    /// of hundreds of COGs, read a few at a time). The files read most recently of all, as many as
    /// were read at once (this one among them), keep up to their share, and give back what they
    /// hold over it after the others. A file being read now keeps all it holds: its lock is only
    /// tried, never waited for.
    fn reclaim(&self) {
        let (Some(budget), Some(mine)) = (self.memory_bytes, &self.budget_use) else { return };
        let over = || BUDGET_HELD.load(Ordering::Relaxed).saturating_sub(budget);
        if over() == 0 {
            return;
        }
        // The registry stays locked until the files have given back, so that files reclaiming at
        // once do not each take the same excess; it is only tried on the others' locks, never waited.
        let mut files = budget_files();
        files.retain(|(_, file)| file.strong_count() > 0);
        let mut others: Vec<(u64, &BudgetFile)> =
            files.iter().filter(|(usage, _)| !Arc::ptr_eq(usage, mine)).map(|f| (f.0.last.load(Ordering::Relaxed), f)).collect();
        // The most recently read of all the others keep their share, busy or holding nothing as
        // they may be; of the rest, the idle files that hold blocks give back, least recently read
        // first, and then those recent ones the blocks they hold over their share (one read alone
        // before the others began may hold all the budget).
        others.sort_unstable_by_key(|&(last, _)| last);
        let keep = BUDGET_AT_ONCE.load(Ordering::Relaxed).saturating_sub(1);
        let split = others.len().saturating_sub(keep);
        let (older, recent) = others.split_at(split);
        for (keeps_share, files) in [(false, older), (true, recent)] {
            for &(last, (usage, file)) in files {
                let excess = over();
                if excess == 0 {
                    return;
                }
                if usage.busy.load(Ordering::Relaxed) || usage.held.load(Ordering::Relaxed) == 0 {
                    continue;
                }
                let Some(file) = file.upgrade() else { continue };
                let Ok(mut other) = file.try_lock() else { continue };
                // A file read again since it was chosen is now among the most recent: it keeps its blocks.
                if usage.last.load(Ordering::Relaxed) != last {
                    continue;
                }
                let share = if keeps_share { other.cache_blocks() as u64 * other.block_size } else { 0 };
                let above = usage.held.load(Ordering::Relaxed).saturating_sub(share);
                if above > 0 {
                    other.give_back(excess.min(above));
                }
            }
        }
    }

    /// Cached blocks between two runs of missing ones that a request fetches again to join them.
    const PLAN_GAP: u64 = 2;

    /// Takes the file's length and its first `first_len` bytes from the process-wide cache, when
    /// it holds the file. A first read shorter than a block (the default one) is taken only when
    /// the cache holds all of it, in the whole file, its prefix or its first block: otherwise it
    /// is requested as a first read is. A first read of whole blocks (`ingested_bytes_at_open`)
    /// is taken block by block. Returns the blocks of the first bytes the cache no longer holds,
    /// or `None` when the first read is to be requested.
    fn load_cached(&mut self, first_len: u64) -> Option<Vec<u64>> {
        let cache = file_cache();
        let file = cache.files.get(&self.key)?;
        let end = first_len.min(file.len);
        let prefix = file.prefix.as_ref().map_or(0, |p| p.len() as u64);
        let first_block = file.blocks.get(&(self.block_size, 0)).map_or(0, |b| b.len() as u64);
        if file.whole.is_none() && first_len < self.block_size && prefix.max(first_block) < end {
            return None;
        }
        self.len = file.len;
        self.whole = file.whole.clone();
        self.prefix = file.prefix.clone();
        self.validator = file.validator.clone();
        self.response_validator = file.validator.clone();
        if self.whole.is_some() || self.prefix.is_some() {
            self.client.response_url = file.response_url.clone();
            self.response_origin = Some(origin(&file.response_url).to_string());
            self.client.restore_redirect_history(file.crossed_origin);
            self.client.observe_response(&file.response_url);
        }
        if self.whole.is_some() || end <= prefix {
            return Some(Vec::new());
        }
        let mut missing = Vec::new();
        for b in 0..end.div_ceil(self.block_size) {
            match file.blocks.get(&(self.block_size, b)) {
                Some(block) => {
                    if self.blocks.insert(b, block.clone()).is_none() {
                        self.order.push_back(b);
                    }
                }
                None => missing.push(b),
            }
        }
        if !self.blocks.is_empty() {
            self.client.response_url = file.response_url.clone();
            self.response_origin = Some(origin(&file.response_url).to_string());
            self.client.restore_redirect_history(file.crossed_origin);
            self.client.observe_response(&file.response_url);
        }
        Some(missing)
    }

    /// Where the bytes this reader stores in the process-wide cache came from.
    fn source(&self) -> CacheSource<'_> {
        (&self.key, &self.client.response_url, self.client.crossed_origin.load(Ordering::Relaxed), self.response_validator.as_deref())
    }

    /// Takes the validator of a response: the bytes stored from it are cached with it, and one
    /// other than the open's shows that the file changed (see [`RangeReader::may_share`]).
    fn observe_validator(&mut self, validator: Option<String>) {
        // A validator is only compared with one from the same origin.
        if origin(&self.client.response_url) != origin(&self.client.url) {
            return;
        }
        // When a change is seen, what the cache holds of the file is of the older version,
        // or of both: dropped, and the response URL is retained for invalidation even if a later
        // request in the same read redirects elsewhere.
        if validators_differ(self.validator.as_deref(), validator.as_deref()) {
            if !self.changed {
                self.changed = true;
                file_cache().forget(&self.key);
            }
            if !self.client.response_url.is_empty() && !self.changed_urls.contains(&self.client.response_url) {
                self.changed_urls.push(self.client.response_url.clone());
            }
        }
        // A response without a validator stores its bytes with none, which drops parts cached
        // with one: they may be of another version.
        self.response_validator = validator;
    }

    fn observe_source(&mut self) {
        let received = origin(&self.client.response_url);
        if self.response_origin.as_deref().is_some_and(|expected| !same_response_origin(expected, received)) {
            self.mixed_origins = true;
            file_cache().forget(&self.key);
        }
        self.response_origin.get_or_insert_with(|| received.to_string());
    }

    /// Takes block `b` from the process-wide cache. Returns whether it held it.
    fn load_cached_block(&mut self, b: u64) -> bool {
        let data = file_cache()
            .files
            .get(&self.key)
            .filter(|file| self.response_origin.as_deref().is_none_or(|expected| same_response_origin(expected, &file.response_url)))
            // Not a block of another version of the file than the one this reader opened.
            .filter(|file| file.validator == self.validator)
            .and_then(|f| f.blocks.get(&(self.block_size, b)).map(|data| (data.clone(), f.crossed_origin)));
        match data {
            Some((d, crossed_origin)) => {
                self.client.restore_redirect_history(crossed_origin);
                if crossed_origin && self.client.check_asset_request(&self.client.url.clone()).is_err() {
                    // The fetch path reports the same refusal before sending a request.
                    return false;
                }
                if self.blocks.insert(b, d).is_none() {
                    self.order.push_back(b);
                }
                self.charge();
                true
            }
            None => false,
        }
    }

    fn store_whole(&mut self, data: Arc<[u8]>) {
        if !self.mixed_origins {
            file_cache().store(self.source(), self.len, Slot::Whole, data.clone(), self.shared_budget);
        }
        self.whole = Some(data);
    }

    fn store_prefix(&mut self, data: Arc<[u8]>) {
        if !self.mixed_origins {
            file_cache().store(self.source(), self.len, Slot::Prefix, data.clone(), self.shared_budget);
        }
        self.prefix = Some(data);
    }

    /// Whether block `b`, after block `last` (`b > last`), is fetched by the same request: at
    /// most `gap` cached blocks lie between them. The planner and the fetcher both count runs by it.
    fn joins(last: u64, b: u64, gap: u64) -> bool {
        b - last <= gap + 1
    }

    /// The blocks a prefetch's requests fetch for block `b` after the plan's block `last`: the
    /// gap before `b` and `b` itself when `b` joins `last`'s request, else `b` alone.
    /// fetched_blocks and fetch_planned count by it, so that room made is the room a batch takes.
    fn added_blocks(last: Option<u64>, b: u64) -> u64 {
        match last {
            Some(last) if Self::joins(last, b, Self::PLAN_GAP) => b - last,
            _ => 1,
        }
    }

    /// The blocks the requests for `plan` (sorted) fetch, the gaps merged into them included.
    fn fetched_blocks(plan: &[u64]) -> u64 {
        debug_assert!(plan.is_sorted(), "a plan is sorted");
        let mut last = None;
        plan.iter()
            .map(|&b| {
                let n = Self::added_blocks(last, b);
                last = Some(b);
                n
            })
            .sum()
    }

    /// A batch of a prefetch after its first, and the least a first batch may take: half the
    /// cache's blocks, so that the batch being read stays while the next one is fetched.
    fn half_cache(&self) -> u64 {
        (self.cache_blocks() / 2).max(1) as u64
    }

    /// The most blocks a prefetch's whole plan may fetch to be fetched in one batch: the room
    /// left in the cache, never less than half the cache, so that the cache holds at most its
    /// size and a half while the batch is stored.
    fn fit_budget(&self) -> u64 {
        (self.cache_blocks().saturating_sub(self.blocks.len()) as u64).max(self.half_cache())
    }

    /// Before a prefetch whose plan fits in the cache beside the cached blocks its `ranges`
    /// cover: drops the oldest blocks the ranges do not cover until the plan fits, so that a
    /// long-lived reader whose cache is full still fetches the plan in one batch. Blocks the
    /// ranges cover stay; those the scan reaches move to the newest end, to be read before they
    /// would be evicted. When the plan cannot fit beside them, nothing is dropped for nothing.
    /// The plan counts as its requests' blocks, the cached gaps they fetch again included (at
    /// most `PLAN_GAP` a join): they are held while the responses are stored, and fetch_planned's
    /// budget counts them the same way, so the plan made room for is fetched in one batch.
    /// Returns whether the plan fits.
    fn make_room(&mut self, plan: &[u64], ranges: &[(u64, u64)]) -> bool {
        let need = Self::fetched_blocks(plan) as usize;
        // Before the spans, which take as much memory as the ranges.
        if need > self.cache_blocks() {
            return false;
        }
        let spans = block_spans(ranges, self.block_size);
        let covered = |b: u64| in_spans(&spans, b);
        if need + self.blocks.keys().filter(|&&b| covered(b)).count() > self.cache_blocks() {
            return false;
        }
        let mut kept = Vec::new();
        while self.blocks.len() + need > self.cache_blocks()
            && let Some(old) = self.order.pop_front()
        {
            if covered(old) {
                kept.push(old);
            } else {
                self.blocks.remove(&old);
            }
        }
        self.order.extend(kept);
        true
    }

    /// Drops the oldest blocks until the cache is within its size. Called before a read or a
    /// prefetch, never during one, so that the blocks being read stay.
    fn evict(&mut self) {
        while self.order.len() > self.cache_blocks()
            && let Some(old) = self.order.pop_front()
        {
            self.blocks.remove(&old);
        }
    }

    /// Fetches the next batch of the prefetch's blocks from its `from`th, those not cached: the
    /// whole plan when its requests fetch at most `budget` blocks ([`Shared::fit_budget`] for a
    /// prefetch's first batch, [`Shared::half_cache`] after; a smaller budget counts as half the
    /// cache), as no batch follows; otherwise a batch of half the cache, even when `budget` is
    /// larger, so that the batch being read stays while the next one is fetched. A batch counts
    /// the blocks its requests fetch, the gaps merged into them included, not the bytes between
    /// them: the rows of tiles of a window, far apart in the file, are fetched together. They
    /// leave the plan, so that a block read again once evicted is fetched alone.
    fn fetch_planned(&mut self, from: usize, budget: u64) -> io::Result<()> {
        let half = self.half_cache();
        let budget = budget.max(half);
        let (mut next, mut fetched, mut to) = (Vec::<u64>::new(), 0u64, from);
        // Where the first half-cache batch ends: (plan index, blocks of `next`).
        let mut half_batch = None;
        while let Some(&b) = self.plan.get(to) {
            if !self.blocks.contains_key(&b) {
                fetched += Self::added_blocks(next.last().copied(), b);
                if fetched > half && half_batch.is_none() {
                    half_batch = Some((to, next.len()));
                }
                if fetched > budget {
                    break;
                }
                next.push(b);
            }
            to += 1;
        }
        // A plan over its budget passed half the cache first (the budget is at least that).
        debug_assert!(fetched <= budget || half_batch.is_some(), "a plan over its budget has a half-cache batch");
        if fetched > budget
            && let Some((end, blocks)) = half_batch
        {
            to = end;
            next.truncate(blocks);
        }
        self.plan.drain(from..to);
        let only = self.plan_only;
        self.fetch_blocks(&next, Self::PLAN_GAP, only)
    }

    /// Stores `data` from block `first_block` in this reader's cache and, when `publish`, in the
    /// process-wide one.
    fn store(&mut self, first_block: u64, data: Vec<u8>, publish: bool) {
        let bs = self.block_size as usize;
        let stored = first_block..first_block + data.len().div_ceil(bs) as u64;
        let mut cache = file_cache();
        for (i, chunk) in data.chunks(bs).enumerate() {
            let b = first_block + i as u64;
            let chunk: Arc<[u8]> = chunk.into();
            if publish && !self.mixed_origins {
                cache.store(self.source(), self.len, Slot::Block(self.block_size, b), chunk.clone(), self.shared_budget);
            }
            if self.blocks.insert(b, chunk).is_none() {
                self.order.push_back(b);
            }
        }
        drop(cache);
        // Readers waiting for these blocks take them now, not when the whole fetch ends.
        if !self.mixed_origins && !self.claimed.is_empty() {
            let landed: Vec<u64> = stored.filter(|b| self.claimed.binary_search(b).is_ok()).collect();
            self.claimed.retain(|b| landed.binary_search(b).is_err());
            release_in_flight(&self.key, self.block_size, landed);
        }
        self.charge();
    }

    /// Whether this fetch splits its long runs into pieces fetched together: with parallel range
    /// requests ([`HttpOptions::parallel_ranges`]), but not while the link's round trip is
    /// [`Shared::unsplit_from`] or more ([`RangeReader::unsplit_from`]). The round trip is the
    /// shortest yet, so a later faster response splits the fetches after it again.
    fn split_runs(&self) -> bool {
        let fastest = self.client.fastest.load(Ordering::Relaxed);
        self.client.options.parallel_ranges
            && !(fastest != u64::MAX && self.unsplit_from.is_some_and(|t| u128::from(fastest) >= t.as_micros()))
    }

    /// Fetches the given blocks (sorted, not cached), merging runs separated by at most `gap`
    /// blocks into one request. Blocks the process-wide cache holds are taken from it, and bytes
    /// the first request returned are not asked again. Separate runs are requested in parallel
    /// (see [`HttpOptions::parallel_ranges`] and [`Shared::fetch_runs_in_parallel`]), and stored
    /// in order as if fetched one after another.
    ///
    /// Blocks another reader of the file is fetching are not requested again: they are waited
    /// for once this reader's own requests are answered, then taken from the process-wide cache
    /// (fetched here after all if it does not hold them, as when that fetch failed).
    fn fetch_blocks(&mut self, blocks: &[u64], gap: u64, only: bool) -> io::Result<()> {
        let blocks: Vec<u64> = blocks.iter().copied().filter(|&b| !self.load_cached_block(b)).collect();
        // A reader whose responses came from several origins keeps them out of the cache.
        // Nor is a block kept when the cache's budget is smaller: a waiter would find nothing.
        if self.mixed_origins || blocks.is_empty() || self.shared_budget < self.block_size {
            return self.fetch_blocks_now(&blocks, gap, only);
        }
        // Runs of the blocks, as `fetch_blocks_now` forms them. A run other readers are fetching
        // whole is left to them. Any other run is fetched here whole, as without them, so that
        // sharing never splits a request in two (scattered reads, such as many threads' pages,
        // would otherwise send more and shorter requests, and wait between them). Only the runs
        // whose requests surely go out at once (the first PARALLEL_RUNS, or one) are claimed: a
        // reader waits only for requests under way, never for runs queued behind another reader's.
        // The runs a fetch sends with places of EXTRA_RUNS are not claimed, as whether it gets any
        // is known only once it starts: another reader may request them too.
        let mut runs = Vec::new();
        let mut start = 0;
        while start < blocks.len() {
            let mut end = start + 1;
            while end < blocks.len() && Self::joins(blocks[end - 1], blocks[end], gap) {
                end += 1;
            }
            runs.push(&blocks[start..end]);
            start = end;
        }
        let (mut fetch, mut others, mut mine) = (Vec::new(), Vec::new(), Vec::new());
        {
            let mut flight = in_flight();
            let fetching = flight.files.entry(self.key.clone()).or_default();
            let at_once = if self.client.options.parallel_ranges { PARALLEL_RUNS } else { 1 };
            let mut sent = 0;
            for run in runs {
                if run.iter().all(|&b| fetching.contains(&(self.block_size, b))) {
                    others.extend_from_slice(run);
                    continue;
                }
                fetch.extend_from_slice(run);
                if sent < at_once {
                    sent += 1;
                    mine.extend(run.iter().copied().filter(|&b| fetching.insert((self.block_size, b))));
                }
            }
            if fetching.is_empty() {
                flight.files.remove(&self.key);
            }
        }
        let mut claim = Claim { key: self.key.clone(), block_size: self.block_size, blocks: mine };
        self.claimed.clone_from(&claim.blocks);
        let fetched = self.fetch_blocks_now(&fetch, gap, only);
        // The claim keeps only the blocks that did not land: those that did left the registry
        // then, and may since be another reader's claim.
        claim.blocks = std::mem::take(&mut self.claimed);
        // Released before waiting, so that two readers never wait for each other.
        drop(claim);
        fetched?;
        if others.is_empty() || self.whole.is_some() {
            return Ok(());
        }
        // A wait ends by the reader's own timeout at the latest, or after WAIT_IN_FLIGHT without
        // one (a request may stall); the reader then requests the bytes itself.
        let wait = self.client.options.timeout.unwrap_or(WAIT_IN_FLIGHT);
        wait_in_flight(&self.key, self.block_size, &others, wait)?;
        let missing: Vec<u64> = others.into_iter().filter(|&b| !self.blocks.contains_key(&b) && !self.load_cached_block(b)).collect();
        // Requested again only once: a reader never waits twice.
        self.fetch_blocks_now(&missing, gap, only)
    }

    /// Fetches the given blocks (sorted, not cached) as [`Shared::fetch_blocks`] does, whether or
    /// not other readers of the file are fetching them.
    fn fetch_blocks_now(&mut self, blocks: &[u64], gap: u64, only: bool) -> io::Result<()> {
        // Runs of consecutive missing blocks (or separated by at most `gap` cached ones).
        let mut spans = Vec::new();
        let mut i = 0;
        while i < blocks.len() {
            let start = blocks[i];
            let mut end = start;
            while i + 1 < blocks.len() && Self::joins(end, blocks[i + 1], gap) {
                i += 1;
                end = blocks[i];
            }
            i += 1;
            spans.push((start, end));
        }
        // Fetched in parallel, a long run is split into near-equal pieces fetched together, as a
        // server sends each response at the pace of one connection. The fetch's runs share the
        // request slots: up to 8 runs take one slot each and share the others by length (the
        // slots a floor share leaves go to the largest remainders), so that several long runs
        // (the rows of tiles of a window) fill the slots once rather than queue pieces behind
        // each other, each a round trip more. Each piece holds SPLIT_RUN_BYTES at least: a run
        // under twice that stays whole, and its share's other slots stay idle. More than 8 runs
        // are a piece each at least, through the 8 slots. With `only` (a reader that does not
        // read the blocks between those wanted), a run joined over such blocks is cut at them
        // where they lie within a quarter piece of a cut, and they are not requested
        // ([`split_span`]): each of a piece's two cuts may move a quarter piece into it, so a
        // piece then holds about half SPLIT_RUN_BYTES at least. Otherwise they are fetched for
        // later reads (a GeoPackage scan reads them).
        if self.split_runs() {
            let slots = PARALLEL_RUNS as u64;
            // A span the file's first bytes hold whole needs no request: it is left out of the
            // shares, and its share of 1 only makes it one piece, which requests nothing.
            let span_held = |end: u64| self.prefix.as_ref().is_some_and(|p| p.len() as u64 >= ((end + 1) * self.block_size).min(self.len));
            let held: Vec<bool> = spans.iter().map(|&(_, end)| span_held(end)).collect();
            let lens: Vec<u64> = spans.iter().zip(&held).filter(|(_, h)| !**h).map(|((start, end), _)| end - start + 1).collect();
            let mut by_len = slot_shares(&lens, slots).into_iter();
            let shares: Vec<u64> = held.iter().map(|&h| if h { 1 } else { by_len.next().unwrap_or(1) }).collect();
            let least = SPLIT_RUN_BYTES.div_ceil(self.block_size).max(1);
            spans = spans
                .into_iter()
                .zip(shares)
                .flat_map(|((start, end), share)| {
                    let pieces = ((end - start + 1) / least).min(share).clamp(1, slots);
                    split_span(if only { blocks } else { &[] }, start, end, pieces)
                })
                .collect();
        }
        let mut runs = Vec::new();
        for (start, end) in spans {
            let first = start * self.block_size;
            let last = ((end + 1) * self.block_size).min(self.len) - 1;
            // The first bytes, already held, start the run when it starts the file.
            let held = match &self.prefix {
                Some(p) if (first as usize) < p.len() => p.len().min(last as usize + 1) - first as usize,
                _ => 0,
            };
            let from = first + held as u64;
            runs.push(Run { start, held, from, last });
        }
        if runs.iter().filter(|run| run.requests()).count() > 1 && self.client.options.parallel_ranges {
            return self.fetch_runs_in_parallel(runs);
        }
        self.fetch_runs_serially(runs)
    }

    /// Fetches and stores `runs` one after another.
    fn fetch_runs_serially(&mut self, runs: Vec<Run>) -> io::Result<()> {
        let base = self.base_offset;
        for run in runs {
            let fetched = run.requests().then(|| self.client.fetch(Some((base + run.from, base + run.last))));
            if self.store_run(run, fetched)? {
                break;
            }
        }
        Ok(())
    }

    /// Fetches `runs` with up to [`PARALLEL_RUNS`] requests in flight, and those of [`EXTRA_RUNS`]
    /// it gets when there are more runs and the file's fastest response took
    /// [`EXTRA_RUNS_FROM`] or more (or none came yet), each sent by a thread of its own through a
    /// copy of the client (and a connection of the shared pool), with the caller's options and
    /// STAC asset policy. A new request starts as soon as one is answered, so a slow response
    /// holds up its own run, not the requests after it; the runs are stored in order, each as
    /// soon as it and the runs before it are in. Responses wait for those before them outside the
    /// cache: a fetch's runs hold at most one batch of [`Shared::fetch_planned`] (the cache's room
    /// left, or half the cache), so the cache holds at most its size and a half while they are
    /// stored.
    ///
    /// A failed run (or a whole file a server sent instead) ends the fetch as the serial one
    /// would: no request starts after it, and those in flight are abandoned, their retries
    /// cancelled and a wait for a response ended within [`CANCEL_POLL`] (see [`CANCEL_READS`]).
    /// No request outlives the fetch.
    fn fetch_runs_in_parallel(&mut self, runs: Vec<Run>) -> io::Result<()> {
        // (index of the run, first byte, last byte) of each request
        let base = self.base_offset;
        let requests: Vec<(usize, u64, u64)> =
            runs.iter().enumerate().filter(|(_, run)| run.requests()).map(|(i, run)| (i, base + run.from, base + run.last)).collect();
        let context = crate::stac::AssetReadContext::capture(crate::stac::AssetReadPolicy::current());
        let window = RequestWindow::new(PARALLEL_RUNS);
        let cancellation = ReadCancellation::capture_with(window.cancel.clone());
        let (sender, responses) = std::sync::mpsc::channel::<(usize, Client, Result<Fetched>)>();
        crate::par::with_waiting_workers(window.cancel.clone(), |parallel| {
            if !parallel {
                return self.fetch_runs_serially(runs);
            }
            // Also cover the caller if the OS refuses every worker and we fall back to serial.
            let _cancellation = cancellation.enter();
            let slow = u128::from(self.client.fastest.load(Ordering::Relaxed)) >= EXTRA_RUNS_FROM.as_micros();
            let mut extra = ExtraRuns::take(if slow { requests.len().saturating_sub(PARALLEL_RUNS) } else { 0 });
            window.widen(extra.0);
            std::thread::scope(|scope| {
                let mut threads = 0;
                for _ in 0..(PARALLEL_RUNS + extra.0).min(requests.len()) {
                    let (sender, window, context, requests, cancellation) = (sender.clone(), &window, &context, &requests, &cancellation);
                    let mut client = self.client.clone();
                    client.cancel = Some(window.cancel.clone());
                    let spawned = std::thread::Builder::new().name("terrio-range".into()).spawn_scoped(scope, move || {
                        // A panicking request stops the others, so that the fetch ends.
                        let _stop = window.stop_on_panic();
                        // A response in flight is abandoned too when the fetch stops.
                        let _cancellation = cancellation.enter();
                        while let Some((run, from, last)) = window.take(requests) {
                            let fetched = context.enter().and_then(|_scope| client.fetch(Some((from, last))));
                            // The range in full, as storing takes it; anything else closes the
                            // window before it is stored.
                            let with_range = matches!(&fetched, Ok(f) if f.status == 206 && f.data.len() as u64 == last - from + 1);
                            window.answered(with_range);
                            // A copy of the client for the storing thread to take back (its URLs and
                            // S3 state): a small cost next to the request's.
                            if sender.send((run, client.clone(), fetched)).is_err() {
                                break;
                            }
                        }
                    });
                    // A thread that cannot be had: the others send the requests.
                    threads += usize::from(spawned.is_ok());
                }
                drop(sender);
                // The places of threads the OS refused go back to the other fetches, all of them
                // when this one falls back to serial.
                extra.keep(threads.saturating_sub(PARALLEL_RUNS));
                if threads == 0 {
                    return self.fetch_runs_serially(runs);
                }
                // A panic here stops the threads too, which would otherwise wait for a place.
                let _stop = window.stop_on_panic();
                let result = self.store_runs_in_order(runs, &responses, &window);
                // Threads still sending a request take no other and end with it, joined here.
                window.stop();
                result
            })
        })
    }

    /// Stores `runs` in order as their `responses` come in. See [`Shared::fetch_runs_in_parallel`].
    fn store_runs_in_order(
        &mut self,
        runs: Vec<Run>,
        responses: &std::sync::mpsc::Receiver<(usize, Client, Result<Fetched>)>,
        window: &RequestWindow,
    ) -> io::Result<()> {
        let mut arrived = HashMap::new();
        for (i, run) in runs.into_iter().enumerate() {
            let fetched = if run.requests() {
                let (client, fetched) = loop {
                    if let Some(response) = arrived.remove(&i) {
                        break response;
                    }
                    let (at, client, fetched) = responses.recv().map_err(|_| {
                        let reason = if window.cancel.load(Ordering::SeqCst) { "request cancelled" } else { "a request thread ended" };
                        io::Error::other(format!("{}: {reason}", redact(&self.client.url)))
                    })?;
                    arrived.insert(at, (client, fetched));
                };
                // the client of the last run in order is kept, as serially (its response URL)
                self.client.adopt(client);
                Some(fetched)
            } else {
                None
            };
            if self.store_run(run, fetched)? {
                return Ok(());
            }
        }
        Ok(())
    }

    /// Stores `run`: its held bytes, then the response for the rest (`None` when the held bytes
    /// cover it). Returns whether the server sent the whole file instead, which is then stored and
    /// ends the fetch.
    fn store_run(&mut self, run: Run, fetched: Option<Result<Fetched>>) -> io::Result<bool> {
        let Run { start, held, from, last } = run;
        let first = (start * self.block_size) as usize;
        let mut data = match &self.prefix {
            Some(p) if held > 0 => p[first..first + held].to_vec(),
            _ => Vec::new(),
        };
        // A block joined from the held first bytes and a response with another validator (or
        // with one where the first bytes had none) may hold two versions: kept for this reader,
        // but not cached for others, as the cache compares validators exactly.
        let mut publish = true;
        if let Some(fetched) = fetched {
            let fetched = fetched.map_err(io::Error::other)?;
            self.observe_source();
            publish = held == 0 || self.validator == fetched.validator;
            self.observe_validator(fetched.validator.clone());
            match fetched.status {
                // the response itself when nothing was held: one copy of the run less
                206 if fetched.data.len() as u64 == last - from + 1 && data.is_empty() => data = fetched.data,
                206 if fetched.data.len() as u64 == last - from + 1 => data.extend_from_slice(&fetched.data),
                200 if !self.is_subfile && fetched.data.len() as u64 == self.len => {
                    self.store_whole(fetched.data.into());
                    return Ok(true);
                }
                200 if self.is_subfile && self.base_offset.checked_add(self.len).is_some_and(|end| end <= fetched.data.len() as u64) => {
                    let start = self.base_offset as usize;
                    let end = (self.base_offset + self.len) as usize;
                    self.store_whole(fetched.data[start..end].into());
                    return Ok(true);
                }
                status => {
                    return Err(io::Error::other(Error::Http(format!(
                        "{}: bytes {}-{}: unexpected response (status {status}, {} bytes)",
                        redact(&self.client.url),
                        self.base_offset + from,
                        self.base_offset + last,
                        fetched.data.len()
                    ))));
                }
            }
        }
        self.store(start, data, publish);
        Ok(false)
    }

    /// Copies the bytes at `pos` into `buf`, fetching what is missing. Returns the count copied.
    fn read_at(&mut self, pos: u64, buf: &mut [u8]) -> io::Result<usize> {
        self.client.check_cached_consent().map_err(io::Error::other)?;
        if pos >= self.len || buf.is_empty() {
            return Ok(0);
        }
        let end = (pos + buf.len() as u64).min(self.len);
        if let Some(p) = &self.prefix
            && end <= p.len() as u64
            && self.whole.is_none()
        {
            let n = (end - pos) as usize;
            buf[..n].copy_from_slice(&p[pos as usize..end as usize]);
            return Ok(n);
        }
        if self.whole.is_none() {
            self.evict();
            let bs = self.block_size;
            let mut missing: Vec<u64> = (pos / bs..=(end - 1) / bs).filter(|b| !self.blocks.contains_key(b)).collect();
            // A block the prefetch asked for: its next batch, from there.
            if let Some(at) = missing.iter().find_map(|b| self.plan.binary_search(b).ok()) {
                self.fetch_planned(at, self.half_cache())?;
                missing.retain(|b| !self.blocks.contains_key(b));
            }
            if self.whole.is_none() && !missing.is_empty() {
                // Requests of at most half the cache's blocks, as a prefetch's later batches are.
                let batch = self.half_cache() as usize;
                for chunk in missing.chunks(batch) {
                    self.fetch_blocks(chunk, 0, false)?;
                    if self.whole.is_some() {
                        break;
                    }
                }
                // Planned blocks past the batch, fetched with the read, leave the plan too.
                if !self.plan.is_empty() && missing.iter().any(|b| self.plan.binary_search(b).is_ok()) {
                    self.plan.retain(|b| missing.binary_search(b).is_err());
                }
            }
        }
        if let Some(whole) = &self.whole {
            let n = (end - pos) as usize;
            buf[..n].copy_from_slice(&whole[pos as usize..end as usize]);
            return Ok(n);
        }
        let mut at = pos;
        while at < end {
            let b = at / self.block_size;
            let block = self.blocks.get(&b).ok_or_else(|| io::Error::other("block missing from the cache"))?;
            let off = (at - b * self.block_size) as usize;
            let n = ((end - at) as usize).min(block.len().saturating_sub(off));
            if n == 0 {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "short block"));
            }
            let dst = (at - pos) as usize;
            buf[dst..dst + n].copy_from_slice(&block[off..off + n]);
            at += n as u64;
        }
        Ok((end - pos) as usize)
    }

    /// The first `n` bytes of the file (fewer when it is shorter).
    fn head(&mut self, n: u64) -> io::Result<Vec<u8>> {
        let mut out = vec![0u8; n.min(self.len) as usize];
        let mut at = 0;
        while at < out.len() {
            let got = self.read_at(at as u64, &mut out[at..])?;
            if got == 0 {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "short read"));
            }
            at += got;
        }
        Ok(out)
    }

    /// Writes the whole file to `out`: see [`Shared::copy_from`].
    fn copy_to(&mut self, out: &mut dyn io::Write) -> Result<()> {
        self.copy_from(0, out)
    }

    /// Writes the file from byte `from` to its end to `out`: the bytes held from there, then the
    /// rest in one request (see [`Client::stream_range`]).
    fn copy_from(&mut self, from: u64, out: &mut dyn io::Write) -> Result<()> {
        self.client.check_cached_consent()?;
        if self.changed {
            return Err(file_changed(&self.client.url));
        }
        if let Some(whole) = &self.whole {
            out.write_all(whole.get(from as usize..).unwrap_or_default())?;
            return Ok(());
        }
        // The bytes held from `from`: of the first bytes, or of the first blocks.
        let mut at = from;
        if let Some(p) = &self.prefix
            && at < p.len() as u64
        {
            out.write_all(&p[at as usize..])?;
            at = p.len() as u64;
        }
        while at < self.len {
            let b = at / self.block_size;
            let Some(block) = self.blocks.get(&b) else { break };
            let off = (at - b * self.block_size) as usize;
            if off >= block.len() {
                break;
            }
            out.write_all(&block[off..])?;
            at += (block.len() - off) as u64;
        }
        if at < self.len {
            let expected = self.validator.clone();
            let res = self.client.stream_range(self.base_offset + at, self.base_offset + self.len - 1, expected.as_deref(), out);
            self.observe_source();
            if self.client.changed {
                self.changed = true;
                if !self.client.response_url.is_empty() && !self.changed_urls.contains(&self.client.response_url) {
                    self.changed_urls.push(self.client.response_url.clone());
                }
                file_cache().forget(&self.key);
            }
            res?;
        }
        Ok(())
    }
}

impl Read for RangeReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.lock()?.read_at(self.pos, buf)?;
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for RangeReader {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.pos = crate::sparse::seek_position(self.pos, self.len, pos)?;
        Ok(self.pos)
    }
}

// GeoParquet files read in place: their footer, then the column chunks asked for.
#[cfg(feature = "parquet")]
impl parquet::file::reader::Length for RangeReader {
    fn len(&self) -> u64 {
        self.len
    }
}

#[cfg(feature = "parquet")]
impl parquet::file::reader::ChunkReader for RangeReader {
    type T = RangeReader;

    fn get_read(&self, start: u64) -> parquet::errors::Result<Self::T> {
        let mut r = self.clone();
        r.pos = start;
        Ok(r)
    }

    fn get_bytes(&self, start: u64, length: usize) -> parquet::errors::Result<bytes::Bytes> {
        // A malformed file may declare more bytes than it has: refused before allocating them.
        if start.checked_add(length as u64).is_none_or(|end| end > self.len) {
            return Err(parquet::errors::ParquetError::EOF(format!(
                "{length} bytes at {start} are past the end of a {}-byte file",
                self.len
            )));
        }
        let mut buf = vec![0; length];
        let mut r = self.clone();
        r.pos = start;
        r.read_exact(&mut buf).map_err(|e| parquet::errors::ParquetError::External(Box::new(e)))?;
        Ok(bytes::Bytes::from(buf))
    }
}

/// A loopback server for the tests of other modules: serves `data` at every path, honouring
/// ranges, and records each request's `Range` header (`None` without one). Returns its base URL.
#[cfg(test)]
pub(crate) fn test_server(data: Vec<u8>) -> (String, Arc<Mutex<Vec<Option<String>>>>) {
    test_server_with(data, None, Duration::ZERO, |_, _| false)
}

/// As [`test_server`], each response sent `delay` after its request came: a link of that round
/// trip.
#[cfg(test)]
pub(crate) fn test_server_delayed(data: Vec<u8>, delay: Duration) -> (String, Arc<Mutex<Vec<Option<String>>>>) {
    test_server_with(data, None, delay, |_, _| false)
}

/// A [`test_server`] that answers a range request `(first, last)` with status 503 when `fail`
/// returns true for it.
#[cfg(test)]
pub(crate) fn test_server_failing(
    data: Vec<u8>,
    fail: impl FnMut(usize, usize) -> bool + Send + 'static,
) -> (String, Arc<Mutex<Vec<Option<String>>>>) {
    test_server_with(data, None, Duration::ZERO, fail)
}

/// A [`test_server`] that answers a range request reaching the file's end from `late`, another
/// document of the same length: a server that shows one file and sends another.
#[cfg(test)]
pub(crate) fn test_server_swapping(data: Vec<u8>, late: Vec<u8>) -> (String, Arc<Mutex<Vec<Option<String>>>>) {
    assert_eq!(data.len(), late.len());
    test_server_with(data, Some(late), Duration::ZERO, |_, _| false)
}

/// A [`test_server`] whose responses are sent `delay` after their request and that answers a
/// range request `(first, last)` with status 503 when `fail` returns true for it.
#[cfg(test)]
fn test_server_with(
    data: Vec<u8>,
    late: Option<Vec<u8>>,
    delay: Duration,
    mut fail: impl FnMut(usize, usize) -> bool + Send + 'static,
) -> (String, Arc<Mutex<Vec<Option<String>>>>) {
    use std::io::{BufRead, BufReader, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let seen: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let record = seen.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut range = None;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                    break;
                }
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("range:") {
                    range = Some(v.trim().to_string());
                }
            }
            record.lock().unwrap().push(range.clone());
            let parsed = range.as_deref().and_then(|r| {
                let (a, b) = r.strip_prefix("bytes=")?.split_once('-')?;
                Some((a.parse::<usize>().ok()?, b.parse::<usize>().ok()?))
            });
            let response = match parsed {
                Some((a, b)) if fail(a, b) => {
                    b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
                }
                Some((a, b)) if a < data.len() => {
                    let b = b.min(data.len() - 1);
                    let head = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {a}-{b}/{}\r\nConnection: close\r\n\r\n",
                        b - a + 1,
                        data.len()
                    );
                    let sent = late.as_ref().filter(|_| b == data.len() - 1).unwrap_or(&data);
                    [head.into_bytes(), sent[a..=b].to_vec()].concat()
                }
                _ => [format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", data.len()).into_bytes(), data.clone()]
                    .concat(),
            };
            std::thread::sleep(delay);
            let _ = stream.write_all(&response);
        }
    });
    (base, seen)
}

/// The requests a [`test_routes`] server saw: each one's request line and headers (names lower
/// case).
#[cfg(test)]
pub(crate) type TestRequests = Arc<Mutex<Vec<(String, Vec<(String, String)>)>>>;

/// A route of a [`test_routes`] server: a path, and the status, headers and body of its answer.
#[cfg(test)]
pub(crate) type TestRoute = (String, u16, Vec<(String, String)>, Vec<u8>);

/// A loopback server for the tests of other modules: answers a request whose path (without its
/// query) is a route's with the route's status, headers and body (whatever the method), and any
/// other with a 404, recording every request. Returns its base URL.
#[cfg(test)]
pub(crate) fn test_routes(routes: Vec<TestRoute>) -> (String, TestRequests) {
    test_routes_with(|_| routes)
}

#[cfg(test)]
pub(crate) fn test_routes_with(make_routes: impl FnOnce(&str) -> Vec<TestRoute>) -> (String, TestRequests) {
    use std::io::{BufRead, BufReader, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let routes = make_routes(&base);
    let seen: TestRequests = Arc::new(Mutex::new(Vec::new()));
    let record = seen.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request_line = String::new();
            let _ = reader.read_line(&mut request_line);
            let mut headers = Vec::new();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                    break;
                }
                if let Some((k, v)) = line.split_once(':') {
                    headers.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
                }
            }
            let path = request_line.split_whitespace().nth(1).unwrap_or("").split('?').next().unwrap_or("").to_string();
            // A request's body is read before the answer, so that closing the connection does not
            // reset it.
            let length = headers.iter().find(|(k, _)| k == "content-length").and_then(|(_, v)| v.parse::<usize>().ok()).unwrap_or(0);
            let mut body = vec![0u8; length];
            let _ = std::io::Read::read_exact(&mut reader, &mut body);
            record.lock().unwrap().push((request_line.trim().to_string(), headers));
            let (status, extra, body) = match routes.iter().find(|(p, ..)| *p == path) {
                Some((_, status, extra, body)) => (*status, extra.clone(), body.clone()),
                None => (404, Vec::new(), Vec::new()),
            };
            let extra: String = extra.iter().map(|(k, v)| format!("{k}: {v}\r\n")).collect();
            let head = format!("HTTP/1.1 {status} Test\r\nContent-Length: {}\r\nConnection: close\r\n{extra}\r\n", body.len());
            let _ = stream.write_all(&[head.into_bytes(), body].concat());
        }
    });
    (base, seen)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::vsi::listing::{xml_elements, xml_unescape};

    /// The spans of a prefetch's ranges hold the blocks the ranges cover and no other, whatever
    /// the ranges' order, overlaps and lengths.
    #[test]
    fn block_spans_hold_the_blocks_of_the_ranges() {
        let cases: [&[(u64, u64)]; 7] = [
            &[],
            &[(40, 0)],
            &[(0, 1), (15, 2)],
            &[(90, 5), (3, 30), (10, 4), (90, 5)],
            &[(0, 100), (20, 3), (50, 60)],
            &[(16, 16), (32, 16), (64, 16)],
            &[(70, u64::MAX), (8, 8)],
        ];
        for ranges in cases {
            for bs in [1, 16, 4096] {
                let spans = block_spans(ranges, bs);
                assert!(spans.windows(2).all(|w| w[0].1 < w[1].0), "{ranges:?}: {spans:?} are sorted and separate");
                for b in 0..130 {
                    let covered = ranges.iter().any(|&(off, len)| len > 0 && b >= off / bs && b <= (off.saturating_add(len) - 1) / bs);
                    assert_eq!(in_spans(&spans, b), covered, "block {b} of {bs} bytes, {ranges:?}");
                }
            }
        }
    }

    #[test]
    fn the_status_of_a_failed_request_is_read_from_its_error() {
        let (base, _) = test_routes(vec![("/found".into(), 503, Vec::new(), vec![b'x'; 10])]);
        let missing = RangeReader::open(&Remote::Url(format!("{base}/missing.dbf"))).unwrap_err();
        assert_eq!(error_status(&missing), Some(404), "{missing}");
        assert_eq!(error_status(&Error::Http("no status here".into())), None);
        assert_eq!(error_status(&Error::InvalidData("x: status 404".into())), None);
    }

    #[test]
    fn tls_failures_keep_their_own_error_variant() {
        let e = http_error("https://example.test/x", ureq::Error::Tls("certificate verify failed"));
        assert!(
            matches!(&e, crate::Error::Tls(m) if m.contains("certificate verify failed") && m.contains("https://example.test/x")),
            "{e}"
        );
        assert!(matches!(http_error("https://example.test/x", ureq::Error::Io(std::io::Error::other("reset"))), crate::Error::Http(_)));
        assert!(matches!(http_error("https://example.test/x", ureq::Error::StatusCode(500)), crate::Error::Http(_)));
        for error in [
            ureq::Error::Rustls(rustls::Error::InvalidCertificate(rustls::CertificateError::UnknownIssuer)),
            ureq::Error::Io(std::io::Error::other(rustls::Error::InvalidCertificate(rustls::CertificateError::UnknownIssuer))),
        ] {
            assert!(!transient(&error), "deterministic TLS errors must not retry: {error}");
            assert!(matches!(http_error("https://example.test/x", error), Error::Tls(_)));
        }
        assert!(transient(&ureq::Error::Io(std::io::Error::other("connection reset"))));
    }

    #[test]
    fn response_body_tls_failures_preserve_their_variant_and_redact_urls() {
        for kind in [io::ErrorKind::InvalidData, io::ErrorKind::TimedOut] {
            let nested = io::Error::new(kind, io::Error::other(rustls::Error::DecryptError));
            assert!(is_tls_io(&nested));
            let error = http_io_error("https://example.test/data?signature=secret", nested);
            assert!(matches!(&error, Error::Tls(message) if message.contains("https://example.test/data") && !message.contains("secret")));
        }
        assert!(matches!(http_io_error("https://example.test/data", io::Error::other("connection reset")), Error::Http(_)));
    }

    /// Catches the request URL of an object whose key holds a `?` or `#`, which the request sends
    /// percent-encoded (`%3F`, `%23`), named with what follows it: terrio shows the key's name up
    /// to there (`s3://bucket/key?<redacted>`), and the HTTP layer's messages show its URL so.
    #[test]
    fn messages_name_an_object_url_without_what_follows_an_encoded_query_or_fragment() {
        for (url, shown) in [
            ("http://127.0.0.1:9/bucket/dem.tif%3FX-Amz-Signature%3DFAKE", "http://127.0.0.1:9/bucket/dem.tif%3F<redacted>"),
            ("http://127.0.0.1:9/bucket/dem.tif%3fsig%3dFAKE", "http://127.0.0.1:9/bucket/dem.tif%3f<redacted>"),
            ("http://127.0.0.1:9/bucket/dem.tif%23sig%3DFAKE", "http://127.0.0.1:9/bucket/dem.tif%23<redacted>"),
            ("http://127.0.0.1:9/bucket/dir%3Fsig%3DFAKE/a.tif?uploadId=FAKE", "http://127.0.0.1:9/bucket/dir%3F<redacted>"),
            ("http://127.0.0.1:9/bucket/dem.tif?X-Amz-Signature=FAKE", "http://127.0.0.1:9/bucket/dem.tif?<redacted>"),
            ("http://127.0.0.1:9/bucket/a%20b%253F.tif", "http://127.0.0.1:9/bucket/a%20b%253F.tif"),
        ] {
            assert_eq!(redact(url), shown, "{url}");
        }
        let (base, _) = test_routes(Vec::new());
        let scope = |k: &str, v: &str| (k.to_string(), Some(v.to_string()));
        crate::config::push_scope(HashMap::from([
            scope("AWS_S3_ENDPOINT", base.trim_start_matches("http://")),
            scope("AWS_HTTPS", "NO"),
            scope("AWS_VIRTUAL_HOSTING", "FALSE"),
            scope("AWS_NO_SIGN_REQUEST", "YES"),
        ]));
        let error = crate::open_raster("s3://bucket/dem.tif?X-Amz-Signature=FAKE").unwrap_err().to_string();
        crate::config::pop_scope();
        assert!(error.contains("/bucket/dem.tif%3F<redacted>") && !error.contains("FAKE"), "{error}");
    }

    /// Catches a service's reply, quoted in an error, repeating what follows the `?` or `#` of the
    /// request's own names (an object key, a URL): each echo, raw, XML-escaped (with entities or
    /// decimal, hexadecimal or zero-padded character references, as serializers write quotes and
    /// apostrophes; also of a name that holds a reference), percent-decoded or percent-encoded (in
    /// either case), is shown up to its `?` or `#`, and a credential-length value escaped otherwise
    /// is redacted, a quoted one too; the rest of the reply, a short value elsewhere, and a name
    /// without a query stay as they are. Echoes that overlap (a name's query the start of
    /// another's, a value the start of another, a value repeated over itself) are redacted whole,
    /// whatever the names' order, and no part of a token is left at the excerpt's end, also when
    /// an echo, raw or written with references, runs past the reply's first 4096 bytes. A refused
    /// service request redirected three times is quoted without the query of any URL it was
    /// redirected to.
    #[test]
    fn quoted_replies_show_the_requests_names_without_what_follows_their_query() {
        let key = "dem.tif?X-Amz-Algorithm=AWS4&X-Amz-Signature=FAKE-TOKEN";
        let sas = "http://127.0.0.1:9/c/b.tif?sv=2024&sig=AB%2BCD%3D1234";
        for (reply, name, quoted) in [
            (
                "<Code>AccessDenied</Code><Key>dem.tif?X-Amz-Algorithm=AWS4&amp;X-Amz-Signature=FAKE-TOKEN</Key>",
                key,
                "<Code>AccessDenied</Code><Key>dem.tif?<redacted></Key>",
            ),
            (
                "<Resource>/bucket/dem.tif%3fX-Amz-Algorithm%3dAWS4%26X-Amz-Signature%3dFAKE-TOKEN</Resource>",
                key,
                "<Resource>/bucket/dem.tif%3f<redacted></Resource>",
            ),
            (
                "The requested URL /bucket/dem.tif?X-Amz-Algorithm=AWS4&X-Amz-Signature=FAKE-TOKEN was not found",
                key,
                "The requested URL /bucket/dem.tif?<redacted> was not found",
            ),
            (
                r#"{"key":"dem.tif?X-Amz-Algorithm=AWS4\u0026X-Amz-Signature=FAKE-TOKEN"}"#,
                key,
                r#"{"key":"dem.tif?X-Amz-Algorithm=AWS4\u0026X-Amz-Signature=<redacted>"}"#,
            ),
            ("<Key>dem.tif#sig=FAKE-TOKEN</Key>", "dem.tif#sig=FAKE-TOKEN", "<Key>dem.tif#<redacted></Key>"),
            ("denied: /c/b.tif?sv=2024&sig=AB+CD=1234", sas, "denied: /c/b.tif?<redacted>"),
            ("<Key>a.tif?v=1</Key><Code>1</Code>", "a.tif?v=1", "<Key>a.tif?<redacted></Key><Code>1</Code>"),
            ("<Code>AccessDenied</Code><Key>plain.tif</Key>", "plain.tif", "<Code>AccessDenied</Code><Key>plain.tif</Key>"),
            ("<Message>ABABABABAB</Message>", "x.tif?k=ABABABAB", "<Message><redacted></Message>"),
            ("<Message>sig=AB%2FCD1234</Message>", "x.tif?sig=AB/CD1234", "<Message>sig=<redacted></Message>"),
            ("<Key>q.tif?n=&#34;FAKE&#34;&amp;sig=1</Key>", "q.tif?n=\"FAKE\"&sig=1", "<Key>q.tif?<redacted></Key>"),
            ("<Key>q.tif?n=&#x27;FAKE&#X27;&#038;sig=1</Key>", "q.tif?n='FAKE'&sig=1", "<Key>q.tif?<redacted></Key>"),
            ("<Key>q.tif?n=\"FAKE\"&amp;sig=1</Key>", "q.tif?n=\"FAKE\"&sig=1", "<Key>q.tif?<redacted></Key>"),
            ("<Message>sig=&#34;FAKE-TOKEN&#34;</Message>", "x.tif?sig=\"FAKE-TOKEN\"", "<Message>sig=<redacted></Message>"),
            (r#"{"url":"/api?a=1&amp;sig=FAKE"}"#, "/api?a=1&amp;sig=FAKE", r#"{"url":"/api?<redacted>"}"#),
            ("<Key>a.tif?n=1&amp;amp;sig=FAKE</Key>", "a.tif?n=1&amp;sig=FAKE", "<Key>a.tif?<redacted></Key>"),
            ("<Message>sig=&QUOT;FAKE-TOKEN&QUOT;</Message>", "/api?sig=\"FAKE-TOKEN\"", "<Message>sig=<redacted></Message>"),
            ("<Key>q.tif?n=1&AMP;sig=FAKE</Key>", "q.tif?n=1&sig=FAKE", "<Key>q.tif?<redacted></Key>"),
            ("<Key>report&#39;s.tif?note=FAKE</Key>", "report&#39;s.tif?note=FAKE", "<Key>report&#<redacted></Key>"),
            ("<Key>report&#39;s.tif?note=&#34;FAKE&#34;</Key>", "report&#39;s.tif?note=\"FAKE\"", "<Key>report&#39;s.tif?<redacted></Key>"),
            ("<Key>report's.tif?note=FAKE</Key>", "report&#39;s.tif?note=FAKE", "<Key>report's.tif?<redacted></Key>"),
            ("invalid a.tif?k=1&amp; retry", "a.tif?k=1&amp", "invalid a.tif?<redacted>; retry"),
            (
                "<Message>X-Amz-Signature=FAKE-1234</Message>",
                "s3://b/a.tif?X-Amz-Signature=FAKE&#45;1234",
                "<Message>X-Amz-Signature=<redacted></Message>",
            ),
            (
                "<Message>X-Amz-Signature=FAKE&#45;1234</Message>",
                "s3://b/a.tif?X-Amz-Signature=FAKE&#45;1234",
                "<Message>X-Amz-Signature=<redacted></Message>",
            ),
            (
                "<Code>AccessDenied</Code><Message>bad request</Message>",
                "/api?q=%26%23x41%3B",
                "<Code>AccessDenied</Code><Message>bad request</Message>",
            ),
            (r#"{"error":"denied","code":"AccessDenied"}"#, "/api?q=%26quot%3B", r#"{"error":"denied","code":"AccessDenied"}"#),
            ("<Message>/api?q=%26%23x41%3B</Message>", "/api?q=%26%23x41%3B", "<Message>/api?<redacted></Message>"),
            ("<Message>/api?q=A</Message>", "/api?q=%26%23x41%3B", "<Message>/api?<redacted></Message>"),
            ("<Key>é#sig=FAKE-TOKEN</Key>", "é#sig=FAKE-TOKEN", "<Key>é#<redacted></Key>"),
            ("<Code>AccessDenied</Code>", "é#", "<Code>AccessDenied</Code>"),
            ("<Key>café#1.tif?sig=FAKE</Key>", "café#1.tif?sig=FAKE", "<Key>café#<redacted></Key>"),
            ("<Key>a'b.tif?note=FAKE</Key>", "a&#X27;b.tif?note=FAKE", "<Key>a'b.tif?<redacted></Key>"),
            ("<Message>abcdefg&amp;hijklmn</Message>", "x.tif?sig=abcdefg&#38;hijklmn", "<Message><redacted></Message>"),
            ("<Message>12345678</Message>", "x.tif?sig=12345678&#34;rest", "<Message><redacted></Message>"),
            ("<Message>/hop%3Fsig%3DFAKE-TOKEN</Message>", "/hop%3Fsig%3DFAKE-TOKEN", "<Message>/hop%3F<redacted></Message>"),
            ("<Message>/hop?sig=FAKE-TOKEN</Message>", "/hop%3Fsig%3DFAKE-TOKEN", "<Message>/hop?<redacted></Message>"),
            ("<Message>/hop%3Fsig=FAKE-TOKEN</Message>", "/hop%3Fsig=FAKE-TOKEN", "<Message>/hop%3F<redacted></Message>"),
            (
                "<Message>/hop%3Fsig%3DFAKE-TOKEN?uploadId=1</Message>",
                "/hop%3Fsig%3DFAKE-TOKEN?uploadId=1",
                "<Message>/hop%3F<redacted>?<redacted></Message>",
            ),
            ("<Message>FAKE-TOKEN</Message>", "/hop%3Fsig%3DFAKE-TOKEN?uploadId=1", "<Message><redacted></Message>"),
            ("<Message>/hop%23sig%3DFAKE-TOKEN</Message>", "/hop%23sig%3DFAKE-TOKEN", "<Message>/hop%23<redacted></Message>"),
        ] {
            assert_eq!(echoes_redacted(reply, &[name]), quoted, "{reply}");
        }
        // Scanning past repeated character references before `?` produces at most two offsets.
        let many_refs = format!("k{}?x=1", "&#39;".repeat(200));
        assert_eq!(private_separators(&many_refs), [Some(2), Some(1 + 5 * 200)]);
        assert_eq!(echoes_redacted("<Key>k?x=1</Key>", &[&many_refs]), "<Key>k?<redacted></Key>");
        // Listing XML decoding remains case-sensitive for named entities.
        assert_eq!(crate::vsi::listing::xml_unescape("&QUOT;&AMP;"), "&QUOT;&AMP;");
        let (to, from) = ("a.tif?sig=FAKE1234", "b.tif?sig=FAKE1234TAIL5678");
        let reply = "<Key>b.tif?sig=FAKE1234TAIL5678</Key><Key>a.tif?sig=FAKE1234</Key>";
        for names in [[to, from], [from, to]] {
            assert_eq!(echoes_redacted(reply, &names), "<Key>b.tif?<redacted></Key><Key>a.tif?<redacted></Key>", "{names:?}");
        }
        for (name, reply, quoted) in [
            (
                "/api?a=FAKEFAKE&b=FAKEFAKETAIL",
                r#"{"url":"/api?a=FAKEFAKE\u0026b=FAKEFAKETAIL"}"#,
                r#"{"url":"/api?a=<redacted>\u0026b=<redacted>"}"#,
            ),
            (
                "/api?b=FAKEFAKETAIL&a=FAKEFAKE",
                r#"{"url":"/api?b=FAKEFAKETAIL\u0026a=FAKEFAKE"}"#,
                r#"{"url":"/api?b=<redacted>\u0026a=<redacted>"}"#,
            ),
        ] {
            assert_eq!(echoes_redacted(reply, &[name]), quoted, "{name}");
        }
        let pad = "x".repeat(300 - 4 - "<Key>".len() - key.find("FAKE").unwrap());
        let quoted = quoted_reply(format!("{pad}<Key>{key}</Key>").as_bytes(), &[key]);
        assert!(quoted.len() <= 300 && quoted.ends_with("<Key>dem.tif?<redacted></Key>") && !quoted.contains("FAKE"), "{quoted}");
        // When the `<redacted>` marker itself would cross the 300-byte limit, stop cleanly before it.
        let near = "x".repeat(300 - "dem.tif?".len() - 5);
        let quoted = quoted_reply(format!("{near}{key}</Key>").as_bytes(), &[key]);
        assert_eq!(quoted, format!("{near}dem.tif?"));
        let long = format!("k.tif?sig=FAKE{}", "A".repeat(5000));
        let quoted = quoted_reply(format!("<Key>{long}</Key>").repeat(3).as_bytes(), &[&long]);
        assert_eq!(quoted, "<Key>k.tif?<redacted></Key>".repeat(3));
        let quotes = format!("k.tif?sig=FAKE{}", "\"".repeat(1000));
        let quoted = quoted_reply(format!("<Key>k.tif?sig=FAKE{}</Key>", "&#34;".repeat(1000)).repeat(3).as_bytes(), &[&quotes]);
        assert_eq!(quoted, "<Key>k.tif?<redacted></Key>".repeat(3));
        let to = |path: &str| vec![("location".to_string(), path.to_string())];
        let (base, _) = test_routes(vec![
            ("/api".into(), 401, Vec::new(), br#"{"code":"Unauthorized","description":"invalid key for /api?key=FAKE-TOKEN"}"#.to_vec()),
            ("/start".into(), 302, to("/hop?key=FAKE-FIRST"), Vec::new()),
            ("/hop".into(), 302, to("/hop2?sig=FAKE-MIDDLE"), Vec::new()),
            ("/hop2".into(), 302, to("/end?code=FAKE-LAST"), Vec::new()),
            (
                "/end".into(),
                401,
                Vec::new(),
                br#"{"description":"invalid key, redirected from /hop?key=FAKE-FIRST and /hop2?sig=FAKE-MIDDLE to /end?code=FAKE-LAST"}"#
                    .to_vec(),
            ),
            ("/start-enc".into(), 302, to("/hop%3Fsig%3DFAKE-ENC"), Vec::new()),
            ("/hop%3Fsig%3DFAKE-ENC".into(), 302, to("/end-enc?code=FAKE-LAST"), Vec::new()),
            (
                "/end-enc".into(),
                401,
                Vec::new(),
                br#"{"description":"invalid key, redirected from /hop%3Fsig%3DFAKE-ENC to /end-enc?code=FAKE-LAST"}"#.to_vec(),
            ),
        ]);
        let url = format!("{base}/api?key=FAKE-TOKEN");
        let error = request_response("GET", &url, None, &[], 1 << 20, Redirects::SameOrigin).err().unwrap().to_string();
        assert!(error.contains("invalid key for /api?<redacted>") && !error.contains("FAKE"), "{error}");
        let error = request_response("GET", &format!("{base}/start"), None, &[], 1 << 20, Redirects::SameOrigin).err().unwrap().to_string();
        let quoted = "redirected from /hop?<redacted> and /hop2?<redacted> to /end?<redacted>";
        assert!(error.contains(quoted) && !error.contains("FAKE"), "{error}");
        let error =
            request_response("GET", &format!("{base}/start-enc"), None, &[], 1 << 20, Redirects::SameOrigin).err().unwrap().to_string();
        let quoted = "redirected from /hop%3F<redacted> to /end-enc?<redacted>";
        assert!(error.contains(quoted) && !error.contains("FAKE"), "{error}");
    }

    /// A reply that repeats a value over itself, for far more bytes than an excerpt shows, is quoted
    /// from its first part, in time and memory that do not grow with its length; one with more
    /// names than can be looked for is not quoted. Wherever what is read of the reply ends, no part
    /// of a token is left.
    #[test]
    fn quoting_a_reply_that_repeats_the_requests_names_over_themselves_is_bounded() {
        let started = std::time::Instant::now();
        let run = "a".repeat(4000);
        let url = format!("http://127.0.0.1:9/search?token={run}");
        for reply in ["a", "&#97;"] {
            let body = reply.repeat((16 << 20) / reply.len());
            assert_eq!(quoted_reply(body.as_bytes(), &[&url]), "<redacted>", "{reply}");
            assert_eq!(echoes_redacted(&body, &[&url]), "<redacted>", "{reply}");
        }
        // Many values, each an echo at every byte.
        let query: Vec<String> = (0..200).map(|i| format!("k{i}={}", "a".repeat(100 + i))).collect();
        let url = format!("/search?{}", query.join("&"));
        assert_eq!(quoted_reply(&b"a".repeat(16 << 20), &[&url]), "<redacted>");
        // More names than are looked for: none of the reply is shown.
        let query: Vec<String> = (0..20_000).map(|i| format!("FAKE{i:08}")).collect();
        let url = format!("/search?{}", query.join("&"));
        assert_eq!(quoted_reply("denied FAKE00000001 ".repeat(1 << 16).as_bytes(), &[&url]), "<redacted>");
        assert_eq!(quoted_reply(b"denied FAKE00000001", &[&url]), "denied <redacted>");
        // A name so long that its echoes take more than is read: none of the reply is shown.
        let long = format!("k.tif?sig={}", "A".repeat(100_000));
        assert_eq!(quoted_reply("denied ".repeat(1 << 18).as_bytes(), &[&long]), "<redacted>");
        assert_eq!(quoted_reply(b"denied", &[&long]), "denied");
        // A token at each place around the end of what is read, after a run that hides all before it.
        let token = "FAKE-TOKEN-0123456789";
        let url = format!("/search?a={}&sig={token}", "a".repeat(40));
        for (separator, escaped) in [("-", 1), ("&", crate::vsi::listing::MAX_XML_REFERENCE)] {
            let longest = url.len() * escaped;
            for back in (0..longest + 200).step_by(7) {
                let read = MAX_QUOTE_SCAN + 2 * (url.len() - "/search".len()) * crate::vsi::listing::MAX_XML_REFERENCE;
                let body = format!("{}{separator}{token} {}", "a".repeat(read - back), "z".repeat(1 << 17));
                let quoted = quoted_reply(body.as_bytes(), &[&url]);
                assert!(quoted.starts_with("<redacted>") && !quoted.contains("FAKE"), "{separator} {back}: {quoted}");
            }
        }
        assert!(started.elapsed() < Duration::from_secs(60), "{:?}", started.elapsed());
    }

    /// [`find_spans`] finds what a search at every byte finds, for needles that overlap themselves
    /// and each other.
    #[test]
    fn echo_spans_are_those_a_search_at_every_byte_finds() {
        let mut state = 1u32;
        let mut text = |length: usize| -> String {
            (0..length)
                .map(|_| {
                    state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    ['a', 'b', 'é'][(state >> 24) as usize % 3]
                })
                .collect()
        };
        for round in 0..2000 {
            let haystack = text(round % 60);
            let needles: Vec<(usize, String)> = (0..3).map(|i| (0, text(1 + (round + i) % 6))).collect();
            let mut found = Vec::new();
            for (_, needle) in &needles {
                found.extend(
                    haystack
                        .char_indices()
                        .filter(|&(at, _)| haystack[at..].starts_with(needle.as_str()))
                        .map(|(at, _)| (at, at + needle.len())),
                );
            }
            assert_eq!(find_spans(&haystack, &needles), merge_spans(found), "{haystack} {needles:?}");
        }
    }

    #[test]
    fn malformed_url_hosts_are_http_errors_even_from_the_default_tls_connector() {
        assert!(matches!(http_error("https://bad..example/data", ureq::Error::Tls("invalid dns name")), Error::Http(_)));
        for url in ["https://example.test/data", "https://127.0.0.1/data", "https://[::1]/data"] {
            assert!(matches!(http_error(url, ureq::Error::Tls("certificate refused")), Error::Tls(_)), "{url}");
        }
    }

    #[test]
    fn object_fetcher_uses_creation_options_without_inheriting_another_scope() {
        const CHILD: &str = "TERRIO_TEST_OBJECT_CREATION_OPTIONS";
        if std::env::var_os(CHILD).is_none() {
            // Keep ambient credentials/proxies out of this loopback regression without
            // changing the parent process's environment or exposing option values.
            let module = module_path!().split_once("::").unwrap().1;
            let name = format!("{module}::{}", stringify!(object_fetcher_uses_creation_options_without_inheriting_another_scope));
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command.args(["--exact", &name]).env(CHILD, "1").env("AWS_NO_SIGN_REQUEST", "YES");
            for key in [
                "GDAL_HTTP_HEADERS",
                "TERRIO_HTTP_HEADERS",
                "HTTP_PROXY",
                "HTTPS_PROXY",
                "ALL_PROXY",
                "http_proxy",
                "https_proxy",
                "all_proxy",
            ] {
                command.env_remove(key);
            }
            let output = command.output().unwrap();
            assert!(output.status.success());
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
            return;
        }
        let (url, seen) = serve_recording_by(
            |headers| {
                if headers.iter().any(|(name, _)| name == "authorization") { b"unexpected header".to_vec() } else { b"isolated".to_vec() }
            },
            None,
        );
        let fetcher = ObjectFetcher::new();
        let data = crate::config::with_options(&[("GDAL_HTTP_HEADERS", "Authorization: synthetic-other-scope")], || {
            fetcher.get(&Remote::Url(format!("{url}/plain")), ByteRange::Whole).unwrap().unwrap()
        });
        assert_eq!(data, b"isolated");
        let expected = format!("{url}/expected");
        let other = format!("{url}/other");
        let fetcher = crate::config::with_options(&[("AWS_S3_ENDPOINT", &expected), ("AWS_VIRTUAL_HOSTING", "NO")], ObjectFetcher::new);
        crate::config::with_options(&[("AWS_S3_ENDPOINT", &other), ("AWS_VIRTUAL_HOSTING", "NO")], || {
            fetcher.get(&Remote::S3(S3Object { bucket: "scope-test".into(), key: "key".into() }), ByteRange::Whole).unwrap();
        });
        assert!(seen.lock().unwrap().iter().any(|(request, _)| request.starts_with("GET /expected/scope-test/key ")));
    }

    #[test]
    fn object_fetcher_documents_are_kept_per_url_query_and_credentials() {
        let _serial = cache_test_guard();
        let doc = |path: &str, status: u16, body: &[u8]| (path.to_string(), status, Vec::new(), body.to_vec());
        let (base, seen) = test_routes(vec![
            doc("/s/zarr.json", 200, b"{}"),
            doc("/s/denied", 403, b""),
            doc("/s/refused", 401, b""),
            doc("/s/empty.json", 200, b""),
        ]);
        let requests = || seen.lock().unwrap().len();
        let get = |path: &str| ObjectFetcher::new().get_document(&Remote::Url(format!("{base}{path}")));
        let with_header =
            |path: &str| crate::config::with_options(&[("GDAL_HTTP_HEADERS", "Authorization: synthetic-scope")], || get(path));
        // Found, missing and empty documents are requested once.
        for _ in 0..2 {
            assert_eq!(get("/s/zarr.json").unwrap().as_deref(), Some(&b"{}"[..]));
            assert_eq!(get("/s/.zmetadata").unwrap(), None);
            assert_eq!(get("/s/empty.json").unwrap().as_deref(), Some(&b""[..]));
        }
        assert_eq!(requests(), 3);
        // Another query string, and the same URL with other credentials, are other files.
        assert!(get("/s/zarr.json?token=1").unwrap().is_some());
        assert!(with_header("/s/zarr.json").unwrap().is_some());
        assert_eq!(with_header("/s/.zmetadata").unwrap(), None);
        assert_eq!(requests(), 6);
        assert!(with_header("/s/zarr.json").unwrap().is_some());
        assert_eq!(requests(), 6);
        // A 403 is missing for a request without credentials only; a failure is not remembered.
        assert_eq!(get("/s/denied").unwrap(), None);
        assert_eq!(get("/s/denied").unwrap(), None);
        assert_eq!(requests(), 7);
        assert_eq!(with_header("/s/denied").unwrap(), None);
        assert_eq!(with_header("/s/denied").unwrap(), None);
        assert_eq!(requests(), 9);
        assert!(get("/s/refused").is_err() && get("/s/refused").is_err());
        assert_eq!(requests(), 11);
        // Other reads of the URL (chunks, ranges) are not served from the documents.
        let fetcher = ObjectFetcher::new();
        let url = Remote::Url(format!("{base}/s/zarr.json"));
        assert_eq!(fetcher.get(&url, ByteRange::Whole).unwrap().as_deref(), Some(&b"{}"[..]));
        assert_eq!(requests(), 12);
        clear_cache();
        assert!(get("/s/zarr.json").unwrap().is_some() && get("/s/.zmetadata").unwrap().is_none());
        assert_eq!(requests(), 14);
    }

    #[test]
    fn object_fetcher_documents_are_not_kept_across_origins_or_under_an_asset_policy() {
        let _serial = cache_test_guard();
        let (far, far_seen) = test_routes(vec![("/d.json".into(), 200, Vec::new(), b"{}".to_vec())]);
        let target = format!("{far}/d.json");
        let (base, seen) = test_routes(vec![
            ("/redirect.json".into(), 302, vec![("Location".into(), target)], Vec::new()),
            ("/plain.json".into(), 200, Vec::new(), b"{}".to_vec()),
        ]);
        let get = |path: &str| ObjectFetcher::new().get_document(&Remote::Url(format!("{base}{path}"))).unwrap();
        // The response came from another origin than the URL's: asked for again each time.
        for _ in 0..2 {
            assert_eq!(get("/redirect.json").as_deref(), Some(&b"{}"[..]));
        }
        assert_eq!((seen.lock().unwrap().len(), far_seen.lock().unwrap().len()), (2, 2));
        // Under a STAC asset read policy, also on the threads a waiting read fans out to.
        let policy = crate::stac::AssetReadPolicy::for_tests(&base, false);
        let _scope = policy.enter().unwrap();
        for _ in 0..2 {
            assert_eq!(get("/plain.json").as_deref(), Some(&b"{}"[..]));
            crate::par::map_waiting(2, 2, |_| Ok(get("/plain.json").is_some())).unwrap().iter().for_each(|found| assert!(found));
        }
        assert_eq!(seen.lock().unwrap().len(), 2 + 6);
    }

    #[test]
    fn object_fetcher_forgets_a_document_on_request() {
        let _serial = cache_test_guard();
        let (base, seen) = test_routes(vec![("/zarr.json".into(), 200, Vec::new(), b"{".to_vec())]);
        let remote = Remote::Url(format!("{base}/zarr.json"));
        let fetcher = ObjectFetcher::new();
        fetcher.get_document(&remote).unwrap();
        fetcher.get_document(&remote).unwrap();
        assert_eq!(seen.lock().unwrap().len(), 1);
        fetcher.forget_document(&remote);
        fetcher.get_document(&remote).unwrap();
        assert_eq!(seen.lock().unwrap().len(), 2);
    }

    #[test]
    fn a_written_s3_object_is_forgotten_in_every_region_and_style() {
        let _serial = cache_test_guard();
        let keys = [
            "https://bucket.s3.amazonaws.com/a/zarr.json k1",
            "https://bucket.s3.us-west-2.amazonaws.com/a/zarr.json?x=1 k2",
            "http://127.0.0.1:9000/bucket/a/zarr.json k3",
            "http://127.0.0.1:9000/prefix/bucket/a/zarr.json k4",
            "https://bucket.s3.amazonaws.com/a/zarr.json.bak k5",
            "https://other.s3.amazonaws.com/a/zarr.json k6",
            "https://mybucket.s3.amazonaws.com/a/zarr.json k7",
            "https://mybucket.example.com/x/a/zarr.json k8",
            "https://other.example.com/mybucket/a/zarr.json k9",
            // A host whose byte at the bucket name's length falls inside a character.
            "https://abcde\u{e9}x.example/a/zarr.json k10",
        ];
        for key in keys {
            file_cache().store_missing(key);
        }
        forget_object(&Remote::S3(crate::s3::S3Object { bucket: "bucket".into(), key: "a/zarr.json".into() }));
        let kept: Vec<String> = file_cache().missing.iter().filter(|k| keys.contains(&k.as_str())).cloned().collect();
        assert_eq!(kept, keys[4..]);
        clear_cache();
    }

    #[test]
    fn in_flight_document_reads_do_not_publish_after_invalidation() {
        let _serial = cache_test_guard();
        // Each scenario holds the first GET on the server until an invalidation runs, then lets
        // the old response finish and checks that the next open re-fetches instead of reusing it.
        for (name, first_status, first_body, invalidate_all) in [
            ("write-vs-read", 200u16, b"{\"v\":1}".as_slice(), false),
            ("create-vs-404", 404u16, b"".as_slice(), false),
            ("clear-vs-read", 200u16, b"{\"v\":1}".as_slice(), true),
        ] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let (arrived_tx, arrived_rx) = std::sync::mpsc::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let hits_srv = hits.clone();
            let first_body_srv = first_body.to_vec();
            let server = std::thread::spawn(move || {
                for n in 0..2 {
                    let (mut stream, _) = listener.accept().unwrap();
                    let mut buf = [0u8; 4096];
                    let _ = stream.read(&mut buf);
                    hits_srv.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        arrived_tx.send(()).unwrap();
                        release_rx.recv().unwrap();
                        let status_line = if first_status == 200 { "200 OK" } else { "404 Not Found" };
                        let head =
                            format!("HTTP/1.1 {status_line}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", first_body_srv.len());
                        stream.write_all(head.as_bytes()).unwrap();
                        stream.write_all(&first_body_srv).unwrap();
                    } else {
                        let body = b"{\"v\":2}";
                        let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                        stream.write_all(head.as_bytes()).unwrap();
                        stream.write_all(body).unwrap();
                    }
                }
            });
            let remote = Remote::Url(format!("{base}/zarr.json"));
            let remote_bg = remote.clone();
            let reader = std::thread::spawn(move || ObjectFetcher::new().get_document(&remote_bg).unwrap());
            arrived_rx.recv().unwrap();
            if invalidate_all {
                clear_cache();
            } else {
                forget_object(&remote);
            }
            release_tx.send(()).unwrap();
            let first = reader.join().unwrap();
            let expected_first = (first_status == 200).then(|| first_body.to_vec());
            assert_eq!(first, expected_first, "{name}: first response");
            let second = ObjectFetcher::new().get_document(&remote).unwrap();
            assert_eq!(second.as_deref(), Some(&b"{\"v\":2}"[..]), "{name}: must re-fetch after invalidation");
            assert_eq!(hits.load(Ordering::SeqCst), 2, "{name}: expected 2 server requests");
            server.join().unwrap();
        }
        clear_cache();
    }

    /// A document read in flight is kept out of the cache by a write of its own object, under any
    /// query string, and by writes it can no longer tell apart, not by a write of another object.
    #[test]
    fn only_writes_of_its_object_keep_a_read_in_flight_out_of_the_cache() {
        let key = "http://h/a/zarr.json ";
        let url = |u: &str| Remote::Url(u.into());
        let mut cache = FileCache::new();
        let since = cache.writes;
        assert!(!cache.written_since(since, key));
        cache.record_forgotten(written_matcher(&url("http://h/b/zarr.json")));
        assert!(!cache.written_since(since, key));
        cache.record_forgotten(written_matcher(&url("http://h/a/zarr.json?sig=1")));
        assert!(cache.written_since(since, key));
        // Started after that write: only later ones count.
        let since = cache.writes;
        assert!(!cache.written_since(since, key));
        for i in 0..WRITES_MAX {
            cache.record_forgotten(written_matcher(&url(&format!("http://h/other/{i}"))));
        }
        assert!(!cache.written_since(since, key));
        // One more, and the first write since `since` is forgotten: it might have been this one.
        cache.record_forgotten(written_matcher(&url("http://h/other/last")));
        assert!(cache.written_since(since, key));
    }

    /// A read of an S3 object is kept out by a write of the object in any region or URL style,
    /// and a read that followed a redirect by a write of where it was sent (checked by its URL).
    #[test]
    fn writes_of_s3_objects_and_redirect_targets_keep_reads_out() {
        let mut cache = FileCache::new();
        let since = cache.writes;
        let object = Remote::S3(crate::s3::S3Object { bucket: "bucket".into(), key: "a/zarr.json".into() });
        cache.record_forgotten(written_matcher(&object));
        assert!(cache.written_since(since, "https://bucket.s3.us-west-2.amazonaws.com/a/zarr.json k"));
        assert!(cache.written_since(since, "http://127.0.0.1:9000/bucket/a/zarr.json k"));
        assert!(!cache.written_since(since, "https://other.s3.amazonaws.com/a/zarr.json k"));
        cache.record_forgotten(written_matcher(&Remote::Url("http://h/v2/zarr.json".into())));
        assert!(!cache.written_since(since, "http://h/a/zarr.json k"));
        assert!(cache.written_since(since, "http://h/v2/zarr.json"));
    }

    /// A document read that followed redirects (`/old` to `/mid` to `/new`) is kept out of the
    /// cache by a write, while it was in flight, of any object it was sent to, and not by a write
    /// of another object.
    #[test]
    fn redirected_document_reads_in_flight_are_kept_out_by_writes_of_their_targets() {
        let _serial = cache_test_guard();
        for (name, written, requests, second_body) in [
            ("target written", "new", 6, b"{\"v\":2}".as_slice()),
            ("redirect written", "mid", 6, b"{\"v\":2}".as_slice()),
            ("other written", "other", 3, b"{\"v\":1}".as_slice()),
        ] {
            clear_cache();
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let (arrived_tx, arrived_rx) = std::sync::mpsc::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
            let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let hits_srv = hits.clone();
            let server = std::thread::spawn(move || {
                let mut target_reads = 0;
                for _ in 0..requests {
                    let (mut stream, _) = listener.accept().unwrap();
                    let request = read_head(&mut BufReader::new(stream.try_clone().unwrap())).join("\n");
                    hits_srv.fetch_add(1, Ordering::SeqCst);
                    let to = if request.starts_with("GET /old/") {
                        Some("/mid/zarr.json")
                    } else if request.starts_with("GET /mid/") {
                        Some("/new/zarr.json")
                    } else {
                        None
                    };
                    if let Some(to) = to {
                        let head = format!("HTTP/1.1 302 Found\r\nLocation: {to}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                        stream.write_all(head.as_bytes()).unwrap();
                        continue;
                    }
                    target_reads += 1;
                    if target_reads == 1 {
                        arrived_tx.send(()).unwrap();
                        release_rx.recv().unwrap();
                    }
                    let body: &[u8] = if target_reads == 1 { b"{\"v\":1}" } else { b"{\"v\":2}" };
                    let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                    stream.write_all(head.as_bytes()).unwrap();
                    stream.write_all(body).unwrap();
                }
            });
            let remote = Remote::Url(format!("{base}/old/zarr.json"));
            let remote_bg = remote.clone();
            let reader = std::thread::spawn(move || ObjectFetcher::new().get_document(&remote_bg).unwrap());
            arrived_rx.recv_timeout(Duration::from_secs(30)).expect("the read reaches its target");
            forget_object(&Remote::Url(format!("{base}/{written}/zarr.json")));
            release_tx.send(()).unwrap();
            assert_eq!(reader.join().unwrap().as_deref(), Some(&b"{\"v\":1}"[..]), "{name}: first read");
            let second = ObjectFetcher::new().get_document(&remote).unwrap();
            assert_eq!(second.as_deref(), Some(second_body), "{name}: second read");
            server.join().unwrap();
            assert_eq!(hits.load(Ordering::SeqCst), requests, "{name}: requests served");
        }
        clear_cache();
    }

    /// A read of an S3 object sent to its bucket's regional URL (its key is at the default
    /// endpoint, and it was not redirected) is kept out by a write that names the regional URL, as
    /// a write redirected there from another key does.
    #[test]
    fn reads_sent_to_a_regional_url_are_kept_out_by_writes_of_it() {
        let mut cache = FileCache::new();
        let since = cache.writes;
        let key = "https://bucket.s3.amazonaws.com/a/zarr.json k";
        let regional = "https://bucket.s3.eu-west-1.amazonaws.com/a/zarr.json".to_string();
        cache.record_forgotten(written_matcher(&Remote::Url(format!("{regional}?X-Amz-Signature=s"))));
        assert!(!cache.written_since(since, key));
        assert!(cache.read_written_since(since, key, std::slice::from_ref(&regional)));
        let other = "https://bucket.s3.eu-west-1.amazonaws.com/b/zarr.json".to_string();
        assert!(!cache.read_written_since(since, key, &[other]));
    }

    /// A validator change detected after a redirect records the final response URL too, so an
    /// overlapping document read of the redirect target is not stored in the cache.
    #[test]
    fn record_change_after_redirect_keeps_target_document_read_out_of_cache() {
        let _serial = cache_test_guard();
        clear_cache();
        let since = file_cache().writes;
        let source = "https://example.test/source.grib2";
        let target = "https://example.test/target.grib2";
        let other = "https://example.test/other.grib2";
        let fetcher = ObjectFetcher::new();
        let _ = fetcher.record_change(&Remote::Url(source.into()), source, &[target]);
        let cache = file_cache();
        assert!(cache.read_written_since(since, &format!("{source} k"), &[source.into()]));
        assert!(cache.read_written_since(since, &format!("{target} k"), &[target.into()]));
        assert!(!cache.read_written_since(since, &format!("{other} k"), &[other.into()]));
        drop(cache);
        clear_cache();
    }

    /// When a multi-run read fetches two missing blocks that redirect to B and C, and only B
    /// reports a validator change while C advances `response_url`, `RangeReader::changed_urls`
    /// retains B so `record_change` still keeps overlapping document reads of B out of the cache.
    #[cfg(feature = "grib")]
    #[test]
    fn two_run_redirect_validator_change_retains_changed_response_url() {
        let _serial = cache_test_guard();
        clear_cache();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let block = 16 * 1024usize;
        let total = 4 * block;
        let server = std::thread::spawn(move || {
            // Expect: open block 0 (/a), pre-read block 2 (/a),
            // run 1 block 1 (/a -> 302 /b -> 206 v2), run 2 block 3 (/a -> 302 /c -> 206 v1).
            for _ in 0..6 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = std::io::BufReader::new(&stream);
                let req = read_head(&mut reader);
                let line = req.first().map(String::as_str).unwrap_or_default();
                let path = line.split_whitespace().nth(1).unwrap_or_default();
                let range = req
                    .iter()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.eq_ignore_ascii_case("range").then(|| v.trim())
                    })
                    .unwrap_or("bytes=0-16383");
                let (s, e) = range.strip_prefix("bytes=").unwrap().split_once('-').unwrap();
                let (s, e): (usize, usize) = (s.parse().unwrap(), e.parse().unwrap());
                let body = vec![0x5Au8; e - s + 1];
                match path {
                    "/a" => {
                        if s == 0 || s == 2 * block {
                            let hdr = format!(
                                "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {s}-{e}/{total}\r\nETag: \"v1\"\r\nConnection: close\r\n\r\n",
                                body.len()
                            );
                            stream.write_all(hdr.as_bytes()).unwrap();
                            stream.write_all(&body).unwrap();
                        } else if s == block {
                            let hdr = format!(
                                "HTTP/1.1 302 Found\r\nLocation: http://{addr}/b\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            );
                            stream.write_all(hdr.as_bytes()).unwrap();
                        } else if s == 3 * block {
                            let hdr = format!(
                                "HTTP/1.1 302 Found\r\nLocation: http://{addr}/c\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            );
                            stream.write_all(hdr.as_bytes()).unwrap();
                        } else {
                            panic!("unexpected range start on /a: {s}");
                        }
                    }
                    "/b" => {
                        let hdr = format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {s}-{e}/{total}\r\nETag: \"v2\"\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        stream.write_all(hdr.as_bytes()).unwrap();
                        stream.write_all(&body).unwrap();
                    }
                    "/c" => {
                        let hdr = format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {s}-{e}/{total}\r\nETag: \"v1\"\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        stream.write_all(hdr.as_bytes()).unwrap();
                        stream.write_all(&body).unwrap();
                    }
                    other => panic!("unexpected path: {other}"),
                }
            }
        });

        let a_url = format!("http://{addr}/a");
        let b_url = format!("http://{addr}/b");
        let c_url = format!("http://{addr}/c");
        let other_url = format!("http://{addr}/other");
        let opts = HttpOptions { block_size: block as u64, ..HttpOptions::default() };
        let mut reader = RangeReader::open_with(&Remote::Url(a_url.clone()), opts).unwrap();
        // Populate block 2 so blocks 0 and 2 are cached, leaving two disjoint missing runs: 1 and 3.
        reader.seek(SeekFrom::Start((2 * block) as u64)).unwrap();
        let mut blk2 = vec![0u8; block];
        reader.read_exact(&mut blk2).unwrap();
        assert!(!reader.changed());

        let since = file_cache().writes;
        reader.seek(SeekFrom::Start(0)).unwrap();
        let mut all = vec![0u8; total];
        reader.read_exact(&mut all).unwrap();
        assert!(reader.changed());

        let urls = reader.changed_urls();
        assert!(urls.contains(&b_url), "expected {b_url} in {urls:?}");
        assert!(urls.contains(&c_url), "expected {c_url} in {urls:?}");

        let fetcher = ObjectFetcher::new();
        let _ = fetcher.record_change(&Remote::Url(a_url.clone()), &reader.url(), &urls);
        let cache = file_cache();
        assert!(cache.read_written_since(since, &format!("{a_url} k"), &[a_url]));
        assert!(cache.read_written_since(since, &format!("{b_url} k"), &[b_url]));
        assert!(cache.read_written_since(since, &format!("{c_url} k"), &[c_url]));
        assert!(!cache.read_written_since(since, &format!("{other_url} k"), &[other_url]));
        drop(cache);
        server.join().unwrap();
        clear_cache();
    }

    #[test]
    fn documents_found_missing_are_remembered_up_to_a_bound() {
        let mut cache = FileCache::new();
        for i in 0..MISSING_MAX + 10 {
            cache.store_missing(&format!("key {i}"));
        }
        assert_eq!(cache.missing.len(), MISSING_MAX);
        assert_eq!(cache.document("key 0", "http://a/x"), None);
        assert_eq!(cache.document(&format!("key {}", MISSING_MAX + 9), "http://a/x"), Some(None));
        // A document that exists again replaces the memory of its absence.
        let key = format!("key {}", MISSING_MAX + 9);
        cache.store((&key, "http://a/x", false, None), 2, Slot::Whole, Arc::from(&b"{}"[..]), 1024);
        assert_eq!(cache.document(&key, "http://a/x").flatten().as_deref(), Some(&b"{}"[..]));
        // From another origin than the one that answered, it is fetched again.
        assert_eq!(cache.document(&key, "http://b/x"), None);
    }

    #[test]
    fn response_origin_changes_invalidate_all_cached_parts() {
        let mut cache = FileCache::new();
        cache.store(("source", "https://b.example/item.json", false, None), 128, Slot::Block(64, 0), Arc::from(&b"bbbb"[..]), 1024);
        cache.store(("source", "https://a.example/item.json", true, None), 128, Slot::Block(32, 0), Arc::from(&b"aaaa"[..]), 1024);
        let file = cache.files.get("source").unwrap();
        assert!(!file.blocks.contains_key(&(64, 0)));
        assert_eq!(file.blocks[&(32, 0)].as_ref(), b"aaaa");
        assert_eq!(cache.bytes, 4);
        cache.store(("source", "https://A.example:443/other.json", false, None), 128, Slot::Block(64, 1), Arc::from(&b"same"[..]), 1024);
        assert!(cache.files["source"].crossed_origin, "later parts cannot erase redirect history");
        assert!(cache.files["source"].blocks.contains_key(&(32, 0)), "equivalent normalized origins keep their parts");
        assert_eq!(cache.bytes, 8);
    }

    #[test]
    fn document_fetch_refuses_a_cached_prefix_from_another_origin() {
        let _serial = cache_test_guard();
        let (base, _) = test_server(vec![b'a'; 64 * 1024]);
        let remote = Remote::Url(format!("{base}/item.json"));
        let key = Client::new(&remote, HttpOptions::from_env()).cache_key();
        file_cache().store(
            (&key, "https://other.example/item.json", true, None),
            64 * 1024,
            Slot::Prefix,
            Arc::from(vec![b'b'; FIRST_READ as usize]),
            1 << 20,
        );
        let error = get_file_response(&remote, Redirects::Any).err().unwrap();
        assert!(matches!(error, Error::InvalidArgument(ref message) if message.contains("different response origins")), "{error}");
        let fresh = get_file_response(&remote, Redirects::Any).unwrap();
        assert!(fresh.body.iter().all(|byte| *byte == b'a'), "mixed cached parts were discarded");
    }

    #[test]
    fn cached_document_transport_keeps_cross_origin_history() {
        let _serial = cache_test_guard();
        crate::config::with_options(
            &[("GDAL_HTTP_HEADERS", "Authorization: synthetic-test"), ("TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS", "NO")],
            || {
                let data = vec![7; 32 * 1024];
                let (base, seen) = test_server(data.clone());
                let url = format!("{base}/archive.zip");
                let remote = Remote::Url(url.clone());
                let reader = RangeReader::open(&remote).unwrap();
                {
                    let mut shared = reader.lock().unwrap();
                    // The transport returned to its original origin before its bytes were cached.
                    shared.client.observe_response("https://other.example/archive.zip");
                    shared.client.observe_response(&url);
                    shared.store_whole(data.clone().into());
                }
                drop(reader);
                let requests = seen.lock().unwrap().len();
                let policy = crate::stac::AssetReadPolicy::for_document(&url).unwrap().unwrap();
                {
                    let _observer = policy.observe_transport();
                    let mut cached = RangeReader::open(&remote).unwrap();
                    let mut bytes = Vec::new();
                    cached.read_to_end(&mut bytes).unwrap();
                    assert_eq!(bytes, data);
                }
                assert_eq!(seen.lock().unwrap().len(), requests, "the second transport must use cached bytes");
                let _scope = policy.enter().unwrap();
                let source = crate::stac::AssetReadPolicy::nested(&format!("{base}/source.tif"));
                assert!(matches!(source, Err(Error::InvalidArgument(ref text)) if text.contains("TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS")));
            },
        );
    }

    #[test]
    fn file_document_with_small_blocks_does_not_prefetch_extra_header() {
        let _serial = cache_test_guard();
        let data = vec![7; 64 * 1024];
        let (base, seen) = serve_recording(data.clone(), None);
        crate::config::with_options(&[("TERRIO_HTTP_BLOCK_SIZE", "4096")], || {
            let response = get_file_response(&Remote::Url(format!("{base}/document.json")), Redirects::Any).unwrap();
            assert_eq!(response.body, data);
            assert_eq!(header_values(&seen, "range"), ["bytes=0-4095", "bytes=4096-65535"]);
        });
    }

    #[test]
    fn reads_retry_after() {
        assert_eq!(retry_after_seconds(" 120 "), Some(120));
        assert_eq!(retry_after_seconds("Sun, 06 Nov 1994 08:49:37 GMT"), None);
        let soon = retry_after_seconds("Fri, 01 Jan 2100 00:00:00 GMT").expect("a date to come");
        assert!(soon > 2_000_000_000, "{soon}");
        assert_eq!(retry_after_seconds("soon"), None);
    }
    use std::io::{BufRead, BufReader, Write};

    #[test]
    fn reads_listing_xml() {
        let xml = "<ListBucketResult><IsTruncated>true</IsTruncated><CommonPrefixes><Prefix>a/b&amp;c/</Prefix></CommonPrefixes>\
                   <CommonPrefixes><Prefix>a/d/</Prefix></CommonPrefixes><NextContinuationToken>t1</NextContinuationToken></ListBucketResult>";
        let prefixes: Vec<String> =
            xml_elements(xml, "CommonPrefixes").iter().flat_map(|b| xml_elements(b, "Prefix")).map(xml_unescape).collect();
        assert_eq!(prefixes, ["a/b&c/", "a/d/"]);
        assert_eq!(xml_elements(xml, "NextContinuationToken"), ["t1"]);
        assert!(xml_elements("<a>", "a").is_empty());
    }

    /// Lists real public directories of Amazon S3, Google Cloud Storage and Azure Blob Storage
    /// (with a Planetary Computer SAS token): `cargo test -p terrio --lib lists_object_stores -- --ignored`.
    #[test]
    #[ignore = "network"]
    fn lists_object_stores() {
        let s3 = list_subdirectories(&Directory::S3 {
            bucket: "hrrrzarr".into(),
            prefix: "sfc/20240101/20240101_00z_anl.zarr/2m_above_ground".into(),
        })
        .expect("S3 listing")
        .expect("listable");
        assert!(s3.contains(&"TMP".to_string()), "{s3:?}");
        let url = "https://hrrrzarr.s3.amazonaws.com/sfc/20240101/20240101_00z_anl.zarr/2m_above_ground";
        assert_eq!(list_subdirectories(&Directory::Url(url.into())).expect("S3 URL listing"), Some(s3.clone()));
        // Path-style S3 URLs.
        let path_style = "https://s3.us-west-1.amazonaws.com/hrrrzarr/sfc/20240101/20240101_00z_anl.zarr/2m_above_ground";
        assert_eq!(list_subdirectories(&Directory::Url(path_style.into())).expect("path-style listing"), Some(s3));
        let gcs = list_subdirectories(&Directory::Url(
            "https://storage.googleapis.com/cmip6/CMIP6/CMIP/NCAR/CESM2/historical/r1i1p1f1/Amon/ta/gn/v20190308".into(),
        ))
        .expect("GCS listing")
        .expect("listable");
        assert!(gcs.contains(&"ta".to_string()) && gcs.contains(&"lat_bnds".to_string()), "{gcs:?}");
        let token: serde_json::Value = serde_json::from_slice(
            &get(&Remote::Url("https://planetarycomputer.microsoft.com/api/sas/v1/token/daymeteuwest/daymet-zarr".into())).expect("token"),
        )
        .expect("JSON");
        let sas = token["token"].as_str().expect("a token");
        let az = list_subdirectories(&Directory::Url(format!("https://daymeteuwest.blob.core.windows.net/daymet-zarr/daily?{sas}")))
            .expect("Azure listing")
            .expect("listable");
        assert!(az.iter().any(|d| d.ends_with(".zarr")), "{az:?}");
        // A plain HTTP server does not list.
        assert_eq!(list_subdirectories(&Directory::Url("https://example.com/a.zarr".into())).expect("no listing"), None);
    }
    use std::net::TcpListener;

    #[derive(Clone, Copy)]
    pub(crate) enum Mode {
        Ranges,
        NoRanges,
        /// The first response closes before its declared body length.
        BrokenBody,
        /// The first request of each connection fails with 503.
        Flaky,
        /// The first request fails with 503 and a 7-byte body, as an ingestion pipeline's
        /// network-statistics test server answers; every request after it, and every one with
        /// `/denied`, is answered as `Ranges`, but `/denied` with 403 and a 6-byte body.
        FlakyWithBody,
        /// `/old` redirects to `/data`.
        Redirect,
        /// Every request is answered 403, as S3 answers for a missing key or denied access.
        Forbidden,
        /// Range requests are answered 206 with the range in `Content-Range`, but the whole file.
        Oversized,
        /// Range requests are answered 206 with the range, its `Content-Range` giving `*` as the
        /// total length (`bytes 0-4095/*`).
        UnknownLength,
        /// Range requests are answered 206 with the range, without `Content-Range`.
        NoContentRange,
        /// The first request is answered with its range; every later one with the whole file (200).
        FirstRangeOnly,
        /// As `Ranges`, a range past the file's first bytes answered after 1 s.
        Slow,
        /// As `Slow`, the first range past the file's first bytes answered 404.
        SlowFailingOnce,
    }

    /// Serves `data` on a local port. Returns the URL and a counter of the requests served.
    pub(crate) fn serve(data: Vec<u8>, mode: Mode) -> (String, Arc<AtomicU64>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/data", listener.local_addr().unwrap());
        let count = Arc::new(AtomicU64::new(0));
        let counter = count.clone();
        std::thread::spawn(move || {
            let mut failed = false;
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut request_line = String::new();
                let _ = reader.read_line(&mut request_line);
                let mut range = None;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                        break;
                    }
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("range: bytes=") {
                        let (a, b) = v.trim().split_once('-').unwrap();
                        range = Some((a.parse::<usize>().unwrap(), b.parse::<usize>().unwrap()));
                    }
                }
                counter.fetch_add(1, Ordering::SeqCst);
                if matches!(mode, Mode::Slow | Mode::SlowFailingOnce) && range.is_some_and(|(a, _)| a > 0) {
                    std::thread::sleep(Duration::from_secs(1));
                }
                let head = |status: &str, extra: &str, len: usize| {
                    format!("HTTP/1.1 {status}\r\nContent-Length: {len}\r\nConnection: close\r\n{extra}\r\n")
                };
                let response = match (mode, range) {
                    (Mode::Forbidden, _) => head("403 Forbidden", "", 0).into_bytes(),
                    (Mode::SlowFailingOnce, Some((a, _))) if a > 0 && !failed => {
                        failed = true;
                        head("404 Not Found", "", 0).into_bytes()
                    }
                    (Mode::BrokenBody, _) if !failed => {
                        failed = true;
                        [head("200 OK", "", data.len()).into_bytes(), data[..1024].to_vec()].concat()
                    }
                    (Mode::Flaky, _) if !failed => {
                        failed = true;
                        head("503 Service Unavailable", "", 0).into_bytes()
                    }
                    (Mode::FlakyWithBody, _) if request_line.contains("/denied") => {
                        [head("403 Forbidden", "", 6).into_bytes(), b"denied".to_vec()].concat()
                    }
                    (Mode::FlakyWithBody, _) if !failed => {
                        failed = true;
                        [head("503 Service Unavailable", "", 7).into_bytes(), b"retry!!".to_vec()].concat()
                    }
                    (Mode::Redirect, _) if request_line.contains("/old") => head("302 Found", "Location: /data\r\n", 0).into_bytes(),
                    (Mode::NoRanges, _) | (_, None) => [head("200 OK", "", data.len()).into_bytes(), data.clone()].concat(),
                    (Mode::FirstRangeOnly, Some(_)) if failed => [head("200 OK", "", data.len()).into_bytes(), data.clone()].concat(),
                    (Mode::Oversized, Some((a, b))) => {
                        let extra = format!("Content-Range: bytes {a}-{b}/{}\r\n", data.len());
                        [head("206 Partial Content", &extra, data.len()).into_bytes(), data.clone()].concat()
                    }
                    (Mode::UnknownLength | Mode::NoContentRange, Some((a, b))) => {
                        let b = b.min(data.len() - 1);
                        let extra =
                            if matches!(mode, Mode::UnknownLength) { format!("Content-Range: bytes {a}-{b}/*\r\n") } else { String::new() };
                        [head("206 Partial Content", &extra, b - a + 1).into_bytes(), data[a..=b].to_vec()].concat()
                    }
                    (_, Some((a, b))) => {
                        let b = b.min(data.len() - 1);
                        let extra = format!("Content-Range: bytes {a}-{b}/{}\r\n", data.len());
                        [head("206 Partial Content", &extra, b - a + 1).into_bytes(), data[a..=b].to_vec()].concat()
                    }
                };
                let _ = stream.write_all(&response);
                if matches!(mode, Mode::FirstRangeOnly) {
                    failed = true;
                }
            }
        });
        (url, count)
    }

    fn test_data() -> Vec<u8> {
        (0..300_000u32).map(|i| (i * 7 % 251) as u8).collect()
    }

    /// Two readers of a file that want the same bytes at once send one request for them: the
    /// second waits for the first's response and takes its blocks from the process-wide cache.
    #[test]
    fn readers_of_a_file_share_a_request_in_flight() {
        let _serial = cache_test_guard();
        let data = test_data();
        let (url, count) = serve(data.clone(), Mode::Slow);
        let mut first = RangeReader::open_with(&Remote::Url(url.clone()), options()).unwrap();
        let mut second = RangeReader::open_with(&Remote::Url(url), options()).unwrap();
        let opened = count.load(Ordering::SeqCst);
        std::thread::scope(|s| {
            let a = s.spawn(|| read_range(&mut first, 100_000, 40_000));
            // the second asks while the first's request is in flight (answered after 1 s)
            wait_for_request(&count, opened);
            let b = s.spawn(|| read_range(&mut second, 110_000, 20_000));
            assert_eq!(a.join().unwrap(), data[100_000..140_000]);
            assert_eq!(b.join().unwrap(), data[110_000..130_000]);
        });
        // The second's blocks (26-31) are among the first's (24-34): one request.
        assert_eq!(count.load(Ordering::SeqCst) - opened, 1);
    }

    /// A reader whose run another reader fetches only part of requests the whole run, as without
    /// the other reader: sharing never splits a request in two.
    #[test]
    fn a_run_another_reader_fetches_part_of_is_requested_whole() {
        let _serial = cache_test_guard();
        let data = test_data();
        let (url, count) = serve(data.clone(), Mode::Slow);
        let mut first = RangeReader::open_with(&Remote::Url(url.clone()), options()).unwrap();
        let mut second = RangeReader::open_with(&Remote::Url(url), options()).unwrap();
        let opened = count.load(Ordering::SeqCst);
        std::thread::scope(|s| {
            let a = s.spawn(|| read_range(&mut first, 110_000, 20_000));
            wait_for_request(&count, opened);
            // blocks 21-39, around the first's 26-31
            let b = s.spawn(|| read_range(&mut second, 90_000, 70_000));
            assert_eq!(a.join().unwrap(), data[110_000..130_000]);
            assert_eq!(b.join().unwrap(), data[90_000..160_000]);
        });
        assert_eq!(count.load(Ordering::SeqCst) - opened, 2);
    }

    /// A reader waiting for another's request in flight requests the bytes itself when that
    /// request fails.
    #[test]
    fn a_reader_requests_the_bytes_whose_request_in_flight_failed() {
        let _serial = cache_test_guard();
        let data = test_data();
        let (url, count) = serve(data.clone(), Mode::SlowFailingOnce);
        let mut first = RangeReader::open_with(&Remote::Url(url.clone()), options()).unwrap();
        let mut second = RangeReader::open_with(&Remote::Url(url), options()).unwrap();
        let opened = count.load(Ordering::SeqCst);
        std::thread::scope(|s| {
            let a = s.spawn(|| {
                first.seek(SeekFrom::Start(100_000)).unwrap();
                first.read_exact(&mut [0u8; 40_000])
            });
            wait_for_request(&count, opened);
            let b = s.spawn(|| read_range(&mut second, 110_000, 20_000));
            assert!(a.join().unwrap().is_err());
            assert_eq!(b.join().unwrap(), data[110_000..130_000]);
        });
        assert_eq!(count.load(Ordering::SeqCst) - opened, 2);
    }

    /// A reader waiting for another's request in flight stops waiting when its read is cancelled.
    #[test]
    fn a_cancelled_read_stops_waiting_for_a_request_in_flight() {
        let _serial = cache_test_guard();
        let data = test_data();
        let (url, count) = serve(data.clone(), Mode::Slow);
        let mut first = RangeReader::open_with(&Remote::Url(url.clone()), options()).unwrap();
        let mut second = RangeReader::open_with(&Remote::Url(url), options()).unwrap();
        let opened = count.load(Ordering::SeqCst);
        let flag = Arc::new(AtomicBool::new(false));
        std::thread::scope(|s| {
            let a = s.spawn(|| read_range(&mut first, 100_000, 40_000));
            wait_for_request(&count, opened);
            let b = s.spawn(|| {
                let _scope = ReadCancellation::capture_with(flag.clone()).enter();
                second.seek(SeekFrom::Start(110_000)).unwrap();
                second.read_exact(&mut [0u8; 20_000])
            });
            // the second is waiting: all its blocks are among the first's
            std::thread::sleep(Duration::from_millis(100));
            flag.store(true, Ordering::SeqCst);
            assert!(b.join().unwrap().is_err());
            assert_eq!(a.join().unwrap(), data[100_000..140_000]);
        });
        assert_eq!(count.load(Ordering::SeqCst) - opened, 1);
    }

    /// A reader waiting for blocks another reader is fetching takes them as soon as they land,
    /// before the rest of that reader's fetch ends.
    #[test]
    fn a_waiting_reader_takes_blocks_as_they_land() {
        let _serial = cache_test_guard();
        let data = test_data();
        // Each of the first reader's two runs (blocks 24-26 and 48-50) is answered once opened.
        let opened = [Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false))];
        let gates = opened.clone();
        let (url, gate) = serve_gated(data.clone(), move |first, _| {
            let run = match first {
                98_304 => &gates[0],
                196_608 => &gates[1],
                _ => return 206,
            };
            let until = Instant::now() + Duration::from_secs(10);
            while !run.load(Ordering::SeqCst) && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(5));
            }
            206
        });
        let first = RangeReader::open_with(&Remote::Url(url.clone()), options()).unwrap();
        let mut second = RangeReader::open_with(&Remote::Url(url), options()).unwrap();
        std::thread::scope(|s| {
            let a = s.spawn(|| first.prefetch(&[(100_000, 8_000), (200_000, 8_000)]));
            gate.wait_until(|seen| seen.firsts.iter().filter(|&&f| f > 0).count() >= 2, Duration::from_secs(10));
            // the second wants blocks 24-25, of the first's first run
            let b = s.spawn(|| read_range(&mut second, 101_000, 4_000));
            std::thread::sleep(Duration::from_millis(100));
            opened[0].store(true, Ordering::SeqCst);
            let until = Instant::now() + Duration::from_secs(5);
            while !b.is_finished() && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(5));
            }
            let finished = b.is_finished();
            opened[1].store(true, Ordering::SeqCst);
            assert!(finished, "the second reader waited for the first's whole fetch");
            assert_eq!(b.join().unwrap(), data[101_000..105_000]);
            a.join().unwrap().unwrap();
        });
        // the second sent no request: the first's two runs are all the server saw
        let mut asked = gate.ranges_asked();
        asked.sort_unstable();
        assert_eq!(asked, [98_304, 196_608]);
    }

    /// A wait for blocks another reader never releases ends at its limit, and the reader then
    /// requests them itself.
    #[test]
    fn a_wait_for_a_request_in_flight_ends_at_its_limit() {
        let (_claim, _) = Claim::take("a wait's limit", 4096, &[1]);
        let started = Instant::now();
        wait_in_flight("a wait's limit", 4096, &[1], Duration::from_millis(100)).unwrap();
        assert!(started.elapsed() >= Duration::from_millis(100));
    }

    /// A fork ends a wait for another reader's request, as it cancels requests, rather than wait
    /// for the wait's limit.
    #[cfg(unix)]
    #[test]
    fn a_fork_ends_a_wait_for_a_request_in_flight() {
        crate::par::alone(30, || {
            let (claim, _) = Claim::take("a fork's wait", 4096, &[1]);
            let waiter = std::thread::spawn(|| {
                let started = Instant::now();
                wait_in_flight("a fork's wait", 4096, &[1], Duration::from_secs(60)).unwrap();
                started.elapsed()
            });
            std::thread::sleep(Duration::from_millis(100));
            let fork = crate::par::ForkInProgress::begin();
            let waited = waiter.join().unwrap();
            drop(fork);
            drop(claim);
            waited < Duration::from_secs(5)
        });
    }

    /// Readers that ask for an object range while another reader's request for it is in flight take
    /// what it returns, a missing object included; once it is answered, a reader requests it again.
    #[test]
    fn object_reads_in_flight_are_shared_while_they_last() {
        // `clear_cache` of another test would take the flight between the readers.
        let _serial = cache_test_guard();
        let calls = AtomicU64::new(0);
        let (started, go) = (std::sync::Barrier::new(2), std::sync::Barrier::new(2));
        let first = |object: Option<Vec<u8>>| {
            share_object_read(("shared-read-a".into(), String::new()), WAIT_IN_FLIGHT, || {
                calls.fetch_add(1, Ordering::SeqCst);
                started.wait();
                go.wait();
                Ok(object)
            })
        };
        std::thread::scope(|s| {
            let a = s.spawn(|| first(None));
            started.wait();
            let b = s.spawn(|| {
                share_object_read(("shared-read-a".into(), String::new()), WAIT_IN_FLIGHT, || panic!("requested while in flight"))
            });
            // The second reader is waiting once it has taken the flight (it holds one more reference).
            let until = Instant::now() + Duration::from_secs(10);
            while object_flights().reads.get(&("shared-read-a".to_string(), String::new())).is_none_or(|f| Arc::strong_count(f) < 3) {
                assert!(Instant::now() < until, "the second reader did not wait");
                std::thread::sleep(Duration::from_millis(1));
            }
            go.wait();
            assert_eq!(a.join().unwrap().unwrap(), None);
            assert_eq!(b.join().unwrap().unwrap(), None);
        });
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(!object_flights().reads.contains_key(&("shared-read-a".to_string(), String::new())));
        let again = share_object_read(("shared-read-a".into(), String::new()), WAIT_IN_FLIGHT, || Ok(Some(vec![1, 2])));
        assert_eq!(again.unwrap(), Some(vec![1, 2]));
    }

    /// A reader waiting for a request in flight that fails requests the object itself, and the one
    /// whose request failed gets its own error.
    #[test]
    fn a_reader_requests_an_object_whose_request_in_flight_failed() {
        // `clear_cache` of another test would take the flight between the readers.
        let _serial = cache_test_guard();
        let (started, go) = (std::sync::Barrier::new(2), std::sync::Barrier::new(2));
        std::thread::scope(|s| {
            let a = s.spawn(|| {
                share_object_read(("shared-read-b".into(), String::new()), WAIT_IN_FLIGHT, || {
                    started.wait();
                    go.wait();
                    Err(Error::Http("first failed".into()))
                })
            });
            started.wait();
            let b = s.spawn(|| share_object_read(("shared-read-b".into(), String::new()), WAIT_IN_FLIGHT, || Ok(Some(vec![7]))));
            let until = Instant::now() + Duration::from_secs(10);
            while object_flights().reads.get(&("shared-read-b".to_string(), String::new())).is_none_or(|f| Arc::strong_count(f) < 3) {
                assert!(Instant::now() < until, "the second reader did not wait");
                std::thread::sleep(Duration::from_millis(1));
            }
            go.wait();
            assert!(a.join().unwrap().is_err());
            assert_eq!(b.join().unwrap().unwrap(), Some(vec![7]));
        });
    }

    /// A reader waits for a request in flight no longer than its own timeout: after it, it requests
    /// the object itself while the first request is still out.
    #[test]
    fn a_wait_for_an_object_in_flight_ends_at_the_readers_timeout() {
        // `clear_cache` of another test would take the flight between the readers.
        let _serial = cache_test_guard();
        let release = std::sync::Barrier::new(2);
        let started = std::sync::Barrier::new(2);
        std::thread::scope(|s| {
            let a = s.spawn(|| {
                share_object_read(("shared-read-c".into(), String::new()), WAIT_IN_FLIGHT, || {
                    started.wait();
                    release.wait();
                    Ok(Some(vec![1]))
                })
            });
            started.wait();
            let begun = Instant::now();
            let b = share_object_read(("shared-read-c".into(), String::new()), Duration::from_millis(100), || Ok(Some(vec![2])));
            assert_eq!(b.unwrap(), Some(vec![2]), "its own request, the first still out");
            assert!(begun.elapsed() < Duration::from_secs(10));
            release.wait();
            assert_eq!(a.join().unwrap().unwrap(), Some(vec![1]));
        });
    }

    /// A reader that gave up waiting does not count as waiting for the request in flight when it ends:
    /// the object it returns is the request's own buffer, not a copy kept for the reader.
    #[test]
    fn a_reader_that_gave_up_waiting_holds_nothing_of_the_request_in_flight() {
        // `clear_cache` of another test would take the flight between the readers.
        let _serial = cache_test_guard();
        let id = ("http://h/gave-up/chunk 0123".to_string(), "At(0, 8)".to_string());
        let started = std::sync::Barrier::new(2);
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let (fetching, fetching_seen) = std::sync::mpsc::channel::<()>();
        let (finish, finished) = std::sync::mpsc::channel::<()>();
        let (wait, finished) = (Mutex::new(wait), Mutex::new(finished));
        let sent = Mutex::new(Some(vec![1u8; 1000]));
        let address = sent.lock().unwrap().as_ref().unwrap().as_ptr();
        std::thread::scope(|s| {
            let leader = s.spawn(|| {
                share_object_read(id.clone(), WAIT_IN_FLIGHT, || {
                    started.wait();
                    let _ = wait.lock().unwrap().recv_timeout(Duration::from_secs(10));
                    Ok(sent.lock().unwrap().take())
                })
            });
            started.wait();
            let reader = s.spawn(|| {
                share_object_read(id.clone(), Duration::from_millis(50), || {
                    fetching.send(()).unwrap();
                    let _ = finished.lock().unwrap().recv_timeout(Duration::from_secs(10));
                    Ok(Some(vec![2]))
                })
            });
            // The reader gave up and requests the object itself; the request in flight then ends.
            fetching_seen.recv_timeout(Duration::from_secs(10)).unwrap();
            release.send(()).unwrap();
            let sent = leader.join().unwrap().unwrap().unwrap();
            assert_eq!(sent.as_ptr(), address, "no copy was made for a reader that does not wait");
            finish.send(()).unwrap();
            assert_eq!(reader.join().unwrap().unwrap(), Some(vec![2]));
        });
    }

    /// A fetcher that expects the validator of its file's open sends its own requests: a response
    /// of another version of the file than its open read fails its read, which another reader's
    /// response must not hide.
    #[cfg(feature = "grib")]
    #[test]
    fn a_fetcher_expecting_a_validator_does_not_share_requests() {
        let _serial = cache_test_guard();
        let (url, count) = serve(test_data(), Mode::Slow);
        let first = ObjectFetcher::new();
        let second = ObjectFetcher::new();
        second.expect_validator("\"v1\"".into());
        let remote = Remote::Url(url);
        let opened = count.load(Ordering::SeqCst);
        std::thread::scope(|s| {
            let a = s.spawn(|| first.get(&remote, ByteRange::At(100, 50)).unwrap());
            wait_for_request(&count, opened);
            let b = s.spawn(|| second.get(&remote, ByteRange::At(100, 50)).unwrap());
            assert_eq!(a.join().unwrap().unwrap(), test_data()[100..150]);
            assert_eq!(b.join().unwrap().unwrap(), test_data()[100..150]);
        });
        assert_eq!(count.load(Ordering::SeqCst) - opened, 2);
    }

    /// A fetcher of written objects sends its own requests: a 403, an error for it, is a missing
    /// object for the reader whose response it would share.
    #[test]
    fn a_fetcher_of_written_objects_does_not_share_requests() {
        let _serial = cache_test_guard();
        let (url, count) = serve(test_data(), Mode::Slow);
        let (first, second) = (ObjectFetcher::new(), ObjectFetcher::of_written_objects());
        let remote = Remote::Url(url);
        let opened = count.load(Ordering::SeqCst);
        std::thread::scope(|s| {
            let a = s.spawn(|| first.get(&remote, ByteRange::At(100, 50)).unwrap());
            wait_for_request(&count, opened);
            let b = s.spawn(|| second.get(&remote, ByteRange::At(100, 50)).unwrap());
            assert_eq!(a.join().unwrap().unwrap(), test_data()[100..150]);
            assert_eq!(b.join().unwrap().unwrap(), test_data()[100..150]);
        });
        assert_eq!(count.load(Ordering::SeqCst) - opened, 2);
    }

    /// A read that starts after its object was written, or after the cache was cleared, sends its
    /// own request rather than join one sent before.
    #[test]
    fn reads_after_a_write_do_not_join_a_request_sent_before_it() {
        let _serial = cache_test_guard();
        for clear in [false, true] {
            let id = ("http://h/written/chunk 0123".to_string(), "At(0, 8)".to_string());
            let started = std::sync::Barrier::new(2);
            let (release, wait) = std::sync::mpsc::channel::<()>();
            let wait = Mutex::new(wait);
            std::thread::scope(|s| {
                let leader = s.spawn(|| {
                    share_object_read(id.clone(), WAIT_IN_FLIGHT, || {
                        started.wait();
                        let _ = wait.lock().unwrap().recv_timeout(Duration::from_secs(10));
                        Ok(Some(vec![1]))
                    })
                });
                started.wait();
                if clear {
                    clear_cache();
                } else {
                    forget_object(&Remote::Url("http://h/written/chunk".into()));
                }
                let begun = Instant::now();
                let own = share_object_read(id.clone(), WAIT_IN_FLIGHT, || Ok(Some(vec![9])));
                assert_eq!(own.unwrap(), Some(vec![9]), "clear: {clear}");
                assert!(begun.elapsed() < Duration::from_secs(5), "clear: {clear}");
                release.send(()).unwrap();
                assert_eq!(leader.join().unwrap().unwrap(), Some(vec![1]));
            });
        }
    }

    /// The readers of one range that a fetcher's request settings (the User-Agent) tell apart send
    /// their own requests.
    #[test]
    fn requests_with_another_user_agent_are_not_shared() {
        let _serial = cache_test_guard();
        let (url, count) = serve(test_data(), Mode::Slow);
        let first = ObjectFetcher::new();
        let mut options = HttpOptions::from_env();
        options.user_agent = "another/1".into();
        let mut second = ObjectFetcher::new();
        second.agent = agent(&options);
        second.options = options;
        let remote = Remote::Url(url);
        let opened = count.load(Ordering::SeqCst);
        std::thread::scope(|s| {
            let a = s.spawn(|| first.get(&remote, ByteRange::At(100, 50)).unwrap());
            wait_for_request(&count, opened);
            let b = s.spawn(|| second.get(&remote, ByteRange::At(100, 50)).unwrap());
            assert_eq!(a.join().unwrap().unwrap(), test_data()[100..150]);
            assert_eq!(b.join().unwrap().unwrap(), test_data()[100..150]);
        });
        assert_eq!(count.load(Ordering::SeqCst) - opened, 2);
    }

    /// Returns once the server has received a request more than the `seen` it had.
    fn wait_for_request(count: &AtomicU64, seen: u64) {
        let until = Instant::now() + Duration::from_secs(10);
        while count.load(Ordering::SeqCst) == seen {
            assert!(Instant::now() < until, "no request reached the server");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn options() -> HttpOptions {
        HttpOptions { block_size: 4096, cache_size: 1 << 20, retry_delay: Duration::from_millis(1), ..Default::default() }
    }

    fn read_range(r: &mut RangeReader, off: u64, len: usize) -> Vec<u8> {
        r.seek(SeekFrom::Start(off)).unwrap();
        let mut buf = vec![0u8; len];
        r.read_exact(&mut buf).unwrap();
        buf
    }

    #[test]
    fn forbidden_is_missing_only_for_unsigned_requests() {
        let (url, _) = serve(Vec::new(), Mode::Forbidden);
        let mut client = Client::new(&Remote::Url(url), options());
        client.missing_ok = true;
        // Anonymous: a missing key.
        assert_eq!(client.fetch_range(None).unwrap().status, 403);
        // Signed: access denied, an error.
        let creds = Credentials { access_key_id: "AKID".into(), secret_access_key: "secret".into(), session_token: None };
        client.s3 = Some(S3Auth { creds: Some(creds), region: Some("us-east-1".into()), discovered: true });
        assert!(client.fetch_range(None).is_err());
    }

    // A prefix is read through the range reader: a broken first answer (here a 200 of a file
    // within ten times the range, which the reader takes whole) is retried as any first read is.
    #[test]
    fn bounded_prefix_retries_a_broken_body() {
        let data = test_data()[..100_000].to_vec();
        let (url, count) = serve(data.clone(), Mode::BrokenBody);
        let (prefix, length) = read_prefix(&Remote::Url(url), 16_384).unwrap();
        assert_eq!(prefix, data[..16_384]);
        assert_eq!(length, Some(data.len() as u64));
        assert_eq!(count.load(Ordering::SeqCst), 2);
    }

    // A prefix is read through the range reader, as GDAL's `/vsicurl/` reads a header: a server
    // that ignores ranges is refused at the first request for a file over ten times the range
    // ("Range downloading not supported by this server!"), its body unread, and a smaller file is
    // taken from that body.
    #[test]
    fn bounded_prefixes_stop_even_when_ranges_are_ignored() {
        let data = test_data();
        for (mode, len) in [(Mode::Ranges, data.len()), (Mode::NoRanges, 100_000)] {
            let (url, count) = serve(data[..len].to_vec(), mode);
            let (prefix, length) = read_prefix(&Remote::Url(url), 16_384).unwrap();
            assert_eq!(prefix, &data[..16_384]);
            assert_eq!(length, Some(len as u64));
            assert_eq!(count.load(Ordering::SeqCst), 1);
        }
        let (url, count) = serve(data.clone(), Mode::NoRanges);
        let error = read_prefix(&Remote::Url(url), 16_384).unwrap_err().to_string();
        assert!(error.contains("range downloading not supported by this server"), "{error}");
        assert_eq!(count.load(Ordering::SeqCst), 1);
        // A prefix read by identification is in the process-wide cache: the open that follows it
        // makes no request for the same bytes.
        let (url, count) = serve(data.clone(), Mode::Ranges);
        read_prefix(&Remote::Url(url.clone()), 16_384).unwrap();
        let mut reader = RangeReader::open(&Remote::Url(url)).unwrap();
        assert_eq!(read_range(&mut reader, 0, 16_384), &data[..16_384]);
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn reads_ranges_through_the_cache() {
        let data = test_data();
        let (url, count) = serve(data.clone(), Mode::Ranges);
        let mut r = RangeReader::open_with(&Remote::Url(url), options()).unwrap();
        assert_eq!(r.len(), data.len() as u64);
        assert_eq!(count.load(Ordering::SeqCst), 1);
        assert_eq!(read_range(&mut r, 100, 50), data[100..150]);
        assert_eq!(count.load(Ordering::SeqCst), 1, "the first block is cached");
        // Spans three missing blocks: one request.
        assert_eq!(read_range(&mut r, 10_000, 10_000), data[10_000..20_000]);
        assert_eq!(count.load(Ordering::SeqCst), 2);
        assert_eq!(read_range(&mut r, 12_000, 100), data[12_000..12_100]);
        assert_eq!(count.load(Ordering::SeqCst), 2);
        // The end of the file, and past it.
        assert_eq!(read_range(&mut r, data.len() as u64 - 10, 10), data[data.len() - 10..]);
        let mut buf = [0u8; 8];
        assert_eq!(r.read(&mut buf).unwrap(), 0);
    }

    /// What a [`serve_gated`] server has seen.
    #[derive(Default)]
    struct Traffic {
        /// The requests being answered.
        in_flight: usize,
        /// The most requests answered at once.
        most: usize,
        /// The first byte of each request received, in order.
        firsts: Vec<usize>,
    }

    /// The requests a [`serve_gated`] server has seen, which its answers can wait on.
    #[derive(Default)]
    struct Gate {
        seen: Mutex<Traffic>,
        changed: std::sync::Condvar,
    }

    impl Gate {
        /// Waits until `done` holds of what the server has seen, at most `timeout`. What `done`
        /// reads should only grow (`most`, not `in_flight`): another request may be answered, and
        /// out of flight, before this one wakes.
        fn wait_until(&self, done: impl Fn(&Traffic) -> bool, timeout: Duration) {
            let seen = self.seen.lock().unwrap();
            drop(self.changed.wait_timeout_while(seen, timeout, |seen| !done(seen)).unwrap());
        }

        fn most(&self) -> usize {
            self.seen.lock().unwrap().most
        }

        /// The first bytes of the requests received, those of the open's first request (byte 0)
        /// left out.
        fn ranges_asked(&self) -> Vec<usize> {
            self.seen.lock().unwrap().firsts.iter().copied().filter(|&first| first > 0).collect()
        }
    }

    /// Serves `data` by range, a connection per thread. Each request is answered with the status
    /// `answer(its first byte, the gate)` returns, once it returns: 206 with the bytes asked,
    /// another status without a body.
    fn serve_gated(data: Vec<u8>, answer: impl Fn(usize, &Gate) -> u16 + Send + Sync + 'static) -> (String, Arc<Gate>) {
        let answer = Arc::new(answer);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/data", listener.local_addr().unwrap());
        let gate = Arc::new(Gate::default());
        let server_gate = gate.clone();
        let data = Arc::new(data);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let (Ok(mut stream), data, gate, answer) = (stream, data.clone(), server_gate.clone(), answer.clone()) else {
                    continue;
                };
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    loop {
                        let mut range = None;
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 {
                            return;
                        }
                        loop {
                            line.clear();
                            if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                                break;
                            }
                            if let Some(v) = line.to_ascii_lowercase().strip_prefix("range: bytes=") {
                                let (a, b) = v.trim().split_once('-').unwrap();
                                range = Some((a.parse::<usize>().unwrap(), b.parse::<usize>().unwrap().min(data.len() - 1)));
                            }
                        }
                        let (a, b) = range.unwrap_or((0, data.len() - 1));
                        {
                            let mut seen = gate.seen.lock().unwrap();
                            seen.in_flight += 1;
                            seen.most = seen.most.max(seen.in_flight);
                            seen.firsts.push(a);
                        }
                        gate.changed.notify_all();
                        let status = answer(a, &gate);
                        // Out of flight before the answer is sent, so that a client holding the
                        // answer sees it out.
                        gate.seen.lock().unwrap().in_flight -= 1;
                        gate.changed.notify_all();
                        // SHORT_206: a 206 whose body, and length, stop short of the range.
                        let b = if status == SHORT_206 { a + (b - a) / 2 } else { b };
                        let sent = if status == 206 || status == SHORT_206 {
                            let head = format!(
                                "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {a}-{b}/{}\r\n\r\n",
                                b - a + 1,
                                data.len()
                            );
                            stream.write_all(head.as_bytes()).and_then(|()| stream.write_all(&data[a..=b]))
                        } else {
                            stream.write_all(format!("HTTP/1.1 {status} Refused\r\nContent-Length: 0\r\n\r\n").as_bytes())
                        };
                        if sent.is_err() {
                            return;
                        }
                    }
                });
            }
        });
        (url, gate)
    }

    /// A stand-in status for [`serve_gated`]: a `206` with less than the range asked.
    const SHORT_206: u16 = 1206;

    /// The prefetch ranges of `n` runs of blocks far apart (none at the start of the file).
    fn separate_runs(n: u64) -> Vec<(u64, u64)> {
        (0..n).map(|i| ((4 + 8 * i) * 4096, 100)).collect()
    }

    /// More separate runs than one fetch ever has in flight.
    const MANY_RUNS: u64 = (PARALLEL_RUNS + EXTRA_RUNS) as u64 + 1;

    /// A file that holds [`MANY_RUNS`] separate runs.
    fn many_runs_data() -> Vec<u8> {
        (0..2u32 << 20).map(|i| (i * 7 % 251) as u8).collect()
    }

    #[test]
    fn parallel_range_requests_check_consent_with_the_callers_options() {
        // A credentialed asset's file: each request checks consent, which the caller's scope
        // gives and the environment of a request thread would not.
        let data = test_data();
        let (url, gate) = serve_gated(data.clone(), |first, gate| {
            if first > 0 {
                gate.wait_until(|seen| seen.most >= 2, Duration::from_secs(10));
            }
            206
        });
        crate::config::with_options(&[("TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS", "YES")], || {
            let policy = crate::stac::AssetReadPolicy::for_tests(&url, true);
            let _entered = policy.enter().expect("the caller's scope gives consent");
            let mut r = RangeReader::open_with(&Remote::Url(url.clone()), options()).unwrap();
            r.prefetch(&separate_runs(2)).expect("consent given by the caller");
            assert_eq!(gate.most(), 2, "requested in parallel");
            assert_eq!(read_range(&mut r, 12 * 4096, 100), data[12 * 4096..12 * 4096 + 100]);
        });
    }

    #[test]
    fn parallel_range_requests_take_the_policy_the_caller_entered_after_the_open() {
        // A file opened with an authorization header, then read under a STAC asset policy without
        // consent: the request threads check the caller's policy, and send nothing.
        let (url, gate) = serve_gated(test_data(), |_, _| 206);
        let r = crate::config::with_options(&[("GDAL_HTTP_HEADERS", "Authorization: synthetic")], || {
            RangeReader::open_with(&Remote::Url(url.clone()), options()).unwrap()
        });
        let policy = crate::stac::AssetReadPolicy::for_tests(&url, false);
        let _entered = policy.enter().expect("no credentials seen yet");
        let error = r.prefetch(&separate_runs(2)).unwrap_err().to_string();
        assert!(error.contains("TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS"), "{error}");
        assert_eq!(gate.ranges_asked(), Vec::<usize>::new(), "no request sent without consent");
    }

    #[test]
    fn a_failed_run_ends_the_prefetch_with_no_request_left() {
        // The first of more runs than places fails at once; the others sent answer a retryable 503 a
        // little later, and the last waits for a place. The error comes back once the requests in
        // flight are abandoned: none of them is retried, and the last is never sent.
        let data = many_runs_data();
        let runs = separate_runs(MANY_RUNS);
        let failed = runs[0].0 as usize;
        let (url, gate) = serve_gated(data, move |first, _| match first {
            0 => 206,
            first if first == failed => 416,
            _ => {
                std::thread::sleep(Duration::from_millis(200));
                503
            }
        });
        let opts = HttpOptions { max_retry: 5, retry_delay: Duration::from_millis(50), cache_size: 8 << 20, ..options() };
        let r = RangeReader::open_with(&Remote::Url(url), opts).unwrap();
        assert!(r.prefetch(&runs).is_err());
        // Longer than the retries would wait.
        std::thread::sleep(Duration::from_millis(500));
        // The threads that had not taken a request when the run failed take none (the places
        // are not all taken on a loaded machine).
        let asked = gate.ranges_asked();
        let mut once = asked.clone();
        once.sort_unstable();
        once.dedup();
        assert_eq!(once.len(), asked.len(), "no request retried: {asked:?}");
        assert!(asked.contains(&failed), "{asked:?}");
        assert!(!asked.contains(&(runs.last().unwrap().0 as usize)), "none sent after the failure: {asked:?}");
    }

    #[test]
    fn a_failed_run_returns_without_waiting_for_a_stalled_request() {
        // The first run fails at once, the second's request stalls: the error comes back as a
        // serial read would return it (it would not have sent the second request), not once the
        // stalled one ends.
        let runs = separate_runs(2);
        let (failed, stalled) = (runs[0].0 as usize, runs[1].0 as usize);
        let (url, gate) = serve_gated(test_data(), move |first, gate| {
            if first == stalled {
                std::thread::sleep(Duration::from_secs(20));
            } else if first == failed {
                // the stalled request is in flight when the run fails
                gate.wait_until(|seen| seen.most >= 2, Duration::from_secs(10));
                return 416;
            }
            206
        });
        let r = RangeReader::open_with(&Remote::Url(url), options()).unwrap();
        let started = Instant::now();
        assert!(r.prefetch(&runs).is_err());
        assert!(started.elapsed() < Duration::from_secs(10), "waited {:?} for the stalled request", started.elapsed());
        assert_eq!(gate.most(), 2, "the stalled request was in flight when the run failed");
    }

    /// A read's cancellation, taken from the calling thread, stops another thread's range requests.
    #[test]
    fn a_read_cancellation_carries_to_another_thread() {
        assert!(ReadCancellation::current().is_none());
        let flag = Arc::new(AtomicBool::new(false));
        let _scope = ReadCancellation::capture_with(flag.clone()).enter();
        let cancellation = ReadCancellation::current().expect("inside a read's scope");
        flag.store(true, Ordering::SeqCst);
        std::thread::spawn(move || {
            let client = Client::new(&Remote::Url("http://127.0.0.1/unused".into()), options());
            assert!(client.check_cancelled().is_ok(), "a new thread has no cancellation of its own");
            let _scope = cancellation.enter();
            assert!(client.check_cancelled().is_err(), "the caller's cancellation must reach the thread");
        })
        .join()
        .unwrap();
    }

    #[test]
    fn nested_read_cancellation_restores_the_caller_after_unwinding() {
        let client = Client::new(&Remote::Url("http://127.0.0.1/unused".into()), options());
        let outer = Arc::new(AtomicBool::new(false));
        let inner = Arc::new(AtomicBool::new(false));
        let outer_scope = ReadCancellation::capture_with(outer.clone()).enter();
        let cancellation = ReadCancellation::capture_with(inner.clone());
        let panic = std::panic::catch_unwind(|| {
            let _scope = cancellation.enter();
            panic!("a worker failed");
        });
        assert!(panic.is_err());
        assert!(inner.load(Ordering::SeqCst), "a panic cancels siblings");
        assert!(!outer.load(Ordering::SeqCst));
        assert!(client.check_cancelled().is_ok(), "the inner cancellation must be gone");
        outer.store(true, Ordering::SeqCst);
        assert!(client.check_cancelled().is_err(), "the enclosing cancellation must remain");
        drop(outer_scope);
        assert!(client.check_cancelled().is_ok(), "the caller's state must be restored");
    }

    #[test]
    fn a_failed_waiting_read_cancels_a_stalled_response() {
        // Remote Zarr uses nested map_waiting calls for chunks and shard runs. Test either
        // request failing, including a higher-index failure cancelling a lower-index wait.
        for (failed_index, nested, retrying) in [(0, false, false), (1, true, false), (1, true, true)] {
            let runs = separate_runs(2);
            let (failed, stalled) = (runs[failed_index].0 as usize, runs[1 - failed_index].0 as usize);
            let (url, gate) = serve_gated(test_data(), move |first, gate| {
                if first == stalled {
                    if retrying {
                        return 503;
                    }
                    std::thread::sleep(Duration::from_secs(20));
                } else if first == failed {
                    gate.wait_until(|seen| seen.firsts.contains(&stalled), Duration::from_secs(10));
                    return 416;
                }
                206
            });
            let opts = HttpOptions { max_retry: 5, retry_delay: Duration::from_secs(20), ..options() };
            let readers: Vec<_> = (0..2).map(|_| RangeReader::open_with(&Remote::Url(url.clone()), opts.clone()).unwrap()).collect();
            let started = Instant::now();
            let result = crate::par::map_waiting(2, 2, |i| {
                let read = |j| {
                    if j != 0 {
                        return Ok(());
                    }
                    let mut reader = readers[i].clone();
                    reader.seek(SeekFrom::Start(runs[i].0)).unwrap();
                    let mut buf = [0; 100];
                    reader.read_exact(&mut buf).map_err(Error::Io)
                };
                if nested { crate::par::map_waiting(2, 2, read).map(drop) } else { read(0) }
            });
            assert!(result.unwrap_err().to_string().contains("416"), "the initiating error must survive cancellation");
            assert!(started.elapsed() < Duration::from_secs(10), "waited {:?} for the stalled response or retry", started.elapsed());
            let asked = gate.ranges_asked();
            assert!(asked.contains(&stalled), "the stalled request was in flight");
            assert_eq!(asked.len(), 2, "no retry after cancellation");
            // A failed batch must not leave the caller's subsequent requests cancelled.
            RangeReader::open_with(&Remote::Url(url), options()).unwrap();
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_fork_cancels_and_joins_parallel_range_requests() {
        crate::par::alone(45, || {
            // Register the existing fork protocol before the read; range workers must join it
            // even when they do not run on the rayon pool or map_waiting workers (#698).
            crate::par::map_waiting(2, 2, Ok).unwrap();
            let release = Arc::new(AtomicBool::new(false));
            let server_release = release.clone();
            let (url, gate) = serve_gated(test_data(), move |first, _| {
                if first > 0 {
                    let deadline = Instant::now() + Duration::from_secs(30);
                    while !server_release.load(Ordering::SeqCst) && Instant::now() < deadline {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                }
                206
            });
            let reader = RangeReader::open_with(&Remote::Url(url), options()).unwrap();
            let (sent, result) = std::sync::mpsc::channel();
            let reading = std::thread::spawn(move || {
                let read = reader.prefetch(&separate_runs(2));
                sent.send((reader, read)).unwrap();
            });
            gate.wait_until(|seen| seen.most >= 2, Duration::from_secs(10));
            assert_eq!(gate.most(), 2, "the range requests must be in flight");
            let started = Instant::now();
            let exit = crate::par::in_child(10, || crate::par::map_waiting(2, 2, Ok).is_ok_and(|v| v == [0, 1]));
            let cancelled = result.recv_timeout(Duration::from_secs(2));
            let promptly = started.elapsed() < Duration::from_secs(10);
            // Always release the server and join the caller, including on the unfixed code.
            release.store(true, Ordering::SeqCst);
            reading.join().unwrap();
            assert!(promptly, "the fork waited for the stalled server");
            assert!(
                cancelled.as_ref().is_ok_and(|(_, read)| read.as_ref().is_err_and(|error| error.to_string().contains("cancelled"))),
                "the fork must cancel the in-flight requests: {:?}",
                cancelled.as_ref().map(|(_, read)| read)
            );
            let (mut reader, _) = cancelled.unwrap();
            let data = test_data();
            reader.prefetch(&separate_runs(2)).unwrap();
            for (offset, len) in separate_runs(2) {
                assert_eq!(read_range(&mut reader, offset, len as usize), data[offset as usize..(offset + len) as usize]);
            }
            assert_eq!(gate.ranges_asked().len(), 4, "two abandoned requests and two recovered requests");
            exit == Some(0)
        });
    }

    #[test]
    fn a_slow_run_does_not_hold_up_the_requests_after_it() {
        // A run more than the places: the first run is answered only once the last is asked, which
        // happens as soon as another run is answered, not once the first is stored.
        let data = many_runs_data();
        let runs = separate_runs(MANY_RUNS);
        let (slow, last) = (runs[0].0 as usize, runs.last().unwrap().0 as usize);
        let (url, gate) = serve_gated(data.clone(), move |first, gate| {
            if first == slow {
                gate.wait_until(|seen| seen.firsts.contains(&last), Duration::from_secs(10));
            }
            206
        });
        let mut r = RangeReader::open_with(&Remote::Url(url), HttpOptions { cache_size: 8 << 20, ..options() }).unwrap();
        let started = std::time::Instant::now();
        r.prefetch(&runs).unwrap();
        assert!(started.elapsed() < Duration::from_secs(5), "the last run waited for the first: {:?}", started.elapsed());
        assert_eq!(gate.ranges_asked().len(), runs.len());
        assert_eq!(read_range(&mut r, last as u64, 100), data[last..last + 100]);
    }

    #[test]
    fn a_failed_run_behind_a_slow_one_starts_no_other_request() {
        // The fourth of more runs than places fails at once (refused, or a range answered short)
        // while the first is slow and the others answer a little later: no request starts after
        // the failure, though the first is not stored yet.
        for failure in [416, SHORT_206] {
            let data = many_runs_data();
            let runs = separate_runs(MANY_RUNS);
            let (slow, failed) = (runs[0].0 as usize, runs[3].0 as usize);
            let (url, gate) = serve_gated(data, move |first, _| match first {
                0 => 206,
                first if first == failed => failure,
                first => {
                    std::thread::sleep(Duration::from_millis(if first == slow { 500 } else { 200 }));
                    206
                }
            });
            let r = RangeReader::open_with(&Remote::Url(url), HttpOptions { cache_size: 8 << 20, ..options() }).unwrap();
            assert!(r.prefetch(&runs).is_err(), "{failure}");
            let asked = gate.ranges_asked();
            assert!(asked.contains(&failed), "{failure}: {asked:?}");
            assert!(!asked.contains(&(runs.last().unwrap().0 as usize)), "{failure}: none sent after the failure: {asked:?}");
        }
    }

    #[test]
    fn abandoned_parallel_requests_are_counted() {
        // One run is refused while the other is unanswered: the fetch fails and abandons the
        // unanswered request. Every request the server saw is counted for the file, the
        // abandoned one included, with no bytes received.
        let _serial = stats_test_guard();
        let runs = separate_runs(2);
        // the first run, stored first, fails: the second is then abandoned in flight
        let (refused, stalled) = (runs[0].0 as usize, runs[1].0 as usize);
        let release = Arc::new(AtomicBool::new(false));
        let server_release = release.clone();
        let (url, gate) = serve_gated(test_data(), move |first, gate| {
            if first == stalled {
                let deadline = Instant::now() + Duration::from_secs(20);
                while !server_release.load(Ordering::SeqCst) && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(5));
                }
            } else if first == refused {
                gate.wait_until(|seen| seen.firsts.contains(&stalled), Duration::from_secs(10));
                return 416;
            }
            206
        });
        let r = RangeReader::open_with(&Remote::Url(url.clone()), options()).unwrap();
        let name = format!("/vsicurl/{url}");
        let counted = || fetch_stats_by_file().into_iter().find(|(n, _)| n == &name).map(|(_, s)| (s.requests, s.bytes));
        let (_, opened_bytes) = counted().unwrap();
        let started = Instant::now();
        let result = r.prefetch(&runs);
        let promptly = started.elapsed() < Duration::from_secs(10);
        release.store(true, Ordering::SeqCst);
        assert!(result.is_err() && promptly, "the fetch must fail without waiting for the stalled response");
        // every request the server saw, the open's included
        let sent = gate.seen.lock().unwrap().firsts.clone();
        assert!(sent.contains(&stalled) && sent.contains(&refused), "{sent:?}");
        assert_eq!(counted(), Some((sent.len() as u64, opened_bytes)), "requests and bytes counted against those sent: {sent:?}");
    }

    #[test]
    fn responses_cut_short_are_counted_with_their_bytes() {
        // Each response sends 10 of its 100 bytes and closes: every attempt, retried or the last,
        // is counted with the bytes it received.
        let _serial = stats_test_guard();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let served = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let server_served = served.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap_or(0) > 0 && line != "\r\n" {
                    line.clear();
                }
                server_served.fetch_add(1, Ordering::SeqCst);
                let _ = stream
                    .write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-99/1000\r\nContent-Length: 100\r\n\r\n0123456789");
            }
        });
        let opts = HttpOptions { max_retry: 2, ..options() };
        for streamed in [false, true] {
            served.store(0, Ordering::SeqCst);
            let url = format!("{base}/cut-{streamed}");
            let mut client = Client::new(&Remote::Url(url.clone()), opts.clone());
            let result = if streamed {
                client.stream_range(0, 99, None, &mut Vec::new()).map(drop)
            } else {
                client.fetch_range_limited(Some("bytes=0-99".to_string()), None).map(drop)
            };
            assert!(result.is_err(), "streamed={streamed}");
            let n = served.load(Ordering::SeqCst) as u64;
            assert!(n >= 1, "streamed={streamed}");
            let name = format!("/vsicurl/{url}");
            let counted = fetch_stats_by_file().into_iter().find(|(n, _)| n == &name).map(|(_, s)| (s.requests, s.bytes));
            assert_eq!(counted, Some((n, 10 * n)), "streamed={streamed}: {n} responses sent");
        }
    }

    #[test]
    fn a_refused_connection_is_not_counted() {
        // Nothing listens on the port: no request reached a server, none is counted.
        let _serial = stats_test_guard();
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let url = format!("http://127.0.0.1:{port}/refused");
        let mut client = Client::new(&Remote::Url(url.clone()), HttpOptions { max_retry: 2, ..options() });
        assert!(client.fetch_range_limited(Some("bytes=0-99".to_string()), None).is_err());
        let name = format!("/vsicurl/{url}");
        assert!(fetch_stats_by_file().iter().all(|(n, _)| n != &name), "{:?}", fetch_stats_by_file());
    }

    /// A server answering 429 with `retry_after` as the header's value until `busy` has passed
    /// since its first request, then 206 with 100 bytes; with the times its requests came.
    fn serve_busy(retry_after: &'static str, busy: Duration) -> (String, Arc<Mutex<Vec<Instant>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/busy", listener.local_addr().unwrap());
        let times = Arc::new(Mutex::new(Vec::<Instant>::new()));
        let seen = times.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap_or(0) > 0 && line != "\r\n" {
                    line.clear();
                }
                let mut seen = seen.lock().unwrap();
                seen.push(Instant::now());
                let answer = if seen[0].elapsed() < busy {
                    format!(
                        "HTTP/1.1 429 Too Many Requests\r\nRetry-After: {retry_after}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    )
                } else {
                    format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-99/1000\r\nContent-Length: 100\r\nConnection: close\r\n\r\n{}",
                        "x".repeat(100)
                    )
                };
                let _ = stream.write_all(answer.as_bytes());
            }
        });
        (url, times)
    }

    /// A range read waits as long as a 429's `Retry-After` asks, though its own retries would all
    /// come and fail before: 1 ms, 2 ms and 4 ms, against a server busy for a second.
    #[test]
    fn a_range_read_waits_for_retry_after() {
        let (url, times) = serve_busy("1", Duration::from_millis(900));
        let mut client = Client::new(&Remote::Url(url), HttpOptions { max_retry: 3, ..options() });
        let fetched = client.fetch_range_limited(Some("bytes=0-99".to_string()), None).unwrap();
        assert_eq!(fetched.data.len(), 100);
        let times = times.lock().unwrap();
        assert_eq!(times.len(), 2, "one 429, then the retry");
        assert!(times[1] - times[0] >= Duration::from_secs(1), "retried after {:?}", times[1] - times[0]);
    }

    /// `Retry-After: 0` is no wait of its own: the retry delay still applies, and each 429 counts
    /// as an attempt, so a server saying 0 does not use the attempts up at once.
    #[test]
    fn a_retry_after_of_zero_keeps_the_retry_delay() {
        let (url, times) = serve_busy("0", Duration::from_secs(60));
        let opts = HttpOptions { max_retry: 2, retry_delay: Duration::from_millis(100), ..options() };
        let mut client = Client::new(&Remote::Url(url), opts);
        assert!(client.fetch_range_limited(Some("bytes=0-99".to_string()), None).is_err());
        let times = times.lock().unwrap();
        assert_eq!(times.len(), 3, "the first request and two retries");
        assert!(times[2] - times[0] >= Duration::from_millis(300), "asked again after {:?}", times[2] - times[0]);
    }

    /// A JSON request (a STAC search, a page of an OGC API) waits as a range read does: a
    /// `Retry-After` is the least wait, and one of zero keeps the retry delay.
    #[test]
    fn a_json_request_waits_for_retry_after_and_at_least_the_retry_delay() {
        let send = |url: &str, body: Option<&[u8]>, delay: &str| {
            crate::config::with_options(&[("TERRIO_HTTP_MAX_RETRY", "2"), ("TERRIO_HTTP_RETRY_DELAY", delay)], || {
                request(if body.is_some() { "POST" } else { "GET" }, url, body, &[], 1000, Redirects::Any)
            })
        };
        for body in [None, Some(&b"{}"[..])] {
            let (url, times) = serve_busy("0", Duration::from_secs(60));
            assert!(send(&url, body, "0.1").is_err());
            let times = times.lock().unwrap();
            assert_eq!(times.len(), 3, "the first request and two retries");
            assert!(times[2] - times[0] >= Duration::from_millis(300), "asked again after {:?}", times[2] - times[0]);
        }
        let (url, times) = serve_busy("1", Duration::from_millis(900));
        assert_eq!(send(&url, None, "0.001").unwrap().len(), 100);
        assert_eq!(times.lock().unwrap().len(), 2, "one 429, then the retry");
    }

    /// A cancelled read does not sit out a long `Retry-After`.
    #[test]
    fn a_cancel_ends_a_retry_after_wait() {
        let (url, times) = serve_busy("60", Duration::from_secs(600));
        let mut client = Client::new(&Remote::Url(url), HttpOptions { max_retry: 3, ..options() });
        let flag = Arc::new(AtomicBool::new(false));
        client.cancel = Some(flag.clone());
        let asked = times.clone();
        let canceller = std::thread::spawn(move || {
            while asked.lock().unwrap().is_empty() {
                std::thread::sleep(Duration::from_millis(10));
            }
            std::thread::sleep(Duration::from_millis(300));
            flag.store(true, Ordering::SeqCst);
        });
        let started = Instant::now();
        let error = client.fetch_range_limited(Some("bytes=0-99".to_string()), None).err().expect("cancelled");
        canceller.join().unwrap();
        assert!(error.to_string().contains("cancelled"), "{error}");
        assert!(started.elapsed() < Duration::from_secs(5), "waited {:?}", started.elapsed());
        assert_eq!(times.lock().unwrap().len(), 1, "no retry after the cancel");
    }

    /// A server that reads each request's head (and a declared body) and answers it with `answer`
    /// as is, then closes the connection; with the number of requests it read.
    pub(crate) fn serve_raw(answer: &'static [u8]) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let served = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let server_served = served.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let (mut line, mut length) = (String::new(), 0);
                while reader.read_line(&mut line).unwrap_or(0) > 0 && line != "\r\n" {
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = v.trim().parse().unwrap_or(0);
                    }
                    line.clear();
                }
                let _ = (&mut reader).take(length).read_to_end(&mut Vec::new());
                server_served.fetch_add(1, Ordering::SeqCst);
                let _ = stream.write_all(answer);
            }
        });
        (base, served)
    }

    /// The requests and bytes received counted for the file at `url`.
    pub(crate) fn counted_for(url: &str) -> Option<(u64, u64)> {
        let name = format!("/vsicurl/{url}");
        fetch_stats_by_file().into_iter().find(|(n, _)| n == &name).map(|(_, s)| (s.requests, s.bytes))
    }

    #[test]
    fn a_host_that_does_not_resolve_is_not_counted() {
        // `.invalid` never resolves (RFC 6761): no request reached a server, none is counted, for
        // the range reads and the JSON requests.
        let _serial = stats_test_guard();
        let url = "http://nonexistent.invalid/a.tif".to_string();
        let mut client = Client::new(&Remote::Url(url.clone()), HttpOptions { max_retry: 2, ..options() });
        assert!(client.fetch_range_limited(Some("bytes=0-99".to_string()), None).is_err());
        assert_eq!(counted_for(&url), None);
        let url = "http://nonexistent.invalid/search".to_string();
        crate::config::with_options(&[("GDAL_HTTP_MAX_RETRY", "2"), ("GDAL_HTTP_RETRY_DELAY", "0.001")], || {
            assert!(get_json_response(&url, "application/json", 1 << 20).is_err());
        });
        assert_eq!(counted_for(&url), None);
    }

    #[test]
    fn json_requests_unanswered_or_cut_short_are_counted() {
        // A request whose connection closes before an answer, and one whose answer stops at 10 of
        // its 100 bytes: each is counted, with the bytes it received.
        let _serial = stats_test_guard();
        for (answer, bytes) in [(&b""[..], 0), (b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n0123456789", 10)] {
            let (base, served) = serve_raw(answer);
            let url = format!("{base}/search");
            crate::config::with_options(&[("GDAL_HTTP_MAX_RETRY", "0")], || {
                assert!(get_json_response(&url, "application/json", 1 << 20).is_err());
            });
            assert_eq!(served.load(Ordering::SeqCst), 1);
            assert_eq!(counted_for(&url), Some((1, bytes)), "{bytes} bytes received");
            // A POST unanswered counts no bytes sent (how much of its body left is not known); one
            // cut short was answered, so its whole body was sent.
            let url = format!("{base}/post");
            crate::config::with_options(&[("GDAL_HTTP_MAX_RETRY", "0")], || {
                assert!(request_response("POST", &url, Some(&[7; 32]), &[], 1 << 20, Redirects::SameOrigin).is_err());
            });
            let name = format!("/vsicurl/{url}");
            let sent = fetch_stats_by_file().into_iter().find(|(n, _)| n == &name).map(|(_, s)| (s.requests, s.bytes, s.sent_bytes));
            assert_eq!(sent, Some((1, bytes, if bytes == 0 { 0 } else { 32 })), "{bytes} bytes received");
        }
    }

    #[test]
    fn a_range_refused_by_a_server_that_ignores_ranges_is_counted() {
        // A 200 for a range that does not start the file is refused before its body is read.
        let _serial = stats_test_guard();
        let (url, count) = serve(test_data(), Mode::NoRanges);
        let mut client = Client::new(&Remote::Url(url.clone()), options());
        let error = client.fetch_range_limited(Some("bytes=100-199".to_string()), None).map(drop).unwrap_err().to_string();
        assert!(error.contains("range downloading not supported"), "{error}");
        assert_eq!(count.load(Ordering::SeqCst), 1);
        assert_eq!(counted_for(&url), Some((1, 0)));
    }

    #[test]
    fn prefetch_requests_separate_runs_in_parallel() {
        let data = test_data();
        for parallel in [true, false] {
            // Each request waits for three in flight: the three runs together, unless serial.
            let wait = if parallel { Duration::from_secs(10) } else { Duration::from_millis(100) };
            let (url, gate) = serve_gated(data.clone(), move |first, gate| {
                if first > 0 {
                    gate.wait_until(|seen| seen.most >= 3, wait);
                }
                206
            });
            let opts = HttpOptions { parallel_ranges: parallel, ..options() };
            let mut r = RangeReader::open_with(&Remote::Url(url), opts).unwrap();
            r.prefetch(&[(10 * 4096, 100), (30 * 4096, 100), (60 * 4096, 5000)]).unwrap();
            assert_eq!(gate.most(), if parallel { 3 } else { 1 }, "parallel_ranges={parallel}");
            assert_eq!(gate.ranges_asked().len(), 3);
            assert_eq!(read_range(&mut r, 60 * 4096, 5000), data[60 * 4096..60 * 4096 + 5000]);
            assert_eq!(read_range(&mut r, 10 * 4096, 100), data[10 * 4096..10 * 4096 + 100]);
        }
    }

    /// A thread holds the round trips by URL when another forks: the fork waits for it, and the
    /// child's first remote client, which takes them, does not hang.
    #[test]
    #[cfg(unix)]
    fn a_child_never_starts_with_the_round_trips_by_url_held() {
        crate::par::alone(60, || {
            let holding = Arc::new(AtomicBool::new(false));
            let h = holding.clone();
            let holder = std::thread::spawn(move || {
                let held = fastest_by_url();
                h.store(true, Ordering::Release);
                std::thread::sleep(Duration::from_millis(300));
                drop(held);
            });
            while !holding.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(1));
            }
            let exit = crate::par::in_child(30, || {
                drop(fastest_response("https://fork.example/f.parquet"));
                true
            });
            assert_eq!(exit, Some(0), "the child hung on the lock (None) or failed (1)");
            holder.join().unwrap();
            true
        });
    }

    #[test]
    fn a_url_signed_again_shares_its_fastest_response() {
        let first = fastest_response("https://fastest.example/f.parquet?X-Amz-Signature=1");
        let again = fastest_response("https://fastest.example/f.parquet?X-Amz-Signature=2#part");
        assert!(Arc::ptr_eq(&first, &again), "the query string and fragment are left out");
        assert!(!Arc::ptr_eq(&first, &fastest_response("https://fastest.example/g.parquet")));
    }

    #[test]
    fn multirange_counts_only_the_values_it_knows() {
        for (value, expected) in
            [("PARALLEL", Some(true)), ("serial", Some(false)), (" Single_Get ", Some(false)), ("yes", None), ("", None)]
        {
            let got = crate::config::with_options(&[("TERRIO_HTTP_MULTIRANGE", value)], HttpOptions::multirange);
            assert_eq!(got, expected, "{value:?}");
            let parallel = crate::config::with_options(&[("TERRIO_HTTP_MULTIRANGE", value)], || HttpOptions::from_env().parallel_ranges);
            assert_eq!(parallel, expected.unwrap_or(true), "{value:?}");
        }
        let gdal = crate::config::with_options(&[("GDAL_HTTP_MULTIRANGE", "SERIAL")], HttpOptions::multirange);
        assert_eq!(gdal, Some(false));
    }

    #[test]
    fn over_a_slow_link_runs_are_not_split_but_separate_runs_go_together() {
        // `unsplit_from(ZERO)`: any measured response makes the link slow. After the open's
        // response, a 2.5 MiB run is one request; three separate runs are still in flight
        // together (each waits for three).
        let data: Vec<u8> = (0..5u32 << 20).map(|i| (i * 7 % 251) as u8).collect();
        let (from, len) = (4096u64, 5u64 << 19);
        let separate = [(3u64 << 20, 100), ((3u64 << 20) + 20 * 4096, 100), ((3u64 << 20) + 50 * 4096, 5000)];
        let (url, gate) = serve_gated(data.clone(), move |first, gate| {
            if first as u64 >= separate[0].0 {
                gate.wait_until(|seen| seen.most >= 3, Duration::from_secs(10));
            }
            206
        });
        let opts = HttpOptions { cache_size: 64 << 20, ..options() };
        let mut r = RangeReader::open_with(&Remote::Url(url), opts).unwrap();
        r.unsplit_from(Duration::ZERO);
        r.prefetch(&[(from, len)]).unwrap();
        assert_eq!(gate.ranges_asked(), [4096], "the run in one request");
        assert_eq!(read_range(&mut r, from, len as usize), data[from as usize..(from + len) as usize]);
        r.prefetch(&separate).unwrap();
        assert_eq!(gate.ranges_asked().len(), 4);
        assert_eq!(gate.most(), 3, "separate runs together");
        let (at, n) = separate[2];
        assert_eq!(read_range(&mut r, at, n as usize), data[at as usize..(at + n) as usize]);
    }

    #[test]
    fn a_long_run_is_fetched_in_pieces_in_parallel() {
        // 2.5 MiB in one range (640 blocks of 4 KiB): two pieces of 1.25 MiB in flight together
        // (each waits for both), one request when serial. Then 1 MiB and a block, under twice
        // SPLIT_RUN_BYTES: one request, without a small piece for the rest.
        let data: Vec<u8> = (0..5u32 << 20).map(|i| (i * 7 % 251) as u8).collect();
        let (from, len) = (4096u64, 5u64 << 19);
        let (short_from, short_len) = (3u64 << 20, (1u64 << 20) + 4096);
        for parallel in [true, false] {
            let wait = if parallel { Duration::from_secs(10) } else { Duration::from_millis(100) };
            let (url, gate) = serve_gated(data.clone(), move |first, gate| {
                if first > 0 && (first as u64) < short_from {
                    gate.wait_until(|seen| seen.most >= 2, wait);
                }
                206
            });
            let opts = HttpOptions { parallel_ranges: parallel, cache_size: 64 << 20, ..options() };
            let mut r = RangeReader::open_with(&Remote::Url(url), opts).unwrap();
            r.prefetch(&[(from, len)]).unwrap();
            let mut asked = gate.ranges_asked();
            asked.sort_unstable();
            let pieces: Vec<usize> = if parallel { vec![4096, 4096 + 320 * 4096] } else { vec![4096] };
            assert_eq!(asked, pieces, "parallel_ranges={parallel}");
            assert_eq!(gate.most(), if parallel { 2 } else { 1 }, "parallel_ranges={parallel}");
            assert_eq!(read_range(&mut r, from, len as usize), data[from as usize..(from + len) as usize]);
            r.prefetch(&[(short_from, short_len)]).unwrap();
            assert_eq!(gate.ranges_asked().len(), pieces.len() + 1, "one request for a run under 2 MiB");
            assert_eq!(read_range(&mut r, short_from, short_len as usize), data[short_from as usize..(short_from + short_len) as usize]);
        }
    }

    #[test]
    fn prefetch_only_leaves_out_the_blocks_between_ranges_at_a_cut() {
        // Two ranges of 320 blocks of 4 KiB, two blocks apart: one joined run of 642 blocks,
        // fetched in two pieces. An equal split cuts it at block 385, the second hole block, and
        // fetches both; `prefetch_only` cuts it at the hole and requests neither. Two requests
        // either way, and the ranges read without another.
        let data: Vec<u8> = (0..5u32 << 20).map(|i| (i * 7 % 251) as u8).collect();
        let (a, b) = ((64 * 4096u64, 320 * 4096u64), (386 * 4096u64, 320 * 4096u64));
        for (only, second) in [(false, 385 * 4096), (true, 386 * 4096)] {
            let (url, gate) = serve_gated(data.clone(), |_, _| 206);
            let opts = HttpOptions { cache_size: 64 << 20, ..options() };
            let mut r = RangeReader::open_with(&Remote::Url(url), opts).unwrap();
            if only { r.prefetch_only(&[a, b]) } else { r.prefetch(&[a, b]) }.unwrap();
            let mut asked = gate.ranges_asked();
            asked.sort_unstable();
            assert_eq!(asked, [64 * 4096, second], "only={only}");
            for (off, len) in [a, b] {
                assert_eq!(read_range(&mut r, off, len as usize), data[off as usize..(off + len) as usize]);
            }
            assert_eq!(gate.ranges_asked().len(), 2, "only={only}");
        }
    }

    /// The most requests a prefetch of `runs` separate runs of 4 KiB had in flight, each held until
    /// `full` are and for 300 ms more, in which one too many would be sent, from a server whose
    /// fastest response took `fastest` (set after the open). Its bytes are checked.
    fn most_in_flight(runs: u64, full: usize, fastest: Duration) -> usize {
        let data = many_runs_data();
        let all = runs as usize + 1; // and the open's request
        let (url, gate) = serve_gated(data.clone(), move |first, gate| {
            if first > 0 {
                gate.wait_until(|seen| seen.most >= full || seen.firsts.len() >= all, Duration::from_secs(10));
                gate.wait_until(|seen| seen.most > full || seen.firsts.len() >= all, Duration::from_millis(300));
            }
            206
        });
        let opts = HttpOptions { cache_size: 8 << 20, ..options() };
        let mut r = RangeReader::open_with(&Remote::Url(url.clone()), opts).unwrap();
        fastest_response(&url).store(fastest.as_micros().try_into().unwrap(), Ordering::Relaxed);
        let runs = separate_runs(runs);
        r.prefetch(&runs).unwrap();
        for &(off, len) in &runs {
            assert_eq!(read_range(&mut r, off, len as usize), data[off as usize..(off + len) as usize]);
        }
        assert_eq!(gate.ranges_asked().len(), runs.len(), "the runs were all prefetched");
        gate.most()
    }

    /// A prefetch of many runs from a file whose fastest response took `EXTRA_RUNS_FROM` or more
    /// has `EXTRA_RUNS` requests in flight beyond `PARALLEL_RUNS`, or those that other fetches
    /// leave it, and gives them back; from a faster one, `PARALLEL_RUNS`. In a process of its
    /// own (`par::alone`), as the fetches of other tests take some too.
    #[test]
    fn a_prefetch_of_many_runs_has_more_requests_in_flight_only_from_a_slow_file() {
        crate::par::alone(60, || {
            let slow = EXTRA_RUNS_FROM * 2;
            let most = most_in_flight(MANY_RUNS, PARALLEL_RUNS + EXTRA_RUNS, slow);
            assert_eq!(most, PARALLEL_RUNS + EXTRA_RUNS);
            let others = ExtraRuns::take(EXTRA_RUNS - 2);
            assert_eq!(most_in_flight(MANY_RUNS, PARALLEL_RUNS + 2, slow), PARALLEL_RUNS + 2);
            let rest = ExtraRuns::take(EXTRA_RUNS);
            assert_eq!(rest.0, 2, "the prefetch gave its own back");
            assert_eq!(most_in_flight(9, PARALLEL_RUNS, slow), PARALLEL_RUNS);
            // Those a fetch cannot use, as when the OS refuses its threads, go back at once.
            let mut others = others;
            others.keep(1);
            let freed = ExtraRuns::take(EXTRA_RUNS);
            assert_eq!(freed.0, EXTRA_RUNS - 3, "only the kept one and the rest stay taken");
            drop((others, rest, freed));
            assert_eq!(most_in_flight(MANY_RUNS, PARALLEL_RUNS, Duration::ZERO), PARALLEL_RUNS, "a fast server");
            EXTRA_TAKEN.load(Ordering::SeqCst) == 0
        });
    }

    /// A process under a memory limit of less than 1 GiB holds an eighth of it in the blocks of its
    /// open files; from 1 GiB up, or without a limit, they are bounded by their caches alone.
    #[test]
    fn file_blocks_are_an_eighth_of_a_memory_limit() {
        assert_eq!(block_budget(None), None);
        assert_eq!(block_budget(Some(64 << 30)), None);
        assert_eq!(block_budget(Some(1 << 30)), None);
        assert_eq!(block_budget(Some(512 << 20)), Some(64 << 20));
        assert_eq!(block_budget(Some(256 << 20)), Some(32 << 20));
    }

    /// Under a memory limit the open files share a budget for their blocks. A file read alone
    /// caches the whole budget, however many others are open, and the files read before it give
    /// their blocks back, the least recently read first, so that together they hold the budget and
    /// a read's blocks at most; files read at once each cache their share. In a process of its own
    /// whose limit, 4 MiB, leaves 512 KiB (128 blocks of 4 KiB) for the open files' caches, of 256
    /// blocks each without it; each file is 74 blocks.
    #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
    #[test]
    fn open_files_share_the_blocks_a_memory_limit_holds() {
        crate::par::alone(120, || {
            let data = test_data();
            let (url, _) = serve(data.clone(), Mode::Ranges);
            let limit = crate::vsi::tests::RssLimit::set(4 << 20);
            assert_eq!(block_budget(crate::usable_memory()), Some(512 << 10));
            let mut files: Vec<RangeReader> =
                (0..4).map(|_| RangeReader::open_with(&Remote::Url(url.clone()), options()).unwrap()).collect();
            let blocks = |r: &RangeReader| r.shared.lock().unwrap().cache_blocks();
            let held = |r: &RangeReader| r.shared.lock().unwrap().blocks.len();
            assert_eq!(blocks(&files[0]), 128, "a file read alone caches the whole budget");
            for i in 0..files.len() {
                for off in (0..data.len()).step_by(16 << 10) {
                    let len = (16 << 10).min(data.len() - off);
                    assert_eq!(read_range(&mut files[i], off as u64, len), data[off..off + len]);
                }
                assert_eq!(held(&files[i]), 74, "a file read alone keeps its blocks");
                let total: usize = files.iter().map(held).sum();
                assert!(total <= 128, "{total} blocks held: the budget at most");
            }
            let total: usize = files.iter().map(held).sum();
            assert_eq!(total, 128, "the budget");
            let all: Vec<usize> = files.iter().map(held).collect();
            assert_eq!(all, [0, 0, 54, 74], "the files read least recently gave their blocks back");
            assert_eq!(BUDGET_HELD.load(Ordering::Relaxed), 128 * 4096, "counted as held, in bytes");
            // Four files read at once: 128 blocks for 4 files, counted 7.
            BUDGET_AT_ONCE.store(4, Ordering::Relaxed);
            assert_eq!(blocks(&files[0]), 18, "the share of a file read with others");
            files.truncate(1);
            assert_eq!(blocks(&files[0]), 128, "no more files read at once than are open");
            assert_eq!(BUDGET_HELD.load(Ordering::Relaxed), 0, "the closed files held nothing");
            drop(limit);
            assert_eq!(blocks(&files[0]), 128, "a reader keeps the budget it opened with");
            let open_free = RangeReader::open_with(&Remote::Url(url), options()).unwrap();
            assert_eq!(blocks(&open_free), 256, "no limit: the cache's size");
            true
        });
    }

    /// Under a memory limit, the files read most recently, as many as were read at once, keep
    /// their blocks when another file's read takes the budget's excess back, and so does a file
    /// being read: those read before them give theirs. Here with 2 files read at once (each
    /// caching 42 of the budget's 128 blocks of 4 KiB), and reads of 40 blocks.
    #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
    #[test]
    fn the_files_read_last_keep_their_blocks_under_a_memory_limit() {
        crate::par::alone(120, || {
            let data = test_data();
            let (url, _) = serve(data.clone(), Mode::Ranges);
            let _limit = crate::vsi::tests::RssLimit::set(4 << 20);
            let mut files: Vec<RangeReader> =
                (0..5).map(|_| RangeReader::open_with(&Remote::Url(url.clone()), options()).unwrap()).collect();
            BUDGET_AT_ONCE.store(2, Ordering::Relaxed);
            let held = |r: &RangeReader| r.shared.lock().unwrap().blocks.len();
            let len = 40 * 4096;
            for file in &mut files[..3] {
                assert_eq!(read_range(file, 0, len), data[..len]);
                assert_eq!(held(file), 40);
            }
            assert_eq!([held(&files[0]), held(&files[1]), held(&files[2])], [40, 40, 40], "120 blocks: within the budget");
            // A look at a file is no read of it: files[1] stays the least recently read.
            assert!(files[1].url().ends_with(url.rsplit('/').next().unwrap()));
            // A file being read (locked) is not taken from.
            let first = files[0].clone();
            let busy = first.lock().unwrap();
            assert_eq!(read_range(&mut files[3], 0, len), data[..len]);
            let left = [held(&files[1]), held(&files[2]), held(&files[3])];
            drop(busy);
            assert_eq!(left, [8, 40, 40], "the least recently read file not being read gave back");
            // Locking files[0] counted as reading it, after files[1] and files[2]: of the files
            // other than the one being read, only the one read last (files[3]) keeps its blocks.
            assert_eq!(read_range(&mut files[4], 0, len), data[..len]);
            let all: Vec<usize> = files.iter().map(held).collect();
            assert_eq!(all, [40, 0, 8, 40, 40], "the files read least recently gave back first");
            true
        });
    }

    /// Under a memory limit, the blocks a file reads as it opens count too: those over the budget
    /// are taken back from the other files at once, not when the next read ends.
    #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
    #[test]
    fn opening_a_file_takes_the_blocks_over_a_memory_limit_back() {
        crate::par::alone(120, || {
            let data = test_data();
            let (url, _) = serve(data.clone(), Mode::Ranges);
            let _limit = crate::vsi::tests::RssLimit::set(4 << 20);
            let open = || RangeReader::open_with(&Remote::Url(url.clone()), options()).unwrap();
            let mut files = [open(), open()];
            for file in &mut files {
                assert_eq!(read_range(file, 0, data.len()), data);
            }
            assert_eq!(BUDGET_HELD.load(Ordering::Relaxed), 512 << 10, "the budget's bytes");
            let opened = open();
            assert!(!opened.shared.lock().unwrap().blocks.is_empty(), "the file holds the blocks it opened with");
            assert_eq!(BUDGET_HELD.load(Ordering::Relaxed), 512 << 10, "the budget's bytes, with the file opened");
            true
        });
    }

    /// Under a memory limit the budget counts bytes, not blocks: files opened with other block
    /// sizes share it by what they hold. Here a file of 4 KiB blocks reads all of its 74 blocks,
    /// then one of 16 KiB blocks all of its 19, which leaves them 88 KiB over the 512 KiB budget:
    /// the first gives back 22 of its blocks of 4 KiB.
    #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
    #[test]
    fn a_memory_limit_counts_the_bytes_of_blocks_of_any_size() {
        crate::par::alone(120, || {
            let data = test_data();
            let (url, _) = serve(data.clone(), Mode::Ranges);
            let _limit = crate::vsi::tests::RssLimit::set(4 << 20);
            let mut small = RangeReader::open_with(&Remote::Url(url.clone()), options()).unwrap();
            let mut large = RangeReader::open_with(&Remote::Url(url), HttpOptions { block_size: 16 << 10, ..options() }).unwrap();
            let held = |r: &RangeReader| r.shared.lock().unwrap().blocks.len();
            for file in [&mut small, &mut large] {
                for off in (0..data.len()).step_by(16 << 10) {
                    let len = (16 << 10).min(data.len() - off);
                    assert_eq!(read_range(file, off as u64, len), data[off..off + len]);
                }
            }
            assert_eq!(held(&large), 19, "the file read last keeps its blocks");
            assert_eq!(held(&small), 74 - 22, "the other gives back the bytes over the budget");
            assert_eq!(BUDGET_HELD.load(Ordering::Relaxed), 512 << 10, "the budget's bytes");
            true
        });
    }

    /// Under a memory limit a read takes the blocks over the budget back from the others as it
    /// stores them, not only once it ends: of 512 KiB, a file holding 74 blocks of 4 KiB gives back
    /// 6 while another, still being read, stores 60.
    #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
    #[test]
    fn a_read_takes_the_blocks_over_a_memory_limit_back_as_it_stores_them() {
        crate::par::alone(120, || {
            let data = test_data();
            let (url, _) = serve(data.clone(), Mode::Ranges);
            let _limit = crate::vsi::tests::RssLimit::set(4 << 20);
            let mut first = RangeReader::open_with(&Remote::Url(url.clone()), options()).unwrap();
            let second = RangeReader::open_with(&Remote::Url(url), options()).unwrap();
            assert_eq!(read_range(&mut first, 0, data.len()), data);
            assert_eq!(first.shared.lock().unwrap().blocks.len(), 74);
            let mut reading = second.lock().unwrap();
            reading.store(0, data[..60 * 4096].to_vec(), false);
            assert_eq!(first.shared.lock().unwrap().blocks.len(), 68, "the idle file gave back during the read");
            assert_eq!(BUDGET_HELD.load(Ordering::Relaxed), 512 << 10, "the budget's bytes, during the read");
            drop(reading);
            assert_eq!(BUDGET_HELD.load(Ordering::Relaxed), 512 << 10, "and after it");
            true
        });
    }

    /// Under a memory limit a file read alone, which took the whole budget, keeps only its share
    /// once files are read at once, recent as its read is: of 256 KiB (64 blocks of 4 KiB) shared
    /// by 2 files read at once (21 blocks each), it gives back the 21 another file then reads.
    #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
    #[test]
    fn a_file_read_alone_gives_back_its_blocks_over_its_share_once_files_are_read_at_once() {
        crate::par::alone(120, || {
            let data = test_data();
            let (url, _) = serve(data.clone(), Mode::Ranges);
            let _limit = crate::vsi::tests::RssLimit::set(2 << 20);
            let mut alone = RangeReader::open_with(&Remote::Url(url.clone()), options()).unwrap();
            let mut other = RangeReader::open_with(&Remote::Url(url), options()).unwrap();
            let held = |r: &RangeReader| r.shared.lock().unwrap().blocks.len();
            for off in (0..64 * 4096).step_by(16 << 10) {
                assert_eq!(read_range(&mut alone, off as u64, 16 << 10), data[off..off + (16 << 10)]);
            }
            assert_eq!(held(&alone), 64, "the whole budget, read alone");
            BUDGET_AT_ONCE.store(2, Ordering::Relaxed);
            assert_eq!(read_range(&mut other, 0, 21 * 4096), data[..21 * 4096]);
            assert_eq!([held(&alone), held(&other)], [43, 21], "the recent file kept its share, not all it held");
            assert_eq!(BUDGET_HELD.load(Ordering::Relaxed), 256 << 10);
            true
        });
    }

    /// Under a memory limit a file's first read, made as it opens, is taken back from the others
    /// as a read's blocks are: with a budget of 64 blocks of 4 KiB held by one file, opening
    /// another leaves them 64 blocks together.
    #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
    #[test]
    fn a_files_first_read_is_taken_back_from_the_others_under_a_memory_limit() {
        crate::par::alone(120, || {
            let data = test_data();
            let (url, _) = serve(data.clone(), Mode::Ranges);
            let _limit = crate::vsi::tests::RssLimit::set(2 << 20);
            let mut first = RangeReader::open_with(&Remote::Url(url.clone()), options()).unwrap();
            for off in (0..64 * 4096).step_by(16 << 10) {
                assert_eq!(read_range(&mut first, off as u64, 16 << 10), data[off..off + (16 << 10)]);
            }
            let opts = HttpOptions { ingested_bytes_at_open: Some(8 * 4096), ..options() };
            let second = RangeReader::open_with(&Remote::Url(url), opts).unwrap();
            let held = |r: &RangeReader| r.shared.lock().unwrap().blocks.len();
            assert_eq!([held(&first), held(&second)], [56, 8], "the first file gave back the second's first blocks");
            assert_eq!(BUDGET_HELD.load(Ordering::Relaxed), 256 << 10);
            true
        });
    }

    /// In a child of `fork`, the reads of the parent's other threads count as neither busy nor
    /// read at once, and a read the forking thread ends there counts no lower than none.
    #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
    #[test]
    fn a_fork_child_counts_none_of_the_parents_reads_under_a_memory_limit() {
        crate::par::alone(120, || {
            let data = test_data();
            let (url, _) = serve(data, Mode::Ranges);
            let _limit = crate::vsi::tests::RssLimit::set(4 << 20);
            let file = RangeReader::open_with(&Remote::Url(url), options()).unwrap();
            let reading = file.lock().unwrap();
            let usage = reading.budget_use.clone().unwrap();
            assert_eq!((BUDGET_BUSY.load(Ordering::Relaxed), usage.busy.load(Ordering::Relaxed)), (1, true));
            budget_after_fork();
            assert_eq!((BUDGET_BUSY.load(Ordering::Relaxed), BUDGET_AT_ONCE.load(Ordering::Relaxed)), (0, 0));
            assert!(!usage.busy.load(Ordering::Relaxed));
            drop(reading);
            assert_eq!(BUDGET_BUSY.load(Ordering::Relaxed), 0, "no wrap below none");
            true
        });
    }

    #[test]
    fn prefetch_merges_ranges() {
        let data = test_data();
        let (url, count) = serve(data.clone(), Mode::Ranges);
        let mut r = RangeReader::open_with(&Remote::Url(url), options()).unwrap();
        // Blocks 10-11 and 13 merge (gap of one block); block 40 is fetched apart.
        r.prefetch(&[(40_960, 5000), (13 * 4096 + 5, 10), (40 * 4096, 100)]).unwrap();
        assert_eq!(count.load(Ordering::SeqCst), 3);
        assert_eq!(read_range(&mut r, 41_000, 4000), data[41_000..45_000]);
        assert_eq!(read_range(&mut r, 12 * 4096, 4096), data[12 * 4096..13 * 4096]);
        assert_eq!(read_range(&mut r, 40 * 4096, 100), data[40 * 4096..40 * 4096 + 100]);
        assert_eq!(count.load(Ordering::SeqCst), 3);
    }

    // A TIFF's byte counts reach `prefetch` unchecked: a count near `u64::MAX` must not wrap the
    // range's end (which planned about 2^48 blocks and aborted on the allocation).
    #[test]
    fn a_prefetch_whose_end_overflows_is_clamped_to_the_file() {
        // The read after the prefetch must find its blocks in the process-wide cache too.
        let _guard = cache_test_guard();
        let data = test_data();
        let (url, count) = serve(data.clone(), Mode::Ranges);
        let mut r = RangeReader::open_with(&Remote::Url(url), options()).unwrap();
        let opened = count.load(Ordering::SeqCst);
        r.prefetch(&[(16, u64::MAX - 15), (5, u64::MAX)]).unwrap();
        // The prefetch fetched (the blocks to the file's end, or their first batch) ...
        assert!(count.load(Ordering::SeqCst) > opened);
        let prefetched = count.load(Ordering::SeqCst);
        // ... so that a read just past the first block needs no request of its own.
        let at = 4096 + 16;
        assert_eq!(read_range(&mut r, at, 100), data[at as usize..at as usize + 100]);
        assert_eq!(count.load(Ordering::SeqCst), prefetched);
    }

    /// The inclusive byte ranges of the requests a [`test_server`] saw.
    fn requested(seen: &[Option<String>]) -> Vec<(u64, u64)> {
        seen.iter()
            .filter_map(|r| r.as_deref()?.strip_prefix("bytes=")?.split_once('-').map(|(a, b)| (a.parse().unwrap(), b.parse().unwrap())))
            .collect()
    }

    // A prefetch larger than the cache (a whole COG's tiles read as one window) is fetched in
    // batches as it is read, each byte once: fetched whole, it was evicted before it was read and
    // fetched again a block per request.
    #[test]
    fn a_prefetch_larger_than_the_cache_is_fetched_once_in_batches() {
        let data = test_data();
        let (url, seen) = test_server(data.clone());
        let opts = HttpOptions { cache_size: 16 * 4096, ..options() };
        let mut r = RangeReader::open_with(&Remote::Url(format!("{url}/big.bin")), opts).unwrap();
        r.prefetch(&[(0, data.len() as u64)]).unwrap();
        let mut read = Vec::new();
        r.read_to_end(&mut read).unwrap();
        assert!(read == data);
        let ranges = requested(&seen.lock().unwrap());
        let bytes: u64 = ranges.iter().map(|(a, b)| b - a + 1).sum();
        // The first read, then batches of half the cache (8 blocks), merged across the prefix.
        assert!(bytes <= data.len() as u64 + 2 * 4096, "{bytes} bytes in {ranges:?}");
        assert!(ranges.len() <= 2 + data.len().div_ceil(8 * 4096), "{ranges:?}");
        // A block of the prefetch read again once evicted is fetched alone, not with a batch.
        let before = seen.lock().unwrap().len();
        assert_eq!(read_range(&mut r, 5 * 4096 + 100, 50), data[5 * 4096 + 100..5 * 4096 + 150]);
        let again: Vec<Option<String>> = seen.lock().unwrap()[before..].to_vec();
        assert!(again.len() <= 1 && again.iter().flatten().all(|r| r == "bytes=20480-24575"), "{again:?}");
    }

    // A read longer than a batch of a prefetch: the blocks past its batch are fetched with the read,
    // and leave the plan too, so that one of them read again once evicted is fetched alone.
    #[test]
    fn blocks_a_read_fetched_past_its_batch_leave_the_plan() {
        let _guard = cache_eviction_test_guard();
        let data = test_data();
        let (url, seen) = test_server(data.clone());
        let opts = HttpOptions { cache_size: 16 * 4096, ..options() };
        let mut r = RangeReader::open_with(&Remote::Url(format!("{url}/long.bin")), opts).unwrap();
        r.prefetch(&[(0, data.len() as u64)]).unwrap();
        // Blocks 0-19: 1-8 fetched by the prefetch, 9-16 a batch, 17-19 with the read.
        assert_eq!(read_range(&mut r, 0, 20 * 4096), data[..20 * 4096]);
        let mut rest = Vec::new();
        r.read_to_end(&mut rest).unwrap();
        assert!(rest == data[20 * 4096..]);
        let before = seen.lock().unwrap().len();
        assert_eq!(read_range(&mut r, 18 * 4096, 100), data[18 * 4096..18 * 4096 + 100]);
        assert_eq!(requested(&seen.lock().unwrap()[before..]), [(18 * 4096, 19 * 4096 - 1)]);
    }

    // A read longer than half the cache, with nothing prefetched, is fetched in requests of at
    // most half the cache's blocks, not in one request for the whole read.
    #[test]
    fn a_read_longer_than_half_the_cache_is_fetched_in_bounded_requests() {
        let data = test_data();
        let (url, seen) = test_server(data.clone());
        let opts = HttpOptions { cache_size: 16 * 4096, ..options() };
        let mut r = RangeReader::open_with(&Remote::Url(format!("{url}/read.bin")), opts).unwrap();
        let before = seen.lock().unwrap().len();
        assert_eq!(read_range(&mut r, 0, 20 * 4096), data[..20 * 4096]);
        let ranges = requested(&seen.lock().unwrap()[before..]);
        assert!(!ranges.is_empty() && ranges.iter().all(|(a, b)| b - a < 8 * 4096), "{ranges:?}");
    }

    // A sparse prefetch larger than the cache (every third block: batches merge across two-block
    // gaps) read in file order and in reverse: each request spans at most half the cache, gaps
    // included. In file order no block is fetched twice; in reverse, only the first batch, which
    // the prefetch fetched before the reads began at the other end.
    #[test]
    fn a_sparse_prefetch_larger_than_the_cache_is_fetched_in_bounded_batches() {
        let data = test_data();
        let (url, seen) = test_server(data.clone());
        let opts = HttpOptions { cache_size: 16 * 4096, ..options() };
        let blocks: Vec<u64> = (1..70).step_by(3).collect();
        for (name, reverse) in [("forward.bin", false), ("reverse.bin", true)] {
            let before = seen.lock().unwrap().len();
            let mut r = RangeReader::open_with(&Remote::Url(format!("{url}/{name}")), opts.clone()).unwrap();
            r.prefetch(&blocks.iter().map(|b| (b * 4096, 4096)).collect::<Vec<_>>()).unwrap();
            let mut order = blocks.clone();
            if reverse {
                order.reverse();
            }
            for b in order {
                let at = (b * 4096) as usize;
                assert_eq!(read_range(&mut r, b * 4096, 4096), data[at..at + 4096], "{name} block {b}");
            }
            let ranges = requested(&seen.lock().unwrap()[before..]);
            assert!(ranges.iter().all(|(a, b)| b - a < 8 * 4096), "{name}: {ranges:?}");
            let refetched: u64 =
                blocks.iter().filter(|&&b| ranges.iter().filter(|(s, e)| *s <= b * 4096 && b * 4096 <= *e).count() > 1).count() as u64;
            // The first batch: blocks 1, 4 and 7, within half the cache (8 blocks) of block 1.
            assert!(refetched <= if reverse { 3 } else { 0 }, "{name}: {refetched} blocks fetched twice in {ranges:?}");
        }
    }

    // A prefetch over half the cache but within it (the rows of tiles of a window, far apart in
    // the file) is fetched at once by the prefetch, in one round of requests.
    #[test]
    fn a_prefetch_within_the_cache_fetches_its_far_apart_runs_at_once() {
        let data = test_data();
        let (url, seen) = test_server(data.clone());
        // 32 blocks of cache; 27 blocks in three runs, 17 or more blocks apart.
        let opts = HttpOptions { cache_size: 32 * 4096, ..options() };
        let mut r = RangeReader::open_with(&Remote::Url(format!("{url}/rows.bin")), opts).unwrap();
        let runs = [(4096, 9 * 4096), (30 * 4096, 9 * 4096), (60 * 4096, 9 * 4096)];
        let before = seen.lock().unwrap().len();
        r.prefetch(&runs).unwrap();
        let mut asked = requested(&seen.lock().unwrap()[before..]);
        asked.sort_unstable();
        assert_eq!(asked, runs.map(|(off, len)| (off, off + len - 1)));
        for (off, len) in runs {
            assert_eq!(read_range(&mut r, off, len as usize), data[off as usize..(off + len) as usize]);
        }
        assert_eq!(seen.lock().unwrap().len(), before + 3, "the reads needed no other request");
    }

    #[test]
    fn slot_shares_give_each_run_a_slot_and_split_the_rest_by_length() {
        assert_eq!(slot_shares(&[100], 8), [8]);
        assert_eq!(slot_shares(&[10, 10, 10], 8), [3, 3, 2]);
        assert_eq!(slot_shares(&[10240, 512], 8), [7, 1]);
        assert_eq!(slot_shares(&[1; 8], 8), [1; 8]);
        // More runs than slots: shares by length, some 0 (a piece each through the slots).
        let many = slot_shares(&[50, 1, 1, 1, 1, 1, 1, 1, 1, 1], 8);
        assert!(many.iter().sum::<u64>() <= 8 && many[0] >= 7, "{many:?}");
        assert_eq!(slot_shares(&[], 8), Vec::<u64>::new());
    }

    #[test]
    fn split_span_cuts_at_holes_near_equal_cuts() {
        // No hole: equal pieces, the first ones a block longer.
        let all: Vec<u64> = (0..=100).collect();
        assert_eq!(split_span(&all, 0, 100, 4), [(0, 25), (26, 50), (51, 75), (76, 100)]);
        // A hole at an equal cut is left out; cuts with no hole near stay equal.
        let one: Vec<u64> = (0..=49).chain(52..=99).collect();
        assert_eq!(split_span(&one, 0, 99, 4), [(0, 24), (25, 49), (52, 74), (75, 99)]);
        // Row groups of 7 blocks read, 2 skipped (a column read by none): 8 pieces, each cut at a
        // hole, so 7 holes (14 blocks) are not requested.
        let groups: Vec<u64> = (0..16).flat_map(|g| g * 9..g * 9 + 7).collect();
        let pieces = split_span(&groups, 0, 141, 8);
        assert_eq!(pieces.len(), 8);
        assert!(pieces.iter().all(|&(a, b)| groups.binary_search(&a).is_ok() && groups.binary_search(&b).is_ok()), "{pieces:?}");
        assert_eq!(pieces.iter().map(|&(a, b)| b - a + 1).sum::<u64>(), 142 - 14);
        // Small pieces: a hole at the cut is left out; a cut that would leave a piece empty after
        // a hole is skipped; more pieces than blocks make a piece a block.
        assert_eq!(split_span(&[0, 1, 3, 4], 0, 4, 2), [(0, 1), (3, 4)]);
        assert_eq!(split_span(&[0, 2], 0, 2, 3), [(0, 0), (2, 2)]);
        assert_eq!(split_span(&[0, 1, 2], 0, 2, 8), [(0, 0), (1, 1), (2, 2)]);
        // No wanted blocks given: equal pieces, holes or not.
        assert_eq!(split_span(&[], 0, 99, 4), [(0, 24), (25, 49), (50, 74), (75, 99)]);
        // Any wanted blocks: at most the pieces asked, in order, non-empty, within the run, every
        // wanted block in one.
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut next = |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        for _ in 0..2000 {
            let mut blocks = vec![0u64];
            for _ in 0..next(60) {
                let last = *blocks.last().unwrap();
                blocks.push(last + 1 + next(3));
            }
            let end = *blocks.last().unwrap();
            let pieces = 1 + next(8);
            let split = split_span(&blocks, 0, end, pieces);
            assert!(!split.is_empty() && split.len() as u64 <= pieces, "{blocks:?} {pieces} {split:?}");
            assert!(split.iter().all(|&(a, b)| a <= b && b <= end), "{split:?}");
            assert!(split.windows(2).all(|w| w[0].1 < w[1].0), "{split:?}");
            assert!(blocks.iter().all(|b| split.iter().any(|&(a, z)| (a..=z).contains(b))), "{blocks:?} {split:?}");
        }
    }

    // A prefetch that cannot fit beside the cached blocks its ranges cover drops nothing to make
    // room: its 10 blocks fit the half-cache budget of a first batch, so they are fetched whole.
    #[test]
    fn a_plan_that_cannot_fit_beside_its_cached_blocks_drops_nothing() {
        let data = test_data();
        let (url, _seen) = test_server(data.clone());
        // 20 blocks of cache, full of blocks 10 to 29; the prefetch covers 15 of them and plans
        // 10 new blocks: 25 do not fit in 20.
        let opts = HttpOptions { cache_size: 20 * 4096, ..options() };
        let mut r = RangeReader::open_with(&Remote::Url(format!("{url}/no-room.bin")), opts).unwrap();
        assert_eq!(read_range(&mut r, 10 * 4096, 20 * 4096), data[10 * 4096..30 * 4096]);
        r.prefetch(&[(15 * 4096, 15 * 4096), (40 * 4096, 10 * 4096)]).unwrap();
        let s = r.lock().unwrap();
        assert!((10..30).chain(40..50).all(|b| s.blocks.contains_key(&b)), "no block of the earlier read dropped, the new ones fetched");
        drop(s);
        // Fetched in one batch, but not held together by the cache: reads on several threads
        // would evict each other's blocks.
        assert!(!r.prefetched_whole(), "a plan that does not fit beside its cached blocks is not whole");
        assert_eq!(read_range(&mut r, 40 * 4096, 10 * 4096), data[40 * 4096..50 * 4096]);
        r.prefetch(&[(40 * 4096, 10 * 4096)]).unwrap();
        assert!(r.prefetched_whole(), "blocks all cached are whole");
    }

    // A plan over the cache's room but under the cache, with room past half the cache, is
    // fetched in batches of half the cache: the first stops at half the cache, not at the room.
    #[test]
    fn a_plan_over_the_room_left_starts_with_half_the_cache() {
        let data = test_data();
        let (url, seen) = test_server(data.clone());
        // 20 blocks of cache holding 6 (room 14); 17 new blocks, with the 6 covered: 23 > 20.
        let opts = HttpOptions { cache_size: 20 * 4096, ..options() };
        let mut r = RangeReader::open_with(&Remote::Url(format!("{url}/half.bin")), opts).unwrap();
        assert_eq!(read_range(&mut r, 10 * 4096, 6 * 4096), data[10 * 4096..16 * 4096]);
        let before = seen.lock().unwrap().len();
        r.prefetch(&[(10 * 4096, 6 * 4096), (40 * 4096, 17 * 4096)]).unwrap();
        let asked = requested(&seen.lock().unwrap()[before..]);
        assert_eq!(asked, [(40 * 4096, 50 * 4096 - 1)], "the first batch is half the cache");
        assert_eq!(read_range(&mut r, 40 * 4096, 17 * 4096), data[40 * 4096..57 * 4096]);
    }

    // A run of 40 MiB and one of 2 MiB take 7 slots and 1: every run has its slot, so the pieces
    // fit in the 8 slots.
    #[test]
    fn each_run_of_a_prefetch_has_a_request_slot() {
        let data: Vec<u8> = (0..46u32 << 20).map(|i| (i * 7 % 251) as u8).collect();
        let (url, seen) = test_server(data.clone());
        let opts = HttpOptions { cache_size: 64 << 20, ..options() };
        let mut r = RangeReader::open_with(&Remote::Url(format!("{url}/long-short.bin")), opts).unwrap();
        let runs = [(1u64 << 20, 40u64 << 20), (43 << 20, 2 << 20)];
        let before = seen.lock().unwrap().len();
        r.prefetch(&runs).unwrap();
        let asked = requested(&seen.lock().unwrap()[before..]);
        assert_eq!(asked.len(), PARALLEL_RUNS, "{asked:?}");
        assert!(asked.contains(&(43 << 20, (45 << 20) - 1)), "the short run in one piece: {asked:?}");
        for (off, len) in runs {
            assert_eq!(read_range(&mut r, off, len as usize), data[off as usize..(off + len) as usize]);
        }
    }

    // A long-lived reader whose cache is full of earlier reads still fetches a plan that fits in
    // the cache in one batch: the oldest blocks the prefetch does not cover make room for it.
    #[test]
    fn a_full_cache_makes_room_for_a_prefetch_that_fits() {
        let data = test_data();
        let (url, seen) = test_server(data.clone());
        // 20 blocks of cache; 15 blocks in three runs, far apart.
        let opts = HttpOptions { cache_size: 20 * 4096, ..options() };
        let mut r = RangeReader::open_with(&Remote::Url(format!("{url}/full.bin")), opts).unwrap();
        // An earlier read fills the cache, one of its blocks covered by the next prefetch.
        assert_eq!(read_range(&mut r, 10 * 4096, 20 * 4096), data[10 * 4096..30 * 4096]);
        let runs = [(4096, 5 * 4096), (30 * 4096, 5 * 4096), (60 * 4096, 5 * 4096), (29 * 4096, 100)];
        let before = seen.lock().unwrap().len();
        r.prefetch(&runs).unwrap();
        let mut asked = requested(&seen.lock().unwrap()[before..]);
        asked.sort_unstable();
        let want: Vec<_> = runs[..3].iter().map(|&(off, len)| (off, off + len - 1)).collect();
        assert_eq!(asked, want, "one batch, the cached block kept");
        for (off, len) in runs {
            assert_eq!(read_range(&mut r, off, len as usize), data[off as usize..(off + len) as usize]);
        }
        assert_eq!(seen.lock().unwrap().len(), before + 3, "the reads needed no other request");
    }

    // Long runs of one prefetch share the request slots: three runs of 4 MiB are fetched in 3, 3
    // and 2 pieces, 8 requests, one per slot.
    #[test]
    fn long_runs_of_one_prefetch_share_the_request_slots() {
        let data: Vec<u8> = (0..20u32 << 20).map(|i| (i * 7 % 251) as u8).collect();
        let (url, seen) = test_server(data.clone());
        let opts = HttpOptions { cache_size: 64 << 20, ..options() };
        let mut r = RangeReader::open_with(&Remote::Url(format!("{url}/long-rows.bin")), opts).unwrap();
        let runs = [(1u64 << 20, 4u64 << 20), (7 << 20, 4 << 20), (13 << 20, 4 << 20)];
        let before = seen.lock().unwrap().len();
        r.prefetch(&runs).unwrap();
        let asked = requested(&seen.lock().unwrap()[before..]);
        assert_eq!(asked.len(), PARALLEL_RUNS, "{asked:?}");
        let sizes: std::collections::BTreeSet<u64> = asked.iter().map(|(a, b)| b - a + 1).collect();
        // 4 MiB (1024 blocks) in 3 pieces: 342, 341 and 341 blocks; in 2: 512 each.
        assert_eq!(sizes, [341 * 4096, 342 * 4096, 512 * 4096].into(), "{asked:?}");
        for (off, len) in runs {
            assert_eq!(read_range(&mut r, off, len as usize), data[off as usize..(off + len) as usize]);
        }
        assert_eq!(seen.lock().unwrap().len(), before + PARALLEL_RUNS, "the reads needed no other request");
    }

    /// A child forked while other threads read remote files reads remote files too: the locks of
    /// remote reads that every thread shares (the cache of remote files, the request statistics,
    /// the path-specific options) are held by the forking thread across the fork, never left held
    /// in the child by a thread it does not have. In a process of its own (`par::alone`).
    ///
    /// Not on macOS: there a child forked while another thread was in the middle of a remote
    /// read died of SIGTRAP (exit by signal 5), as forked children of multi-threaded test
    /// processes do in `par`'s tests. The cause is unconfirmed; the lock-only regression below
    /// checks the hand-off on macOS without calling system networking libraries in the child.
    #[test]
    #[cfg(all(unix, not(target_os = "macos")))]
    fn a_child_forked_during_remote_reads_reads_remote_files() {
        crate::par::alone(90, || {
            use std::sync::atomic::AtomicBool;
            let (url, _) = serve(test_data(), Mode::Ranges);
            // One read first, which does the one-time initializations of the code a read runs
            // (the dependencies' lazy statics, such as the HTTP client's default headers): no
            // lock can hold those across a fork, and a child forked while another thread was in
            // the middle of one would wait for it forever. Forking in the middle of an operation
            // is what GDAL forbids too; the locks shared by reads that follow are the subject.
            let mut r = RangeReader::open_with(&Remote::Url(url.clone()), options()).unwrap();
            assert_eq!(read_range(&mut r, 0, 1000), test_data()[..1000]);
            let stop = Arc::new(AtomicBool::new(false));
            let mut threads = Vec::new();
            // A thread reading a remote file in a loop, as an application's worker does.
            let (u, s) = (url.clone(), stop.clone());
            threads.push(std::thread::spawn(move || {
                while !s.load(Ordering::Acquire) {
                    let mut r = RangeReader::open_with(&Remote::Url(u.clone()), options()).unwrap();
                    assert_eq!(read_range(&mut r, 100_000, 10_000), test_data()[100_000..110_000]);
                }
            }));
            // A thread holding those locks for a while at a time, so that every fork finds them held.
            let s = stop.clone();
            threads.push(std::thread::spawn(move || {
                while !s.load(Ordering::Acquire) {
                    {
                        let _cache = file_cache();
                        let _hosts = stats(&HOST_STATS);
                        let _files = stats(&FILE_STATS);
                        let _options = path_options_read();
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
            }));
            std::thread::sleep(Duration::from_millis(50));
            for _ in 0..5 {
                let u = url.clone();
                let exit = crate::par::in_child(30, move || {
                    RangeReader::open_with(&Remote::Url(u), options())
                        .is_ok_and(|mut r| read_range(&mut r, 200_000, 1000) == test_data()[200_000..201_000])
                });
                assert_eq!(exit, Some(0), "the child hung (None) or failed (1)");
            }
            stop.store(true, Ordering::Release);
            for t in threads {
                t.join().unwrap();
            }
            true
        });
    }

    /// Each HTTP lock independently delays a fork until its holder releases it, and is available
    /// in both processes afterwards. Unlike a remote read in the child, this also runs on macOS:
    /// no HTTP agent, resolver or proxy settings are initialized. Independent probes of the actual
    /// locks catch any omitted guard, even if the holder's sleep ends before the fork is scheduled.
    #[test]
    #[cfg(unix)]
    fn each_remote_read_lock_is_handed_off_across_a_fork() {
        use std::any::Any;

        struct Case {
            name: &'static str,
            hold: fn() -> Box<dyn Any>,
            available: fn() -> bool,
        }

        crate::par::alone(60, || {
            crate::par::fork_safe();
            let cases = [
                Case { name: "file cache", hold: || Box::new(FILE_CACHE.lock().unwrap()), available: || FILE_CACHE.try_lock().is_ok() },
                Case { name: "budget files", hold: || Box::new(budget_files()), available: || BUDGET_FILES.try_lock().is_ok() },
                Case {
                    name: "host statistics",
                    hold: || Box::new(HOST_STATS.lock().unwrap()),
                    available: || HOST_STATS.try_lock().is_ok(),
                },
                Case {
                    name: "file statistics",
                    hold: || Box::new(FILE_STATS.lock().unwrap()),
                    available: || FILE_STATS.try_lock().is_ok(),
                },
                Case {
                    name: "path options reader",
                    hold: || Box::new(PATH_OPTIONS.read().unwrap()),
                    available: || PATH_OPTIONS.try_write().is_ok(),
                },
                Case {
                    name: "path options writer",
                    hold: || Box::new(PATH_OPTIONS.write().unwrap()),
                    available: || PATH_OPTIONS.try_read().is_ok(),
                },
                Case {
                    name: "retry warnings",
                    hold: || Box::new(RETRY_WARNINGS.lock().unwrap()),
                    available: || RETRY_WARNINGS.try_lock().is_ok(),
                },
                Case {
                    name: "process agent",
                    hold: || Box::new(PROCESS_AGENT.lock().unwrap()),
                    available: || PROCESS_AGENT.try_lock().is_ok(),
                },
                Case {
                    name: "learned S3 regions",
                    hold: || Box::new(S3_REGIONS.lock().unwrap()),
                    available: || S3_REGIONS.try_lock().is_ok(),
                },
            ];
            // Check each guard independently of thread scheduling. A fork that is delayed until
            // after the holder's sleep below must not hide an omitted lock in `hold_for_fork`.
            let mut held = Vec::new();
            hold_for_fork(&mut held);
            for case in &cases {
                assert!(!(case.available)(), "{}: hold_for_fork omitted the lock", case.name);
            }
            drop(held);
            for Case { name, hold, available } in cases {
                assert!(available(), "{name}: dropping the guards did not release the lock");
                let (holding, released) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
                let (h, r) = (holding.clone(), released.clone());
                let holder = std::thread::spawn(move || {
                    // Only this lock is held: another lock cannot accidentally serialize the fork.
                    let guard = hold();
                    h.store(true, Ordering::Release);
                    std::thread::sleep(Duration::from_millis(300));
                    r.store(true, Ordering::Release);
                    drop(guard);
                });
                while !holding.load(Ordering::Acquire) {
                    std::thread::sleep(Duration::from_millis(1));
                }
                let exit = crate::par::in_child(10, || {
                    // Check the child's snapshot, before trying the lock: the parent's later
                    // release cannot make a fork that skipped this lock look successful.
                    released.load(Ordering::Acquire) && available()
                });
                holder.join().unwrap();
                assert_eq!(exit, Some(0), "{name}: the fork skipped the lock, the child failed or timed out");
                assert!(available(), "{name}: the parent did not release the fork's guard");
            }
            true
        });
    }

    /// A child forked while another thread records a retry warning records its own: the retry
    /// warnings' lock is held by the forking thread across the fork, as the other locks of remote
    /// reads are, never left held in the child by a thread it does not have. In a process of its
    /// own (`par::alone`), so that no other test delays the fork until the lock is free anyway
    /// (one that held the fork's other locks would).
    #[test]
    #[cfg(unix)]
    fn a_child_forked_while_a_retry_warning_is_recorded_records_its_own() {
        use std::sync::atomic::AtomicBool;
        crate::par::alone(60, || {
            let (holding, released) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
            let (h, r) = (holding.clone(), released.clone());
            // A thread recording a warning when the fork starts, holding the lock long enough that
            // the fork finds it held.
            let holder = std::thread::spawn(move || {
                let warnings = retry_warnings();
                h.store(true, Ordering::Release);
                std::thread::sleep(Duration::from_millis(300));
                r.store(true, Ordering::Release);
                drop(warnings);
            });
            while !holding.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(1));
            }
            // The grandchild checks that the fork waited for the lock, then records and takes a
            // warning of its own; no other process sees its recording.
            let exit = crate::par::in_child(10, move || {
                record_retry_warnings(true);
                retry_warning(503, "http://127.0.0.1/forked-child.bin", Duration::from_millis(500), 0);
                released.load(Ordering::Acquire) && take_retry_warnings().iter().any(|w| w.contains("forked-child.bin"))
            });
            holder.join().is_ok() && exit == Some(0)
        });
    }

    /// A child forked while another thread holds the process agent's lock gets an agent of its
    /// own: the lock is held by the forking thread across the fork, as the module's other locks
    /// are, never left held in the child by a thread it does not have.
    #[test]
    #[cfg(unix)]
    fn a_child_forked_while_the_process_agent_lock_is_held_gets_its_own() {
        use std::sync::atomic::AtomicBool;
        crate::par::alone(60, || {
            let (holding, released) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
            let (h, r) = (holding.clone(), released.clone());
            let holder = std::thread::spawn(move || {
                crate::par::fork_safe();
                let agent = PROCESS_AGENT.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                h.store(true, Ordering::Release);
                std::thread::sleep(Duration::from_millis(300));
                r.store(true, Ordering::Release);
                drop(agent);
            });
            while !holding.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(1));
            }
            let exit = crate::par::in_child(10, move || {
                let options = HttpOptions::default();
                process_agent(agent_settings(&options), &options);
                released.load(Ordering::Acquire)
            });
            holder.join().is_ok() && exit == Some(0)
        });
    }

    /// A server keeping its connections open (HTTP/1.1 keep-alive) answering any range of
    /// `data` at any path, and the number of connections it has accepted.
    #[cfg(unix)]
    fn serve_keep_alive(data: Vec<u8>) -> (String, Arc<AtomicU64>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let connections = Arc::new(AtomicU64::new(0));
        let accepted = connections.clone();
        let data = Arc::new(data);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                accepted.fetch_add(1, Ordering::SeqCst);
                let data = data.clone();
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    loop {
                        let head = read_head(&mut reader);
                        if head.is_empty() {
                            return;
                        }
                        let range = head.iter().find_map(|l| {
                            let l = l.to_ascii_lowercase();
                            let (a, b) = l.strip_prefix("range: bytes=")?.split_once('-')?;
                            Some((a.parse::<usize>().ok()?, b.parse::<usize>().ok()?.min(data.len() - 1)))
                        });
                        let (a, b) = range.unwrap_or((0, data.len() - 1));
                        let status = if range.is_some() { "206 Partial Content" } else { "200 OK" };
                        let head = format!(
                            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nContent-Range: bytes {a}-{b}/{}\r\n\r\n",
                            b - a + 1,
                            data.len()
                        );
                        if stream.write_all(&[head.as_bytes(), &data[a..=b]].concat()).is_err() {
                            return;
                        }
                    }
                });
            }
        });
        (url, connections)
    }

    /// A server answering requests on each connection with successive `heads` (then the last)
    /// and "ok", never closing a
    /// connection itself, and the number of connections it has accepted.
    fn serve_open_connections(heads: Vec<&'static str>, split: bool) -> (String, Arc<AtomicU64>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let connections = Arc::new(AtomicU64::new(0));
        let accepted = connections.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                accepted.fetch_add(1, Ordering::SeqCst);
                let heads = heads.clone();
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut request = 0;
                    while !read_head(&mut reader).is_empty() {
                        let head = heads[request.min(heads.len() - 1)];
                        request += 1;
                        let response = format!("{head}\r\nContent-Length: 2\r\n\r\nok");
                        let result = if split {
                            let boundary = response.find("\r\n\r\n").unwrap() + 4;
                            stream.write_all(&response.as_bytes()[..boundary]).and_then(|_| {
                                std::thread::sleep(std::time::Duration::from_millis(10));
                                stream.write_all(&response.as_bytes()[boundary..])
                            })
                        } else {
                            stream.write_all(response.as_bytes())
                        };
                        if result.is_err() {
                            return;
                        }
                    }
                });
            }
        });
        (url, connections)
    }

    /// An HTTP/1.0 response without the keep-alive option ends its connection (RFC 9112, section
    /// 9.3): the next request opens another one rather than being sent on a connection the server
    /// may have closed (issue #632). With `Connection: keep-alive`, or in HTTP/1.1, the
    /// connection is reused. The server here leaves every connection open, so a reuse shows.
    #[test]
    fn http10_responses_without_keep_alive_end_their_connection() {
        for (head, expected) in [
            ("HTTP/1.0 200 OK", 3),
            ("HTTP/1.0 200 OK\r\nConnection: Keep-Alive", 1),
            ("HTTP/1.1 200 OK", 1),
            ("HTTP/1.1 200 OK\r\nConnection: close", 3),
        ] {
            let (url, connections) = serve_open_connections(vec![head], false);
            let agent = new_agent(&options());
            for _ in 0..3 {
                let mut response = agent.get(&url).call().unwrap();
                assert_eq!(response.body_mut().read_to_vec().unwrap(), b"ok");
            }
            assert_eq!(connections.load(Ordering::SeqCst), expected, "{head:?}");
        }
    }

    /// Without TLS cryptography (a CPU `rustls-graviola` cannot run on, in a build without
    /// `ring-fallback`), an HTTPS request fails with the reason before connecting, with or without
    /// an additional CA bundle, and is not retried; plain HTTP is unaffected.
    #[test]
    fn https_without_tls_cryptography_fails_with_the_reason_before_connecting() {
        let reason = "HTTPS is unavailable on this CPU: test";
        for ca_bundle in [None, Some(std::env::temp_dir().join("terrio-no-such-bundle.pem"))] {
            let (url, connections) = serve_open_connections(vec!["HTTP/1.1 200 OK"], false);
            let options = HttpOptions { ca_bundle: ca_bundle.clone(), ..options() };
            let agent = new_agent_with(&options, Err(reason.into()));
            let mut response = agent.get(&url).call().unwrap();
            assert_eq!(response.body_mut().read_to_vec().unwrap(), b"ok");
            let https = url.replacen("http://", "https://", 1);
            let error = agent.get(&https).call().unwrap_err();
            assert!(error.to_string().contains(reason), "{ca_bundle:?}: {error}");
            assert!(!transient(&error), "{ca_bundle:?}: {error}");
            assert_eq!(connections.load(Ordering::SeqCst), 1, "{ca_bundle:?}: the HTTPS request connected");
            let mut client = Client::with_agent(&Remote::Url(https), options, agent);
            let error = client.fetch(Some((0, 15))).err().unwrap();
            assert!(matches!(&error, Error::Http(message) if message.contains(reason)), "{ca_bundle:?}: {error}");
            assert_eq!(connections.load(Ordering::SeqCst), 1, "{ca_bundle:?}: the read connected");
        }
    }

    /// Persistence is checked again after each request on a reused connection.
    #[test]
    fn http10_keep_alive_can_end_after_a_reused_request() {
        let (url, connections) = serve_open_connections(vec!["HTTP/1.0 200 OK\r\nConnection: keep-alive", "HTTP/1.0 200 OK"], false);
        let agent = new_agent(&options());
        for expected in [1, 1, 2] {
            let mut response = agent.get(&url).call().unwrap();
            assert_eq!(response.body_mut().read_to_vec().unwrap(), b"ok");
            assert_eq!(connections.load(Ordering::SeqCst), expected);
        }
    }

    /// Informational heads do not determine final-response persistence (RFC 9112 section 9.3).
    #[test]
    fn informational_headers_before_http10_do_not_keep_the_connection_alive() {
        for split in [false, true] {
            let (url, connections) = serve_open_connections(vec!["HTTP/1.1 103 Early Hints\r\n\r\nHTTP/1.0 200 OK"], split);
            let agent = new_agent(&options());
            for _ in 0..3 {
                let mut response = agent.get(&url).call().unwrap();
                assert_eq!(response.body_mut().read_to_vec().unwrap(), b"ok");
            }
            assert_eq!(connections.load(Ordering::SeqCst), 3, "split={split}");
        }
    }

    #[test]
    fn reads_whether_a_response_closes_its_connection() {
        assert_eq!(closes_after(b"HTTP/1.0 200 OK\r\nContent-Le"), None);
        assert_eq!(closes_after(b"HTTP/1.0 200 OK\r\nContent-Length: 2\r\n\r\nok"), Some(true));
        assert_eq!(closes_after(b"HTTP/1.0 206 Partial\nConnection: foo, keep-alive\n\n"), Some(false));
        assert_eq!(closes_after(b"HTTP/1.0 200 OK\r\nX-Connection: keep-alive\r\n\r\n"), Some(true));
        assert_eq!(closes_after(b"HTTP/1.1 200 OK\r\n\r\n"), Some(false));
        assert_eq!(closes_after(b"HTTP/1.1 103 Early Hints\r\n\r\n"), None);
        assert_eq!(closes_after(b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.0 200 OK\r\nContent-Le"), None);
        assert_eq!(closes_after(b"HTTP/1.1 103 Early Hints\r\n\r\nHTTP/1.0 200 OK\r\n\r\n"), Some(true));
        assert_eq!(closes_after(b"HTTP/1.0 200 OK\n\nConnection: keep-alive\r\n\r\n"), Some(true));
    }

    /// Remote files opened one after another, each with a client of its own, send their requests
    /// over one connection, and files opened from 4 threads at once over at most 4: the clients
    /// share the process's agent. In a process of its own (`par::alone`), where no other test
    /// rebuilds that agent with other settings.
    #[test]
    #[cfg(unix)]
    fn remote_files_opened_one_after_another_share_one_connection() {
        crate::par::alone(60, || {
            let (url, connections) = serve_keep_alive(test_data());
            let open_and_read = |name: String| {
                let mut r = RangeReader::open_with(&Remote::Url(name), options()).unwrap();
                assert_eq!(read_range(&mut r, 100_000, 1000), test_data()[100_000..101_000]);
            };
            for i in 0..8 {
                open_and_read(format!("{url}one-{i}.bin"));
            }
            let one = connections.load(Ordering::SeqCst);
            std::thread::scope(|s| {
                for t in 0..4 {
                    let (open_and_read, url) = (&open_and_read, &url);
                    s.spawn(move || (0..8).for_each(|i| open_and_read(format!("{url}many-{t}-{i}.bin"))));
                }
            });
            let many = connections.load(Ordering::SeqCst);
            assert!(one == 1 && many <= 4, "{one} connections for 8 files one after another, {many} after 32 more from 4 threads");
            true
        });
    }

    /// A child forked inside an [`AgentScope`] sends the requests it makes itself through an
    /// agent of its own, over connections of its own: the scope's agent, built in the parent,
    /// holds the parent's sockets, which the child must neither use nor close (ending the
    /// inherited scope in the child leaks that agent). The parent's agent keeps its connection.
    #[test]
    #[cfg(unix)]
    fn a_child_forked_inside_an_agent_scope_uses_connections_of_its_own() {
        crate::par::alone(60, || {
            let (url, connections) = serve_keep_alive(test_data());
            let get = move |agent: &ureq::Agent| {
                agent
                    .get(url.as_str())
                    .header("Range", "bytes=0-99")
                    .call()
                    .is_ok_and(|mut r| r.body_mut().read_to_vec().is_ok_and(|body| body == test_data()[..100]))
            };
            let scope = AgentScope::new();
            let parent = agent(&options());
            assert!(get(&parent));
            assert_eq!(connections.load(Ordering::SeqCst), 1);
            let in_child = get.clone();
            let exit = crate::par::in_child(10, move || {
                let own = in_child(&agent(&options()));
                drop(scope);
                own
            });
            assert_eq!(exit, Some(0), "the child hung (None) or failed (1)");
            assert_eq!(connections.load(Ordering::SeqCst), 2, "the child's request opened a connection of its own");
            get(&parent) && connections.load(Ordering::SeqCst) == 2
        });
    }

    /// A remote file's reader and an object fetcher made before a fork send the child's requests
    /// over a connection of the child's own, not over the warm one they hold from the parent; the
    /// parent's requests keep that one.
    #[test]
    #[cfg(unix)]
    fn clients_made_before_a_fork_use_connections_of_the_childs_own() {
        crate::par::alone(60, || {
            let (url, connections) = serve_keep_alive(test_data());
            let count = || connections.load(Ordering::SeqCst);
            let mut reader = RangeReader::open_with(&Remote::Url(format!("{url}reader.bin")), options()).unwrap();
            let fetcher = ObjectFetcher::new();
            let object = Remote::Url(format!("{url}object.bin"));
            let fetch = |at: usize| {
                fetcher.get(&object, ByteRange::At(at as u64, 100)).ok().flatten().as_deref() == Some(&test_data()[at..at + 100])
            };
            assert!(fetch(0));
            assert_eq!(read_range(&mut reader, 0, 100), test_data()[..100]);
            let warm = count();
            // Each child makes one request through one of the two; the parent then makes one more.
            assert_eq!(crate::par::in_child(10, || read_range(&mut reader, 100_000, 100) == test_data()[100_000..100_100]), Some(0));
            assert_eq!(count(), warm + 1, "the reader's request in the child opened a connection of its own");
            assert_eq!(read_range(&mut reader, 200_000, 100), test_data()[200_000..200_100]);
            assert_eq!(count(), warm + 1, "the parent's request kept its connection");
            assert_eq!(crate::par::in_child(10, || fetch(1000)), Some(0));
            assert_eq!(count(), warm + 2, "the fetcher's request in the child opened a connection of its own");
            fetch(2000) && count() == warm + 2
        });
    }

    #[test]
    fn server_without_ranges_downloads_once() {
        // At most ten times the first range (4096 bytes), as GDAL accepts.
        let data = test_data()[..40_000].to_vec();
        let (url, count) = serve(data.clone(), Mode::NoRanges);
        let mut r = RangeReader::open_with(&Remote::Url(url), options()).unwrap();
        assert_eq!(r.len(), data.len() as u64);
        assert_eq!(read_range(&mut r, 12_345, 7_000), data[12_345..19_345]);
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn server_without_ranges_is_refused_for_a_large_file() {
        // GDAL: "Range downloading not supported by this server!", before the body is read.
        let (url, _) = serve(test_data(), Mode::NoRanges);
        let err = RangeReader::open_with(&Remote::Url(url), options()).err().unwrap().to_string();
        assert!(err.contains("range downloading not supported"), "{err}");
    }

    #[test]
    fn a_partial_response_is_read_no_further_than_the_range() {
        let (url, _) = serve(test_data(), Mode::Oversized);
        let err = RangeReader::open_with(&Remote::Url(url), options()).err().unwrap().to_string();
        assert!(err.contains("larger than the range asked"), "{err}");
    }

    /// A 206 whose `Content-Range` gives `*` as the total length (RFC 9110 §14.4: the server does
    /// not know it) is refused for that reason, its URL redacted, not as a 206 without
    /// `Content-Range`.
    #[test]
    fn a_partial_response_of_unknown_total_length_is_refused_for_that_reason() {
        let (url, _) = serve(test_data(), Mode::UnknownLength);
        let err = RangeReader::open_with(&Remote::Url(format!("{url}?sig=secret")), options()).err().unwrap().to_string();
        assert_eq!(err, format!("HTTP: {url}?<redacted>: Content-Range gives no total length (`*`)"));
    }

    /// A 206 without `Content-Range` is refused for that reason, not as one whose total length is
    /// `*`.
    #[test]
    fn a_partial_response_without_content_range_is_refused_for_that_reason() {
        let (url, _) = serve(test_data(), Mode::NoContentRange);
        let err = RangeReader::open_with(&Remote::Url(url.clone()), options()).err().unwrap().to_string();
        assert_eq!(err, format!("HTTP: {url}: no Content-Range in a 206 response"));
    }

    #[test]
    fn error_responses_count_as_requests_with_their_bodies() {
        // As GDAL's network statistics count them: each response is a request, with its body.
        let _serial = stats_test_guard();
        let data = test_data();
        let (url, count) = serve(data.clone(), Mode::FlakyWithBody);
        let host = host_of(&url).to_string();
        let mut r = RangeReader::open_with(&Remote::Url(url.clone()), options()).unwrap();
        assert_eq!(read_range(&mut r, 0, 10), data[..10]);
        let sent = count.load(Ordering::SeqCst);
        let stats = |host: &str| fetch_stats_by_host().into_iter().find(|(h, _)| h == host).map(|(_, s)| s).unwrap();
        let first = stats(&host);
        assert_eq!(first.requests, sent, "the retried 503 is a request");
        assert_eq!(first.bytes - 7, (first.requests - 1) * 4096, "its 7-byte body and the 4096-byte block");
        assert!(RangeReader::open_with(&Remote::Url(url.replace("/data", "/denied")), options()).is_err());
        let after = stats(&host);
        assert_eq!((after.requests - first.requests, after.bytes - first.bytes), (1, 6), "a refused request and its body");
        let files: BTreeMap<String, FetchStats> = fetch_stats_by_file().into_iter().collect();
        assert_eq!(files[&format!("/vsicurl/{url}")], first, "per file, as per host");
        assert_eq!(files[&format!("/vsicurl/{}", url.replace("/data", "/denied"))], FetchStats { requests: 1, bytes: 6, sent_bytes: 0 });
    }

    #[test]
    fn retries_and_follows_redirects() {
        let data = test_data();
        let (url, count) = serve(data.clone(), Mode::Flaky);
        let mut r = RangeReader::open_with(&Remote::Url(url), options()).unwrap();
        assert_eq!(read_range(&mut r, 0, 10), data[..10]);
        assert_eq!(count.load(Ordering::SeqCst), 2);

        let (url, _) = serve(data.clone(), Mode::Redirect);
        let mut r = RangeReader::open_with(&Remote::Url(url.replace("/data", "/old")), options()).unwrap();
        assert_eq!(read_range(&mut r, 5000, 10), data[5000..5010]);
    }

    /// Serves "ok" on a local port after closing the first `dropped` connections without a
    /// response and answering the next request 503. Returns the address.
    fn serve_after_failures(dropped: usize) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        std::thread::spawn(move || {
            for (i, stream) in listener.incoming().enumerate() {
                let Ok(mut stream) = stream else { continue };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap_or(0) > 0 && !line.trim().is_empty() {
                    line.clear();
                }
                let response: &[u8] = if i < dropped {
                    continue;
                } else if i == dropped {
                    b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                } else {
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
                };
                let _ = stream.write_all(response);
            }
        });
        addr
    }

    /// While recording, each retry leaves GDAL's warning: code 0 for a connection closed without
    /// a response, the status otherwise, and the delay slept, doubled at each retry; a URL holding
    /// a signature is redacted.
    #[test]
    fn records_retry_warnings_as_gdal_words_them() {
        let range_url = format!("http://{}/file.bin", serve_after_failures(2));
        let get_url = format!("http://{}/doc.json?sig=secret", serve_after_failures(1));
        record_retry_warnings(true);
        let opts = HttpOptions { retry_delay: Duration::from_millis(100), ..options() };
        let mut r = RangeReader::open_with(&Remote::Url(range_url.clone()), opts).unwrap();
        assert_eq!(read_range(&mut r, 0, 2), b"ok");
        let body = get_with_headers(&get_url, &[("X-Test".to_string(), "1".to_string())], Redirects::Any).unwrap();
        assert_eq!(body, b"ok");
        // Other tests may retry meanwhile: only these servers' warnings count.
        let warnings = take_retry_warnings();
        record_retry_warnings(false);
        let ours = |base: &str| warnings.iter().filter(|w| w.contains(base)).cloned().collect::<Vec<_>>();
        assert_eq!(
            ours(&range_url),
            [
                format!("HTTP error code: 0 - {range_url}. Retrying again in 0.1 secs"),
                format!("HTTP error code: 0 - {range_url}. Retrying again in 0.2 secs"),
                format!("HTTP error code: 503 - {range_url}. Retrying again in 0.4 secs"),
            ]
        );
        let redacted = get_url.replace("sig=secret", "<redacted>");
        let get_warnings = ours(&redacted);
        assert_eq!(get_warnings.len(), 2, "{warnings:?}");
        assert!(get_warnings[0].starts_with(&format!("HTTP error code: 0 - {redacted}. Retrying again in ")), "{get_warnings:?}");
        assert!(get_warnings[1].starts_with(&format!("HTTP error code: 503 - {redacted}. Retrying again in ")), "{get_warnings:?}");
        assert!(warnings.iter().all(|w| !w.contains("secret")));
        // Not recording: nothing is kept.
        let off_url = format!("http://{}/file.bin", serve_after_failures(1));
        let mut r = RangeReader::open_with(&Remote::Url(off_url.clone()), options()).unwrap();
        assert_eq!(read_range(&mut r, 0, 2), b"ok");
        record_retry_warnings(true);
        let left = take_retry_warnings();
        record_retry_warnings(false);
        assert!(left.iter().all(|w| !w.contains(&off_url)), "{left:?}");
    }

    #[test]
    fn evicts_old_blocks() {
        let data = test_data();
        let (url, _) = serve(data.clone(), Mode::Ranges);
        let opts = HttpOptions { cache_size: 16 * 4096, ..options() };
        let mut r = RangeReader::open_with(&Remote::Url(url), opts).unwrap();
        assert_eq!(read_range(&mut r, 0, data.len()), data);
        assert!(r.lock().unwrap().blocks.len() <= 74);
        assert_eq!(read_range(&mut r, 1000, 10), data[1000..1010]);
        assert!(r.lock().unwrap().blocks.len() <= 17);
        assert_eq!(read_range(&mut r, 200_000, 10), data[200_000..200_010]);
    }

    #[test]
    fn parses_headers() {
        assert_eq!(content_range_total("bytes 0-99/1234"), Some(1234));
        assert_eq!(content_range_total("bytes */1234"), Some(1234));
        assert_eq!(no_total_length(Some("bytes 0-99/many")), "Content-Range gives no readable total length");
        assert_eq!(redact("https://a.org/b.tif?sv=1&sig=abc"), "https://a.org/b.tif?<redacted>");
        assert_eq!(redact("https://a.org/b.tif?x=1"), "https://a.org/b.tif?<redacted>");
        assert_eq!(resolve_redirect("https://a.org/x/y.tif?q=1", "/z.tif"), "https://a.org/z.tif");
        assert_eq!(resolve_redirect("https://a.org/x/y.tif", "z.tif"), "https://a.org/x/z.tif");
        assert_eq!(resolve_redirect("https://a.org/x/y.tif", "https://b.org/c"), "https://b.org/c");
    }

    /// A request as a recording server saw it: its request line and headers (names lower case).
    type Seen = Arc<Mutex<Vec<(String, Vec<(String, String)>)>>>;

    /// Serves `data` with ranges on a local port, recording every request. Requests for `/old`
    /// are redirected to `redirect_to` when given. Returns the server's base URL and its record.
    fn serve_recording(data: Vec<u8>, redirect_to: Option<String>) -> (String, Seen) {
        serve_recording_by(move |_| data.clone(), redirect_to)
    }

    /// [`serve_recording`] of the data `data_for` returns for a request's headers.
    fn serve_recording_by(
        data_for: impl Fn(&[(String, String)]) -> Vec<u8> + Send + 'static,
        redirect_to: Option<String>,
    ) -> (String, Seen) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let seen: Seen = Arc::new(Mutex::new(Vec::new()));
        let record = seen.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut request_line = String::new();
                let _ = reader.read_line(&mut request_line);
                let mut headers = Vec::new();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                        break;
                    }
                    if let Some((k, v)) = line.split_once(':') {
                        headers.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
                    }
                }
                let range = headers.iter().find(|(k, _)| k == "range").and_then(|(_, v)| {
                    let (a, b) = v.strip_prefix("bytes=")?.split_once('-')?;
                    Some((a.parse::<usize>().ok()?, b.parse::<usize>().ok()?))
                });
                let data = data_for(&headers);
                record.lock().unwrap().push((request_line.trim().to_string(), headers));
                let head = |status: &str, extra: &str, len: usize| {
                    format!("HTTP/1.1 {status}\r\nContent-Length: {len}\r\nConnection: close\r\n{extra}\r\n")
                };
                let response = match (&redirect_to, range) {
                    (Some(to), _) if request_line.contains("/old") => head("302 Found", &format!("Location: {to}\r\n"), 0).into_bytes(),
                    (_, Some((a, b))) => {
                        let b = b.min(data.len() - 1);
                        let extra = format!("Content-Range: bytes {a}-{b}/{}\r\n", data.len());
                        [head("206 Partial Content", &extra, b - a + 1).into_bytes(), data[a..=b].to_vec()].concat()
                    }
                    _ => [head("200 OK", "", data.len()).into_bytes(), data.clone()].concat(),
                };
                let _ = stream.write_all(&response);
            }
        });
        (base, seen)
    }

    fn header_values(seen: &Seen, name: &str) -> Vec<String> {
        seen.lock().unwrap().iter().flat_map(|(_, h)| h.iter().filter(|(k, _)| k == name).map(|(_, v)| v.clone())).collect()
    }

    /// An open file's requests carry the headers resolved when it was opened, as GDAL's
    /// `/vsicurl/` handle reads its options when it is created: a path-specific credential
    /// replaced while the file is open changes neither what the open file sends nor what its cache
    /// entry holds. An open with credential A never reads bytes fetched with credential B.
    #[test]
    fn an_open_file_keeps_the_credentials_it_was_opened_with() {
        // The reopen reads from the process-wide cache: hence the guard.
        let _serial = cache_test_guard();
        // Every byte of the file is the credential's label: `A` for `Authorization: A`.
        let (base, seen) = serve_recording_by(
            |headers| {
                let label = headers.iter().find(|(k, _)| k == "authorization").map_or("-", |(_, v)| v.as_str());
                label.as_bytes().repeat(16 * 4096 / label.len())
            },
            None,
        );
        let url = format!("{base}/by-credential.bin");
        let prefix = format!("{base}/");
        let read_block = |reader: &mut RangeReader, block: u64| {
            let mut buf = vec![0u8; 4096];
            reader.seek(SeekFrom::Start(block * 4096)).unwrap();
            reader.read_exact(&mut buf).unwrap();
            buf
        };
        set_path_specific_option(&prefix, "GDAL_HTTP_HEADERS", Some("Authorization: A"));
        // The default cache size: a reader's budget bounds the whole process-wide cache when it
        // stores, so a small one would evict other tests' entries.
        let opts = HttpOptions { cache_size: HttpOptions::default().cache_size, ..options() };
        let mut opened_with_a = RangeReader::open_with(&Remote::Url(url.clone()), opts.clone()).unwrap();
        set_path_specific_option(&prefix, "GDAL_HTTP_HEADERS", Some("Authorization: B"));
        let block = read_block(&mut opened_with_a, 5);
        set_path_specific_option(&prefix, "GDAL_HTTP_HEADERS", Some("Authorization: A"));
        let mut reopened_with_a = RangeReader::open_with(&Remote::Url(url.clone()), opts).unwrap();
        let again = read_block(&mut reopened_with_a, 5);
        clear_path_specific_options(Some(prefix.as_str()));
        assert!(block.iter().all(|&b| b == b'A'), "the reader opened with A read bytes fetched with B");
        assert!(again.iter().all(|&b| b == b'A'), "A's cache entry holds bytes fetched with B");
        assert_eq!(header_values(&seen, "authorization"), vec!["A", "A"], "the header block, then block 5, both with A");
    }

    #[test]
    fn same_origin_redirects_are_decided_by_scheme_host_and_port() {
        let same = |asked: &str, to: &str| Redirects::SameOrigin.allow(asked, to);
        assert!(same("http://a.test:81/x.json", "http://a.test:81/y.json"));
        assert!(same("https://a.test/x.json", "HTTPS://A.TEST:443/y.json"));
        assert!(!same("http://a.test:81/x.json", "http://a.test:82/x.json"), "another port");
        assert!(!same("http://a.test/x.json", "https://a.test/x.json"), "another scheme");
        assert!(!same("http://a.test/x.json", "http://a.test@b.test/x.json"), "user information before another host");
        assert!(!same("http://a.test/x.json", "http://b.test/a.test/x.json"));
        assert!(!same("http://a.test/x.json", "no-scheme/x.json"));
        assert!(Redirects::Any.allow("http://a.test/x.json", "http://b.test/x.json"));
    }

    /// The refusal of a redirect under `TERRIO_HTTP_FOLLOW_CROSS_ORIGIN`, to the origin `other`.
    fn kept_on_origin(other: &str) -> String {
        format!(
            "a redirect to another origin ({other}) was not followed: reads stay on the origin they were given \
             (TERRIO_HTTP_FOLLOW_CROSS_ORIGIN is not YES)"
        )
    }

    /// A read of the whole file at a URL.
    type ReadAll = fn(&str) -> Result<Vec<u8>>;

    /// Reads of `url` through the range reader, a whole-body `GET`, an object fetched whole (a
    /// request without a redirect policy of its own) and a `GET` with a header (the request loop
    /// of the signing token fetch with an API key, and of STAC requests with headers or a body),
    /// each the whole of the file.
    fn reads() -> [(&'static str, ReadAll); 4] {
        [
            ("range reader", |url| {
                let reader = RangeReader::open(&Remote::Url(url.to_string()))?;
                let mut out = Vec::new();
                reader.lock()?.copy_to(&mut out)?;
                Ok(out)
            }),
            ("whole-body GET", |url| get(&Remote::Url(url.to_string()))),
            ("object fetched whole", |url| {
                Ok(ObjectFetcher::new().get(&Remote::Url(url.to_string()), ByteRange::Whole)?.unwrap_or_default())
            }),
            ("GET with a header", |url| {
                get_with_headers_capped(url, &[("X-Read".to_string(), "1".to_string())], json_max_size(), Redirects::for_reads())
            }),
        ]
    }

    /// The yes/no options read GDAL's words after trimming, in any case. An unknown word leaves TLS
    /// verified and requests not printed, and keeps redirects on their origin; a blank one is unset.
    #[test]
    fn yes_no_options_read_gdal_words() {
        for (value, yes) in [
            ("YES", true),
            ("true", true),
            ("On", true),
            ("1", true),
            (" yes ", true),
            ("NO", false),
            ("False", false),
            ("off", false),
            ("0", false),
            ("y", false),
            ("2", false),
            ("never", false),
        ] {
            for (ssl, log) in [("TERRIO_HTTP_UNSAFESSL", "TERRIO_HTTP_LOG"), ("GDAL_HTTP_UNSAFESSL", "CPL_CURL_VERBOSE")] {
                let o = crate::config::with_options(&[(ssl, value), (log, value)], HttpOptions::from_env);
                assert_eq!((o.unsafe_ssl, o.log), (yes, yes), "{ssl}, {log}: {value:?}");
            }
            let expected = if yes { Redirects::Any } else { Redirects::SameOriginRead };
            assert_eq!(Redirects::for_reads_with(|_| Some(value.to_string())), expected, "{value:?}");
        }
        for value in ["", "  "] {
            let o = crate::config::with_options(&[("TERRIO_HTTP_UNSAFESSL", value), ("TERRIO_HTTP_LOG", value)], HttpOptions::from_env);
            assert!(!o.unsafe_ssl && !o.log, "{value:?}");
            assert_eq!(Redirects::for_reads_with(|_| Some(value.to_string())), Redirects::Any, "{value:?}");
        }
        assert_eq!(Redirects::for_reads_with(|_| None), Redirects::Any);
    }

    /// A read follows a redirect to another origin (another port), unless
    /// `TERRIO_HTTP_FOLLOW_CROSS_ORIGIN` is set to another value than `YES`: the redirect is then
    /// refused before anything is sent to that origin, by an error naming the option.
    #[test]
    fn a_read_follows_a_redirect_to_another_origin_unless_the_option_keeps_it_on_its_own() {
        let data: Vec<u8> = (0..20_000u32).map(|i| (i % 251) as u8).collect();
        let (other, other_seen) = serve_recording(data.clone(), None);
        let (asked, _) = serve_recording(vec![0], Some(format!("{other}/data.bin")));
        for (label, read) in reads() {
            let url = |value: &str| format!("{asked}/old-{}-{}.bin", label.replace(' ', "-"), value.replace(' ', "_"));
            let reached = other_seen.lock().unwrap().len();
            for value in ["NO", "off", "0", "never"] {
                let refused = crate::config::with_options(&[(FOLLOW_CROSS_ORIGIN, value)], || read(&url(value)));
                let message = refused.as_ref().map_or_else(ToString::to_string, |d| format!("read, {} bytes", d.len()));
                assert!(message.contains(&kept_on_origin(&other)), "{label}, {value}: {message}");
            }
            assert_eq!(other_seen.lock().unwrap().len(), reached, "{label}: a refused redirect reached the other origin");
            assert_eq!(read(&url("default")).unwrap(), data, "{label}, not set");
            for value in ["YES", "true", "", "  "] {
                let followed = crate::config::with_options(&[(FOLLOW_CROSS_ORIGIN, value)], || read(&url(value)));
                assert_eq!(followed.unwrap(), data, "{label}, {value:?}");
            }
            assert!(other_seen.lock().unwrap().len() > reached, "{label}: the redirects were not followed");
        }
    }

    /// Under `TERRIO_HTTP_FOLLOW_CROSS_ORIGIN=NO`, a redirect within the origin is followed.
    #[test]
    fn a_read_kept_on_its_origin_follows_redirects_within_it() {
        let data: Vec<u8> = (0..20_000u32).map(|i| (i % 241) as u8).collect();
        let body = data.clone();
        let (base, seen) = test_routes_with(move |base| {
            vec![
                ("/old.bin".to_string(), 302, vec![("Location".to_string(), format!("{base}/new.bin"))], Vec::new()),
                ("/new.bin".to_string(), 200, Vec::new(), body),
            ]
        });
        for (label, read) in reads() {
            let url = format!("{base}/old.bin?{}", label.replace(' ', "-"));
            let followed = crate::config::with_options(&[(FOLLOW_CROSS_ORIGIN, "NO")], || read(&url));
            assert_eq!(followed.unwrap(), data, "{label}");
        }
        assert!(seen.lock().unwrap().iter().any(|(line, _)| line.contains("/new.bin")));
    }

    /// Under `TERRIO_HTTP_FOLLOW_CROSS_ORIGIN=NO`, every redirect of a read is checked, not only
    /// its first: a redirect within the origin is followed, and the next one, to another origin,
    /// is refused before anything is sent there. Without the option, the read follows both.
    #[test]
    fn a_read_kept_on_its_origin_checks_every_redirect() {
        let data: Vec<u8> = (0..20_000u32).map(|i| (i % 239) as u8).collect();
        let (other, other_seen) = serve_recording(data.clone(), None);
        let to_other = format!("{other}/data.bin");
        let (asked, seen) = test_routes_with(move |base| {
            vec![
                ("/old.bin".to_string(), 302, vec![("Location".to_string(), format!("{base}/hop.bin"))], Vec::new()),
                ("/hop.bin".to_string(), 302, vec![("Location".to_string(), to_other)], Vec::new()),
            ]
        });
        let hops = || seen.lock().unwrap().iter().filter(|(line, _)| line.contains(" /hop.bin ")).count();
        let mut wrong = Vec::new();
        for (label, read) in reads() {
            let url = format!("{asked}/old.bin?{}", label.replace(' ', "-"));
            let (hopped, reached) = (hops(), other_seen.lock().unwrap().len());
            let refused = crate::config::with_options(&[(FOLLOW_CROSS_ORIGIN, "NO")], || read(&url));
            let message = refused.as_ref().map_or_else(ToString::to_string, |d| format!("read, {} bytes", d.len()));
            if !message.contains(&kept_on_origin(&other)) {
                wrong.push(format!("{label}: {message}"));
            }
            if hops() == hopped {
                wrong.push(format!("{label}: the redirect within the origin was not followed"));
            }
            if other_seen.lock().unwrap().len() != reached {
                wrong.push(format!("{label}: the other origin was asked"));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
        for (label, read) in reads() {
            let url = format!("{asked}/old.bin?{}-not-set", label.replace(' ', "-"));
            assert_eq!(read(&url).unwrap(), data, "{label}, not set");
        }
    }

    /// Serves `data` with ranges to the requests of its first block (a range from 0), and
    /// redirects every other request to the same path on `to`. Returns its base URL.
    pub(crate) fn serve_first_block_then_redirect(data: Vec<u8>, to: String) -> String {
        serve_first_block_with_etag_then_redirect(data, to, None)
    }

    /// [`serve_first_block_then_redirect`], the first block's responses carrying `etag`, if any.
    pub(crate) fn serve_first_block_with_etag_then_redirect(data: Vec<u8>, to: String, etag: Option<&str>) -> String {
        let etag = etag.map_or_else(String::new, |tag| format!("ETag: {tag}\r\n"));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut request_line = String::new();
                let _ = reader.read_line(&mut request_line);
                let path = request_line.split_whitespace().nth(1).unwrap_or("/").to_string();
                let range = read_head(&mut reader).iter().find_map(|line| {
                    let line = line.to_ascii_lowercase();
                    let (a, b) = line.strip_prefix("range: bytes=")?.split_once('-')?;
                    Some((a.parse::<usize>().ok()?, b.parse::<usize>().ok()?))
                });
                let response = match range {
                    Some((0, b)) => {
                        let b = b.min(data.len() - 1);
                        let head = format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes 0-{b}/{}\r\n{etag}Connection: close\r\n\r\n",
                            b + 1,
                            data.len()
                        );
                        [head.into_bytes(), data[..=b].to_vec()].concat()
                    }
                    _ => {
                        format!("HTTP/1.1 302 Found\r\nLocation: {to}{path}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").into_bytes()
                    }
                };
                let _ = stream.write_all(&response);
            }
        });
        base
    }

    /// A file whose content and validator a test changes, served at `/<any name>` as a server
    /// that keeps an `ETag` (or a `Last-Modified` date when it starts with no quote) does.
    pub(crate) struct Versioned {
        /// The file and its validator.
        pub(crate) file: Mutex<(Vec<u8>, String)>,
        /// The requests served.
        pub(crate) requests: AtomicU64,
        /// The requests that carried `If-Range`.
        pub(crate) if_range: AtomicU64,
        /// A validator the file takes from the request with this number on (counted from 1): a
        /// file changed in the middle of a read.
        pub(crate) change_at: Mutex<Option<(u64, String)>>,
    }

    impl Versioned {
        /// Replaces the file and its validator.
        pub(crate) fn replace(&self, data: Vec<u8>, validator: &str) {
            *self.file.lock().unwrap() = (data, validator.to_string());
        }
    }

    /// Serves `data` with `validator` on a local port, answering ranges with 206 and a range with
    /// an `If-Range` that is not the file's validator with the whole file (200), as RFC 9110 has
    /// it. Returns the base URL and the served state.
    pub(crate) fn serve_versioned(data: Vec<u8>, validator: &str) -> (String, Arc<Versioned>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let state = Arc::new(Versioned {
            file: Mutex::new((data, validator.to_string())),
            requests: AtomicU64::new(0),
            if_range: AtomicU64::new(0),
            change_at: Mutex::new(None),
        });
        let served = state.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut request_line = String::new();
                let _ = reader.read_line(&mut request_line);
                let head = read_head(&mut reader);
                let value = |name: &str| {
                    head.iter().find_map(|line| {
                        let (k, v) = line.split_once(':')?;
                        k.trim().eq_ignore_ascii_case(name).then(|| v.trim().to_string())
                    })
                };
                let range = value("range").and_then(|v| {
                    let (a, b) = v.strip_prefix("bytes=")?.split_once('-')?;
                    Some((a.parse::<usize>().ok()?, b.parse::<usize>().ok()?))
                });
                let if_range = value("if-range");
                let n = served.requests.fetch_add(1, Ordering::SeqCst) + 1;
                if let Some((_, validator)) = served.change_at.lock().unwrap().take_if(|(at, _)| *at <= n) {
                    served.file.lock().unwrap().1 = validator;
                }
                served.if_range.fetch_add(u64::from(if_range.is_some()), Ordering::SeqCst);
                let (data, validator) = served.file.lock().unwrap().clone();
                let header = if validator.starts_with('"') || validator.starts_with("W/") { "ETag" } else { "Last-Modified" };
                let response = match range.filter(|_| if_range.as_deref().is_none_or(|v| v == validator)) {
                    Some((a, b)) => {
                        let b = b.min(data.len() - 1);
                        let head = format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {a}-{b}/{}\r\n{header}: {validator}\r\nConnection: close\r\n\r\n",
                            b + 1 - a,
                            data.len()
                        );
                        [head.into_bytes(), data[a..=b].to_vec()].concat()
                    }
                    None => {
                        let head = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n{header}: {validator}\r\nConnection: close\r\n\r\n",
                            data.len()
                        );
                        [head.into_bytes(), data].concat()
                    }
                };
                let _ = stream.write_all(&response);
            }
        });
        (base, state)
    }

    /// Drops every file from the process-wide cache as its eviction does, without the new
    /// generation [`clear_cache`] starts.
    pub(crate) fn evict_cached_files() {
        let mut cache = file_cache();
        cache.files.clear();
        cache.order.clear();
        cache.bytes = 0;
    }

    /// Catches an open that takes its first block from the process-wide cache, stored without a
    /// validator, and fetches its second from a server that now sends an `ETag`, adopting that
    /// tag as its version: it records a change instead.
    #[cfg(feature = "grib")]
    #[test]
    fn an_open_joining_cached_bytes_without_a_validator_and_a_tagged_response_records_a_change() {
        let _serial = cache_test_guard();
        let data = test_data();
        let (base, served) = serve_versioned(data.clone(), "");
        let remote = Remote::Url(format!("{base}/first-bytes.bin"));
        let options =
            |blocks: u64| HttpOptions { block_size: 4096, ingested_bytes_at_open: Some(blocks * 4096), ..HttpOptions::from_env() };
        let first = RangeReader::open_with(&remote, options(1)).unwrap();
        assert!(!first.changed() && first.validator().is_none());
        served.replace(data, "\"2\"");
        let second = RangeReader::open_with(&remote, options(2)).unwrap();
        assert!(second.changed(), "block 0 from the cache without a validator, block 1 with \"2\"");
        let third = RangeReader::open_with(&remote, options(2)).unwrap();
        assert!(!third.changed(), "the cache's entry was dropped: the next open fetches both blocks");
    }

    /// Catches validators of different kinds, or an entity tag and its weak form, taken for two
    /// versions of a file: only two tags whose opaque parts differ, or two different dates, do.
    #[test]
    fn validators_differ_only_within_their_kind() {
        let differ = |a: &str, b: &str| validators_differ(Some(a), Some(b));
        let date = |d: &str| format!("{DATE_VALIDATOR}{d}");
        assert!(differ("\"1\"", "\"2\""));
        assert!(differ("W/\"1\"", "\"2\""));
        assert!(differ(&date("Sat, 05 Dec 2026 00:00:00 GMT"), &date("Sat, 05 Dec 2026 00:00:01 GMT")));
        assert!(!differ("W/\"1\"", "\"1\""), "a weak comparison");
        assert!(!differ("\"1\"", &date("Sat, 05 Dec 2026 00:00:00 GMT")), "an entity tag and a date are not comparable");
        assert!(!differ("abc", &date("Sat, 05 Dec 2026 00:00:00 GMT")), "an unquoted entity tag is still a tag");
        assert!(!validators_differ(Some("\"1\""), None) && !validators_differ(None, None));
    }

    /// Catches a server that ignores ranges taken for a changed file, or a changed file taken for
    /// one: a whole file in answer to `If-Range` with the tag sent, or its weak form, is no change;
    /// with another tag, no validator or a date, it is. A range with another tag is a change.
    #[test]
    fn a_whole_file_in_answer_to_if_range_shows_a_change_unless_it_has_the_tag() {
        let date = format!("{DATE_VALIDATOR}Sat, 05 Dec 2026 00:00:00 GMT");
        let sent = Some("\"1\"");
        assert!(!shows_change(sent, 200, Some("\"1\"")));
        assert!(!shows_change(sent, 200, Some("W/\"1\"")), "a weakened tag");
        assert!(shows_change(sent, 200, Some("\"2\"")));
        assert!(shows_change(sent, 200, None), "no validator");
        assert!(shows_change(sent, 200, Some(&date)), "a date");
        assert!(shows_change(sent, 206, Some("\"2\"")));
        assert!(!shows_change(sent, 206, None), "a range without a validator");
        assert!(shows_change(Some("W/\"1\""), 206, Some("W/\"2\"")), "a weak tag, compared");
        assert!(!shows_change(None, 200, Some("\"2\"")), "nothing expected");
    }

    /// Catches the process-wide cache holding parts of two versions of a file: a block stored
    /// with another validator than the parts held (or with one where they had none) replaces them
    /// all, and one stored with the same validator keeps them.
    #[test]
    fn a_part_of_another_version_replaces_the_cached_parts() {
        let mut cache = FileCache::new();
        let url = "https://a.example/f.grib2";
        cache.store(("f", url, false, Some("\"1\"")), 128, Slot::Block(64, 0), Arc::from(&b"old0"[..]), 1024);
        cache.store(("f", url, false, Some("\"1\"")), 128, Slot::Block(64, 1), Arc::from(&b"old1"[..]), 1024);
        cache.store(("f", url, false, Some("\"1\"")), 128, Slot::Prefix, Arc::from(&b"o"[..]), 1024);
        assert_eq!(cache.files["f"].blocks.len(), 2, "the same version keeps the parts");
        cache.store(("f", url, false, Some("\"2\"")), 128, Slot::Block(64, 1), Arc::from(&b"new1"[..]), 1024);
        let file = &cache.files["f"];
        assert!(file.prefix.is_none() && !file.blocks.contains_key(&(64, 0)), "the older version's parts are dropped");
        assert_eq!(file.blocks[&(64, 1)].as_ref(), b"new1");
        assert_eq!(file.validator.as_deref(), Some("\"2\""));
        assert_eq!(cache.bytes, 4);
        // Parts stored without a validator, then a response with one: replaced too.
        cache.store(("g", url, false, None), 128, Slot::Block(64, 0), Arc::from(&b"none"[..]), 1024);
        cache.store(("g", url, false, Some("\"3\"")), 128, Slot::Block(64, 1), Arc::from(&b"tag3"[..]), 1024);
        assert!(!cache.files["g"].blocks.contains_key(&(64, 0)), "a part without a validator is dropped");
    }

    /// A read kept on its origin keeps its later requests there too: a file whose first block
    /// comes from its own origin and the rest from a redirect to another is refused when the rest
    /// is read, by the range reader and by a remote vector document downloaded whole, and the
    /// other origin is not asked. Without the option, the range reader reads the file whole, and
    /// the document is refused for its bytes' two origins after the other origin was asked.
    #[test]
    fn a_read_kept_on_its_origin_keeps_its_later_requests_there() {
        let features: Vec<String> = (0..400)
            .map(|i| {
                format!(
                    r#"{{"type":"Feature","properties":{{"name":"feature {i:04}"}},"geometry":{{"type":"Point","coordinates":[{i},1]}}}}"#
                )
            })
            .collect();
        let data = format!(r#"{{"type":"FeatureCollection","features":[{}]}}"#, features.join(",")).into_bytes();
        assert!(data.len() > 2 * FIRST_READ as usize, "{} bytes", data.len());
        let (other, other_seen) = serve_recording(data.clone(), None);
        let asked = serve_first_block_then_redirect(data.clone(), other.clone());
        let ranged = |url: &str| -> Result<Vec<u8>> {
            let reader = RangeReader::open(&Remote::Url(url.to_string()))?;
            let mut out = Vec::new();
            reader.lock()?.copy_to(&mut out)?;
            Ok(out)
        };
        let document = |url: &str| crate::open_vector(url, &crate::VectorOpenOptions::default()).map(|v| v.layers[0].features.len());
        let kept = [(FOLLOW_CROSS_ORIGIN, "NO")];
        let refused = crate::config::with_options(&kept, || ranged(&format!("{asked}/ranged.bin")));
        assert!(refused.as_ref().is_err_and(|e| e.to_string().contains(&kept_on_origin(&other))), "{:?}", refused.map(|d| d.len()));
        let refused = crate::config::with_options(&kept, || document(&format!("{asked}/features")));
        assert!(refused.as_ref().is_err_and(|e| e.to_string().contains(&kept_on_origin(&other))), "{refused:?}");
        assert_eq!(other_seen.lock().unwrap().len(), 0, "the other origin was asked");
        assert_eq!(ranged(&format!("{asked}/ranged-followed.bin")).unwrap(), data);
        let reached = other_seen.lock().unwrap().len();
        let mixed = document(&format!("{asked}/features-followed"));
        assert!(mixed.as_ref().is_err_and(|e| e.to_string().contains("came from different response origins")), "{mixed:?}");
        assert!(other_seen.lock().unwrap().len() > reached, "the document's redirect was not followed");
    }

    /// The header lines of a request or a response, up to the blank line.
    fn read_head(reader: &mut impl BufRead) -> Vec<String> {
        let mut lines = Vec::new();
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                return lines;
            }
            lines.push(line.trim().to_string());
        }
    }

    /// A `POST` is counted with the body it sends, per host and per file (named for the URL asked,
    /// its query left out): once for each response but a redirect, so one retried after a 503 counts
    /// its body twice, and the 307 that keeps it within its origin is not counted.
    #[test]
    fn a_post_is_counted_with_the_body_it_sends() {
        let _serial = stats_test_guard();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let host = listener.local_addr().unwrap().to_string();
        let server = std::thread::spawn(move || {
            [(503, "", ""), (307, "/stats/moved", ""), (200, "", "{\"ok\":1}")].map(|(status, to, answer)| {
                let mut stream = listener.accept().unwrap().0;
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let length = read_head(&mut reader)
                    .iter()
                    .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap()))
                    .unwrap_or(0);
                let mut body = vec![0u8; length];
                reader.read_exact(&mut body).unwrap();
                let head =
                    format!("HTTP/1.1 {status} Test\r\nLocation: {to}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", answer.len());
                stream.write_all(&[head.as_bytes(), answer.as_bytes()].concat()).unwrap();
                body.len()
            })
        });
        let body = vec![b'x'; 300];
        let url = format!("http://{host}/stats/search?token=secret");
        let response = request_response("POST", &url, Some(&body), &[], 1 << 20, Redirects::Any).unwrap();
        assert_eq!(response.body, b"{\"ok\":1}");
        assert_eq!(server.join().unwrap(), [300, 300, 300]);
        let expected = Some(FetchStats { requests: 2, bytes: 8, sent_bytes: 600 });
        let by_host = fetch_stats_by_host().into_iter().find(|(h, _)| *h == host).map(|(_, s)| s);
        assert_eq!(by_host, expected, "per host");
        let name = format!("/vsicurl/http://{host}/stats/search");
        let by_file = fetch_stats_by_file().into_iter().find(|(n, _)| *n == name).map(|(_, s)| s);
        assert_eq!(by_file, expected, "per file");
    }

    /// The process's agent is reused while its settings, the proxy variables and the process
    /// stay the same, and rebuilt when one of them changes (a forked child has another id).
    #[test]
    fn process_agent_is_rebuilt_when_settings_proxy_or_process_change() {
        let slot = std::sync::Mutex::new(None);
        let builds = std::cell::Cell::new(0);
        let options = HttpOptions::default();
        let settings =
            |timeout: Option<Duration>| -> AgentSettings { (timeout, options.connect_timeout, options.user_agent.clone(), None, false) };
        let get = |pid: u32, proxy: Option<&str>, timeout: Option<Duration>| {
            let proxy = vec![proxy.map(std::ffi::OsString::from)];
            cached_agent(&slot, pid, proxy, settings(timeout), || {
                builds.set(builds.get() + 1);
                new_agent(&options)
            });
            builds.get()
        };
        assert_eq!(get(1, None, None), 1);
        assert_eq!(get(1, None, None), 1);
        assert_eq!(get(1, None, Some(Duration::from_secs(5))), 2);
        assert_eq!(get(1, Some("http://proxy:3128"), Some(Duration::from_secs(5))), 3);
        assert_eq!(get(2, Some("http://proxy:3128"), Some(Duration::from_secs(5))), 4);
        assert_eq!(get(2, Some("http://proxy:3128"), Some(Duration::from_secs(5))), 4);
    }

    /// `agent_in` keeps an agent made in this process and replaces one from another (a fork).
    #[test]
    fn an_agent_from_another_process_is_replaced() {
        let made = new_agent(&HttpOptions::default());
        let here = std::cell::Cell::new(0);
        let child = || {
            here.set(here.get() + 1);
            new_agent(&HttpOptions::default())
        };
        agent_in(std::process::id(), &made, child);
        assert_eq!(here.get(), 0);
        agent_in(std::process::id().wrapping_add(1), &made, child);
        assert_eq!(here.get(), 1);
    }

    /// Extracts `host:port` from a proxy request target, whether authority-form (`CONNECT host:port`)
    /// or absolute-form (`http://host/path`, which ureq 3.6.1+ sends for plain HTTP over an HTTP
    /// proxy per RFC 9112 section 3.2.2).
    fn proxy_target(raw: &str) -> String {
        raw.parse::<ureq::http::Uri>()
            .ok()
            .and_then(|uri| {
                let host = uri.host()?;
                let port = uri.port_u16().unwrap_or(if uri.scheme_str() == Some("https") { 443 } else { 80 });
                Some(format!("{host}:{port}"))
            })
            .unwrap_or_else(|| raw.to_string())
    }

    /// A loopback HTTP proxy standing in for every host: it handles both `CONNECT` tunnels and
    /// forwarded plain-HTTP requests (absolute-form), records the target (`host:port`), then
    /// answers with `answer(target)`, a whole response. Hosts are seen as the client asks for them,
    /// without a name being resolved or the machine being left.
    fn serve_proxy(answer: impl Fn(&str) -> String + Send + 'static) -> (ureq::Agent, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy = ureq::Proxy::new(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let targets: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let record = targets.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let first = read_head(&mut reader);
                let mut parts = first.first().map(String::as_str).unwrap_or("").split_whitespace();
                let method = parts.next().unwrap_or("");
                let raw_target = parts.next().unwrap_or("");
                let target = if method == "CONNECT" {
                    let _ = stream.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n");
                    let _ = read_head(&mut reader);
                    raw_target.to_string()
                } else {
                    proxy_target(raw_target)
                };
                record.lock().unwrap().push(target.clone());
                let _ = stream.write_all(answer(&target).as_bytes());
            }
        });
        let agent = ureq::Agent::config_builder().http_status_as_error(false).max_redirects(0).proxy(Some(proxy)).build().into();
        (agent, targets)
    }

    /// A client for `s3://bucket/key.tif` on Amazon's endpoints (over plain HTTP, through the
    /// proxy `agent`), without credentials or a configured region.
    fn amazon_client(agent: ureq::Agent) -> Client {
        let remote = Remote::S3(S3Object { bucket: "bucket".to_string(), key: "key.tif".to_string() });
        Client::with_auth(&remote, options(), agent, Some((None, None)), crate::config::ThreadOptions::capture())
    }

    /// The options of [`amazon_client`]'s requests: Amazon's endpoints over plain HTTP, whatever
    /// the environment says.
    fn amazon_scope() -> HashMap<String, Option<String>> {
        HashMap::from([
            ("AWS_HTTPS".to_string(), Some("NO".to_string())),
            ("AWS_S3_ENDPOINT".to_string(), None),
            ("AWS_VIRTUAL_HOSTING".to_string(), None),
        ])
    }

    #[test]
    fn same_origin_reads_refuse_cross_origin_bucket_region_discovery() {
        for status in [301, 307, 400] {
            let (agent, targets) = serve_proxy(move |_| {
                format!("HTTP/1.1 {status} Region\r\nx-amz-bucket-region: us-west-2\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            });
            crate::config::push_scope(amazon_scope());
            let mut client = amazon_client(agent);
            client.redirects = Redirects::SameOriginRead;
            let result = client.fetch(Some((0, 99)));
            crate::config::pop_scope();
            let error = result.err().expect("region redirect must be refused").to_string();
            assert!(error.contains(FOLLOW_CROSS_ORIGIN), "{error}");
            assert_eq!(*targets.lock().unwrap(), vec!["bucket.s3.amazonaws.com:80".to_string()]);
        }
    }

    /// On Amazon's endpoints a bucket's region, as a server names it (`x-amz-bucket-region`),
    /// becomes part of the host (`s3.<region>.amazonaws.com`): a value that is not a region name
    /// is refused before anything is sent, so no request reaches any other host. A region name is
    /// followed to its regional endpoint.
    #[test]
    fn a_bucket_region_that_is_not_a_region_name_reaches_no_other_host() {
        // The region learned at the end is kept for the process: not left to other tests.
        let _serial = cache_test_guard();
        let refused = [
            "evil.example",
            "evil.example/x?",
            "evil.example:8080/x?",
            "x@evil.example/",
            "evil%2Eexample",
            "us-west-2.evil.example",
            "us-west-2?",
            "us-west-2#",
            "us-west-2:80",
            "US-WEST-2",
        ];
        for region in refused {
            let header = region.to_string();
            let (agent, targets) = serve_proxy(move |_| {
                format!("HTTP/1.1 301 Moved Permanently\r\nx-amz-bucket-region: {header}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            });
            crate::config::push_scope(amazon_scope());
            let mut client = amazon_client(agent);
            let got = client.fetch(Some((0, 99))).map(|f| f.status);
            crate::config::pop_scope();
            let err = got.err().map(|e| e.to_string()).unwrap_or_default();
            assert!(err.contains("which is not a region name"), "{region:?}: {err}");
            assert_eq!(*targets.lock().unwrap(), vec!["bucket.s3.amazonaws.com:80".to_string()], "{region:?}");
        }
        let (agent, targets) = serve_proxy(|target| match target {
            "bucket.s3.amazonaws.com:80" => {
                "HTTP/1.1 301 Moved Permanently\r\nx-amz-bucket-region: us-west-2\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_string()
            }
            _ => "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-3/4\r\nContent-Length: 4\r\nConnection: close\r\n\r\ndata"
                .to_string(),
        });
        crate::config::push_scope(amazon_scope());
        let mut client = amazon_client(agent);
        let got = client.fetch(Some((0, 99))).map(|f| f.data);
        crate::config::pop_scope();
        clear_cache();
        assert_eq!(got.unwrap(), b"data");
        let expected = ["bucket.s3.amazonaws.com:80", "bucket.s3.us-west-2.amazonaws.com:80"];
        assert_eq!(*targets.lock().unwrap(), expected.map(String::from).to_vec());
    }

    /// A bucket's region learned from a redirect is kept for the process, as GDAL 3.13.3 keeps it
    /// (`VSIS3UpdateParams`) until `VSICurlClearCache`: a store opened again sends its requests to
    /// the regional endpoint from the first, and finds the documents its first open read cached.
    #[test]
    fn a_reopened_s3_store_uses_the_region_its_first_open_learned() {
        let _serial = cache_test_guard();
        clear_cache();
        let (agent, targets) = serve_proxy(|target| match target {
            "bucket.s3.amazonaws.com:80" => {
                "HTTP/1.1 301 Moved Permanently\r\nx-amz-bucket-region: us-west-2\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_string()
            }
            _ => "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}".to_string(),
        });
        let object = |key: &str| Remote::S3(S3Object { bucket: "bucket".to_string(), key: key.to_string() });
        crate::config::push_scope(amazon_scope());
        let open = || {
            let mut fetcher = ObjectFetcher::new();
            fetcher.agent = agent.clone();
            fetcher.auth = (None, None);
            let doc = fetcher.get_document(&object("s.zarr/zarr.json")).unwrap();
            let chunk = fetcher.get(&object("s.zarr/c/0"), ByteRange::Whole).unwrap();
            (doc, chunk, std::mem::take(&mut *targets.lock().unwrap()))
        };
        let (global, regional) = ("bucket.s3.amazonaws.com:80".to_string(), "bucket.s3.us-west-2.amazonaws.com:80".to_string());
        let first = open();
        let again = open();
        // A fetcher whose reads stay on their origin is not sent to the learned region.
        let mut scope = amazon_scope();
        scope.insert(FOLLOW_CROSS_ORIGIN.to_string(), Some("NO".to_string()));
        crate::config::push_scope(scope);
        let mut same_origin = ObjectFetcher::new();
        same_origin.agent = agent.clone();
        same_origin.auth = (None, None);
        assert!(same_origin.get(&object("s.zarr/c/1"), ByteRange::Whole).is_err());
        crate::config::pop_scope();
        assert_eq!(std::mem::take(&mut *targets.lock().unwrap()), std::slice::from_ref(&global));
        clear_cache();
        let cleared = open();
        crate::config::pop_scope();
        assert_eq!(first.2, [global.clone(), regional.clone(), regional.clone()]);
        assert_eq!((again.0.as_deref(), again.1.as_deref()), (Some(&b"{}"[..]), Some(&b"{}"[..])));
        assert_eq!(again.2, [regional]);
        assert_eq!(cleared.2, first.2);
        // The region learned is not left to other tests' fetchers of `bucket`.
        clear_cache();
    }

    /// A single file opened in a bucket whose region an earlier open learned sends its requests
    /// there from the first, as a reopened store's do: a server answering with the bucket's
    /// region (`x-amz-bucket-region`) until a request is signed for it sees one request per open,
    /// not two.
    #[test]
    fn a_file_opened_in_a_bucket_whose_region_was_learned_requests_it_directly() {
        let _serial = cache_test_guard();
        clear_cache();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let host = listener.local_addr().unwrap().to_string();
        let signed_for: Arc<Mutex<Vec<String>>> = Arc::default();
        let record = signed_for.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let head = read_head(&mut BufReader::new(stream.try_clone().unwrap()));
                let auth = head.iter().find(|l| l.to_ascii_lowercase().starts_with("authorization:")).cloned().unwrap_or_default();
                // `Credential=<key>/<date>/<region>/s3/aws4_request`.
                let region = auth.split('/').nth(2).unwrap_or_default().to_string();
                let answer = if region == "eu-west-1" {
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-3/4\r\nContent-Length: 4\r\nConnection: close\r\n\r\ndata"
                } else {
                    "HTTP/1.1 301 Moved Permanently\r\nx-amz-bucket-region: eu-west-1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                };
                record.lock().unwrap().push(region);
                let _ = stream.write_all(answer.as_bytes());
            }
        });
        let scope = |k: &str, v: &str| (k.to_string(), Some(v.to_string()));
        crate::config::push_scope(HashMap::from([
            scope("AWS_S3_ENDPOINT", &host),
            scope("AWS_HTTPS", "NO"),
            scope("AWS_VIRTUAL_HOSTING", "FALSE"),
            scope("AWS_ACCESS_KEY_ID", "AKID"),
            scope("AWS_SECRET_ACCESS_KEY", "secret"),
            scope("AWS_REGION", "us-east-1"),
        ]));
        let object = |key: &str| Remote::S3(S3Object { bucket: "bucket".to_string(), key: key.to_string() });
        let open = |key: &str| {
            let mut r = RangeReader::open_with(&object(key), options()).unwrap();
            let data = read_range(&mut r, 0, 4);
            (data, std::mem::take(&mut *signed_for.lock().unwrap()))
        };
        let first = open("a.tif");
        let second = open("b.tif");
        // A stat and a listing of the bucket go there too.
        let stat = store::stat(&object("e.tif")).map(|s| s.is_some());
        let stat_signed = std::mem::take(&mut *signed_for.lock().unwrap());
        let listed = list_subdirectories(&Directory::S3 { bucket: "bucket".into(), prefix: "p".into() }).map(|_| ());
        let listing_signed = std::mem::take(&mut *signed_for.lock().unwrap());
        // A region learned before the bucket moved: followed to the bucket's new one, kept instead.
        learn_region(&S3Object { bucket: "bucket".to_string(), key: String::new() }, "us-west-2");
        let moved = open("c.tif");
        let after = open("d.tif");
        crate::config::pop_scope();
        clear_cache();
        assert_eq!(first, (b"data".to_vec(), vec!["us-east-1".to_string(), "eu-west-1".to_string()]));
        assert_eq!(second, (b"data".to_vec(), vec!["eu-west-1".to_string()]));
        assert!(stat.unwrap());
        assert!(listed.is_ok(), "{listed:?}");
        assert_eq!((stat_signed, listing_signed), (vec!["eu-west-1".to_string()], vec!["eu-west-1".to_string()]));
        assert_eq!(moved, (b"data".to_vec(), vec!["us-west-2".to_string(), "eu-west-1".to_string()]));
        assert_eq!(after, (b"data".to_vec(), vec!["eu-west-1".to_string()]));
        // On Amazon's endpoints the learned region is another host: taken only where the client's
        // redirects may go.
        crate::config::push_scope(amazon_scope());
        learn_region(&S3Object { bucket: "bucket".to_string(), key: String::new() }, "us-west-2");
        let mut same_origin = amazon_client(agent(&options()));
        same_origin.redirects = Redirects::SameOriginRead;
        let refused = (same_origin.use_learned_region(), same_origin.url.clone());
        let mut any = amazon_client(agent(&options()));
        any.redirects = Redirects::Any;
        let taken = (any.use_learned_region(), any.url.clone());
        crate::config::pop_scope();
        clear_cache();
        assert_eq!(refused, (None, "http://bucket.s3.amazonaws.com/key.tif".to_string()));
        assert_eq!(taken, (Some("us-west-2".to_string()), "http://bucket.s3.us-west-2.amazonaws.com/key.tif".to_string()));
    }

    /// An S3 object is kept in the process-wide cache under its URL at the bucket's default
    /// endpoint, whichever region its requests go to: a file opened with a learned region, or one
    /// whose region a request discovers, has the key its open stored it under, which a GRIB
    /// reader's fetcher compares its own requests' with and drops when the file changes.
    #[test]
    fn an_s3_object_has_one_cache_key_in_every_region() {
        let _serial = cache_test_guard();
        clear_cache();
        let (agent, _) = serve_proxy(|target| match target {
            "bucket.s3.amazonaws.com:80" => {
                "HTTP/1.1 301 Moved Permanently\r\nx-amz-bucket-region: us-west-2\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_string()
            }
            _ => "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-3/4\r\nContent-Length: 4\r\nConnection: close\r\n\r\ndata"
                .to_string(),
        });
        crate::config::push_scope(amazon_scope());
        let mut discovering = amazon_client(agent.clone());
        let before = discovering.cache_key();
        let fetched = discovering.fetch(Some((0, 3))).map(|f| f.data);
        let discovered = (discovering.url.clone(), discovering.cache_key());
        let mut learning = amazon_client(agent);
        learning.redirects = Redirects::Any;
        let default_key = learning.cache_key();
        learning.use_learned_region();
        let learned = (learning.url.clone(), learning.cache_key());
        crate::config::pop_scope();
        clear_cache();
        assert_eq!(fetched.unwrap(), b"data");
        let regional = "http://bucket.s3.us-west-2.amazonaws.com/key.tif".to_string();
        assert_eq!(discovered, (regional.clone(), before));
        assert_eq!(learned, (regional, default_key));
    }

    #[test]
    fn region_names_are_checked_as_their_use_needs() {
        for name in ["us-east-1", "us-gov-west-1", "cn-northwest-1", "us-isob-east-1", "ap-southeast-5", "eu-central-2"] {
            assert!(s3::is_region_name(name), "{name}");
        }
        for name in [
            "",
            "us",
            "us-east",
            "us-east-",
            "-east-1",
            "useast-1",
            "u-east-1",
            "us-east-1a",
            "us-East-1",
            "us--1",
            "us-east-1.x",
            "fr-par",
            "nyc3",
        ] {
            assert!(!s3::is_region_name(name), "{name}");
        }
        // On Amazon's endpoints, region names only.
        crate::config::push_scope(amazon_scope());
        let amazon = ["us-west-2", "fr-par", "nyc3", "a.b"].map(s3::usable_region);
        crate::config::pop_scope();
        assert_eq!(amazon, [true, false, false, false]);
        // With an endpoint of one's own, where the region only signs: S3-compatible names too.
        crate::config::push_scope(HashMap::from([("AWS_S3_ENDPOINT".to_string(), Some("http://127.0.0.1:9".to_string()))]));
        let own = ["us-west-2", "fr-par", "nyc3", "my_region", "a.b", "a/b", "a:1", "a@b", "a%2E", ""].map(s3::usable_region);
        crate::config::pop_scope();
        assert_eq!(own, [true, true, true, true, false, false, false, false, false, false]);
    }

    #[test]
    fn parses_gdal_http_headers_as_gdal() {
        // Comma-separated, as a tile server builds it.
        assert_eq!(
            parse_header_lines("x-ms-version:2021-08-06,Authorization: Bearer abc"),
            vec![("x-ms-version".into(), "2021-08-06".into()), ("Authorization".into(), "Bearer abc".into())]
        );
        // GDAL's documented example: a quoted value with an escaped comma and double quote.
        assert_eq!(
            parse_header_lines(r#"Foo: Bar,"Baz: escaped backslash \\, escaped double-quote \", end of value",Another: Header"#),
            vec![
                ("Foo".into(), "Bar".into()),
                ("Baz".into(), r#"escaped backslash \, escaped double-quote ", end of value"#.into()),
                ("Another".into(), "Header".into()),
            ]
        );
        // \r\n-separated: commas are part of values.
        assert_eq!(parse_header_lines("A: 1,2\r\nB: 3"), vec![("A".into(), "1,2".into()), ("B".into(), "3".into())]);
        // A line break smuggled inside a quoted value is not a valid header: it is dropped rather
        // than split into a second, injected header.
        assert_eq!(parse_header_lines("\"X-A: ok\nInjected: yes\",B: 2"), vec![("B".into(), "2".into())]);
        assert!(parse_header_lines("no colon here").is_empty());
    }

    #[test]
    fn path_specific_options_follow_gdal_precedence() {
        let p = "/vsicurl/https://precedence.test/";
        set_path_specific_option(p, "gdal_http_headers", Some("A: outer"));
        set_path_specific_option(&format!("{p}inner/"), "GDAL_HTTP_HEADERS", Some("A: inner"));
        assert_eq!(path_specific_option(&format!("{p}inner/x.tif"), "GDAL_HTTP_HEADERS").as_deref(), Some("A: inner"));
        assert_eq!(path_specific_option(&format!("{p}other/x.tif"), "GDAL_HTTP_HEADERS").as_deref(), Some("A: outer"));
        assert_eq!(path_specific_option("/vsicurl/https://elsewhere.test/x.tif", "GDAL_HTTP_HEADERS"), None);
        set_path_specific_option(&format!("{p}inner/"), "GDAL_HTTP_HEADERS", None);
        assert_eq!(path_specific_option(&format!("{p}inner/x.tif"), "GDAL_HTTP_HEADERS").as_deref(), Some("A: outer"));
        clear_path_specific_options(Some(p));
        assert_eq!(path_specific_option(&format!("{p}x.tif"), "GDAL_HTTP_HEADERS"), None);
    }

    #[test]
    fn path_specific_header_reaches_its_host_and_not_a_redirect_target() {
        let data = test_data();
        let (other, other_seen) = serve_recording(data.clone(), None);
        let (base, seen) = serve_recording(data.clone(), Some(format!("{other}/data")));
        set_path_specific_option(&format!("/vsicurl/{base}/"), "GDAL_HTTP_HEADERS", Some("Authorization: Bearer secret-for-a"));
        // Read from the host the token is bound to: every request carries it.
        let mut r = RangeReader::open_with(&Remote::Url(format!("{base}/data")), options()).unwrap();
        assert_eq!(read_range(&mut r, 9000, 10), data[9000..9010]);
        let sent = header_values(&seen, "authorization");
        assert_eq!(sent.len(), seen.lock().unwrap().len(), "every request to the bound host has the header");
        assert!(sent.iter().all(|v| v == "Bearer secret-for-a"));
        // Read a URL on the bound host that redirects to another host: the first request has the
        // token, the redirected ones do not.
        let mut r = RangeReader::open_with(&Remote::Url(format!("{base}/old")), options()).unwrap();
        assert_eq!(read_range(&mut r, 100, 10), data[100..110]);
        assert!(!other_seen.lock().unwrap().is_empty(), "the redirect was followed");
        assert!(header_values(&other_seen, "authorization").is_empty(), "the token never reaches the other host");
        clear_path_specific_options(Some(&format!("/vsicurl/{base}/")));
        // Negative control: without the option, no header is sent.
        let before = seen.lock().unwrap().len();
        let _ = RangeReader::open_with(&Remote::Url(format!("{base}/data")), options()).unwrap();
        let after: Vec<_> = seen.lock().unwrap()[before..].to_vec();
        assert!(after.iter().all(|(_, h)| h.iter().all(|(k, _)| k != "authorization")));
    }

    #[test]
    fn thread_options_set_headers_for_their_thread() {
        let data = test_data();
        let (base, seen) = serve_recording(data, None);
        crate::config::push_scope(HashMap::from([("GDAL_HTTP_HEADERS".to_string(), Some("X-Tenant: one".to_string()))]));
        let _ = RangeReader::open_with(&Remote::Url(format!("{base}/data")), options()).unwrap();
        crate::config::pop_scope();
        // Another thread, without the scope, sends no such header.
        let url = format!("{base}/data");
        std::thread::spawn(move || RangeReader::open_with(&Remote::Url(url), options()).unwrap()).join().unwrap();
        let tenants = header_values(&seen, "x-tenant");
        assert_eq!(tenants, vec!["one".to_string()]);
        assert_eq!(seen.lock().unwrap().len(), 2);
    }

    /// An object fetcher's requests carry the headers its creating thread set, from any thread (a
    /// store's chunks are fetched by worker threads): its clients resolve their headers under the
    /// fetcher's options, not the fetching thread's.
    #[test]
    fn an_object_fetcher_sends_its_creating_threads_headers_from_any_thread() {
        let (base, seen) = serve_recording(test_data(), None);
        crate::config::push_scope(HashMap::from([("GDAL_HTTP_HEADERS".to_string(), Some("X-Tenant: one".to_string()))]));
        let fetcher = ObjectFetcher::new();
        crate::config::pop_scope();
        let remote = Remote::Url(format!("{base}/chunk"));
        let got = std::thread::scope(|s| s.spawn(|| fetcher.get(&remote, ByteRange::At(0, 10))).join().unwrap()).unwrap();
        assert_eq!(got.map(|d| d.len()), Some(10));
        assert_eq!(header_values(&seen, "x-tenant"), vec!["one".to_string()]);
    }

    #[test]
    fn azure_token_goes_to_marked_blobs_only() {
        let data = test_data();
        let (base, seen) = serve_recording(data, None);
        crate::config::push_scope(HashMap::from([
            ("AZURE_STORAGE_ACCESS_TOKEN".to_string(), Some("tok".to_string())),
            ("CPL_AZURE_ENDPOINT".to_string(), Some(base.clone())),
        ]));
        let _ = RangeReader::open_with(&Remote::Url(format!("{}{base}/data", azure_bearer_prefix())), options()).unwrap();
        // The same URL read as a plain URL (GDAL's /vsicurl/) gets no Azure token.
        let _ = RangeReader::open_with(&Remote::Url(format!("{base}/data")), options()).unwrap();
        crate::config::pop_scope();
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        let auth = |i: usize| seen[i].1.iter().find(|(k, _)| k == "authorization").map(|(_, v)| v.clone());
        let version = |i: usize| seen[i].1.iter().find(|(k, _)| k == "x-ms-version").map(|(_, v)| v.clone());
        assert_eq!(auth(0).as_deref(), Some("Bearer tok"));
        assert_eq!(version(0).as_deref(), Some(AZURE_X_MS_VERSION));
        assert!(seen[0].0.starts_with("GET /data"), "the marker is never sent: {}", seen[0].0);
        assert_eq!(auth(1), None);
    }

    #[test]
    fn counts_requests_per_host_and_ingests_header_bytes() {
        let _serial = stats_test_guard();
        let data = test_data();
        let (base, seen) = serve_recording(data.clone(), None);
        // Counters outlive test servers, and the OS may reuse a previous server's port.
        let host = host_of(&base).to_string();
        let before = fetch_stats_by_host().into_iter().find(|(h, _)| *h == host).map(|(_, s)| s).unwrap_or_default();
        let opts = HttpOptions { ingested_bytes_at_open: Some(10_000), ..options() };
        let mut r = RangeReader::open_with(&Remote::Url(format!("{base}/data")), opts).unwrap();
        // 10,000 bytes rounded up to whole 4096-byte blocks, in one request.
        assert_eq!(header_values(&seen, "range"), vec!["bytes=0-12287".to_string()]);
        assert_eq!(read_range(&mut r, 12_000, 200), data[12_000..12_200], "the ingested blocks are cached");
        assert_eq!(seen.lock().unwrap().len(), 1);
        let stats = fetch_stats_by_host().into_iter().find(|(h, _)| *h == host).map(|(_, s)| s).unwrap();
        assert_eq!(stats.requests - before.requests, 1);
        assert_eq!(stats.bytes - before.bytes, 12_288);
    }

    /// A panic elsewhere while the statistics were locked poisons their locks: counting per host
    /// and per file, reporting and resetting go on (they stopped silently before).
    #[test]
    fn network_statistics_survive_a_poisoned_lock() {
        let _serial = stats_test_guard();
        let _ = std::thread::spawn(|| {
            let _hosts = HOST_STATS.lock().unwrap();
            let _files = FILE_STATS.lock().unwrap();
            panic!("a panic while the statistics are locked");
        })
        .join();
        assert!(HOST_STATS.is_poisoned() && FILE_STATS.is_poisoned());
        let name = "/vsicurl/http://poisoned.example/a.tif";
        let counted = || {
            let host = fetch_stats_by_host().into_iter().find(|(h, _)| h == "poisoned.example").map(|(_, s)| (s.requests, s.bytes));
            let file = fetch_stats_by_file().into_iter().find(|(f, _)| f == name).map(|(_, s)| (s.requests, s.bytes));
            (host, file)
        };
        record_fetch("http://poisoned.example/a.tif", name, 7);
        assert_eq!(counted(), (Some((1, 7)), Some((1, 7))), "counted per host and per file");
        reset_fetch_stats();
        assert_eq!(counted(), (None, None), "reset per host and per file");
    }

    /// The bytes the recorded requests asked for (each `Range` header's length).
    fn asked_bytes(seen: &Seen) -> u64 {
        header_values(seen, "range")
            .iter()
            .map(|r| {
                let (a, b) = r.trim_start_matches("bytes=").split_once('-').unwrap();
                b.parse::<u64>().unwrap() - a.parse::<u64>().unwrap() + 1
            })
            .sum()
    }

    /// While a test holds `cache_test_guard`, a store does not evict, whatever the storing
    /// reader's budget: what a request-counting test cached stays until it ends.
    #[test]
    fn the_cache_test_guard_holds_the_caches_eviction() {
        let _serial = cache_test_guard();
        let mut cache = file_cache();
        cache.store(("guard-test://first", "guard-test://first", false, None), 5, Slot::Whole, Arc::from(&b"first"[..]), 1 << 20);
        // A budget the cache is already over: without the guard, this store evicts the oldest
        // entries, the one above among them.
        cache.store(("guard-test://second", "guard-test://second", false, None), 6, Slot::Whole, Arc::from(&b"second"[..]), 6);
        assert!(cache.files.get("guard-test://first").is_some_and(|f| f.whole.is_some()), "evicted while the guard was held");
    }

    #[test]
    fn the_first_request_asks_for_gdals_first_read() {
        let _serial = cache_test_guard();
        let data = test_data();
        let (base, seen) = serve_recording(data.clone(), None);
        let opts = HttpOptions { block_size: 65_536, ..options() };
        let mut r = RangeReader::open_with(&Remote::Url(format!("{base}/data")), opts).unwrap();
        assert_eq!(header_values(&seen, "range"), vec!["bytes=0-16383".to_string()]);
        assert_eq!(read_range(&mut r, 100, 16_000), data[100..16_100], "read from the first bytes");
        assert_eq!(seen.lock().unwrap().len(), 1);
        // Past them: the rest of the first block, not its first bytes again.
        assert_eq!(read_range(&mut r, 16_000, 1_000), data[16_000..17_000]);
        assert_eq!(header_values(&seen, "range"), vec!["bytes=0-16383".to_string(), "bytes=16384-65535".to_string()]);
        assert_eq!(read_range(&mut r, 0, 65_536), data[..65_536]);
        assert_eq!(seen.lock().unwrap().len(), 2);
    }

    /// Catches a reader keyed for sharing by the generation of the process-wide cache after its
    /// open rather than at it: a reader whose open overlapped a `clear_cache` (here, the
    /// generation moved after the open) has no sharing key, since its bytes may predate it.
    #[cfg(feature = "grib")]
    #[test]
    fn a_reader_whose_cache_generation_moved_after_open_has_no_sharing_key() {
        // The generation is bumped and not restored, as every `clear_cache` call in other tests
        // bumps it: readers and tests only compare a reader's generation with the current one,
        // never with a fixed value, so moving it forward cannot change another test's outcome.
        let _serial = cache_test_guard();
        let (url, _) = serve(test_data(), Mode::Ranges);
        let r = RangeReader::open(&Remote::Url(url.clone())).unwrap();
        let generation = CACHE_GENERATION.load(Ordering::Relaxed).to_string();
        let key = r.sharing_key().unwrap();
        assert_eq!(key.split('\n').nth(1), Some(generation.as_str()), "the key's generation: {key:?}");
        CACHE_GENERATION.fetch_add(1, Ordering::Relaxed);
        assert_eq!(r.sharing_key(), None, "the generation moved since the open");
        let again = RangeReader::open(&Remote::Url(url)).unwrap();
        assert!(again.sharing_key().is_some(), "a reader opened since");
    }

    #[test]
    fn a_file_opened_again_is_read_from_the_process_wide_cache() {
        // As GDAL's /vsicurl/ cache: a reopened file costs no request.
        let _serial = cache_test_guard();
        let data = test_data();
        let (base, seen) = serve_recording(data.clone(), None);
        let url = format!("{base}/data");
        let mut r = RangeReader::open_with(&Remote::Url(url.clone()), options()).unwrap();
        assert_eq!(read_range(&mut r, 10_000, 100), data[10_000..10_100]);
        let n = seen.lock().unwrap().len();
        assert_eq!(n, 2);
        let mut again = RangeReader::open_with(&Remote::Url(url.clone()), options()).unwrap();
        assert_eq!(read_range(&mut again, 10_000, 100), data[10_000..10_100]);
        assert_eq!(seen.lock().unwrap().len(), n, "opened and read again from the cache");
        // With a header (a credential), the same URL is another entry: requested, with the header.
        crate::config::push_scope(HashMap::from([("GDAL_HTTP_HEADERS".to_string(), Some("X-Tenant: one".to_string()))]));
        let _ = RangeReader::open_with(&Remote::Url(url.clone()), options()).unwrap();
        crate::config::pop_scope();
        assert_eq!(seen.lock().unwrap().len(), n + 1, "bytes fetched without the header are not returned to an open with it");
        assert_eq!(header_values(&seen, "x-tenant"), vec!["one".to_string()]);
        // And bytes fetched with it are not returned to an open without it.
        let other = format!("{base}/other");
        crate::config::push_scope(HashMap::from([("GDAL_HTTP_HEADERS".to_string(), Some("X-Tenant: one".to_string()))]));
        let _ = RangeReader::open_with(&Remote::Url(other.clone()), options()).unwrap();
        crate::config::pop_scope();
        let _ = RangeReader::open_with(&Remote::Url(other), options()).unwrap();
        assert_eq!(seen.lock().unwrap().len(), n + 3);
        clear_cache();
        let _ = RangeReader::open_with(&Remote::Url(url), options()).unwrap();
        assert_eq!(seen.lock().unwrap().len(), n + 4, "requested again after clear_cache");
    }

    /// With `GDAL_INGESTED_BYTES_AT_OPEN` over a block, the first open of a GeoTIFF requests the
    /// ingested bytes, in one request, and the opens of the URL after it take them from the
    /// process-wide cache, without a request.
    #[cfg(feature = "geotiff")]
    #[test]
    fn ingested_header_bytes_are_requested_once_and_reopened_from_the_cache() {
        let _serial = cache_test_guard();
        let config = crate::RasterConfig { cols: 1024, rows: 1024, bands: 1, data_type: crate::DataType::U8, ..Default::default() };
        let pixels = crate::raster::RasterData::U8((0..1024 * 1024).map(|i| (i % 251) as u8).collect());
        let source = crate::RasterDataset::new(crate::Raster::from_data_native(config, pixels).unwrap(), false);
        let options = crate::RasterWriteOptions {
            driver: Some(crate::formats::RasterDriver::Cog),
            compression: Some("NONE".into()),
            ..Default::default()
        };
        let bytes = crate::memory::write_raster_bytes(&source, "source.tif", &options).unwrap();
        assert!(bytes.len() > 1_000_000);
        let (base, seen) = serve_recording(bytes, None);
        let url = format!("{base}/a.tif");
        crate::config::push_scope(HashMap::from([("GDAL_INGESTED_BYTES_AT_OPEN".to_string(), Some("131072".to_string()))]));
        let mut per_open = Vec::new();
        for _ in 0..3 {
            let requests = seen.lock().unwrap().len();
            let asked = asked_bytes(&seen);
            assert_eq!(crate::LazyRaster::open(&url).unwrap().width(), 1024);
            let requests = seen.lock().unwrap().len() - requests;
            per_open.push((requests, asked_bytes(&seen) - asked));
        }
        crate::config::pop_scope();
        // (requests, bytes) of each open.
        assert_eq!(per_open, [(1, 131_072), (0, 0), (0, 0)], "{:?}", header_values(&seen, "range"));
    }

    /// An open that ingests more of a file than the process-wide cache holds takes what it holds
    /// and requests only the rest: after an open that read the first 16,384 bytes, an open
    /// ingesting three 65,536-byte blocks asks for the bytes after them, the next open asks for
    /// nothing, and once the first and the last block are dropped from the cache, an open asks
    /// for those two alone.
    #[test]
    fn an_open_requests_only_the_ingested_bytes_the_cache_does_not_hold() {
        let _serial = cache_test_guard();
        let data = test_data();
        let (base, seen) = serve_recording(data.clone(), None);
        let url = format!("{base}/data");
        let first = HttpOptions { block_size: 65_536, ..options() };
        RangeReader::open_with(&Remote::Url(url.clone()), first.clone()).unwrap();
        let ingest = HttpOptions { ingested_bytes_at_open: Some(196_608), ..first };
        let mut r = RangeReader::open_with(&Remote::Url(url.clone()), ingest.clone()).unwrap();
        RangeReader::open_with(&Remote::Url(url.clone()), ingest.clone()).unwrap();
        assert_eq!(header_values(&seen, "range"), ["bytes=0-16383", "bytes=16384-196607"]);
        assert_eq!(read_range(&mut r, 150_000, 1_000), data[150_000..151_000], "read from the blocks taken at open");
        assert_eq!(seen.lock().unwrap().len(), 2);
        let mut cache = file_cache();
        let key = cache.files.keys().find(|key| key.starts_with(&format!("{url} "))).unwrap().clone();
        let blocks = &mut cache.files.get_mut(&key).unwrap().blocks;
        let dropped: u64 = blocks.iter().filter(|((_, b), _)| *b != 1).map(|(_, d)| d.len() as u64).sum();
        blocks.retain(|&(_, b), _| b == 1);
        cache.bytes -= dropped;
        drop(cache);
        let mut r = RangeReader::open_with(&Remote::Url(url), ingest).unwrap();
        // the two runs are requested in parallel, so in either order
        let mut asked = header_values(&seen, "range")[2..].to_vec();
        asked.sort();
        assert_eq!(asked, ["bytes=131072-196607", "bytes=16384-65535"]);
        assert_eq!(read_range(&mut r, 0, 196_608), data[..196_608]);
        assert_eq!(seen.lock().unwrap().len(), 4);
    }

    #[test]
    fn a_small_file_from_a_server_without_ranges_is_reopened_from_the_cache() {
        // GDAL's requests for a reopened 4 x 4 GeoTIFF are [503, 200].
        let _serial = cache_test_guard();
        let data = test_data()[..700].to_vec();
        let (url, count) = serve(data.clone(), Mode::Flaky);
        let opts = HttpOptions { block_size: 65_536, ..options() };
        for _ in 0..4 {
            let mut r = RangeReader::open_with(&Remote::Url(url.clone()), opts.clone()).unwrap();
            assert_eq!(read_range(&mut r, 0, 700), data);
        }
        assert_eq!(count.load(Ordering::SeqCst), 2, "a 503, then the file once");
    }

    #[test]
    fn a_listing_page_over_its_cap_is_refused() {
        // Sync plan guarantee #3 for #199's listings: a page is read no further than its cap.
        let page = b"<ListBucketResult><IsTruncated>false</IsTruncated></ListBucketResult>".to_vec();
        let (url, _) = serve(page.clone(), Mode::NoRanges);
        assert_eq!(store::list_get(&url).unwrap(), Some(page));
        let mut big = b"<ListBucketResult>".to_vec();
        big.resize(MAX_LISTING_PAGE_BYTES as usize + 1, b' ');
        let (url, _) = serve(big, Mode::NoRanges);
        let err = store::list_get(&url).unwrap_err().to_string();
        assert!(err.contains(&format!("larger than the {MAX_LISTING_PAGE_BYTES} bytes allowed")), "{err}");
    }

    #[test]
    fn an_s3_listing_page_over_its_cap_is_refused() {
        let mut big = b"<ListBucketResult>".to_vec();
        big.resize(MAX_LISTING_PAGE_BYTES as usize + 1, b' ');
        let (url, count) = serve(big, Mode::NoRanges);
        let host = url.trim_start_matches("http://").trim_end_matches("/data").to_string();
        let scope = |k: &str, v: &str| (k.to_string(), Some(v.to_string()));
        crate::config::push_scope(HashMap::from([
            scope("AWS_S3_ENDPOINT", &host),
            scope("AWS_HTTPS", "NO"),
            scope("AWS_VIRTUAL_HOSTING", "FALSE"),
            scope("AWS_NO_SIGN_REQUEST", "YES"),
        ]));
        let listed = list_subdirectories(&Directory::S3 { bucket: "bucket".into(), prefix: "store.zarr".into() });
        crate::config::pop_scope();
        let err = listed.unwrap_err().to_string();
        assert!(err.contains(&format!("larger than the {MAX_LISTING_PAGE_BYTES} bytes allowed")), "{err}");
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_token_response_over_its_cap_is_refused() {
        let token = br#"{"msft:expiry":"2026-10-24T18:00:00Z","token":"st=1&se=2&sp=rl&sig=x"}"#.to_vec();
        let (url, _) = serve(token.clone(), Mode::NoRanges);
        assert_eq!(get_with_headers_capped(&url, &[], MAX_TOKEN_BYTES, Redirects::Any).unwrap(), token);
        let (url, _) = serve(vec![b' '; MAX_TOKEN_BYTES as usize + 1], Mode::NoRanges);
        let err = get_with_headers_capped(&url, &[], MAX_TOKEN_BYTES, Redirects::Any).unwrap_err().to_string();
        assert!(err.contains(&format!("larger than the {MAX_TOKEN_BYTES} bytes allowed")), "{err}");
        // With headers (an API key), through the other request path.
        let headers = vec![("Ocp-Apim-Subscription-Key".to_string(), "k".to_string())];
        let err = get_with_headers_capped(&url, &headers, MAX_TOKEN_BYTES, Redirects::Any).unwrap_err().to_string();
        assert!(err.contains("bytes allowed"), "{err}");
    }

    #[test]
    fn json_documents_are_capped_as_gdal_caps_them() {
        let parse = crate::block_cache::parse_byte_size;
        for (text, expected) in [
            ("", None),
            ("0", Some(0)),
            ("1024", Some(1024)),
            ("12", Some(12)),
            ("64MB", Some(64 << 20)),
            ("100MB", Some(104_857_600)),
            ("2k", Some(2048)),
            ("1GiB", None),
            ("1.5G", Some(1_610_612_736)),
            ("10%", None),
            (" 2 MB ", Some(2 << 20)),
            ("-1", None),
            ("abc", None),
            ("12 parsecs", None),
            ("99999999999999999999G", None),
            ("1e3", None),
            ("1.", Some(1)),
            ("5 b", Some(5)),
            ("0.5K", Some(512)),
        ] {
            assert_eq!(parse(text), expected, "{text:?}");
        }
        assert_eq!(json_max_size(), 104_857_600, "GDAL's CPL_JSON_MAX_SIZE default, 100MB");
        let doc = vec![b' '; 3000];
        let (url, _) = serve(doc.clone(), Mode::NoRanges);
        crate::config::push_scope(HashMap::from([("CPL_JSON_MAX_SIZE".to_string(), Some("2K".to_string()))]));
        let whole = get(&Remote::Url(url.clone()));
        let headers = vec![("X-A".to_string(), "1".to_string())];
        let with_headers = get_with_headers(&url, &headers, Redirects::Any);
        crate::config::pop_scope();
        for r in [whole, with_headers] {
            let err = r.unwrap_err().to_string();
            assert!(err.contains("larger than the 2048 bytes allowed"), "{err}");
        }
        assert_eq!(get(&Remote::Url(url)).unwrap(), doc, "within the default cap");
    }

    #[test]
    fn document_caps_bound_the_initial_ignored_range_body() {
        let _stats = stats_test_guard();
        let cap = 32768;
        crate::config::with_options(&[("GDAL_INGESTED_BYTES_AT_OPEN", "65536")], || {
            for size in [cap, cap + 1, cap * 4] {
                let body = vec![b'x'; size];
                let (url, _) = serve(body.clone(), Mode::NoRanges);
                let result = get_file_response_checked(&Remote::Url(url.clone()), cap as u64, Redirects::Any, None);
                if size <= cap {
                    assert_eq!(result.unwrap().body, body);
                } else {
                    assert!(result.err().expect("an oversized document must fail").to_string().contains("32768 bytes allowed"));
                }
                let received = fetch_stats_by_file().into_iter().find(|(name, _)| name == &format!("/vsicurl/{url}")).unwrap().1.bytes;
                assert!(received <= cap as u64, "a document cap must apply before the first body is buffered: {received}");
            }
        });
    }

    #[test]
    fn document_caps_bound_initial_bodies_without_content_length() {
        use std::io::BufRead;
        let _stats = stats_test_guard();
        let cap = 32768;
        for size in [cap, cap * 4] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}/document.vrt", listener.local_addr().unwrap());
            let server = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let mut request = std::io::BufReader::new(stream.try_clone().unwrap());
                loop {
                    let mut line = String::new();
                    if request.read_line(&mut line).unwrap() == 0 || line.trim().is_empty() {
                        break;
                    }
                }
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n");
                let _ = stream.write_all(&vec![b'x'; size]);
            });
            crate::config::with_options(&[("GDAL_INGESTED_BYTES_AT_OPEN", "65536")], || {
                let result = get_file_response_checked(&Remote::Url(url.clone()), cap as u64, Redirects::Any, None);
                if size <= cap {
                    assert_eq!(result.unwrap().body, vec![b'x'; size]);
                } else {
                    assert!(result.err().expect("an oversized document must fail").to_string().contains("32768 bytes allowed"));
                }
            });
            server.join().unwrap();
            let received = fetch_stats_by_file().into_iter().find(|(name, _)| name == &format!("/vsicurl/{url}")).unwrap().1.bytes;
            assert!(received <= cap as u64 + 1, "an unframed response must stop at the cap plus its sentinel byte: {received}");
        }
    }

    #[test]
    fn a_document_file_is_read_by_range_and_capped_before_its_body() {
        let data = test_data();
        let (base, seen) = serve_recording(data.clone(), None);
        assert_eq!(get_file(&Remote::Url(format!("{base}/doc.json")), Redirects::Any).unwrap(), data);
        assert_eq!(
            header_values(&seen, "range"),
            vec!["bytes=0-16383".to_string(), format!("bytes=16384-{}", data.len() - 1)],
            "the first read, then the rest"
        );
        crate::config::push_scope(HashMap::from([("TERRIO_JSON_MAX_SIZE".to_string(), Some("100000".to_string()))]));
        let err = get_file(&Remote::Url(format!("{base}/big.json")), Redirects::Any).unwrap_err().to_string();
        crate::config::pop_scope();
        assert!(err.contains("larger than the 100000 bytes allowed"), "{err}");
        assert_eq!(seen.lock().unwrap().len(), 3, "refused after the first read");
        // A server that ignores ranges: refused for a file over ten times the first read.
        let (url, count) = serve(data, Mode::NoRanges);
        let err = get_file(&Remote::Url(url.replace("/data", "/doc.json")), Redirects::Any).unwrap_err().to_string();
        assert!(err.contains("range downloading not supported"), "{err}");
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }

    // Without the GDAL backend: with it, what terrio refuses goes on to GDAL (gdal_fallback).
    #[cfg(not(feature = "gdal"))]
    #[test]
    fn a_remote_file_that_is_not_what_its_name_says_is_refused_after_its_first_read() {
        // 64 MiB of noise named .tif, .png or .jpg is not downloaded whole
        // (67,174,400 bytes); GDAL reads 16,384 and refuses. Each name is read twice (identified,
        // then opened), the second time from the process-wide cache: hence the guard.
        let _serial = cache_test_guard();
        let noise = vec![0x55u8; 1_000_000];
        let (base, seen) = serve_recording(noise, None);
        for name in ["junk.tif", "junk.png", "junk.jpg", "junk.jp2"] {
            let err = crate::LazyRaster::open(&format!("{base}/{name}")).err().map(|e| e.to_string()).unwrap_or_default();
            assert!(!err.is_empty(), "{name} opened");
        }
        let ranges = header_values(&seen, "range");
        assert!(ranges.iter().all(|r| r == "bytes=0-16383"), "{ranges:?}");
        assert!(asked_bytes(&seen) <= 4 * FIRST_READ, "{ranges:?}");
        assert_eq!(seen.lock().unwrap().len(), 4, "one request each");
    }

    #[test]
    fn a_remote_file_that_is_what_its_name_says_is_downloaded_by_range() {
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        png.extend((0..200_000u32).map(|i| (i % 251) as u8));
        let (base, seen) = serve_recording(png.clone(), None);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.png");
        download_checked(&Remote::Url(format!("{base}/a.png")), &path, &|head, len| {
            crate::formats::check_remote_head("a.png", "a.png", head, len)
        })
        .unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), png);
        assert_eq!(header_values(&seen, "range"), vec!["bytes=0-16383".to_string(), format!("bytes=16384-{}", png.len() - 1)]);
    }

    /// A download that leaves out a range keeps the file's length and offsets, the range zeros:
    /// the bytes after it in one request from there, or from the first response when it held the
    /// whole file (a server that ignores ranges, for a small file); a range outside the file is
    /// refused.
    #[test]
    fn a_download_leaves_out_the_bytes_skipped() {
        let data = test_data();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("copy");
        for (mode, len, gap, requests) in
            [(Mode::Ranges, data.len(), 1_000..200_000, 2), (Mode::Ranges, data.len(), 0..0, 2), (Mode::NoRanges, 100_000, 1_000..5_000, 1)]
        {
            let (url, count) = serve(data[..len].to_vec(), mode);
            download_checked_without(&Remote::Url(url), &path, &|_, _| Ok(()), |_| Ok(gap.clone())).unwrap();
            let mut want = data[..len].to_vec();
            want[gap.start as usize..gap.end as usize].fill(0);
            assert_eq!(std::fs::read(&path).unwrap(), want, "{gap:?}");
            assert_eq!(count.load(Ordering::SeqCst), requests, "{gap:?}");
        }
        let (url, _) = serve(data.clone(), Mode::Ranges);
        let past = data.len() as u64 + 1;
        assert!(download_checked_without(&Remote::Url(url), &path, &|_, _| Ok(()), |_| Ok(5..past)).is_err());
    }

    /// Documents a raster open refuses, of about `len` bytes each: GeoJSON, random bytes, CSV
    /// and XML, with the format [`crate::formats::sniff`] finds in each.
    fn documents(len: usize) -> Vec<(Option<&'static str>, Vec<u8>)> {
        let mut geojson = br#"{"type":"FeatureCollection","features":[{"type":"Feature","properties":{"s":""#.to_vec();
        geojson.resize(len, b'x');
        geojson.extend_from_slice(br#""},"geometry":{"type":"Point","coordinates":[1,2]}}]}"#);
        let mut state = 5u64;
        let noise = (0..len)
            .map(|_| {
                state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
                (state >> 33) as u8
            })
            .collect();
        let mut csv = b"id,name,value\n".to_vec();
        let mut xml = br#"<?xml version="1.0"?><root>"#.to_vec();
        while csv.len() < len {
            csv.extend_from_slice(b"1,a,2\n");
            xml.extend_from_slice(b"<a>1</a>");
        }
        vec![(Some("GEOJSON"), geojson), (None, noise), (None, csv), (Some("XML"), xml)]
    }

    /// Without an allow-list, a raster open of a remote document named for no raster
    /// driver (`x`, `dir.json/x`, with a query, through `/vsicurl/`) or for ENVI (`x.dat`, read
    /// with a `.hdr` a remote file comes without) downloaded it whole, then refused it naming the
    /// local copy: 49,999,930 bytes or more of a 50,000,000-byte GeoJSON, random, CSV or XML
    /// document, where GDAL reads 49,152. Its first bytes show no format the read takes: it is
    /// refused after them (16,384 bytes, one request), by the whole read and the lazy open alike,
    /// naming the dataset.
    // Without the GDAL backend: with it, what terrio refuses goes on to GDAL (gdal_fallback).
    #[cfg(not(feature = "gdal"))]
    #[test]
    fn a_remote_document_named_for_no_raster_driver_is_refused_after_its_first_bytes() {
        let _serial = cache_test_guard();
        let scratch = std::env::temp_dir().to_string_lossy().into_owned();
        for (format, doc) in documents(1_000_000) {
            assert_eq!(crate::formats::sniff(&doc[..FIRST_READ as usize]), format);
            let shows = match format {
                Some(format) => format!("its first 16384 bytes hold {format} data"),
                None => "its first 16384 bytes show no known format".to_string(),
            };
            for lazy in [false, true] {
                let (base, seen) = serve_recording(doc.clone(), None);
                for (name, shown) in [
                    (format!("{base}/x"), format!("{base}/x")),
                    (format!("{base}/x.dat"), format!("{base}/x.dat")),
                    (format!("{base}/dir.json/x"), format!("{base}/dir.json/x")),
                    (format!("{base}/q/x?sig=secret"), format!("{base}/q/x")),
                    (format!("/vsicurl/{base}/v/x"), format!("/vsicurl/{base}/v/x")),
                ] {
                    let requests = seen.lock().unwrap().len();
                    let asked = asked_bytes(&seen);
                    let opened = if lazy { crate::LazyRaster::open(&name).map(|_| ()) } else { crate::open_raster(&name).map(|_| ()) };
                    let err = opened.unwrap_err().to_string();
                    let requests = seen.lock().unwrap().len() - requests;
                    let asked = asked_bytes(&seen) - asked;
                    assert!(asked <= FIRST_READ && requests <= 1, "{name} (lazy {lazy}): {asked} bytes in {requests} requests: {err}");
                    assert_eq!(err, format!("'{shown}' not recognized as being in a supported raster format: {shows}"));
                    assert!(!err.contains(&scratch), "{err}");
                }
                assert_eq!(header_values(&seen, "range").len(), seen.lock().unwrap().len(), "every request has a range");
            }
        }
    }

    /// A remote file named for no raster driver whose first bytes show a format the whole read
    /// takes under that name is read as before: a netCDF file or a GRIB file named `x` is read
    /// whole, as its local copy is. A TIFF named `x` opens in place by range. With wbraster's
    /// detection asked for, such a name is not judged: wbraster looks for the format in the whole
    /// file, and the error names the dataset, not the temporary copy.
    #[test]
    fn a_remote_raster_named_for_no_raster_driver_is_read_as_before() {
        let _serial = cache_test_guard();
        let scratch = std::env::temp_dir().to_string_lossy().into_owned();
        let all_ranged = |seen: &Seen| header_values(seen, "range").len() == seen.lock().unwrap().len();
        let tiff = std::fs::read("tests/data/user_crs/merc.tif").unwrap();
        let (base, seen) = serve_recording(tiff, None);
        let lazy = crate::LazyRaster::open(&format!("{base}/x")).unwrap().read().unwrap();
        let local = crate::open_raster("tests/data/user_crs/merc.tif").unwrap();
        assert_eq!((lazy.raster.data.to_f64_vec(), lazy.geo_transform()), (local.raster.data.to_f64_vec(), local.geo_transform()));
        assert!(all_ranged(&seen));
        let whole: &[&str] = &[
            #[cfg(feature = "netcdf-hdf5")]
            "tests/data/rotated_pole/eur11.nc",
            #[cfg(feature = "grib")]
            "tests/data/grib/simple.grib2",
        ];
        let bits = |ds: &crate::RasterDataset| ds.raster.data.to_f64_vec().iter().map(|v| v.to_bits()).collect::<Vec<_>>();
        for path in whole {
            let bytes = std::fs::read(path).unwrap();
            let (base, seen) = serve_recording(bytes.clone(), None);
            let remote = crate::open_raster(&format!("{base}/x")).unwrap();
            let local = crate::open_raster(path).unwrap();
            assert_eq!((bits(&remote), remote.geo_transform()), (bits(&local), local.geo_transform()), "{path}");
            assert!(asked_bytes(&seen) >= bytes.len() as u64 && all_ranged(&seen), "{path}: read whole");
        }
        let (_, geojson) = documents(200_000).swap_remove(0);
        let (base, seen) = serve_recording(geojson.clone(), None);
        crate::config::push_scope(scope(&[("TERRIO_WBRASTER_FALLBACK", "YES")]));
        let err = crate::open_raster(&format!("{base}/x")).map(|_| ()).unwrap_err().to_string();
        crate::config::pop_scope();
        assert!(asked_bytes(&seen) >= geojson.len() as u64, "read whole for wbraster: {err}");
        assert!(err.starts_with(&format!("'{base}/x': ")) && !err.contains(&scratch), "{err}");
    }

    /// A remote file named for no raster driver, or for ENVI (`x.dat`), whose first bytes show a
    /// format that the whole read of a raster does not take under that name was downloaded whole
    /// before that read refused it: TIFF, PNG and JPEG named for ENVI, and a JPEG 2000, a
    /// WebP, a GeoPackage, a PMTiles archive, a VRT, a STAC item and, named for ENVI, a GRIB,
    /// netCDF or HDF5 file. Each is refused after its first 16,384 bytes, the same failure, the
    /// error naming the dataset and what its first bytes hold.
    // Without the GDAL backend: with it, what terrio refuses goes on to GDAL (gdal_fallback).
    #[cfg(not(feature = "gdal"))]
    #[test]
    fn a_remote_raster_the_whole_read_does_not_take_under_its_name_is_refused_after_its_first_bytes() {
        let _serial = cache_test_guard();
        let file = |magic: &[u8], len: usize| {
            let mut v = magic.to_vec();
            v.resize(len, 0);
            v
        };
        let mut stac = serde_json::to_vec(&serde_json::json!({"type": "Feature", "stac_version": "1.0.0",
            "stac_extensions": ["tiled-assets"], "id": "a", "properties": {"pad": "x".repeat(1_000_000)}}))
        .unwrap();
        stac.truncate(1_000_000);
        let both: &[&str] = &["x", "x.dat"];
        let cases: Vec<(&str, Vec<u8>, &[&str])> = vec![
            ("GTIFF", file(b"II*\0", 30_000_000), &["x.dat"]),
            ("PNG", file(b"\x89PNG\r\n\x1a\n", 30_000_000), &["x.dat"]),
            ("JPEG", file(&[0xFF, 0xD8, 0xFF, 0xE0], 1_000_000), &["x.dat"]),
            ("JP2", file(b"\0\0\0\x0cjP  \r\n\x87\n", 1_000_000), both),
            ("WEBP", file(b"RIFF\0\0\0\0WEBP", 1_000_000), both),
            ("GPKG", file(b"SQLite format 3\0", 1_000_000), both),
            ("PMTILES", file(b"PMTiles\x03", 1_000_000), both),
            ("VRT", file(br#"<VRTDataset rasterXSize="1" rasterYSize="1">"#, 1_000_000), both),
            ("STAC", stac, both),
            ("GRIB", file(b"GRIB\0\0\0\x02", 1_000_000), &["x.dat"]),
            ("NETCDF", file(b"CDF\x01", 1_000_000), &["x.dat"]),
            ("HDF5", file(b"\x89HDF\r\n\x1a\n", 1_000_000), &["x.dat"]),
        ];
        for (format, bytes, names) in cases {
            let opens: &[bool] = if format == "GTIFF" { &[false] } else { &[false, true] };
            for &lazy in opens {
                let (base, seen) = serve_recording(bytes.clone(), None);
                for name in names {
                    let url = format!("{base}/{name}");
                    let requests = seen.lock().unwrap().len();
                    let asked = asked_bytes(&seen);
                    let opened = if lazy { crate::LazyRaster::open(&url).map(|_| ()) } else { crate::open_raster(&url).map(|_| ()) };
                    let err = opened.unwrap_err().to_string();
                    let asked = asked_bytes(&seen) - asked;
                    let requests = seen.lock().unwrap().len() - requests;
                    assert!(asked <= FIRST_READ && requests == 1, "{url} (lazy {lazy}): {asked} bytes in {requests} requests: {err}");
                    assert_eq!(
                        err,
                        format!(
                            "'{url}' not recognized as being in a supported raster format: its first 16384 bytes hold {format} data, \
                             which terrio does not read whole under this name"
                        )
                    );
                }
            }
        }
    }

    /// The generic open of a remote file (`info`, `open`) named for no driver, or for ENVI, read
    /// it whole the same way: a 1,000,000-byte GeoJSON, random, CSV or XML document named `x`,
    /// `x.dat` or `dir.json/x`, or PNG named `x.dat`, was downloaded whole and refused, naming the local copy. It is
    /// refused after its first 16,384 bytes, naming the dataset; a netCDF file named `x` is still
    /// read whole, and a CSV document named `x.csv` too (as a vector, by its name).
    // Without the GDAL backend: with it, what terrio refuses goes on to GDAL (gdal_fallback).
    #[cfg(not(feature = "gdal"))]
    #[test]
    fn remote_info_reads_known_vectors_and_bounds_unknown_format_probes() {
        let _serial = cache_test_guard();
        let scratch = std::env::temp_dir().to_string_lossy().into_owned();
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        png.resize(1_000_000, 0);
        let mut files = documents(1_000_000);
        files.push((Some("PNG"), png));
        for (format, bytes) in files {
            let shows = match format {
                Some("XML") => "hold XML data".to_string(),
                Some(format) => format!("hold {format} data, which terrio does not read whole under this name"),
                None => "show no known format".to_string(),
            };
            let (base, seen) = serve_recording(bytes, None);
            for name in ["x", "x.dat", "dir.json/x"] {
                // Native image signatures select readers under names of no raster driver.
                // ENVI's name still requires its header and is refused before downloading.
                if format == Some("PNG") && name != "x.dat" {
                    continue;
                }
                let url = format!("{base}/{name}");
                let asked = asked_bytes(&seen);
                if format == Some("GEOJSON") {
                    let crate::info::Info::Vector(info) = crate::info::info_path(&url, &Default::default()).unwrap() else {
                        panic!("not a vector")
                    };
                    assert_eq!(info.driver, "GeoJSON");
                    assert_eq!(info.layers[0].feature_count, 1);
                    assert!(asked_bytes(&seen) - asked >= 1_000_000, "valid vector read whole");
                    continue;
                }
                let err = crate::info::info_path(&url, &Default::default()).map(|_| ()).unwrap_err().to_string();
                let asked = asked_bytes(&seen) - asked;
                assert!(asked <= FIRST_READ, "{url}: {asked} bytes: {err}");
                assert_eq!(err, format!("'{url}' not recognized as being in a supported file format: its first 16384 bytes {shows}"));
                assert!(!err.contains(&scratch), "{err}");
            }
        }
        #[cfg(feature = "netcdf-hdf5")]
        {
            let bytes = std::fs::read("tests/data/rotated_pole/eur11.nc").unwrap();
            let (base, seen) = serve_recording(bytes.clone(), None);
            assert!(matches!(crate::info::info_path(&format!("{base}/x"), &Default::default()), Ok(crate::info::Info::Raster(_))));
            assert!(asked_bytes(&seen) >= bytes.len() as u64, "read whole");
        }
        let (_, csv) = documents(200_000).swap_remove(2);
        let (base, seen) = serve_recording(csv.clone(), None);
        let read = crate::info::info_path(&format!("{base}/x.csv"), &Default::default());
        assert!(matches!(read, Ok(crate::info::Info::Vector(_))), "{:?}", read.err());
        assert!(asked_bytes(&seen) >= csv.len() as u64, "read whole");
    }

    /// A remote file named for a format terrio reads whole whose first bytes do not show that
    /// format was downloaded whole before the format's reader refused it: 49,999,930 bytes of a
    /// 50,000,000-byte GeoJSON document named `.vrt`, `.nc`, `.webp`, `.h5` or `.gpkg`, where GDAL
    /// reads 49,152, and `.vrt` under an allow-list that has VRT too. It is refused after its first
    /// 16,384 bytes, by the whole read and the lazy open alike, naming the dataset (without its
    /// query), as a file named `.tif` is; so are the other formats read whole whose files start
    /// with a signature (MBTiles, Imagine, DTED, Surfer, Esri ASCII grids).
    // Without the GDAL backend: with it, what terrio refuses goes on to GDAL (gdal_fallback).
    #[cfg(not(feature = "gdal"))]
    #[test]
    fn a_remote_file_named_for_a_format_read_whole_is_refused_unless_its_first_bytes_show_it() {
        let _serial = cache_test_guard();
        let (_, geojson) = documents(1_000_000).swap_remove(0);
        let names = [
            ("x.vrt", "VRT"),
            ("x.nc", "NETCDF"),
            ("x.nc4", "NETCDF"),
            ("x.cdf", "NETCDF"),
            ("x.webp", "WEBP"),
            ("x.h5", "HDF5"),
            ("x.hdf5", "HDF5"),
            ("x.he5", "HDF5"),
            ("x.gpkg", "GPKG"),
            ("x.mbtiles", "MBTILES"),
            ("x.img", "HFA"),
            ("x.dt1", "DTED"),
            ("x.grd", "GSBG"),
            ("x.asc", "AAIGRID"),
        ];
        for lazy in [false, true] {
            let (base, seen) = serve_recording(geojson.clone(), None);
            for (name, driver) in names {
                let url = format!("{base}/{name}?sig=secret");
                let requests = seen.lock().unwrap().len();
                let asked = asked_bytes(&seen);
                let opened = if lazy { crate::LazyRaster::open(&url).map(|_| ()) } else { crate::open_raster(&url).map(|_| ()) };
                let err = opened.unwrap_err().to_string();
                let requests = seen.lock().unwrap().len() - requests;
                let asked = asked_bytes(&seen) - asked;
                assert!(asked <= FIRST_READ && requests == 1, "{name} (lazy {lazy}): {asked} bytes in {requests} requests: {err}");
                assert_eq!(
                    err,
                    format!(
                        "'{base}/{name}' not recognized as being in a supported file format: named for {driver}, it holds GEOJSON data"
                    )
                );
            }
        }
        // A tile service's allow-list has VRT: the name passes it, the first bytes do not.
        let (base, seen) = serve_recording(geojson, None);
        crate::config::push_scope(scope(&[("TERRIO_ALLOWED_DRIVERS", "COG,GRIB,GTiff,JP2OpenJPEG,JPEG,MEM,PNG,VRT")]));
        let vrt = crate::LazyRaster::open(&format!("{base}/x.vrt")).map(|_| ()).unwrap_err().to_string();
        let nc = crate::LazyRaster::open(&format!("{base}/x.nc")).map(|_| ()).unwrap_err().to_string();
        crate::config::pop_scope();
        assert!(vrt.ends_with("named for VRT, it holds GEOJSON data"), "{vrt}");
        assert!(nc.contains("the NETCDF driver is not allowed"), "{nc}");
        assert!(asked_bytes(&seen) <= FIRST_READ && seen.lock().unwrap().len() == 1, "{:?}", header_values(&seen, "range"));
    }

    /// A genuine remote file under the name of a format terrio reads whole still opens as its local
    /// copy does, downloaded whole as before: the files terrio writes as Esri ASCII grid, Surfer 6
    /// grid, GeoPackage, netCDF, DTED and WebP, an Esri ASCII grid whose header comes after a blank
    /// line in capitals, and an HDF5 file named `.h5`.
    #[test]
    fn a_genuine_remote_file_named_for_its_format_is_read_whole_as_before() {
        let _serial = cache_test_guard();
        let dir = tempfile::tempdir().unwrap();
        let raster = |bands: usize| {
            let cfg = crate::raster::RasterConfig {
                cols: 8,
                rows: 6,
                bands,
                x_min: 10.0,
                y_min: 47.0,
                cell_size: 0.25,
                nodata: -9999.0,
                data_type: crate::raster::DataType::U8,
                crs: crate::raster::CrsInfo::from_epsg(4326),
                ..Default::default()
            };
            let data = (0..48 * bands).map(|i| (i * 5 % 251) as u8).collect();
            crate::raster::Raster::from_data_native(cfg, crate::raster::RasterData::U8(data)).unwrap()
        };
        let mut files: Vec<(String, Vec<u8>)> = Vec::new();
        let written = [("x.asc", 1), ("x.grd", 1), ("x.gpkg", 1), ("x.nc", 1), ("x.dt1", 1), ("x.webp", 3)];
        for (name, bands) in written.into_iter().filter(|(name, _)| cfg!(feature = "webp") || !name.ends_with(".webp")) {
            let path = dir.path().join(name);
            crate::write_raster(&raster(bands), path.to_str().unwrap(), &Default::default()).unwrap();
            files.push((name.to_string(), std::fs::read(&path).unwrap()));
        }
        files.push(("y.asc".to_string(), b"\n  NCOLS 2\r\nNROWS 1\r\nxllcorner 0\r\nyllcorner 0\r\ncellsize 1\r\n1 2\r\n".to_vec()));
        files.push(("x.h5".to_string(), std::fs::read("tests/data/netcdf_bands/axes.nc").unwrap()));
        let bits =
            |ds: crate::RasterDataset| (ds.raster.data.to_f64_vec().iter().map(|v| v.to_bits()).collect::<Vec<_>>(), ds.geo_transform());
        for (name, bytes) in files {
            let local = dir.path().join(format!("local-{name}"));
            std::fs::write(&local, &bytes).unwrap();
            let expected = bits(crate::open_raster(local.to_str().unwrap()).unwrap());
            for lazy in [false, true] {
                let (base, seen) = serve_recording(bytes.clone(), None);
                let url = format!("{base}/{name}");
                let remote = if lazy { crate::LazyRaster::open(&url).and_then(|mut r| r.read()) } else { crate::open_raster(&url) };
                assert_eq!(bits(remote.unwrap()), expected, "{name} (lazy {lazy})");
                assert!(asked_bytes(&seen) >= bytes.len() as u64, "{name} (lazy {lazy}): read whole");
                assert_eq!(header_values(&seen, "range").len(), seen.lock().unwrap().len(), "every request has a range");
            }
        }
    }

    /// The names GDAL's SRTMHGT driver and terrio's take a tile under.
    const TILE_NAMES: [&str; 8] =
        ["N37W120.hgt", "N37W120.img", "N37W120.hgts", "N37W120.err", "N37W120.num", "N37W120.swb", "N37W120.raw", "N37W120.SRTMSWBD.raw"];

    /// A 3" SRTM tile: 1201 x 1201 big-endian Int16 samples, the first void.
    fn srtm_tile() -> Vec<u8> {
        (0..1201 * 1201).flat_map(|i: i32| if i == 0 { -32768i16 } else { (i % 3000) as i16 }.to_be_bytes()).collect()
    }

    /// A remote SRTM tile named for Imagine (`N37W120.img`, as NASADEM names its tiles) was refused
    /// after its first 16,384 bytes, which show no Imagine header, and one named `.hgts`, `.err`,
    /// `.num`, `.swb` or `.raw` after them too, as no format the read takes under its name, where
    /// GDAL reads them all: an SRTM tile has no signature, and is known by its name and size, as
    /// GDAL's SRTMHGT driver knows one (`VSIStatL`). Under every one of those names, a tile is read
    /// as its local copy is (driver, samples, georeferencing, nodata, unit), by the whole read and
    /// the lazy open: its first 16,384 bytes, then the rest (the lazy open's in pieces of 1 MiB
    /// fetched in parallel).
    #[test]
    fn a_remote_srtm_tile_is_read_under_every_name_the_driver_takes() {
        let _serial = cache_test_guard();
        let tile = srtm_tile();
        let dir = tempfile::tempdir().unwrap();
        let read = |ds: crate::RasterDataset| {
            let samples: Vec<u64> = ds.raster.data.to_f64_vec().iter().map(|v| v.to_bits()).collect();
            let unit = ds.band_metadata.first().and_then(|b| b.unit.clone());
            (ds.driver.name(), samples, ds.geo_transform(), ds.nodata(), ds.crs().epsg, unit)
        };
        for name in TILE_NAMES {
            let local = dir.path().join(name);
            std::fs::write(&local, &tile).unwrap();
            let expected = read(crate::open_raster(local.to_str().unwrap()).unwrap());
            assert_eq!((expected.0, expected.3, expected.4), ("SRTMHGT", Some(-32768.0), Some(4326)), "{name}");
            for lazy in [false, true] {
                let (base, seen) = serve_recording(tile.clone(), None);
                let url = format!("{base}/{name}");
                let remote = if lazy { crate::LazyRaster::open(&url).and_then(|mut r| r.read()) } else { crate::open_raster(&url) };
                let remote = remote.unwrap_or_else(|e| panic!("{name} (lazy {lazy}): {e}"));
                assert!(read(remote) == expected, "{name} (lazy {lazy}): read otherwise than its local copy");
                let mut asked = header_values(&seen, "range");
                asked.sort();
                let expected =
                    if lazy { tile_requests(tile.len()) } else { vec!["bytes=0-16383".into(), format!("bytes=16384-{}", tile.len() - 1)] };
                assert_eq!(asked, expected, "{name} (lazy {lazy})");
            }
        }
    }

    /// A remote file named as an SRTM tile without a tile's size is no tile, as GDAL's SRTMHGT
    /// driver finds from its size (`VSIStatL`) without reading it: refused after its first request
    /// (at most 16,384 bytes), whatever its content (a tile and one more byte, zeros, a GeoJSON
    /// document), by the whole read and the lazy open, where one named `.hgt` was downloaded whole
    /// before the reader refused it.
    // Without the GDAL backend: with it, what terrio refuses goes on to GDAL (gdal_fallback).
    #[cfg(not(feature = "gdal"))]
    #[test]
    fn a_remote_file_named_as_an_srtm_tile_without_its_size_is_refused_after_its_first_request() {
        let _serial = cache_test_guard();
        let mut plus_one = srtm_tile();
        plus_one.push(0);
        let (_, geojson) = documents(1_000_000).swap_remove(0);
        for content in [plus_one, vec![0u8; 3_000_000], geojson] {
            for name in TILE_NAMES {
                for lazy in [false, true] {
                    let (base, seen) = serve_recording(content.clone(), None);
                    let url = format!("{base}/{name}");
                    let opened = if lazy { crate::LazyRaster::open(&url).map(|_| ()) } else { crate::open_raster(&url).map(|_| ()) };
                    let err = opened.unwrap_err().to_string();
                    let requests = seen.lock().unwrap().len();
                    let asked = asked_bytes(&seen);
                    assert!(requests == 1 && asked <= FIRST_READ, "{name} (lazy {lazy}): {asked} bytes in {requests} requests: {err}");
                    assert!(err.starts_with(&format!("'{url}' not recognized as being in a supported")), "{name} (lazy {lazy}): {err}");
                    if name.ends_with(".hgt") {
                        let len = content.len();
                        assert!(err.ends_with(&format!("named for SRTMHGT, it has {len} bytes, which is no SRTM tile's size")), "{err}");
                    }
                }
            }
        }
    }

    /// Under an allow-list without SRTMHGT, a remote tile named for a driver the list has
    /// (`N37W120.img`, HFA's) is refused after its first request as SRTM data, as it was refused
    /// there as no Imagine file, rather than downloaded whole and refused by the reader; named
    /// `.hgt`, it is refused by its name, unrequested; named `.hgts`, after the first request that
    /// identified it. `driver=` (`check_drivers`) refuses the tile named `.img` after that request
    /// too unless it has SRTMHGT. With SRTMHGT allowed, the tiles named `.hgts` and `.img` open, in
    /// the two requests of an open without a list.
    #[test]
    fn a_remote_srtm_tile_under_an_allow_list_without_srtmhgt_is_refused_after_its_first_request() {
        let _serial = cache_test_guard();
        let (base, seen) = serve_recording(srtm_tile(), None);
        crate::config::push_scope(scope(&[("TERRIO_ALLOWED_DRIVERS", "HFA,GTiff")]));
        let whole = crate::open_raster(&format!("{base}/a/N37W120.img")).map(|_| ()).unwrap_err().to_string();
        let lazy = crate::LazyRaster::open(&format!("{base}/b/N37W120.img")).map(|_| ()).unwrap_err().to_string();
        let hgt = crate::LazyRaster::open(&format!("{base}/c/N37W120.hgt")).map(|_| ()).unwrap_err().to_string();
        let hgts = crate::LazyRaster::open(&format!("{base}/d/N37W120.hgts")).map(|_| ()).unwrap_err().to_string();
        crate::config::pop_scope();
        for (dir, name, err) in [("a", "N37W120.img", whole), ("b", "N37W120.img", lazy), ("d", "N37W120.hgts", hgts)] {
            let refusal = format!("'{base}/{dir}/{name}' holds SRTMHGT data, and the SRTMHGT driver is not allowed (allowed: HFA, GTIFF)");
            assert_eq!(err, refusal);
        }
        assert!(hgt.contains("the SRTMHGT driver is not allowed"), "{hgt}");
        assert_eq!(header_values(&seen, "range"), ["bytes=0-16383"; 3]);
        assert_eq!(seen.lock().unwrap().len(), 3);
        let url = format!("{base}/e/N37W120.img");
        let err = crate::formats::check_drivers(&url, &["HFA".to_string()]).unwrap_err().to_string();
        assert_eq!(err, format!("'{url}' holds SRTMHGT data, and the SRTMHGT driver is not allowed (allowed: HFA)"));
        assert_eq!(seen.lock().unwrap().len(), 4, "refused after its first request");
        let (base, seen) = serve_recording(srtm_tile(), None);
        crate::formats::check_drivers(&format!("{base}/N37W120.img"), &["HFA".to_string(), "SRTMHGT".to_string()]).unwrap();
        crate::config::push_scope(scope(&[("TERRIO_ALLOWED_DRIVERS", "HFA,SRTMHGT")]));
        let img = crate::LazyRaster::open(&format!("{base}/N37W120.img")).and_then(|mut r| r.read());
        let hgts = crate::LazyRaster::open(&format!("{base}/N37W120.hgts")).and_then(|mut r| r.read());
        crate::config::pop_scope();
        assert_eq!((img.unwrap().driver.name(), hgts.unwrap().driver.name()), ("SRTMHGT", "SRTMHGT"));
        let mut asked = header_values(&seen, "range");
        asked.sort();
        let mut two = [tile_requests(srtm_tile().len()), tile_requests(srtm_tile().len())].concat();
        two.sort();
        assert_eq!(asked, two);
    }

    /// The requests a lazy read of a whole remote tile of `len` bytes makes, sorted: its first
    /// 16,384 bytes, then the rest of its blocks (of the default size) as one run split into
    /// near-equal pieces of SPLIT_RUN_BYTES at least, at most PARALLEL_RUNS of them.
    fn tile_requests(len: usize) -> Vec<String> {
        let bs = HttpOptions::default().block_size;
        let blocks = (len as u64).div_ceil(bs);
        let pieces = (blocks / SPLIT_RUN_BYTES.div_ceil(bs)).clamp(1, PARALLEL_RUNS as u64);
        let (size, longer) = (blocks / pieces, blocks % pieces);
        let mut out = vec!["bytes=0-16383".to_string()];
        for k in 0..pieces {
            let first = k * size + k.min(longer);
            let end = first + size + u64::from(k < longer);
            out.push(format!("bytes={}-{}", (first * bs).max(16384), (end * bs).min(len as u64) - 1));
        }
        out.sort();
        out
    }

    /// A remote file under a tile's extension whose name is no tile's (`big.hgt`, `N38W120_v2.hgt`),
    /// which GDAL's SRTMHGT driver does not take, was downloaded whole before the reader refused it:
    /// one named `.hgt` by every read, one under another of the extensions by every read but a
    /// raster open's, which judges a name of no driver by its first bytes. It is refused after its
    /// first request (at most 16,384 bytes), a GeoJSON document as a genuine tile so named, by the
    /// whole read, the lazy open and a download alike; named `.img`, by Imagine's signature, as
    /// before. A Surfer 6 grid so named, which the read takes under any name, is read whole.
    // Without the GDAL backend: with it, what terrio refuses goes on to GDAL (gdal_fallback).
    #[cfg(not(feature = "gdal"))]
    #[test]
    fn a_remote_file_under_a_tile_extension_not_named_as_a_tile_is_refused_after_its_first_request() {
        let _serial = cache_test_guard();
        let (_, geojson) = documents(1_000_000).swap_remove(0);
        let names = ["big.hgt", "big.HGT", "N38W120_v2.hgt", "big.hgts", "big.err", "big.num", "big.swb", "big.raw", "big.img"];
        for content in [geojson, srtm_tile()] {
            for name in names {
                for how in ["whole", "lazy", "download"] {
                    let (base, seen) = serve_recording(content.clone(), None);
                    let url = format!("{base}/{name}");
                    let opened = match how {
                        "whole" => crate::open_raster(&url).map(|_| ()),
                        "lazy" => crate::LazyRaster::open(&url).map(|_| ()),
                        _ => crate::vfs::resolve(&url).map(|_| ()),
                    };
                    let err = opened.err().map(|e| e.to_string()).unwrap_or_else(|| format!("{name} ({how}): opened"));
                    let requests = seen.lock().unwrap().len();
                    let asked = asked_bytes(&seen);
                    assert!(requests == 1 && asked <= FIRST_READ, "{name} ({how}): {asked} bytes in {requests} requests: {err}");
                    assert!(err.starts_with(&format!("'{url}' not recognized as being in a supported")), "{name} ({how}): {err}");
                    if name.to_ascii_lowercase().ends_with(".hgt") {
                        assert!(err.ends_with("named for SRTMHGT, its name is no SRTM tile's"), "{err}");
                    }
                }
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let grd = dir.path().join("x.grd");
        let cfg = crate::raster::RasterConfig {
            cols: 8,
            rows: 6,
            bands: 1,
            x_min: 10.0,
            y_min: 47.0,
            cell_size: 0.5,
            nodata: -9999.0,
            data_type: crate::raster::DataType::U8,
            crs: crate::raster::CrsInfo::from_epsg(4326),
            ..Default::default()
        };
        let data = crate::raster::RasterData::U8((0..48).map(|i| (i * 5 % 251) as u8).collect());
        crate::write_raster(&crate::raster::Raster::from_data_native(cfg, data).unwrap(), grd.to_str().unwrap(), &Default::default())
            .unwrap();
        let surfer = std::fs::read(&grd).unwrap();
        assert!(surfer.starts_with(b"DSBB"));
        let local = crate::open_raster(grd.to_str().unwrap()).unwrap().raster.data.to_f64_vec();
        let (base, seen) = serve_recording(surfer.clone(), None);
        let ds = crate::open_raster(&format!("{base}/big.hgt")).unwrap();
        assert_eq!((ds.driver.name(), ds.raster.data.to_f64_vec()), ("GSBG", local));
        assert!(asked_bytes(&seen) >= surfer.len() as u64, "read whole");
    }

    /// Remotely, a Surfer 6 grid, which the read takes by its content whatever its name, was
    /// downloaded whole and opened as GSBG under an allow-list without GSBG when its name was an
    /// unsigned driver's (`big.hgt` of 50,000,000 bytes under SRTMHGT and GTiff: 2 requests, the
    /// whole file). Under any name a raster read takes, it is refused after its first request (at
    /// most 16,384 bytes), by the whole read, the lazy open and a download; with GSBG allowed, it
    /// opens as before.
    #[test]
    fn a_remote_surfer_6_grid_under_an_allow_list_without_gsbg_is_refused_after_its_first_request() {
        let _serial = cache_test_guard();
        let mut grid = b"DSBB".to_vec();
        grid.extend_from_slice(&[10, 0, 10, 0]);
        for v in [0.0f64, 9.0, 0.0, 9.0, 0.0, 1.0] {
            grid.extend_from_slice(&v.to_le_bytes());
        }
        grid.resize(1_000_000, 0);
        for name in ["big.hgt", "N37W120.hgt", "x.xyz", "x.dat", "x.tif", "noext"] {
            for how in ["whole", "lazy", "download"] {
                let (base, seen) = serve_recording(grid.clone(), None);
                let url = format!("{base}/{name}");
                crate::config::push_scope(scope(&[("TERRIO_ALLOWED_DRIVERS", "SRTMHGT,GTiff,XYZ,ENVI")]));
                let opened = match how {
                    "whole" => crate::open_raster(&url).map(|_| ()),
                    "lazy" => crate::LazyRaster::open(&url).map(|_| ()),
                    _ => crate::vfs::resolve(&url).map(|_| ()),
                };
                crate::config::pop_scope();
                let err = opened.err().map(|e| e.to_string()).unwrap_or_else(|| format!("{name} ({how}): opened"));
                let requests = seen.lock().unwrap().len();
                let asked = asked_bytes(&seen);
                assert!(requests == 1 && asked <= FIRST_READ, "{name} ({how}): {asked} bytes in {requests} requests: {err}");
                let refusal = format!("'{url}' holds GSBG data, and the GSBG driver is not allowed (allowed: SRTMHGT, GTIFF, XYZ, ENVI)");
                assert_eq!(err, refusal, "{name} ({how})");
            }
        }
        let (base, seen) = serve_recording(grid.clone(), None);
        crate::config::push_scope(scope(&[("TERRIO_ALLOWED_DRIVERS", "SRTMHGT,GTiff,GSBG")]));
        let ds = crate::open_raster(&format!("{base}/big.hgt"));
        crate::config::pop_scope();
        assert_eq!(ds.unwrap().driver.name(), "GSBG");
        assert!(asked_bytes(&seen) >= grid.len() as u64, "read whole");
    }

    /// Formats a read finds by their content where the open judged other first bytes, remotely: a
    /// GRIB message after a TIFF's signature, named for no driver, which the whole read would
    /// download to read as GRIB, and a TIFF named for PNG, whose content the open does not judge
    /// and the lazy open read as a TIFF. Each is refused after its first request when the list
    /// leaves out the driver its content shows, and the TIFF opens with GTiff allowed.
    #[test]
    fn a_remote_file_read_by_content_needs_that_driver_allowed() {
        let _serial = cache_test_guard();
        let mut grib = b"II*\0".to_vec();
        grib.resize(100, 0);
        grib.extend_from_slice(b"GRIB\0\0\0\x02");
        grib.resize(1_000_000, 0);
        let (base, seen) = serve_recording(grib, None);
        crate::config::push_scope(scope(&[("TERRIO_ALLOWED_DRIVERS", "GTiff")]));
        let err = crate::open_raster(&format!("{base}/x")).map(|_| ()).unwrap_err().to_string();
        crate::config::pop_scope();
        assert_eq!(err, format!("'{base}/x' holds GRIB data, and the GRIB driver is not allowed (allowed: GTIFF)"));
        let requests = seen.lock().unwrap().len();
        assert!(requests == 1 && asked_bytes(&seen) <= FIRST_READ, "refused after its first request");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("g.tif");
        let cfg = crate::raster::RasterConfig { cols: 4, rows: 3, bands: 1, data_type: crate::raster::DataType::U8, ..Default::default() };
        let raster = crate::raster::Raster::from_data_native(cfg, crate::raster::RasterData::U8((0..12).collect())).unwrap();
        crate::write_raster(&raster, path.to_str().unwrap(), &Default::default()).unwrap();
        for (drivers, opened) in [("PNG", false), ("PNG,GTiff", true)] {
            let (base, seen) = serve_recording(std::fs::read(&path).unwrap(), None);
            crate::config::push_scope(scope(&[("TERRIO_ALLOWED_DRIVERS", drivers)]));
            let lazy = crate::LazyRaster::open(&format!("{base}/x.png")).map(|r| r.driver().name()).map_err(|e| e.to_string());
            crate::config::pop_scope();
            let refusal = format!("'{base}/x.png' holds GTiff data, and the GTiff driver is not allowed (allowed: PNG)");
            assert_eq!(lazy, if opened { Ok("GTiff") } else { Err(refusal) });
            assert_eq!(seen.lock().unwrap().len(), 1);
        }
    }

    #[cfg(feature = "grib")]
    #[test]
    fn a_remote_grib_without_a_grib_extension_is_read_by_range() {
        // Files with NOAA's names (`gfs.t00z.pgrb2.1p00.f000`) are not downloaded whole
        // (41,329,883 bytes for one GFS band); a named file is read message by message.
        let message = include_bytes!("../tests/data/grib/simple.grib2");
        let bands = crate::LazyRaster::open("tests/data/grib/simple.grib2").unwrap().band_count();
        let file: Vec<u8> = message.iter().copied().cycle().take(message.len() * 200).collect();
        let (base, seen) = serve_recording(file.clone(), None);
        let r = crate::LazyRaster::open(&format!("{base}/gfs.t00z.pgrb2.1p00.f000")).unwrap();
        assert!(r.is_lazy(), "read band by band, by range");
        assert_eq!(r.band_count(), 200 * bands);
        assert_eq!(header_values(&seen, "range").len(), seen.lock().unwrap().len(), "every request has a range");
    }

    #[test]
    fn a_download_is_refused_when_the_server_stops_honouring_ranges() {
        // The rest of a file is one more range request: a whole body in answer is refused, not
        // appended to the bytes already written.
        let data = test_data();
        let (url, count) = serve(data, Mode::FirstRangeOnly);
        let dir = tempfile::tempdir().unwrap();
        let err = download(&Remote::Url(url.replace("/data", "/a.dat")), &dir.path().join("a.dat")).unwrap_err().to_string();
        assert!(err.contains("range downloading not supported"), "{err}");
        assert_eq!(count.load(Ordering::SeqCst), 2);
    }

    /// Options of a test's thread scope.
    fn scope(pairs: &[(&str, &str)]) -> HashMap<String, Option<String>> {
        pairs.iter().map(|(k, v)| (k.to_string(), Some(v.to_string()))).collect()
    }

    /// A dataset name never chooses the host the Azure token goes to
    /// (`azure+https://attacker.example/...`, `az://attacker.example?x=/container/blob`). Names
    /// that would reach another host than the configured endpoint send no request at all.
    #[test]
    fn an_azure_token_never_reaches_a_host_a_dataset_name_chooses() {
        let (base, seen) = serve_recording(test_data(), None);
        let host = base.trim_start_matches("http://").to_string();
        crate::config::push_scope(scope(&[("AZURE_STORAGE_ACCESS_TOKEN", "dummy-token"), ("CPL_AZURE_USE_HTTPS", "NO")]));
        let names = [
            format!("azure+{base}/asset.tif"),
            format!("azure+https://{host}/asset.tif"),
            format!("/vsicurl/azure+{base}/asset.tif"),
            format!("az://{host}?ignored=/container/asset.tif"),
            format!("/vsiaz/{host}?ignored=/container/asset.tif"),
            format!("az://acct@{host}/container/asset.tif"),
            format!("az://{}/container/asset.tif", host.replace(':', "%3A")),
            format!("az://{host}/container/asset.tif"),
            format!("/vsizip//vsiaz/{host}?x=/container/a.zip/a.tif"),
        ];
        let mut errors = Vec::new();
        for name in &names {
            assert!(!matches!(crate::vfs::Location::parse(name), crate::vfs::Location::Url(_)), "{name} parsed as a URL");
            errors.push(crate::LazyRaster::open(name).err().map(|e| e.to_string()).unwrap_or_else(|| format!("{name} opened")));
        }
        crate::config::pop_scope();
        assert!(seen.lock().unwrap().is_empty(), "requests reached the host the names chose: {:?}", seen.lock().unwrap());
        assert!(errors.iter().all(|e| e.contains("not a valid Azure location") || e.contains("not a dataset name")), "{errors:?}");
    }

    /// A `user:password@` before a container or bucket is neither sent to the store, in the path of a
    /// request, nor named in the error, for reads, listings and copies.
    #[test]
    fn a_user_name_before_a_container_is_not_requested() {
        let (base, seen) = serve_recording(test_data(), None);
        crate::config::push_scope(scope(&[
            ("AZURE_STORAGE_ACCOUNT", "account"),
            ("AZURE_STORAGE_SAS_TOKEN", "sig=FAKE"),
            ("CPL_AZURE_ENDPOINT", &base),
        ]));
        let mut errors = Vec::new();
        for name in [
            "az://user:FAKE@c/a.tif",
            "/vsiaz/user:FAKE@c/a.tif",
            "gs://user:FAKE@b/a.tif",
            "/vsigs/user%3AFAKE%40b/a.tif",
            "az://user%3AFAKE%40c/a.tif",
        ] {
            for name in [name.to_string(), format!("/vsizip/{{{name}.zip}}/a.tif"), format!("/vsisubfile/0_10,{name}")] {
                assert!(crate::vfs::Location::parse(&name).is_local_backed(), "{name}");
                errors.push((name.clone(), crate::LazyRaster::open(&name).map(|_| ()).unwrap_err()));
            }
            errors.push((name.into(), crate::vsi::list(name, &Default::default()).map(|_| ()).unwrap_err()));
        }
        let source = "/vsimem/user-name-before-a-container.bin";
        crate::memfs::write(std::path::Path::new(source), b"data").unwrap();
        for name in [
            "az://user:FAKE@c/a.bin",
            "/vsiaz/user:FAKE@c/a.bin",
            "gs://user:FAKE@b/a.bin",
            "/vsigs/user:FAKE@b/a.bin",
            "s3://user:FAKE@b/a.bin",
        ] {
            for name in [name.to_string(), format!("/vsicurl/{name}")] {
                let error = crate::vsi::copy(source, &name, &Default::default()).map(|_| ()).unwrap_err();
                assert!(matches!(error, crate::Error::InvalidArgument(_)), "{name}: {error}");
                errors.push((name, error));
            }
        }
        crate::config::pop_scope();
        // Without a configured account, the first component is the account.
        let root_blob = |name: &str| match crate::vfs::Location::parse(name) {
            crate::vfs::Location::Url(url) => assert!(url.contains("/logo@2x.png"), "{url}"),
            other => panic!("{name}: {other:?}"),
        };
        crate::config::push_scope(scope(&[("AZURE_STORAGE_ACCOUNT", "account")]));
        root_blob("/vsiaz/logo@2x.png");
        crate::config::pop_scope();
        crate::config::push_scope(scope(&[("AZURE_STORAGE_SAS_TOKEN", "sig=FAKE"), ("CPL_AZURE_ENDPOINT", &base)]));
        for name in ["az://account/user:FAKE@c/a.tif", "/vsiaz/account/user:FAKE@c/a.tif", "az://account/user:FAKE@c"] {
            assert!(crate::vfs::Location::parse(name).is_local(), "{name}");
            errors.push((name.into(), crate::LazyRaster::open(name).map(|_| ()).unwrap_err()));
            errors.push((name.into(), crate::vsi::list(name, &Default::default()).map(|_| ()).unwrap_err()));
        }
        root_blob("az://account/logo@2x.png");
        crate::config::pop_scope();
        for (name, error) in errors {
            let error = error.to_string();
            assert!(!error.contains("FAKE"), "{name}: {error}");
        }
        assert!(seen.lock().unwrap().is_empty(), "{:?}", seen.lock().unwrap());
        assert!(!std::path::Path::new("gs:").exists() && !std::path::Path::new("az:").exists());
    }

    /// The token goes to the configured endpoint, and a marked URL elsewhere is not requested.
    #[test]
    fn an_azure_token_reaches_only_the_configured_endpoint() {
        let (base, seen) = serve_recording(test_data(), None);
        let endpoint = format!("{base}/devstoreaccount1");
        crate::config::push_scope(scope(&[
            ("AZURE_STORAGE_ACCESS_TOKEN", "dummy-token"),
            ("AZURE_STORAGE_ACCOUNT", "devstoreaccount1"),
            ("CPL_AZURE_ENDPOINT", &endpoint),
        ]));
        let remote = crate::vfs::Location::parse("/vsiaz/container/blob.bin").remote().unwrap();
        let opened = RangeReader::open_with(&remote, options());
        crate::config::pop_scope();
        assert!(opened.is_ok());
        let first = seen.lock().unwrap()[0].clone();
        assert!(first.0.starts_with("GET /devstoreaccount1/container/blob.bin"), "{}", first.0);
        assert!(first.1.iter().any(|(k, v)| k == "authorization" && v == "Bearer dummy-token"));
        // A marked URL that is not on the configured endpoint (none here): refused, unrequested.
        let (other, other_seen) = serve_recording(test_data(), None);
        crate::config::push_scope(scope(&[("AZURE_STORAGE_ACCESS_TOKEN", "dummy-token")]));
        let marked = RangeReader::open_with(&Remote::Url(format!("{}{other}/data", azure_bearer_prefix())), options());
        crate::config::pop_scope();
        assert!(marked.err().unwrap().to_string().contains("only from the configured endpoint"));
        assert!(other_seen.lock().unwrap().is_empty());
        // An account from the path alone gets no token (GDAL's /vsiaz/ takes it from the
        // configuration); a configured account keeps the host whatever the path holds.
        crate::config::push_scope(scope(&[("AZURE_STORAGE_ACCESS_TOKEN", "dummy-token")]));
        let path_account = crate::vfs::Location::parse("az://acct/container/b.tif");
        crate::config::pop_scope();
        assert_eq!(path_account, crate::vfs::Location::Url("https://acct.blob.core.windows.net/container/b.tif".into()));
        crate::config::push_scope(scope(&[("AZURE_STORAGE_ACCESS_TOKEN", "dummy-token"), ("AZURE_STORAGE_ACCOUNT", "acct")]));
        let configured = crate::vfs::Location::parse("az://evil.example?x=/container/b.tif");
        crate::config::pop_scope();
        let crate::vfs::Location::Url(url) = configured else { panic!("{configured:?}") };
        let url = url.strip_prefix(azure_bearer_prefix()).expect("marked for the token");
        assert_eq!(crate::vfs::url_origin(url), crate::vfs::url_origin("https://acct.blob.core.windows.net/"), "{url}");
    }

    #[test]
    fn a_remote_vector_is_read_by_range_and_a_server_without_ranges_is_refused() {
        // Remote vector reads send a Range, and a server without ranges is refused, as GDAL
        // refuses it ("Range downloading not supported by this server!").
        let features: Vec<String> = (0..4000)
            .map(|i| format!(r#"{{"type":"Feature","properties":{{"i":{i}}},"geometry":{{"type":"Point","coordinates":[{},1]}}}}"#, i % 90))
            .collect();
        let doc = format!(r#"{{"type":"FeatureCollection","features":[{}]}}"#, features.join(",")).into_bytes();
        assert!(doc.len() as u64 > 10 * FIRST_READ);
        let (url, count) = serve(doc.clone(), Mode::NoRanges);
        let err =
            crate::open_vector(&url.replace("/data", "/big.geojson"), &crate::VectorOpenOptions::default()).err().unwrap().to_string();
        assert!(err.contains("range downloading not supported"), "{err}");
        assert_eq!(count.load(Ordering::SeqCst), 1);
        let (base, seen) = serve_recording(doc.clone(), None);
        let v = crate::open_vector(&format!("{base}/big.geojson"), &crate::VectorOpenOptions::default()).unwrap();
        assert_eq!(v.layers[0].features.len(), 4000);
        let ranges = header_values(&seen, "range");
        assert_eq!(ranges.len(), seen.lock().unwrap().len(), "every request has a range: {ranges:?}");
    }

    #[cfg(feature = "geotiff")]
    #[test]
    fn extensionless_raster_metadata_reuses_the_vector_probe_range() {
        let _serial = cache_test_guard();
        for driver in [crate::formats::RasterDriver::GTiff, crate::formats::RasterDriver::Cog] {
            let config = crate::RasterConfig { cols: 1024, rows: 1024, bands: 1, data_type: crate::DataType::U8, ..Default::default() };
            let raster = crate::Raster::from_data_native(config, crate::raster::RasterData::U8(vec![42; 1024 * 1024])).unwrap();
            let source = crate::RasterDataset::new(raster, false);
            let options = crate::RasterWriteOptions { driver: Some(driver), compression: Some("NONE".into()), ..Default::default() };
            let bytes = crate::memory::write_raster_bytes(&source, "source.tif", &options).unwrap();
            assert!(bytes.len() > 1_000_000);
            let (base, seen) = serve_recording(bytes, None);
            let baseline = crate::LazyRaster::open(&format!("{base}/baseline")).unwrap();
            assert_eq!(baseline.width(), 1024);
            let before_requests = seen.lock().unwrap().len();
            let before_bytes = asked_bytes(&seen);
            let before = (before_requests, before_bytes);
            let url = format!("{base}/info");
            assert!(matches!(crate::info::info_path(&url, &Default::default()), Ok(crate::info::Info::Raster(_))));
            let after_requests = seen.lock().unwrap().len() - before.0;
            let after_bytes = asked_bytes(&seen) - before.1;
            let after = (after_requests, after_bytes);
            assert_eq!(after, before, "{driver:?}: metadata dispatch must reuse the first cached range");
            assert!(after.1 <= FIRST_READ, "metadata must not fetch raster tiles");
            eprintln!("{driver:?}: direct lazy metadata and extensionless info each use {} request(s), {} range bytes", after.0, after.1);
            let count = seen.lock().unwrap().len();
            crate::info::info_path(&url, &Default::default()).unwrap();
            assert_eq!(seen.lock().unwrap().len(), count, "the repeated metadata read stays cached");
        }
    }

    #[test]
    fn wfs_identification_reads_a_bounded_prefix_not_the_capabilities_document() {
        let _serial = stats_test_guard();
        let mut document =
            br#"<wfs:WFS_Capabilities xmlns:wfs="http://www.opengis.net/wfs/2.0" version="2.0.0"><FeatureTypeList/><!--"#.to_vec();
        document.extend(vec![b'x'; 1_000_000]);
        document.extend_from_slice(b"--></wfs:WFS_Capabilities>");
        let (base, _) = serve_recording(document, None);
        let found = crate::inspection::identify(&format!("WFS:{base}/ows?map=demo"), false).unwrap().unwrap();
        assert_eq!(found.driver, "WFS");
        assert!(!found.deep);
        let stats = fetch_stats_by_host().into_iter().find(|(host, _)| host == host_of(&base)).unwrap().1;
        assert_eq!(stats.requests, 1);
        assert_eq!(stats.bytes, crate::inspection::IDENTIFICATION_HEADER_BYTES as u64);
    }

    /// A self-signed certificate for `localhost`/`127.0.0.1` (openssl req -x509, 100-year,
    /// RSA-2048, no passphrase), embedded so the test needs no key generation. It is not a trust
    /// anchor anywhere, which is the point.
    // gitleaks:allow -- test-only throwaway key for a localhost test server, not a credential.
    const SELF_SIGNED_CERT: &str = "-----BEGIN CERTIFICATE-----\nMIIDJzCCAg+gAwIBAgIUW+E7bqN6MDhOcuCum/n0CRWi9BIwDQYJKoZIhvcNAQEL\nBQAwFDESMBAGA1UEAwwJbG9jYWxob3N0MCAXDTI2MTEyNzE0MTIxOFoYDzIxMjYx\nMTAzMTQxMjE4WjAUMRIwEAYDVQQDDAlsb2NhbGhvc3QwggEiMA0GCSqGSIb3DQEB\nAQUAA4IBDwAwggEKAoIBAQDPeor+RXgraMj7+yhn4sC+PJn/pt7OEo11aTUgSMj4\nQMgowj0/KSEx5MxEGOvvEiSPjcZ4DAXMi3y3WNLArSiKKjBguyI5Ui6NUgLlG9Dg\nYDf3Voo99IGYf5MAZ7T9LEVmn/d9Hnc9t3gqnoPBDYM0YiZBQCliHSRXA4Zxq+nj\nytIdKJVQNPunP83XaqHE6BiJ6QUrrX3Z7/i+SVTGWlvuMTMQMiR23+vhg/VLlwRS\nnuNptjpZJ3MYzWwfMN/1IzWyNR6MbQMplFecAWdOwTrqG640dRITzA2ek2ujS1hi\n9EMc4V/JaBNKDy60T6LuZgLCXB32xX4Ts48Btm5VkdrzAgMBAAGjbzBtMB0GA1Ud\nDgQWBBQsZu8FLTmhN3RZ0wLO6389WYdGLzAfBgNVHSMEGDAWgBQsZu8FLTmhN3RZ\n0wLO6389WYdGLzAPBgNVHRMBAf8EBTADAQH/MBoGA1UdEQQTMBGCCWxvY2FsaG9z\ndIcEfwAAATANBgkqhkiG9w0BAQsFAAOCAQEAg6MK+WDWN9MOuhlL8n1BW1gqgBwU\nJ7cvfCQ09uSA0IqPVF14kcxhJ3ro1YPIQCDvM/GCaDR4L77AtS+SqixXdSHuTcjm\nIjxe68kDuluoJ4TOBfZEdLvy/w1eJ5q8DxQeYXeysAuLJTOVY+jlEc/6Tfp8NEah\noEeXMq6GGAJYpwQEWbRQ8/4r/yYOYJCy9WBYScsg4/rS2edtcgePSJxenVMiVAPv\n/55oPdweHB/iq0GZ5nI5G7QE7j1K6cAeNDDXPP/5n8MYRiraAG/wqHpTGlOGoR0f\ngPkQWlPfG1y3c8OuCT/Y8Pnq88hYL6N5eNYhkqu8EhkFg7x7mk3lwlzdZA==\n-----END CERTIFICATE-----\n";
    // gitleaks:allow -- test-only throwaway key for a localhost test server, not a credential.
    const SELF_SIGNED_KEY: &str = "-----BEGIN PRIVATE KEY-----\nMIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQDPeor+RXgraMj7\n+yhn4sC+PJn/pt7OEo11aTUgSMj4QMgowj0/KSEx5MxEGOvvEiSPjcZ4DAXMi3y3\nWNLArSiKKjBguyI5Ui6NUgLlG9DgYDf3Voo99IGYf5MAZ7T9LEVmn/d9Hnc9t3gq\nnoPBDYM0YiZBQCliHSRXA4Zxq+njytIdKJVQNPunP83XaqHE6BiJ6QUrrX3Z7/i+\nSVTGWlvuMTMQMiR23+vhg/VLlwRSnuNptjpZJ3MYzWwfMN/1IzWyNR6MbQMplFec\nAWdOwTrqG640dRITzA2ek2ujS1hi9EMc4V/JaBNKDy60T6LuZgLCXB32xX4Ts48B\ntm5VkdrzAgMBAAECggEAUgzeudbEQrqCPTBils7UNYdmyXT3CNzKZ4PPODDAlXid\nD41dRkSgNYiLhWSrrVRp9AF32xK6Gl2RWTq9wefYr+cmUaK/0pZfBZFIxs08yfcT\nOvPU4NJ4i9Pr0Q2yRCsFWSPq7maldlk/ou8kIK0U1Zr5EPXsR7pJnEWvHfYEHYpq\nQrKaxxb8VDXRrfDZgSwG6NKl2VnvdEQbBOzxHX5TbNeFZL4EooIoo4lAesc+wBv3\nKuz7OQTe0yVwrK0BKw34zwWdD3eqkNAX71FO1jC3SjWIKk01yqP119giostYoYa4\nNjvoBLEeVpeQbqHZfDKaIqva85HRO5EJ73859yy/wQKBgQDrCrXJVf0LLXO9DReM\nwfjpNba3uKV+UN5Cc1YB3M9yASRPzlbCO4UUvgW1PSaZIkfw65Aau7WwO3QWBA5I\nfXjw1UnPQwjryjmKe0o35wTuPIjc20pUu5FNDhdqZUqQegAKYVjY3VaOC4BxVZ4X\neSKPnqVMbnGZTODvKhKgH+21QQKBgQDh+qZh20teg5qhOzgWYRiew2qh17l9I/9D\nVpJdsHOHlDuAktLcU8s3F3ak9vA36UdfZKsfXPaSExhBW2+UEu2XJcL0UvM9lrYn\n4hM1FHFrHcOMtM/EWCXi2yYKjCiuiTP5OwfmWQBE5niVkk9/5Budj4bvpRLRVsFD\nwQxmD+v/MwKBgQCjduhk5Qu+mVbUFWXafBDryHKSJbXbOszI9EPNuc8AX7DsW/nU\nzeZJPbrkiGnuuHvGH14yaXf73+1lXl68pZ7WB9B0eA+dRSBtoj9Ez8OLGMiqqUxx\nz51HNNSuJ1ILVv3uOjO7Z3xJ/8/NgpkXhCS4M8KMfIc+8cvCKcWYXXxJwQKBgD7x\nH5K2EAIdSd6Krg6dsMvXxkWZ3pJaimjpHg92bFdhFEm1m4G+3SVVJbjBBxuroDOT\nyI4NyKfbJbBelW967i5hWDHRQOrwpX/qWks4jHa3bZYtbolTvAm53JinfVVP5egP\nZx3jwE1wnDmc7QPEN2Tla0IoiltAfMgwZxGucZ89AoGAAuZ/3UbUdJB7fyG99zC2\ncNHgDCzc1/5o8S6BoXL5BsccFUucd1Qc7a8ASzEGbtT3IDLxKiAZft/Ppbg/0Wkk\nNX23GfPshEi7ipDp72UT+Aa5QRcZTf/tjei6BLEYa37q3+W1hn9bdV4E/5/ZXBTx\nhCHOW9TxjMniEPuPLdb1IRI=\n-----END PRIVATE KEY-----\n";

    /// Serves `body` over TLS on a local port with the embedded self-signed certificate.
    /// Returns the URL.
    fn serve_tls_self_signed(body: Vec<u8>) -> String {
        use rustls::pki_types::{CertificateDer, PrivateKeyDer};
        let mut certs = Vec::new();
        let mut key = None;
        for item in ureq::tls::parse_pem(format!("{SELF_SIGNED_CERT}{SELF_SIGNED_KEY}").as_bytes()) {
            match item.unwrap() {
                ureq::tls::PemItem::Certificate(c) => certs.push(CertificateDer::from(c.der().to_vec())),
                // The embedded key is PKCS#8 ("BEGIN PRIVATE KEY").
                ureq::tls::PemItem::PrivateKey(k) => {
                    key = Some(PrivateKeyDer::Pkcs8(rustls::pki_types::PrivatePkcs8KeyDer::from(k.der().to_vec())))
                }
                _ => {}
            }
        }
        let provider = tls::crypto_provider().expect("TLS cryptography for the test server");
        let config = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(certs, key.unwrap())
            .unwrap();
        let config = std::sync::Arc::new(config);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("https://{}/data", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                let config = config.clone();
                let body = body.clone();
                std::thread::spawn(move || {
                    let conn = rustls::ServerConnection::new(config).unwrap();
                    let mut stream = rustls::StreamOwned::new(conn, stream);
                    let mut request = Vec::new();
                    let mut chunk = [0u8; 4096];
                    loop {
                        // Drive TLS I/O until the HTTP request arrives, rather than treating an
                        // empty plaintext buffer after the handshake as the end of the request.
                        match stream.read(&mut chunk) {
                            Ok(0) | Err(_) => return,
                            Ok(n) => {
                                request.extend_from_slice(&chunk[..n]);
                                if request.windows(4).any(|w| w == b"\r\n\r\n") {
                                    break;
                                }
                            }
                        }
                    }
                    let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                    if stream.write_all(head.as_bytes()).and_then(|_| stream.write_all(&body)).is_err() {
                        return;
                    }
                    stream.conn.send_close_notify();
                    let _ = stream.flush();
                });
            }
        });
        url
    }

    /// `TERRIO_HTTP_UNSAFESSL=YES` (or GDAL's `GDAL_HTTP_UNSAFESSL`) makes HTTPS accept a
    /// self-signed certificate, on its own connection pool; the default refuses it. As GDAL
    /// 3.13.3's `GDAL_HTTP_UNSAFESSL` (curl's `CURLOPT_SSL_VERIFYPEER=0`).
    #[test]
    fn unsafessl_skips_tls_verification_on_its_own_pool() {
        if tls::crypto_provider().is_err() {
            eprintln!("TLS verification integration check skipped: no TLS cryptography on this CPU");
            return;
        }
        let url = serve_tls_self_signed(b"secure-body".to_vec());
        // The default agent refuses the self-signed certificate.
        assert!(request("GET", &url, None, &[], 1024, Redirects::SameOrigin).is_err());
        // The option, read from the environment under either name, accepts it.
        for name in ["TERRIO_HTTP_UNSAFESSL", "GDAL_HTTP_UNSAFESSL"] {
            crate::config::push_scope(HashMap::from([(name.to_string(), Some("YES".to_string()))]));
            let options = HttpOptions::from_env();
            assert!(options.unsafe_ssl, "{name}");
            assert_eq!(request("GET", &url, None, &[], 1024, Redirects::SameOrigin).unwrap(), b"secure-body");
            crate::config::pop_scope();
        }
        assert!(!HttpOptions::from_env().unsafe_ssl, "unset again");
        // Verified and unverified clients never share a connection pool.
        let verified = agent_settings(&HttpOptions::default());
        let unverified = agent_settings(&HttpOptions { unsafe_ssl: true, ..Default::default() });
        assert_ne!(verified, unverified);
    }

    /// Bytes fetched without certificate verification never reach a verified open of the same URL:
    /// `cache_key` includes `unsafe_ssl`, so the verified open misses the cache and makes a real
    /// TLS connection, which the self-signed certificate fails.
    #[test]
    fn unsafe_ssl_never_shares_cached_bytes_with_a_verified_open() {
        if tls::crypto_provider().is_err() {
            eprintln!("TLS cache isolation integration check skipped: no TLS cryptography on this CPU");
            return;
        }
        let _serial = cache_test_guard();
        let url = serve_tls_self_signed(b"cached-body".to_vec());
        let remote = Remote::Url(url.clone());
        crate::config::push_scope(HashMap::from([("TERRIO_HTTP_UNSAFESSL".to_string(), Some("YES".to_string()))]));
        let body = get(&remote);
        crate::config::pop_scope();
        assert_eq!(body.unwrap(), b"cached-body");
        let err = get(&remote).unwrap_err();
        assert!(matches!(err, Error::Tls(_)), "the verified open made a real TLS connection and failed: {err}");
    }

    /// A real certificate failure from ureq 3.5.2 (the version in Cargo.lock) surfaces as
    /// `Error::Tls`, not `Error::Http`: the default agent refuses the self-signed server's
    /// certificate during the handshake.
    #[test]
    fn a_real_certificate_failure_is_error_tls() {
        if tls::crypto_provider().is_err() {
            eprintln!("TLS certificate integration check skipped: no TLS cryptography on this CPU");
            return;
        }
        let url = serve_tls_self_signed(b"x".to_vec());
        let err = get(&Remote::Url(url)).unwrap_err();
        assert!(matches!(err, Error::Tls(_)), "{err}");
    }

    /// Answers each connection's first bytes (a ClientHello) with `reply`, then closes it, as a
    /// legacy server does. Returns the address.
    fn serve_legacy_handshake(reply: &'static [u8]) -> std::net::SocketAddr {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut hello = [0u8; 4096];
                if stream.read(&mut hello).is_ok() {
                    let _ = stream.write_all(reply);
                }
            }
        });
        address
    }

    /// `get` of `url` without retries, with `options` scoped.
    fn get_once(url: &str, options: &[(&str, &str)]) -> Error {
        let mut scope = HashMap::from([("TERRIO_HTTP_MAX_RETRY".to_string(), Some("0".to_string()))]);
        scope.extend(options.iter().map(|(name, value)| (name.to_string(), Some(value.to_string()))));
        crate::config::push_scope(scope);
        let result = get(&Remote::Url(url.to_string()));
        crate::config::pop_scope();
        result.unwrap_err()
    }

    /// A server that refuses TLS 1.2 and 1.3 with a `protocol_version` alert (as one offering only
    /// TLS 1.0 or 1.1 does, observed with OpenSSL 4.1 `s_server -tls1_1`), or that shares no cipher
    /// suite with rustls and answers `handshake_failure` (`s_server -cipher AES128-SHA`), fails with
    /// an error that names the cause and what to do, on the default client and the custom ones.
    #[test]
    fn legacy_tls_alerts_name_the_cause() {
        if tls::crypto_provider().is_err() {
            eprintln!("legacy TLS check skipped: no TLS cryptography on this CPU");
            return;
        }
        // Fatal alerts in a TLS 1.0 record: protocol_version (70) and handshake_failure (40).
        let protocol_version = serve_legacy_handshake(&[0x15, 0x03, 0x01, 0x00, 0x02, 0x02, 70]);
        let handshake_failure = serve_legacy_handshake(&[0x15, 0x03, 0x01, 0x00, 0x02, 0x02, 40]);
        for options in [&[][..], &[("TERRIO_HTTP_UNSAFESSL", "YES")][..]] {
            let error = get_once(&format!("https://{protocol_version}/wfs"), options);
            let Error::Tls(message) = &error else { panic!("{error}") };
            assert!(message.contains("ProtocolVersion") && message.contains("only TLS 1.0 or 1.1"), "{message}");
            assert!(message.contains("TLS-terminating proxy") && message.contains("`gdal` feature"), "{message}");
            let error = get_once(&format!("https://{handshake_failure}/wfs"), options);
            let Error::Tls(message) = &error else { panic!("{error}") };
            assert!(message.contains("HandshakeFailure") && message.contains("shares no cipher suite"), "{message}");
            assert!(message.contains("CBC"), "{message}");
        }
    }

    /// A server that closes the connection after the ClientHello without a word (observed:
    /// `gis.police.pl` and `uslugi.wrotamazowsza.pl`, which offer only the CBC suite
    /// `ECDHE-RSA-AES256-SHA384`) fails with a TLS error that says what such servers do, on the
    /// default client and the custom ones. The same close on plain HTTP stays an HTTP error.
    #[test]
    fn a_handshake_the_server_closes_names_legacy_servers() {
        if tls::crypto_provider().is_err() {
            eprintln!("legacy TLS check skipped: no TLS cryptography on this CPU");
            return;
        }
        let silent = serve_legacy_handshake(b"");
        for options in [&[][..], &[("TERRIO_HTTP_UNSAFESSL", "YES")][..]] {
            let error = get_once(&format!("https://{silent}/wfs"), options);
            let Error::Tls(message) = &error else { panic!("{error}") };
            assert!(message.contains("closed the connection during the TLS handshake"), "{message}");
            assert!(message.contains("only CBC cipher suites"), "{message}");
        }
        let error = get_once(&format!("http://{silent}/wfs"), &[]);
        assert!(matches!(&error, Error::Http(message) if !message.contains("TLS handshake")), "{error}");
    }

    /// A connection that received bytes is not marked when it closes: an ordinary TLS failure
    /// (a refused self-signed certificate) has no legacy hint.
    #[test]
    fn ordinary_tls_failures_have_no_legacy_hint() {
        if tls::crypto_provider().is_err() {
            eprintln!("legacy TLS check skipped: no TLS cryptography on this CPU");
            return;
        }
        let url = serve_tls_self_signed(b"x".to_vec());
        let error = get_once(&url, &[]);
        let Error::Tls(message) = &error else { panic!("{error}") };
        assert!(!message.contains("TLS-terminating proxy") && !message.contains("TLS handshake"), "{message}");
    }

    #[test]
    fn from_env_respects_platform_timeout_limits() {
        struct PopScope;
        impl Drop for PopScope {
            fn drop(&mut self) {
                crate::config::pop_scope();
            }
        }
        // Windows can represent deadlines that overflow Instant on Unix platforms.
        let large = Duration::from_secs(10_000_000_000_000_000_000);
        let large_timeout = Instant::now().checked_add(large).map(|_| large);
        for (value, expected) in [("1e30", None), ("1e19", large_timeout)] {
            crate::config::push_scope(std::collections::HashMap::from([
                ("TERRIO_HTTP_TIMEOUT".into(), Some(value.into())),
                ("TERRIO_HTTP_CONNECTTIMEOUT".into(), Some(value.into())),
                ("TERRIO_HTTP_RETRY_DELAY".into(), Some(value.into())),
            ]));
            let _guard = PopScope;
            let opts = HttpOptions::from_env();
            let def = HttpOptions::default();
            assert_eq!(opts.timeout, expected, "{value}");
            assert_eq!(opts.connect_timeout, expected.unwrap_or(def.connect_timeout), "{value}");
            assert_eq!(opts.retry_delay, expected.unwrap_or(def.retry_delay), "{value}");
        }
    }

    #[test]
    fn resolve_redirect_handles_protocol_relative_and_query_scheme() {
        assert_eq!(resolve_redirect("https://origin.example/a/b", "//cdn.example/tile.tif"), "https://cdn.example/tile.tif");
        assert_eq!(
            resolve_redirect("https://origin.example/a/b", "/download?next=https://other.example/x"),
            "https://origin.example/download?next=https://other.example/x"
        );
        assert_eq!(
            resolve_redirect("https://origin.example/a/b", "next?url=https://other.example/x"),
            "https://origin.example/a/next?url=https://other.example/x"
        );
        assert_eq!(
            resolve_redirect("https://origin.example/a/b", "?next=https://other.example/x"),
            "https://origin.example/a/b?next=https://other.example/x"
        );
        assert_eq!(resolve_redirect("https://origin.example", "next"), "https://origin.example/next");
        assert_eq!(resolve_redirect("https://origin.example/a/b", "https://cdn.example/c"), "https://cdn.example/c");
    }

    #[test]
    fn subfile_zero_length_reads_empty_and_copy_checks_validator_change() {
        use std::io::{BufRead, BufReader, Write as _};
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let _guard = cache_test_guard();
        clear_cache();
        let body_v1 = vec![b'A'; 128 * 1024];
        let body_v2 = vec![b'B'; 128 * 1024];
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_bg = hits.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).is_err() || req_line.is_empty() {
                    continue;
                }
                let mut range_hdr = None;
                let mut if_range_hdr = None;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" || line == "\n" {
                        break;
                    }
                    if let Some((k, v)) = line.split_once(':') {
                        if k.eq_ignore_ascii_case("range") {
                            range_hdr = Some(v.trim().to_string());
                        } else if k.eq_ignore_ascii_case("if-range") {
                            if_range_hdr = Some(v.trim().to_string());
                        }
                    }
                }
                let n = hits_bg.fetch_add(1, Ordering::SeqCst);
                let (data, etag) = if n >= 1 { (&body_v2, "\"v2\"") } else { (&body_v1, "\"v1\"") };
                if let Some(ref ir) = if_range_hdr
                    && ir != etag
                {
                    let hdr = format!("HTTP/1.1 200 OK\r\nETag: {etag}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", data.len());
                    let _ = stream.write_all(hdr.as_bytes());
                    let _ = stream.write_all(data);
                    continue;
                }
                if let Some(r) = range_hdr.and_then(|r| r.strip_prefix("bytes=").map(str::to_string))
                    && let Some((a, b)) = r.split_once('-')
                {
                    let start: usize = a.parse().unwrap();
                    let end: usize = b.parse::<usize>().unwrap().min(data.len() - 1);
                    let slice = &data[start..=end];
                    let hdr = format!(
                        "HTTP/1.1 206 Partial Content\r\nETag: {etag}\r\nContent-Range: bytes {start}-{end}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        data.len(),
                        slice.len()
                    );
                    let _ = stream.write_all(hdr.as_bytes());
                    let _ = stream.write_all(slice);
                }
            }
        });

        // 1. `Some(0)` subfile length yields an empty reader with zero network requests.
        let empty_remote = Remote::Url(format!("http://{addr}/empty.bin"));
        let mut r0 = RangeReader::open_subfile(&empty_remote, 10, Some(0), HttpOptions::default()).unwrap();
        assert_eq!(r0.len(), 0);
        let mut buf = Vec::new();
        r0.read_to_end(&mut buf).unwrap();
        assert!(buf.is_empty());
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        // 2. `copy_to` / `stream_range` detects ETag change via `If-Range` and fails instead of mixing versions.
        let changing_remote = Remote::Url(format!("http://{addr}/changing.bin"));
        let opts = HttpOptions { block_size: 16 * 1024, ..HttpOptions::default() };
        let r = RangeReader::open_subfile_with_first_read(
            &changing_remote,
            0,
            Some(96 * 1024),
            opts,
            Redirects::for_reads(),
            None,
            Some(16 * 1024),
        )
        .unwrap();
        let mut out = Vec::new();
        let err = r.copy_to(&mut out).unwrap_err();
        assert!(err.to_string().contains("changed"), "expected file_changed error, got: {err}");
        // Next open fetches fresh v2 bytes because the stale slice cache entry was evicted.
        let opts2 = HttpOptions { block_size: 16 * 1024, ..HttpOptions::default() };
        let mut r2 = RangeReader::open_subfile_with_first_read(
            &changing_remote,
            0,
            Some(16 * 1024),
            opts2,
            Redirects::for_reads(),
            None,
            Some(16 * 1024),
        )
        .unwrap();
        let mut fresh = Vec::new();
        r2.read_to_end(&mut fresh).unwrap();
        assert_eq!(fresh, vec![b'B'; 16 * 1024]);
        assert_eq!(hits.load(Ordering::SeqCst), 3);
    }

    /// A `request_response` answered 503/429, or whose connection closes unanswered, is not sent
    /// again when its work is cancelled while it backs off: the answer or error is its result as
    /// soon as it is cancelled.
    #[test]
    fn a_request_cancelled_while_it_backs_off_is_not_sent_again() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        for status in [503u16, 429, 0] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}/item", listener.local_addr().unwrap());
            let sent = Arc::new(AtomicUsize::new(0));
            let responded = Arc::new(AtomicBool::new(false));
            let counted = sent.clone();
            let done_reply = responded.clone();
            std::thread::spawn(move || {
                for mut stream in listener.incoming().flatten() {
                    counted.fetch_add(1, Ordering::SeqCst);
                    let mut line = String::new();
                    let _ = BufReader::new(&stream).read_line(&mut line);
                    match status {
                        503 => {
                            let _ = stream.write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                            let _ = stream.flush();
                        }
                        429 => {
                            let _ = stream.write_all(
                                b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 30\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            );
                            let _ = stream.flush();
                        }
                        _ => {}
                    }
                    drop(stream);
                    done_reply.store(true, Ordering::SeqCst);
                }
            });

            let flag = Arc::new(AtomicBool::new(false));
            let finished = Arc::new(AtomicBool::new(false));
            let _scope = ReadCancellation::capture_with(flag.clone()).enter();
            let cancel = std::thread::spawn({
                let (flag, responded, finished) = (flag.clone(), responded.clone(), finished.clone());
                move || {
                    while !responded.load(Ordering::SeqCst) && !finished.load(Ordering::SeqCst) {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    std::thread::sleep(Duration::from_millis(200));
                    flag.store(true, Ordering::SeqCst);
                }
            });

            let options = [("GDAL_HTTP_MAX_RETRY", "3"), ("GDAL_HTTP_RETRY_DELAY", "30")];
            let started = Instant::now();
            let result = crate::config::with_options(&options, || request_response("GET", &url, None, &[], 1 << 20, Redirects::SameOrigin));
            finished.store(true, Ordering::SeqCst);
            cancel.join().unwrap();

            let error = result.err().map(|e| e.to_string()).unwrap_or_default();
            assert!(status == 0 || error.contains(&status.to_string()) || error.contains("cancelled"), "status {status}: {error}");
            assert_eq!(sent.load(Ordering::SeqCst), 1, "status {status}: {error}");
            assert!(started.elapsed() < Duration::from_secs(5), "status {status}: waited {:?}", started.elapsed());
        }
        assert!(!transient(&ureq::Error::Io(io::Error::other("request cancelled"))));
    }

    /// A cancelled `request_response` sends no request before starting and follows no redirect.
    #[test]
    fn a_cancelled_request_does_not_start_or_follow_a_redirect() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let sent = Arc::new(AtomicUsize::new(0));
        let flag = Arc::new(AtomicBool::new(true));

        let counted = sent.clone();
        let cancel_on_hit = flag.clone();
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                counted.fetch_add(1, Ordering::SeqCst);
                let mut line = String::new();
                let _ = BufReader::new(&stream).read_line(&mut line);
                cancel_on_hit.store(true, Ordering::SeqCst);
                let _ = stream.write_all(b"HTTP/1.1 302 Found\r\nLocation: /next\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                let _ = stream.flush();
            }
        });

        let _scope = ReadCancellation::capture_with(flag.clone()).enter();
        let url = format!("http://{addr}/start");

        // Already cancelled before sending: zero requests.
        let err = request_response("GET", &url, None, &[], 1 << 20, Redirects::SameOrigin).err().unwrap();
        assert!(err.to_string().contains("cancelled"), "{err}");
        assert_eq!(sent.load(Ordering::SeqCst), 0);

        // Cancelled while receiving a 302: the redirect is not followed (either the 302 or the cancellation is returned).
        flag.store(false, Ordering::SeqCst);
        let err = request_response("GET", &url, None, &[], 1 << 20, Redirects::SameOrigin).err().unwrap();
        let msg = err.to_string();
        assert!(msg.contains("302") || msg.contains("cancelled"), "{msg}");
        assert_eq!(sent.load(Ordering::SeqCst), 1);
    }
}
