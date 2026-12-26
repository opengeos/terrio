//! Where the keys of a Zarr store are read from: a local directory, or a prefix of remote objects
//! (HTTP(S) URLs, `s3://`, `gs://` and `az://` objects, GDAL's `/vsicurl/`, `/vsis3/`, `/vsigs/`
//! and `/vsiaz/` names), read in place: metadata documents when first needed (all at once when
//! the store has consolidated metadata), chunks one by one, or byte ranges of them (the index and
//! inner chunks of a shard).

use super::icechunk::{MAIN, Revision, split_revision};
use crate::Result;
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// A part of an object: the whole object, `length` bytes from `offset`, or the last `n` bytes.
pub(crate) use crate::sparse::ObjectRange as Range;

enum Backend {
    Local(PathBuf),
    /// Objects fetched by the caller (terrio-js, with `fetch`): see [`crate::sparse::SparseObjects`].
    Sparse(Arc<crate::sparse::SparseObjects>),
    /// The nodes and chunks of an Icechunk repository: see [`super::icechunk`].
    Icechunk(Box<super::icechunk::Repository>),
    #[cfg(remote)]
    Remote {
        base: RemoteBase,
        fetcher: Box<crate::http::ObjectFetcher>,
    },
}

/// The prefix remote keys are appended to.
#[cfg(remote)]
#[derive(Debug, Clone)]
enum RemoteBase {
    /// An URL without its query, and the query (with its `?`, or empty) added to every key.
    Url {
        prefix: String,
        query: String,
    },
    S3 {
        bucket: String,
        prefix: String,
    },
}

/// What GDAL 3.14 names the files of an Icechunk repository with: `/vsiicechunk/{repository?tag=name}`.
pub(crate) const ICECHUNK_FILES: &str = "/vsiicechunk/{";

/// The metadata documents a store's consolidated metadata holds.
const METADATA_FILES: [&str; 4] = [".zarray", ".zattrs", ".zgroup", "zarr.json"];

/// A Zarr store.
pub(crate) struct Store {
    backend: Backend,
    /// The store's name, for messages: its path or URL.
    name: String,
    /// The metadata documents by key (`a/b/.zarray`, `a/b/zarr.json`), when the store has
    /// consolidated metadata: they are not looked for elsewhere.
    consolidated: Option<HashMap<String, Value>>,
    /// Metadata documents read so far (`None` for missing ones).
    cache: Mutex<HashMap<String, Option<Value>>>,
    /// The root of a remote store is a Zarr v3 node: v2 documents (`.zarray`, `.zattrs`,
    /// `.zgroup`) are missing without being requested, as a v3 hierarchy holds v3 nodes.
    v3: bool,
    /// How long before a read a local file's newest time must be for [`Node::stamp`] to give one.
    settle: std::time::Duration,
    /// The child names listed so far of remote keys.
    #[cfg(remote)]
    listings: Mutex<HashMap<String, Vec<String>>>,
}

/// How long before a read a local chunk file's newest time must be for another array to place the
/// chunk it kept ([`Node::stamp`]). In tests, 0 (files written and read at once count as settled)
/// unless a test opens its node with `Node::local_with_settle`.
const STAMP_SETTLE: std::time::Duration = if cfg!(test) { std::time::Duration::ZERO } else { std::time::Duration::from_secs(2) };

/// A node (group, array or object) of a store: its key, `""` for the store's root.
#[derive(Clone)]
pub(crate) struct Node {
    store: Arc<Store>,
    key: String,
}

impl std::fmt::Debug for Node {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.display())
    }
}

impl PartialEq for Node {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.store, &other.store) && self.key == other.key
    }
}

fn join_key(base: &str, rel: &str) -> String {
    let mut parts: Vec<&str> = if rel.starts_with('/') { Vec::new() } else { base.split('/').filter(|s| !s.is_empty()).collect() };
    for seg in rel.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            s => parts.push(s),
        }
    }
    parts.join("/")
}

/// A local path whatever the current directory is when its files are read. Paths in memory stay as
/// they are: on Windows, `std::path::absolute` would prefix the drive.
fn absolute(path: &Path) -> PathBuf {
    if crate::memfs::is_virtual(path) {
        return path.to_path_buf();
    }
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Whether a local directory is a Zarr node.
fn local_node(p: &Path) -> bool {
    crate::memfs::is_dir(p) && METADATA_FILES.iter().any(|f| crate::memfs::is_file(&p.join(f)))
}

/// Whether a local directory is an Icechunk repository: version 2's `repo` file, or version 1's
/// `main` branch.
pub(crate) fn is_icechunk(dir: &Path) -> bool {
    use super::icechunk::{MAGIC, MAIN_REF};
    let start = || Store::directory(dir).get("repo", Range::At(0, MAGIC.len() as u64));
    (crate::memfs::is_file(&dir.join("repo")) && start().is_ok_and(|b| b.as_deref() == Some(MAGIC)))
        || (crate::memfs::is_file(&dir.join(MAIN_REF)) && crate::memfs::is_dir(&dir.join("snapshots")))
}

fn safe_key(key: &str, local: bool, remote_url: bool) -> bool {
    if key.is_empty() {
        return true;
    }
    if key.contains(['\\', '\0']) || (remote_url && key.contains(['?', '#'])) {
        return false;
    }
    for seg in key.split('/') {
        let bytes = seg.as_bytes();
        if seg == ".."
            || (local && cfg!(windows) && bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
            || (remote_url && (seg.eq_ignore_ascii_case("%2e%2e") || seg.eq_ignore_ascii_case(".%2e") || seg.eq_ignore_ascii_case("%2e.")))
        {
            return false;
        }
    }
    true
}

/// The object of a remote store at `key`.
#[cfg(remote)]
fn remote_object(base: &RemoteBase, key: &str) -> crate::http::Remote {
    use crate::http::Remote;
    match base {
        RemoteBase::Url { prefix, query } => {
            Remote::Url(if key.is_empty() { format!("{prefix}{query}") } else { format!("{prefix}/{key}{query}") })
        }
        RemoteBase::S3 { bucket, prefix } => Remote::S3(crate::s3::S3Object {
            bucket: bucket.clone(),
            key: if prefix.is_empty() { key.to_string() } else { format!("{prefix}/{key}") },
        }),
    }
}

/// Whether [`Store::read`] fetches raw object data or a cacheable metadata document.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ReadKind {
    Data,
    Document,
}

impl Store {
    fn new(backend: Backend, name: String) -> Self {
        Self {
            backend,
            name,
            consolidated: None,
            cache: Mutex::new(HashMap::new()),
            v3: false,
            settle: STAMP_SETTLE,
            #[cfg(remote)]
            listings: Mutex::new(HashMap::new()),
        }
    }

    /// The files of a local directory, by their paths in it.
    pub(super) fn directory(path: &Path) -> Self {
        Self::new(Backend::Local(path.to_path_buf()), path.display().to_string())
    }

    /// Reads a key: `None` when there is no such object.
    pub(crate) fn get(&self, key: &str, range: Range) -> Result<Option<Vec<u8>>> {
        self.read(key, range, ReadKind::Data)
    }

    /// Reads a whole object that never changes once written, kept as a metadata document is.
    pub(super) fn get_unchanging(&self, key: &str) -> Result<Option<Vec<u8>>> {
        let object = self.read(key, Range::Whole, ReadKind::Document)?;
        if object.is_none() {
            self.forget(key);
        }
        Ok(object)
    }

    /// Reads a key as raw data or as a metadata document. On a remote store, a metadata document
    /// kept from an earlier open is returned from the process-wide cache without a request (see
    /// `ObjectFetcher::get_document`).
    #[cfg_attr(not(remote), allow(unused_variables))]
    fn read(&self, key: &str, range: Range, kind: ReadKind) -> Result<Option<Vec<u8>>> {
        let local = matches!(self.backend, Backend::Local(_));
        #[cfg(remote)]
        let remote_url = matches!(self.backend, Backend::Remote { base: RemoteBase::Url { .. }, .. });
        #[cfg(not(remote))]
        let remote_url = false;
        if !safe_key(key, local, remote_url) {
            return Err(crate::Error::InvalidData(format!("Zarr: invalid store key '{key}'")));
        }
        match &self.backend {
            Backend::Local(root) => {
                use std::io::{Read, Seek, SeekFrom};
                let p = if key.is_empty() { root.clone() } else { root.join(key) };
                if crate::memfs::is_virtual(&p) {
                    // In memory: the range, read in place.
                    let Ok(shared) = crate::memfs::read_shared(&p) else { return Ok(None) };
                    let all = shared.as_ref();
                    let len = all.len() as u64;
                    let (start, end) = match range {
                        Range::Whole => (0, len),
                        Range::At(offset, n) => (offset.min(len), offset.saturating_add(n).min(len)),
                        Range::Suffix(n) => (len.saturating_sub(n), len),
                    };
                    return Ok(Some(all[start as usize..end as usize].to_vec()));
                }
                let mut f = match std::fs::File::open(&p) {
                    Ok(f) if p.is_file() => f,
                    Ok(_) => return Ok(None),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                    Err(e) => return Err(e.into()),
                };
                // Into a buffer this thread kept from an earlier chunk when one is large enough:
                // see `zarr::spare`.
                let mut out = match range {
                    Range::Whole => f.metadata().ok().and_then(|m| usize::try_from(m.len()).ok()),
                    Range::At(_, len) => usize::try_from(len).ok(),
                    Range::Suffix(_) => None,
                }
                .and_then(super::zarr::spare)
                .unwrap_or_default();
                match range {
                    Range::Whole => {
                        f.read_to_end(&mut out)?;
                    }
                    Range::At(offset, len) => {
                        f.seek(SeekFrom::Start(offset))?;
                        f.take(len).read_to_end(&mut out)?;
                    }
                    Range::Suffix(n) => {
                        let size = f.metadata()?.len();
                        f.seek(SeekFrom::Start(size.saturating_sub(n)))?;
                        f.read_to_end(&mut out)?;
                    }
                }
                Ok(Some(out))
            }
            Backend::Sparse(objects) => Ok(objects.get(key, range)?),
            Backend::Icechunk(repository) => repository.read(key, range),
            #[cfg(remote)]
            Backend::Remote { base, fetcher } => {
                use crate::http::ByteRange;
                let remote = remote_object(base, key);
                let range = match range {
                    Range::Whole => ByteRange::Whole,
                    Range::At(o, l) => ByteRange::At(o, l),
                    Range::Suffix(n) => ByteRange::Suffix(n),
                };
                match kind {
                    ReadKind::Document => fetcher.get_document(&remote),
                    ReadKind::Data => fetcher.get(&remote, range),
                }
            }
        }
    }

    /// The "subdirectories" of a key of a remote store, as its object store lists them (cached).
    #[cfg(remote)]
    fn list(&self, base: &RemoteBase, key: &str) -> Vec<String> {
        use crate::http::Directory;
        if let Some(v) = self.listings.lock().ok().and_then(|l| l.get(key).cloned()) {
            return v;
        }
        let join = |prefix: &str| match (prefix.is_empty(), key.is_empty()) {
            (_, true) => prefix.to_string(),
            (true, false) => key.to_string(),
            (false, false) => format!("{}/{key}", prefix.trim_end_matches('/')),
        };
        let dir = match base {
            RemoteBase::Url { prefix, query } => Directory::Url(format!("{}{query}", join(prefix))),
            RemoteBase::S3 { bucket, prefix } => Directory::S3 { bucket: bucket.clone(), prefix: join(prefix) },
        };
        // A store that cannot be listed has no children found this way. A failed request (a
        // timeout) is not remembered, so that the next lookup tries again.
        match crate::http::list_subdirectories(&dir) {
            Ok(listed) => {
                let names = listed.unwrap_or_default();
                if let Ok(mut l) = self.listings.lock() {
                    l.insert(key.to_string(), names.clone());
                }
                names
            }
            Err(e) => {
                crate::warnings::warn(format!("Zarr: listing {}: {e}", self.name));
                Vec::new()
            }
        }
    }

    fn is_local(&self) -> bool {
        matches!(self.backend, Backend::Local(_))
    }

    /// Whether the caller fetches the objects (terrio-js): a read missing some fails, and runs
    /// again once they are fetched (see [`crate::sparse::SparseObjects`]).
    pub(super) fn is_sparse(&self) -> bool {
        matches!(self.backend, Backend::Sparse(_))
    }

    /// Whether the caller fetches the objects and some that a read needed are not fetched yet.
    fn awaits_objects(&self) -> bool {
        match &self.backend {
            Backend::Sparse(objects) => objects.has_missing(),
            Backend::Icechunk(repository) => repository.files().awaits_objects(),
            _ => false,
        }
    }

    /// Whether objects are requested from a server (not a local directory, nor objects the
    /// caller fetches into memory).
    fn is_served(&self) -> bool {
        if let Backend::Icechunk(repository) = &self.backend {
            return repository.files().is_served();
        }
        #[cfg(remote)]
        let served = matches!(self.backend, Backend::Remote { .. });
        #[cfg(not(remote))]
        let served = false;
        served
    }

    /// A metadata document (JSON), from the consolidated metadata or read and cached. A read
    /// that fails (a network error) or a document that is not JSON is an error, and is not
    /// cached: only missing documents are.
    fn json(&self, key: &str) -> Result<Option<Value>> {
        if let Some(c) = &self.consolidated
            && let Some(v) = c.get(key)
        {
            return Ok(Some(v.clone()));
        }
        // Consolidated metadata lists every node of a remote store: the rest is not looked for.
        if self.consolidated.is_some() && !self.is_local() {
            return Ok(None);
        }
        if let Some(v) = self.cache.lock().ok().and_then(|c| c.get(key).cloned()) {
            return Ok(v);
        }
        if self.v3 && matches!(key.rsplit('/').next(), Some(".zarray" | ".zattrs" | ".zgroup")) {
            return Ok(None);
        }
        let v = match self.read(key, Range::Whole, ReadKind::Document)? {
            Some(b) => Some(serde_json::from_slice::<Value>(&b).map_err(|e| {
                // Not kept for the next open either: the server may answer well once it recovers.
                self.forget(key);
                crate::Error::InvalidData(format!("Zarr: {key} of {} is not valid JSON: {e}", self.name))
            })?),
            None => None,
        };
        if let Ok(mut c) = self.cache.lock() {
            c.insert(key.to_string(), v.clone());
        }
        Ok(v)
    }

    /// Where the store is: its address, whatever name it was opened by.
    #[cfg(remote)]
    pub(super) fn location(&self) -> std::borrow::Cow<'_, str> {
        match &self.backend {
            Backend::Remote { base: RemoteBase::Url { prefix, query }, .. } => format!("{prefix}{query}").into(),
            Backend::Remote { base: RemoteBase::S3 { bucket, prefix }, .. } => format!("s3://{bucket}/{prefix}").into(),
            _ => self.name.as_str().into(),
        }
    }

    /// The rule for the files that the store names outside itself, as those a STAC item names:
    /// `None` for a local store. Its own server's get the headers the store's do, unless that server
    /// sent the reader to another one.
    #[cfg(remote)]
    pub(super) fn asset_policy(&self) -> Result<Option<crate::stac::AssetReadPolicy>> {
        let policy = crate::stac::AssetReadPolicy::for_document(&self.location())?;
        if let (Some(policy), Backend::Remote { fetcher, .. }) = (&policy, &self.backend)
            && fetcher.crossed_origin()
        {
            policy.observe_cross_origin();
        }
        Ok(policy)
    }

    /// Drops what the process-wide cache keeps of a remote store's document, found or missing.
    pub(super) fn forget(&self, key: &str) {
        #[cfg(remote)]
        if let Backend::Remote { base, fetcher } = &self.backend {
            fetcher.forget_document(&remote_object(base, key));
        }
        #[cfg(not(remote))]
        let _ = key;
    }

    /// A metadata document looked for (that may not be there): one that is not JSON counts as
    /// missing, as some servers answer unknown paths with a page; read failures are errors.
    fn probe(&self, key: &str) -> Result<Option<Value>> {
        match self.json(key) {
            Err(crate::Error::InvalidData(_)) => Ok(None),
            r => r,
        }
    }

    /// Reads the consolidated metadata at the root, when there is some: v2's `.zmetadata`, or the
    /// `consolidated_metadata` of a v3 root group. For a store whose objects the caller fetches,
    /// the `zarr.json` of the node at `node` (below the root, `""` for none) is requested in the
    /// first round, with the root's documents, so that a v3 store without consolidated metadata
    /// does not request it in a later round (a round trip). With consolidated metadata it is one
    /// request in vain, and a v2 node always pays it: its `.zarray` is not requested early, as v2
    /// stores nearly always have consolidated metadata.
    fn load_consolidated(&mut self, node: &str) -> Result<()> {
        let mut map = HashMap::new();
        // Both looked for at once: on a remote store, each is a round trip. Carry both the
        // caller's thread options and any STAC asset read policy into pool workers so STAC cache
        // exclusion and consent checks behave identically to the serial path.
        let this = &*self;
        let context = crate::stac::AssetReadContext::capture(crate::stac::AssetReadPolicy::current());
        let found = crate::par::map_range(2, |i| {
            let _scope = context.enter()?;
            this.probe([".zmetadata", "zarr.json"][i])
        });
        // The first round (the root's documents not fetched yet): the node's `zarr.json` is
        // requested with them. Its result is not used here; the lookups that need it read it later.
        if self.is_sparse() && !node.is_empty() && found.iter().any(Result::is_err) {
            let _ = self.probe(&join_key(node, "zarr.json"));
        }
        let forget_provisional = |store: &Self| {
            store.forget(".zmetadata");
            store.forget("zarr.json");
            if !node.is_empty() {
                store.forget(&join_key(node, "zarr.json"));
            }
        };
        let mut found = found.into_iter();
        let v2_res = found.next().unwrap_or(Ok(None));
        let root_res = found.next().unwrap_or(Ok(None));
        let v2 = match v2_res {
            Ok(v) => v,
            Err(err) => {
                forget_provisional(self);
                return Err(err);
            }
        };
        // A v2 store's consolidated metadata stands alone: a failed read of the root's
        // `zarr.json` (a transient error, a 403) does not fail it.
        let root = if v2.as_ref().is_some_and(|m| m["metadata"].is_object()) {
            root_res.unwrap_or(None)
        } else {
            match root_res {
                Ok(v) => v,
                Err(err) => {
                    forget_provisional(self);
                    return Err(err);
                }
            }
        };
        // Neither root document: a v2 store without consolidated metadata, or one being written
        // (its `.zgroup` there before its `.zmetadata`). `.zmetadata` is looked for again at the
        // next open, so that a store written since is opened with its consolidated metadata.
        if v2.is_none() && root.is_none() {
            self.forget(".zmetadata");
        }
        // Requests saved on a remote store only: a local one looks for every document, as it
        // costs nothing.
        self.v3 = !self.is_local() && root.as_ref().is_some_and(|r| r["zarr_format"] == 3);
        if let Some(m) = v2
            && let Some(meta) = m["metadata"].as_object()
        {
            for (k, v) in meta {
                map.insert(k.trim_start_matches('/').to_string(), v.clone());
            }
        } else if let Some(root) = root
            && let Some(meta) = root["consolidated_metadata"]["metadata"].as_object()
            && !meta.is_empty()
        {
            let mut r = root.clone();
            if let Some(o) = r.as_object_mut() {
                o.remove("consolidated_metadata");
            }
            map.insert("zarr.json".to_string(), r);
            for (k, v) in meta {
                map.insert(join_key(k, "zarr.json"), v.clone());
            }
        }
        if !map.is_empty() {
            self.consolidated = Some(map);
        }
        Ok(())
    }
}

impl Node {
    /// Opens a local directory: an Icechunk repository at the last commit of its `main` branch, or
    /// a Zarr store ([`Node::local`]).
    pub(crate) fn directory(path: &Path) -> Result<Node> {
        if super::zarr::has_root_file(path) || !is_icechunk(path) {
            return Ok(Self::local(path));
        }
        let path = absolute(path);
        Self::icechunk(Store::directory(&path), path.display().to_string(), String::new(), MAIN)?
            .ok_or_else(|| crate::Error::InvalidData(format!("Icechunk: {} has no 'main' branch", path.display())))
    }

    /// The root of the Icechunk repository `name`, at the branch, the tag or the snapshot it ends with
    /// (see [`split_revision`]).
    pub(crate) fn repository(name: &str) -> Result<Node> {
        use crate::vfs::Location;
        // GDAL's names of the arrays keep the prefix: `/vsiicechunk/{ICECHUNK:repository?tag=name}`.
        let name = if super::has_prefix(name, "ICECHUNK:") { &name[9..] } else { name };
        let (path, revision) = split_revision(name)?;
        // Named without the query of a URL, which may hold its signature.
        #[cfg(remote)]
        let served = |base| {
            let name = path.split_once('?').map_or(path, |(p, _)| p).to_string();
            Store::new(Backend::Remote { base, fetcher: Box::new(crate::http::ObjectFetcher::new()) }, name)
        };
        let files = match Location::parse(path) {
            Location::Local(p) => Store::directory(&absolute(&p)),
            #[cfg(remote)]
            Location::Url(url) => {
                let (prefix, query) = url.split_once('?').map_or((&*url, String::new()), |(p, q)| (p, format!("?{q}")));
                served(RemoteBase::Url { prefix: prefix.trim_end_matches('/').to_string(), query })
            }
            #[cfg(remote)]
            Location::S3 { bucket, key } => served(RemoteBase::S3 { bucket, prefix: key.trim_end_matches('/').to_string() }),
            _ => return Err(crate::Error::Unsupported("Icechunk: a repository in an archive or a part of a file".into())),
        };
        // GDAL's name for it, which the names of its arrays are made from: they keep the revision.
        let named = format!("{ICECHUNK_FILES}{}{}}}", files.name, &name[path.len()..]);
        Self::icechunk(files, named, String::new(), revision)?.ok_or_else(|| {
            let path = crate::vsi::redact_diagnostic_location(path);
            crate::Error::InvalidData(format!("Icechunk: {path} is not a repository with the {revision}"))
        })
    }

    /// The node at `key` of the store `name`, the Icechunk repository whose files `files` are: `None`
    /// when they are not a repository's.
    fn icechunk(files: Store, name: String, key: String, revision: Revision) -> Result<Option<Node>> {
        let Some((repository, documents)) = super::icechunk::Repository::open(files, revision)? else { return Ok(None) };
        let mut store = Store::new(Backend::Icechunk(Box::new(repository)), name);
        store.consolidated = Some(documents);
        store.v3 = true;
        Ok(Some(Node { store: Arc::new(store), key }))
    }

    /// Opens a local directory: the store is rooted at its outermost ancestor that is a Zarr node,
    /// so that the groups above it are found.
    pub(crate) fn local(path: &Path) -> Node {
        Self::local_settling(path, STAMP_SETTLE)
    }

    /// [`Node::local`] whose chunk files must be `settle` old for [`Node::stamp`] to give one.
    #[cfg(test)]
    pub(crate) fn local_with_settle(path: &Path, settle: std::time::Duration) -> Node {
        Self::local_settling(path, settle)
    }

    fn local_settling(path: &Path, settle: std::time::Duration) -> Node {
        let path = absolute(path);
        let mut root = path.clone();
        while let Some(parent) = root.parent()
            && local_node(parent)
        {
            root = parent.to_path_buf();
        }
        let key = path.strip_prefix(&root).map(|k| k.to_string_lossy().replace('\\', "/")).unwrap_or_default();
        let mut store = Store::new(Backend::Local(root.clone()), root.display().to_string());
        // Local files are read as they are found: unreadable metadata is reported when used.
        let _ = store.load_consolidated("");
        store.settle = settle;
        Node { store: Arc::new(store), key }
    }

    /// Opens a remote location. The store is rooted at the last path component ending in
    /// `.zarr` or `.icechunk` (or at the location itself), and the node is the rest of the path. It is a
    /// Zarr store, or else an Icechunk repository (looked for first when its name says so).
    /// The store is named `given` (the location as the user wrote it, such as
    /// `az://container/store.zarr`, when it is the store itself) in messages and subdataset names.
    #[cfg(remote)]
    pub(crate) fn remote_named(loc: &crate::vfs::Location, given: &str) -> Result<Node> {
        use crate::vfs::Location;
        let split = |path: &str| -> (String, String) {
            let path = path.trim_end_matches('/');
            let segs: Vec<&str> = path.split('/').collect();
            match segs.iter().rposition(|s| crate::formats::names_zarr_store(s)) {
                Some(i) => (segs[..=i].join("/"), segs[i + 1..].join("/")),
                None => (path.to_string(), String::new()),
            }
        };
        let (base, key, name) = match loc {
            Location::Url(u) => {
                let (path, query) = u.split_once('?').map_or((u.as_str(), String::new()), |(p, q)| (p, format!("?{q}")));
                let (prefix, key) = split(path);
                (RemoteBase::Url { prefix: prefix.clone(), query }, key, prefix)
            }
            Location::S3 { bucket, key } => {
                let (prefix, rest) = split(key);
                let name = format!("s3://{bucket}/{prefix}");
                (RemoteBase::S3 { bucket: bucket.clone(), prefix }, rest, name)
            }
            _ => return Err(crate::Error::InvalidArgument("not a remote location".into())),
        };
        // The name as given, when it names the store itself (not a node below it).
        let given = given.trim_end_matches('/');
        let name = if key.is_empty() && !given.is_empty() && !given.contains('?') { given.to_string() } else { name };
        let files =
            || Store::new(Backend::Remote { base: base.clone(), fetcher: Box::new(crate::http::ObjectFetcher::new()) }, name.clone());
        let named = match &base {
            RemoteBase::Url { prefix, .. } | RemoteBase::S3 { prefix, .. } => prefix.to_ascii_lowercase().ends_with(".icechunk"),
        };
        // A server ignores what it does not know of a query: `main` would be read.
        let revision =
            matches!(&base, RemoteBase::Url { query, .. } if ["?branch=", "?tag=", "?snapshot="].iter().any(|r| query.contains(r)));
        let icechunk = |key: String| {
            if revision {
                return Err(crate::Error::InvalidArgument(
                    "a branch, a tag or a snapshot is chosen in a name that starts with ICECHUNK: (ICECHUNK:repository?tag=name)".into(),
                ));
            }
            Self::icechunk(files(), name.clone(), key, MAIN)
        };
        if named && let Some(node) = icechunk(key.clone())? {
            return Ok(node);
        }
        let mut store = files();
        store.load_consolidated("")?;
        let node = Node { store: Arc::new(store), key };
        let found = node.has_metadata();
        if !matches!(found, Ok(true)) {
            // A store not written yet, or a probe that failed (a server error): no miss of this
            // open is kept, so that an open waiting for the store finds it once it is written.
            let misses: Vec<String> = node
                .store
                .cache
                .lock()
                .map(|c| c.iter().filter(|(_, v)| v.is_none()).map(|(k, _)| k.clone()).collect())
                .unwrap_or_default();
            for k in &misses {
                node.store.forget(k);
            }
            found?;
            if !named && let Some(node) = icechunk(node.key.clone())? {
                return Ok(node);
            }
            return Err(crate::Error::InvalidData(format!("Zarr: no Zarr metadata at {}", node.display())));
        }
        Ok(node)
    }

    /// The array at `array` of an object store whose metadata `documents` (by file name) are not sent yet:
    /// they are not requested, only its chunks are.
    #[cfg(remote)]
    pub(crate) fn unpublished(array: &crate::vsi::Node, documents: HashMap<String, Value>) -> Result<Node> {
        use crate::vsi::Node as Object;
        let base = match array {
            Object::S3 { bucket, key } => RemoteBase::S3 { bucket: bucket.clone(), prefix: key.clone() },
            Object::Url { base, query } => {
                let query = if query.is_empty() { String::new() } else { format!("?{query}") };
                RemoteBase::Url { prefix: base.clone(), query }
            }
            _ => return Err(crate::Error::InvalidArgument("not a remote location".into())),
        };
        let fetcher = Box::new(crate::http::ObjectFetcher::of_written_objects());
        let mut store = Store::new(Backend::Remote { base, fetcher }, array.shown());
        store.consolidated = Some(documents);
        Ok(Node { store: Arc::new(store), key: String::new() })
    }

    /// Whether the store has consolidated metadata or the node a metadata document.
    fn has_metadata(&self) -> Result<bool> {
        let mut found = self.store.consolidated.is_some();
        for f in METADATA_FILES {
            if found {
                break;
            }
            found = self.store.probe(&join_key(&self.key, f))?.is_some();
        }
        Ok(found)
    }

    /// Opens a store whose objects the caller fetches (see [`crate::sparse::SparseObjects`]),
    /// named `name` in messages: its root, or the node at `key`. Fails until the metadata it
    /// reads is fetched.
    pub(crate) fn sparse(objects: Arc<crate::sparse::SparseObjects>, name: &str, key: &str) -> Result<Node> {
        let key = key.trim_matches('/');
        let mut store = Store::new(Backend::Sparse(objects), name.to_string());
        store.load_consolidated(key)?;
        let node = Node { store: Arc::new(store), key: key.to_string() };
        if !node.has_metadata()? {
            return Err(crate::Error::InvalidData(format!("Zarr: no Zarr metadata at {}", node.display())));
        }
        Ok(node)
    }

    /// Like [`Node::sparse`], returning `Ok(None)` when no metadata document exists at `key`,
    /// while propagating parse or read errors on a document that is present.
    pub(crate) fn sparse_opt(objects: Arc<crate::sparse::SparseObjects>, name: &str, key: &str) -> Result<Option<Node>> {
        let key = key.trim_matches('/');
        let mut store = Store::new(Backend::Sparse(objects), name.to_string());
        store.load_consolidated(key)?;
        let node = Node { store: Arc::new(store), key: key.to_string() };
        if node.store.consolidated.is_some() {
            return Ok(Some(node));
        }
        let mut first_err = None;
        for f in METADATA_FILES {
            match node.json(f) {
                Ok(Some(_)) => return Ok(Some(node)),
                Ok(None) => {}
                Err(crate::Error::InvalidData(msg)) => {
                    if first_err.is_none() {
                        first_err = Some(crate::Error::InvalidData(msg));
                    }
                }
                Err(e) => return Err(e),
            }
        }
        match first_err {
            Some(e) => Err(e),
            None => Ok(None),
        }
    }

    /// The root of the Icechunk repository `name` whose files the caller fetches, at the last commit of
    /// its `main` branch: `None` when they are not a repository's. Fails until those it reads are fetched.
    pub(crate) fn sparse_repository(objects: Arc<crate::sparse::SparseObjects>, name: &str) -> Result<Option<Node>> {
        Self::icechunk(Store::new(Backend::Sparse(objects), name.to_string()), name.to_string(), String::new(), MAIN)
    }

    /// The node at a path relative to this one (`..` going up; a leading `/` from the root).
    pub(crate) fn join(&self, rel: &str) -> Node {
        Node { store: self.store.clone(), key: join_key(&self.key, rel) }
    }

    /// Whether the node is in an Icechunk repository.
    pub(super) fn in_repository(&self) -> bool {
        matches!(self.store.backend, Backend::Icechunk(_))
    }

    /// The node above, when this is not the store's root.
    pub(crate) fn parent(&self) -> Option<Node> {
        if self.key.is_empty() {
            return None;
        }
        Some(Node { store: self.store.clone(), key: self.key.rsplit_once('/').map_or("", |(p, _)| p).to_string() })
    }

    /// The node's name: the last component of its key (of the store's name at the root).
    pub(crate) fn name(&self) -> String {
        let k = if self.key.is_empty() { self.store.name.trim_end_matches('/') } else { &self.key };
        k.rsplit(['/', '\\']).next().unwrap_or_default().to_string()
    }

    /// The directory of a local store; `None` for others.
    pub(crate) fn local_root(&self) -> Option<&Path> {
        match &self.store.backend {
            Backend::Local(root) => Some(root),
            _ => None,
        }
    }

    /// Whether the chunks kept in memory may be given without asking the store for them.
    pub(crate) fn gives_kept_chunks(&self) -> bool {
        !matches!(&self.store.backend, Backend::Icechunk(repository) if !repository.gives_kept_chunks())
    }

    /// The local directory the store's files are in, which an output there would replace.
    pub(crate) fn source_directory(&self) -> Option<&Path> {
        match &self.store.backend {
            Backend::Local(root) => Some(root),
            Backend::Icechunk(repository) => match &repository.files().backend {
                Backend::Local(root) => Some(root),
                _ => None,
            },
            _ => None,
        }
    }

    /// The store's path or URL, and the node's key in it (`""` at the root).
    pub(crate) fn store_and_key(&self) -> (&str, &str) {
        (&self.store.name, &self.key)
    }

    /// The node's full path or URL, for messages.
    pub(crate) fn display(&self) -> String {
        if self.key.is_empty() { self.store.name.clone() } else { format!("{}/{}", self.store.name.trim_end_matches('/'), self.key) }
    }

    /// A metadata document of the node (`.zarray`, `zarr.json`...), `None` when missing; an
    /// error when it cannot be read.
    pub(crate) fn json(&self, file: &str) -> Result<Option<Value>> {
        self.store.json(&join_key(&self.key, file))
    }

    /// Reads an object below the node (a chunk), or part of it. `None` when it is missing.
    pub(crate) fn get(&self, rel: &str, range: Range) -> Result<Option<Vec<u8>>> {
        self.store.get(&join_key(&self.key, rel), range)
    }

    /// [`Node::get`] of a whole object a reader of the store needs on every open (a coordinate
    /// array's chunk): on a remote store through the process-wide cache of remote files, as a
    /// metadata document is, so that a reopen of the store does not fetch it again. An object
    /// found missing is not kept, as a chunk may be written later: the next read requests it.
    pub(crate) fn get_document(&self, rel: &str) -> Result<Option<Vec<u8>>> {
        let key = join_key(&self.key, rel);
        let object = self.store.read(&key, Range::Whole, ReadKind::Document)?;
        if object.is_none() {
            self.store.forget(&key);
        }
        Ok(object)
    }

    /// Drops what the process-wide cache kept of an object read by [`Node::get_document`] that
    /// turned out not to be what it is read as (a truncated chunk, an error page sent with 200).
    pub(crate) fn forget_document(&self, rel: &str) {
        self.store.forget(&join_key(&self.key, rel));
    }

    /// The bytes the file at `rel` below the node holds: `None` when it is not a file on the disk (of
    /// a store in memory or on a server), is missing, or cannot be asked.
    pub(crate) fn file_len(&self, rel: &str) -> Option<u64> {
        let Backend::Local(root) = &self.store.backend else { return None };
        let key = join_key(&self.key, rel);
        if crate::memfs::is_virtual(root) || !safe_key(&key, true, false) {
            return None;
        }
        std::fs::metadata(root.join(key)).ok().filter(|m| m.is_file()).map(|m| m.len())
    }

    /// What identifies the local file at `rel` below the node as it is now, for the chunks kept
    /// decoded from it: a number that changes when the file does (its identity, size and times,
    /// where the system tells them: its length and modification time elsewhere than on Unix), or
    /// `Some(0)` for a store that is not a local directory on the disk (nothing tells that a
    /// chunk changed there). `None` for a local file that is missing, whose metadata cannot be
    /// read, or whose newest time is less than the store's settle time (2 seconds) before now: a later rewrite of the
    /// same size within a tick of the file system's clock (a few milliseconds on some, up to 2
    /// seconds on others) could leave its times as they are. A chunk is kept with the stamp of
    /// its file taken before the file was read, and is served only while the stamp is the same.
    pub(crate) fn stamp(&self, rel: &str) -> Option<u64> {
        use std::hash::{Hash, Hasher};
        let Backend::Local(root) = &self.store.backend else { return Some(0) };
        let key = join_key(&self.key, rel);
        if crate::memfs::is_virtual(root) {
            return Some(0);
        }
        if !safe_key(&key, true, false) {
            return None;
        }
        let m = std::fs::metadata(root.join(key)).ok()?;
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut newest = m.modified().ok()?;
        let mut h = std::collections::hash_map::DefaultHasher::new();
        m.len().hash(&mut h);
        newest.hash(&mut h);
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            (m.dev(), m.ino(), m.mtime(), m.mtime_nsec(), m.ctime(), m.ctime_nsec()).hash(&mut h);
            if let Ok(after) = u64::try_from(m.ctime()) {
                newest = newest.max(std::time::UNIX_EPOCH + std::time::Duration::new(after, m.ctime_nsec() as u32));
            }
        }
        let settled = newest.checked_add(self.store.settle).is_some_and(|t| t <= std::time::SystemTime::now());
        settled.then(|| h.finish() | 1)
    }

    /// The names of the child nodes: the subdirectories of a local store, the nodes the
    /// consolidated metadata lists, or else the "subdirectories" an object store lists (Amazon
    /// S3, Google Cloud Storage, Azure Blob Storage; none for a plain HTTP server).
    pub(crate) fn children(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        if let Some(c) = &self.store.consolidated {
            let prefix = if self.key.is_empty() { String::new() } else { format!("{}/", self.key) };
            for k in c.keys() {
                if let Some(rest) = k.strip_prefix(&prefix)
                    && let Some((child, _)) = rest.split_once('/')
                    && !out.iter().any(|o| o == child)
                {
                    out.push(child.to_string());
                }
            }
        }
        #[cfg(remote)]
        if self.store.consolidated.is_none()
            && let Backend::Remote { base, .. } = &self.store.backend
        {
            out.extend(self.store.list(base, &self.key));
        }
        if let Backend::Local(root) = &self.store.backend {
            let dir = if self.key.is_empty() { root.clone() } else { root.join(&self.key) };
            for (n, _) in crate::memfs::subdirs(&dir) {
                if !out.contains(&n) {
                    out.push(n);
                }
            }
        }
        out.sort();
        out
    }

    /// Whether the store's files are not in a local directory.
    pub(crate) fn is_remote(&self) -> bool {
        self.source_directory().is_none()
    }

    /// Whether the metadata of the store's root is read without asking a server for it.
    pub(crate) fn knows_root(&self) -> bool {
        self.store.consolidated.is_some() || self.store.v3 || self.store.is_local()
    }

    /// Whether the store's objects are requested from a server, each request waiting on it.
    pub(crate) fn is_served(&self) -> bool {
        self.store.is_served()
    }

    /// Whether the store's objects are fetched by the caller and some that a read needed are not
    /// fetched yet: the open runs again once they are (see [`crate::sparse::SparseObjects`]).
    pub(crate) fn awaits_objects(&self) -> bool {
        self.store.awaits_objects()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The chunks of an array being written to Azure are read back where they are sent, with the SAS token.
    #[cfg(remote)]
    #[test]
    fn an_unpublished_array_is_read_where_its_chunks_are_sent() {
        let sas = [("AZURE_STORAGE_ACCOUNT", "account"), ("AZURE_STORAGE_SAS_TOKEN", "sv=1&sig=SECRET")];
        crate::config::with_options(&sas, || {
            let array = crate::vsi::Node::writable_prefix("az://container/x.zarr").unwrap().join("x").unwrap();
            let documents = HashMap::from([("zarr.json".to_string(), serde_json::json!({"node_type": "array"}))]);
            let node = Node::unpublished(&array, documents).unwrap();
            let Backend::Remote { base, .. } = &node.store.backend else { panic!("a remote store") };
            let url = "https://account.blob.core.windows.net/container/x.zarr/x/c/0/0?sv=1&sig=SECRET";
            assert_eq!(remote_object(base, "c/0/0"), crate::http::Remote::Url(url.into()));
            assert_eq!(node.json("zarr.json").unwrap().unwrap()["node_type"], "array");
            assert_eq!(node.json(".zarray").unwrap(), None);
            assert!(!node.display().contains("SECRET"));
        });
    }

    /// A chunk of an array being written that the store refuses to give back is an error, not a chunk of nodata;
    /// one it does not have is missing.
    #[cfg(remote)]
    #[test]
    fn a_denied_chunk_of_an_unpublished_array_is_an_error() {
        use std::io::{Read, Write};
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let array = crate::vsi::Node::Url {
            base: format!("http://{}/container/x", server.local_addr().unwrap()),
            query: "sp=wl&sig=SECRET".into(),
        };
        let answers = std::thread::spawn(move || {
            for status in ["403 Forbidden", "404 Not Found"] {
                let (mut stream, _) = server.accept().unwrap();
                let _ = stream.read(&mut [0; 4096]).unwrap();
                write!(stream, "HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
            }
        });
        let node = Node::unpublished(&array, HashMap::new()).unwrap();
        let denied = node.get("c/0/0", Range::Whole).unwrap_err().to_string();
        assert!(denied.contains("403") && denied.contains("allow reading") && !denied.contains("SECRET"), "{denied}");
        assert_eq!(node.get("c/0/1", Range::Whole).unwrap(), None);
        answers.join().unwrap();
    }

    /// A missing file or one that cannot be read has no stamp, so nothing is kept from it or placed
    /// for it; a settled one has a stamp that changes with its times and size.
    #[test]
    fn a_stamp_needs_a_file_as_it_is() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("zarr.json"), "{}").unwrap();
        let f = dir.path().join("c0");
        std::fs::write(&f, [1u8; 8]).unwrap();
        let node = Node::local(dir.path());
        assert_eq!(node.stamp("missing"), None);
        assert_eq!(node.stamp("../escape"), None);
        let first = node.stamp("c0").expect("a file settled in tests");
        assert_ne!(first, 0);
        assert_eq!(node.stamp("c0"), Some(first));
        std::fs::write(&f, [1u8; 9]).unwrap();
        assert_ne!(node.stamp("c0"), Some(first));
    }

    #[test]
    fn joins_keys() {
        assert_eq!(join_key("a/b", "c"), "a/b/c");
        assert_eq!(join_key("a/b", "../c"), "a/c");
        assert_eq!(join_key("a/b", "/c/./d"), "c/d");
        assert_eq!(join_key("", "c/.zarray"), "c/.zarray");
        assert_eq!(join_key("a", ".."), "");
        assert!(safe_key("a/b/c.0", false, true));
        assert!(safe_key("2026-01-01T00:00:00/0", false, true));
        assert!(!safe_key(r"..\..\secret", true, false));
        assert_eq!(safe_key("C:secret", true, false), !cfg!(windows));
        assert!(safe_key("x:1", false, true));
        assert!(!safe_key("%2e%2e/secret", false, true));
        assert!(!safe_key(".%2E/secret", false, true));
        assert!(!safe_key("a?sig=1", false, true));
        assert!(safe_key("a?sig=1", true, false));
        assert!(safe_key("a#?", false, false));
        assert!(!safe_key("a#frag", false, true));
        assert!(safe_key("a#frag", true, false));
        assert!(!safe_key("../escape", true, false));
    }

    /// A range of a store's object in memory is read in place: the object is not copied, so a
    /// window's requests for the inner chunks of a large shard each copy only their range.
    #[test]
    fn ranges_of_objects_in_memory_copy_only_the_range() {
        let root = Path::new("/vsimem/zarr_store_ranges/a.zarr");
        crate::memfs::write(&root.join("c/0/0"), vec![7u8; 1 << 20]).unwrap();
        let node = Node::local(root);
        crate::memfs::COPIED.with(|c| c.set(0));
        assert_eq!(node.get("c/0/0", Range::At(10, 4)).unwrap(), Some(vec![7u8; 4]));
        assert_eq!(node.get("c/0/0", Range::Suffix(3)).unwrap(), Some(vec![7u8; 3]));
        assert_eq!(crate::memfs::COPIED.with(|c| c.get()), 0);
        assert!(crate::memfs::remove_file(&root.join("c/0/0")));
    }

    #[cfg(remote)]
    #[test]
    fn parallel_root_probes_honor_stac_asset_read_policy() {
        let _serial = crate::http::cache_test_guard();
        let (base, seen) = crate::http::test_routes(vec![(
            "/stac.zarr/zarr.json".into(),
            200,
            Vec::new(),
            br#"{"zarr_format":3,"node_type":"group"}"#.to_vec(),
        )]);
        let loc = crate::vfs::Location::Url(format!("{base}/stac.zarr"));
        let policy = crate::stac::AssetReadPolicy::for_tests(&base, false);
        {
            let _scope = policy.enter().unwrap();
            // Both root probes (`.zmetadata` 404 and `zarr.json` 200) run through `par::map_range`:
            // neither may populate or read from the process-wide document cache under STAC.
            for expected in [2usize, 4] {
                Node::remote_named(&loc, "").unwrap();
                assert_eq!(seen.lock().unwrap().len(), expected, "STAC open must re-request both root documents");
            }
        }
        // Outside the STAC scope, the store was never cached during the STAC opens, so the first
        // plain open fetches both root documents and the second reuses them from cache.
        Node::remote_named(&loc, "").unwrap();
        assert_eq!(seen.lock().unwrap().len(), 6);
        Node::remote_named(&loc, "").unwrap();
        assert_eq!(seen.lock().unwrap().len(), 6);
        crate::http::clear_cache();
    }
}
