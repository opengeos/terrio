//! Icechunk repositories (<https://icechunk.io>) read as Zarr stores: a branch, a tag or a commit of
//! a repository of format version 1 or 2 (2.1 included).
//!
//! A commit of a repository is a snapshot: one file with the `zarr.json` of every node and, for
//! each array, the manifests that list where its chunks are (a range of a chunk file, or the bytes
//! themselves when small). [`Repository`] answers the reads of a [`Store`]'s keys from them, so that
//! the Zarr driver reads a repository as it reads any store.
//!
//! Written from the format's specification and its FlatBuffers schemas
//! (`icechunk-format/flatbuffers/*.fbs` of Icechunk 2.4.2, commit 94ce637a), no code translated. The
//! official crates are not used: `icechunk` is asynchronous and adds about a hundred crates without
//! its default features, and `icechunk-format` needs the C Zstandard library and a newer Rust than
//! terrio's. The files read here have few fields, found by the `slot` constants below, their places
//! in the schemas' tables; a slot never changes within a format version. For a new version, compare
//! its schemas with those, then add its number to [`VERSIONS`].
//!
//! A chunk may be a part of a file outside the repository (a virtual chunk). The file is read from an
//! object store or a server only, never from the local disk, and under the rule of a STAC item's
//! assets: a repository on a server does not choose where the user's credentials are sent.
//!
//! Version 3 is not final and is refused by its number.

use super::zarr_store::{Range, Store};
use crate::{Error, Result};
use serde_json::Value;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

/// The format versions read.
const VERSIONS: std::ops::RangeInclusive<u8> = 1..=2;

/// The first bytes of every metadata file.
pub(super) const MAGIC: &[u8] = "ICE🧊CHUNK".as_bytes();

/// The file naming the snapshot of the `main` branch in a version 1 repository.
pub(super) const MAIN_REF: &str = "refs/branch.main/ref.json";

/// The most bytes a metadata file may decompress to.
const MAX_METADATA: usize = 1 << 30;

/// The most bytes of manifests kept decompressed; the last one read is kept whatever its size.
const MAX_MANIFESTS: usize = 256 << 20;

/// The most bytes of the name of a file outside the repository.
const MAX_LOCATION: usize = 64 << 10;

/// What a metadata file holds, by the number in its header.
#[derive(Clone, Copy)]
enum Kind {
    Snapshot = 1,
    Manifest = 2,
    Repository = 6,
}

/// The places of the fields read in the schemas' tables.
mod slot {
    pub const REPO_TAGS: usize = 1;
    pub const REPO_BRANCHES: usize = 2;
    pub const REPO_SNAPSHOTS: usize = 4;
    pub const REPO_STATUS: usize = 5;
    pub const STATUS_AVAILABILITY: usize = 0;
    pub const REF_NAME: usize = 0;
    pub const REF_SNAPSHOT: usize = 1;
    pub const SNAPSHOT_INFO_ID: usize = 0;
    pub const SNAPSHOT_NODES: usize = 2;
    pub const NODE_ID: usize = 0;
    pub const NODE_PATH: usize = 1;
    pub const NODE_USER_DATA: usize = 2;
    pub const NODE_DATA_TYPE: usize = 3;
    pub const NODE_DATA: usize = 4;
    pub const ARRAY_MANIFESTS: usize = 2;
    pub const MANIFEST_REF_ID: usize = 0;
    pub const MANIFEST_REF_EXTENTS: usize = 1;
    pub const MANIFEST_ARRAYS: usize = 1;
    pub const MANIFEST_LOCATION_DICTIONARY: usize = 2;
    pub const ARRAY_MANIFEST_NODE: usize = 0;
    pub const ARRAY_MANIFEST_REFS: usize = 1;
    pub const CHUNK_INDEX: usize = 0;
    pub const CHUNK_INLINE: usize = 1;
    pub const CHUNK_OFFSET: usize = 2;
    pub const CHUNK_LENGTH: usize = 3;
    pub const CHUNK_ID: usize = 4;
    pub const CHUNK_LOCATION: usize = 5;
    pub const CHUNK_ETAG: usize = 6;
    pub const CHUNK_LAST_MODIFIED: usize = 7;
    pub const CHUNK_COMPRESSED_LOCATION: usize = 8;
}

/// `NodeData`'s number for an array.
const ARRAY_NODE: u8 = 1;
/// `RepoAvailability`'s number for a repository whose owner stopped its use.
const OFFLINE: u8 = 2;

type FileId = [u8; 12];
type NodeId = [u8; 8];

fn bad(message: impl std::fmt::Display) -> Error {
    Error::InvalidData(format!("Icechunk: {message}"))
}

/// Why a file that decompresses cannot be used.
fn damaged(file: &str) -> Error {
    bad(format!("{file} is damaged"))
}

/// A file's name: its id in Crockford's base 32, upper case and not padded.
fn file_name(id: &FileId) -> String {
    let digits = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
    let (mut out, mut held, mut bits) = (String::with_capacity(20), 0u32, 0);
    for &b in id {
        held = (held << 8) | u32::from(b);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            out.push(digits[(held >> bits) as usize & 31] as char);
        }
    }
    if bits > 0 {
        out.push(digits[(held << (5 - bits)) as usize & 31] as char);
    }
    out
}

/// The FlatBuffers payload of a metadata file.
fn payload(name: &str, file: &[u8], kind: Kind) -> Result<Vec<u8>> {
    // The magic, the name of the program that wrote the file (24 bytes), then three numbers.
    let at = MAGIC.len() + 24;
    let (Some([version, file_kind, compression]), true) = (file.get(at..at + 3), file.starts_with(MAGIC)) else {
        return Err(bad(format!("{name} is not an Icechunk file")));
    };
    if !VERSIONS.contains(version) {
        return Err(Error::Unsupported(format!("Icechunk: {name} is of format version {version}; versions 1 and 2 are read")));
    }
    if *file_kind != kind as u8 {
        return Err(damaged(name));
    }
    let body = &file[at + 3..];
    match compression {
        0 => Ok(body.to_vec()),
        1 => zrip::decompress_with_limit(body, MAX_METADATA).map_err(|e| match e {
            zrip::DecompressError::OutputTooSmall => {
                Error::ResourceLimit(format!("Icechunk: {name} decompresses to more than {MAX_METADATA} bytes"))
            }
            e => bad(format!("{name}: zstd: {e}")),
        }),
        n => Err(bad(format!("{name}: unknown compression {n}"))),
    }
}

fn at<const N: usize>(buf: &[u8], pos: usize) -> Option<[u8; N]> {
    buf.get(pos..pos.checked_add(N)?)?.try_into().ok()
}

fn u32_at(buf: &[u8], pos: usize) -> Option<u32> {
    at(buf, pos).map(u32::from_le_bytes)
}

/// A FlatBuffers table: where it is in its file. A field is `None` when the table does not have it
/// or when it would be outside the file.
#[derive(Clone, Copy)]
struct Table<'a> {
    buf: &'a [u8],
    pos: usize,
}

/// A FlatBuffers vector of elements of a fixed size, all of them inside the file.
#[derive(Clone, Copy)]
struct Vector<'a> {
    buf: &'a [u8],
    pos: usize,
    len: usize,
}

impl<'a> Table<'a> {
    fn root(buf: &'a [u8]) -> Option<Self> {
        Some(Self { buf, pos: u32_at(buf, 0)? as usize })
    }

    /// Where a field is in the table: 0 when the table does not have it, `None` when the file is cut
    /// before what says so.
    fn offset(&self, slot: usize) -> Option<u16> {
        let vtable = usize::try_from(self.pos as i64 - i64::from(i32::from_le_bytes(at(self.buf, self.pos)?))).ok()?;
        let entry = 4 + 2 * slot;
        if entry + 2 > usize::from(u16::from_le_bytes(at(self.buf, vtable)?)) {
            return Some(0);
        }
        at(self.buf, vtable.checked_add(entry)?).map(u16::from_le_bytes)
    }

    /// The position of a field's value (or of the offset to it).
    fn field(&self, slot: usize) -> Option<usize> {
        let offset = self.offset(slot).filter(|&offset| offset != 0)?;
        self.pos.checked_add(usize::from(offset))
    }

    fn fixed<const N: usize>(&self, slot: usize) -> Option<[u8; N]> {
        at(self.buf, self.field(slot)?)
    }

    /// A number, 0 when left out, as the schemas' defaults are.
    fn u64(&self, slot: usize) -> u64 {
        self.fixed(slot).map_or(0, u64::from_le_bytes)
    }

    fn table(&self, slot: usize) -> Option<Self> {
        let pos = self.field(slot)?;
        Some(Self { buf: self.buf, pos: pos.checked_add(u32_at(self.buf, pos)? as usize)? })
    }

    fn vector(&self, slot: usize, size: usize) -> Option<Vector<'a>> {
        let Self { pos, buf } = self.table(slot)?;
        let len = u32_at(buf, pos)? as usize;
        let pos = pos + 4;
        (len.checked_mul(size)? <= buf.len() - pos).then_some(Vector { buf, pos, len })
    }

    fn bytes(&self, slot: usize) -> Option<&'a [u8]> {
        let v = self.vector(slot, 1)?;
        v.buf.get(v.pos..v.pos + v.len)
    }
}

impl<'a> Vector<'a> {
    fn u32s(self) -> impl Iterator<Item = u32> {
        (0..self.len).filter_map(move |i| u32_at(self.buf, self.pos + 4 * i))
    }

    /// The table an element of a vector of tables points to.
    fn table(self, i: usize) -> Option<Table<'a>> {
        let pos = self.pos + 4 * i;
        (i < self.len).then_some(Table { buf: self.buf, pos: pos.checked_add(u32_at(self.buf, pos)? as usize)? })
    }

    fn tables(self) -> impl Iterator<Item = Option<Table<'a>>> {
        (0..self.len).map(move |i| self.table(i))
    }
}

/// An array of a snapshot: its number of dimensions, and the manifests listing its chunks with the
/// chunks each may list, `from..to` along each dimension.
struct ArrayChunks {
    id: NodeId,
    rank: usize,
    manifests: Vec<(FileId, Vec<std::ops::Range<u32>>)>,
}

/// A manifest being read by one thread, which others wait for, or read.
type Slot = Arc<Mutex<Option<Arc<Vec<u8>>>>>;

/// A manifest kept: its file, its slot and its size once read.
type KeptManifest = (FileId, Slot, usize);

/// What a repository is read at.
#[derive(Clone, Copy)]
pub(super) enum Revision<'a> {
    /// The last commit of a branch when the repository is opened.
    Branch(&'a str),
    Tag(&'a str),
    /// A commit, by the id `icechunk` lists it with.
    Snapshot(&'a str),
}

impl std::fmt::Display for Revision<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Branch(name) => write!(f, "branch '{name}'"),
            Self::Tag(name) => write!(f, "tag '{name}'"),
            Self::Snapshot(id) => write!(f, "snapshot '{id}'"),
        }
    }
}

/// What is read when a name does not say.
pub(super) const MAIN: Revision = Revision::Branch("main");

/// Splits `repository?branch=name`, `?tag=name` or `?snapshot=id`, as GDAL 3.14 does: at the last
/// `?`, and what follows it must be one of these. A misspelt one sent to a server as a query would
/// be ignored there, and `main` read.
pub(super) fn split_revision(name: &str) -> Result<(&str, Revision<'_>)> {
    let Some((repository, selector)) = name.rsplit_once('?') else { return Ok((name, MAIN)) };
    let revision = match selector.split_once('=') {
        Some((_, value)) if value.is_empty() || value.contains('&') => None,
        Some(("branch", name)) => Some(Revision::Branch(name)),
        Some(("tag", name)) => Some(Revision::Tag(name)),
        Some(("snapshot", id)) => Some(Revision::Snapshot(id)),
        _ => None,
    };
    let revision = revision.ok_or_else(|| {
        Error::InvalidArgument("Icechunk: what follows the '?' of a repository is one of branch=name, tag=name and snapshot=id".into())
    })?;
    Ok((repository, revision))
}

/// A commit of a repository.
pub(super) struct Repository {
    /// The directory the repository is in.
    files: Box<Store>,
    /// The arrays by path, without a leading `/`.
    arrays: HashMap<String, ArrayChunks>,
    /// The manifests kept, the last one used at the end, and their sizes; with the number of forks
    /// of the process they were kept in.
    manifests: Mutex<(u64, Vec<KeptManifest>)>,
    /// The options the repository was opened with: the files outside it are read by any thread.
    #[cfg(remote)]
    context: crate::stac::AssetReadContext,
    /// What requests those files, by bucket or server.
    #[cfg(remote)]
    fetchers: Mutex<HashMap<String, Arc<crate::http::ObjectFetcher>>>,
    /// Set once such a file was read with the user's credentials: the consent that took counts for
    /// the chunks kept in memory too.
    #[cfg(remote)]
    credentialed: std::sync::OnceLock<Box<crate::stac::AssetReadPolicy>>,
}

/// Reads a snapshot or a manifest, which must be there.
fn metadata(files: &Store, name: &str, kind: Kind) -> Result<Vec<u8>> {
    let file = files.get_unchanging(name)?.ok_or_else(|| bad(format!("{name} is missing")))?;
    let payload = payload(name, &file, kind);
    if payload.is_err() {
        // Not kept for the next open either: the server may answer well once it recovers.
        files.forget(name);
    }
    payload
}

/// The name of the snapshot of `revision` in a version 2 repository, from its `repo` file.
fn listed_snapshot(repo: &[u8], revision: Revision) -> Result<String> {
    let find = || {
        let repo = Table::root(repo)?;
        let offline = repo.table(slot::REPO_STATUS)?.fixed::<1>(slot::STATUS_AVAILABILITY) == Some([OFFLINE]);
        let snapshots = repo.vector(slot::REPO_SNAPSHOTS, 4)?;
        let named = |refs: usize, name: &str| {
            let found = repo.vector(refs, 4)?.tables().flatten().find(|r| r.bytes(slot::REF_NAME) == Some(name.as_bytes()));
            let Some(found) = found else { return Some(None) };
            // Left out when it is 0; one cut off is not 0.
            let at = match found.offset(slot::REF_SNAPSHOT)? {
                0 => 0,
                _ => u32::from_le_bytes(found.fixed(slot::REF_SNAPSHOT)?),
            };
            Some(Some(file_name(&snapshots.table(at as usize)?.fixed(slot::SNAPSHOT_INFO_ID)?)))
        };
        let name = match revision {
            Revision::Branch(name) => named(slot::REPO_BRANCHES, name)?,
            Revision::Tag(name) => named(slot::REPO_TAGS, name)?,
            Revision::Snapshot(id) => {
                snapshots.tables().flatten().filter_map(|s| s.fixed(slot::SNAPSHOT_INFO_ID)).map(|s| file_name(&s)).find(|s| s == id)
            }
        };
        Some((offline, name))
    };
    match find().ok_or_else(|| damaged("repo"))? {
        (true, _) => Err(Error::Unsupported("Icechunk: the repository is set offline".into())),
        (_, None) => Err(bad(format!("the repository has no {revision}"))),
        (_, Some(name)) => Ok(name),
    }
}

/// The name of the snapshot of `revision` in a version 1 repository, which has a file per branch and
/// tag. `None` when there is no such file, as when `files` are not a repository's.
fn referenced_snapshot(files: &Store, revision: Revision) -> Result<Option<String>> {
    let is_id = |s: &str| s.len() == 20 && s.bytes().all(|b| b.is_ascii_alphanumeric());
    let (folder, name) = match revision {
        Revision::Branch(name) => ("branch", name),
        Revision::Tag(name) => ("tag", name),
        Revision::Snapshot(id) => return Ok(is_id(id).then(|| id.to_string())),
    };
    if !name.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b)) {
        return Err(Error::Unsupported(format!(
            "Icechunk: {revision} of a repository of format version 1: only names of letters, digits, '-', '_' and '.' are read"
        )));
    }
    let file = format!("refs/{folder}.{name}/ref.json");
    let reference = files.get(&file, Range::Whole)?.and_then(|r| serde_json::from_slice::<Value>(&r).ok());
    let id = reference.as_ref().and_then(|r| r["snapshot"].as_str()).filter(|id| is_id(id)).map(str::to_string);
    // The file of a deleted tag stays, beside another that says so.
    let deleted = id.is_some() && folder == "tag" && files.get(&format!("{file}.deleted"), Range::Whole)?.is_some();
    Ok(id.filter(|_| !deleted))
}

/// The `zarr.json` of every node of a snapshot by key, and its arrays by path.
fn nodes(name: &str, snapshot: &[u8]) -> Result<(HashMap<String, Value>, HashMap<String, ArrayChunks>)> {
    let (mut documents, mut arrays) = (HashMap::new(), HashMap::new());
    let list = Table::root(snapshot).and_then(|s| s.vector(slot::SNAPSHOT_NODES, 4)).ok_or_else(|| damaged(name))?;
    for node in list.tables() {
        let read = || {
            let node = node?;
            let path = std::str::from_utf8(node.bytes(slot::NODE_PATH)?).ok()?.trim_matches('/').to_string();
            let document: Value = serde_json::from_slice(node.bytes(slot::NODE_USER_DATA)?).ok()?;
            let chunks = if node.fixed(slot::NODE_DATA_TYPE)? == [ARRAY_NODE] {
                let rank = document["shape"].as_array()?.len();
                let manifests = node.table(slot::NODE_DATA)?.vector(slot::ARRAY_MANIFESTS, 4)?;
                let manifests = manifests.tables().map(|m| {
                    let m = m?;
                    let extents = m.vector(slot::MANIFEST_REF_EXTENTS, 8)?;
                    let bounds: Vec<u32> = Vector { len: extents.len * 2, ..extents }.u32s().collect();
                    let extents: Vec<_> = bounds.as_chunks::<2>().0.iter().map(|b| b[0]..b[1]).collect();
                    (extents.len() == rank).then_some((m.fixed(slot::MANIFEST_REF_ID)?, extents))
                });
                Some(ArrayChunks { id: node.fixed(slot::NODE_ID)?, rank, manifests: manifests.collect::<Option<_>>()? })
            } else {
                None
            };
            Some((path, document, chunks))
        };
        let (path, document, chunks) = read().ok_or_else(|| damaged(name))?;
        documents.insert(if path.is_empty() { "zarr.json".to_string() } else { format!("{path}/zarr.json") }, document);
        if let Some(chunks) = chunks {
            arrays.insert(path, chunks);
        }
    }
    Ok((documents, arrays))
}

/// Where a manifest lists the chunk of an array at `index`: `None` when it does not.
fn find_chunk<'a>(name: &str, manifest: &'a [u8], array: &NodeId, index: &[u32]) -> Result<Option<Table<'a>>> {
    let find = || {
        let arrays = Table::root(manifest)?.vector(slot::MANIFEST_ARRAYS, 4)?;
        let mut refs = None;
        for a in arrays.tables() {
            let a = a?;
            if a.fixed(slot::ARRAY_MANIFEST_NODE)? == *array {
                refs = Some(a.vector(slot::ARRAY_MANIFEST_REFS, 4)?);
                break;
            }
        }
        let Some(refs) = refs else { return Some(None) };
        // Sorted by index.
        let (mut low, mut high) = (0, refs.len);
        while low < high {
            let middle = low + (high - low) / 2;
            let chunk = refs.table(middle)?;
            match chunk.vector(slot::CHUNK_INDEX, 4)?.u32s().cmp(index.iter().copied()) {
                Ordering::Less => low = middle + 1,
                Ordering::Greater => high = middle,
                Ordering::Equal => return Some(Some(chunk)),
            }
        }
        Some(None)
    };
    find().ok_or_else(|| damaged(name))
}

/// Where the file of a virtual chunk is, named as terrio names files: `None` when the manifest is
/// damaged. Version 2 compresses the names of a large manifest, with a dictionary it holds.
fn location(chunk: &Table) -> Option<String> {
    let location = match chunk.bytes(slot::CHUNK_LOCATION) {
        Some(location) => location.to_vec(),
        None => {
            let compressed = chunk.bytes(slot::CHUNK_COMPRESSED_LOCATION)?;
            match Table::root(chunk.buf)?.bytes(slot::MANIFEST_LOCATION_DICTIONARY).filter(|d| !d.is_empty()) {
                Some(d) => zrip::decompress_with_dict_and_limit(compressed, &zrip::Dictionary::from_bytes(d).ok()?, MAX_LOCATION),
                None => zrip::decompress_with_limit(compressed, MAX_LOCATION),
            }
            .ok()?
        }
    };
    let location = String::from_utf8(location).ok()?;
    let alias =
        [("gcs://", "gs://"), ("azure://", "az://")].into_iter().find_map(|(a, b)| Some(format!("{b}{}", location.strip_prefix(a)?)));
    Some(alias.unwrap_or(location))
}

/// The bytes `range` takes of an object of `len` bytes: from, to.
fn within(range: Range, len: u64) -> (u64, u64) {
    match range {
        Range::Whole => (0, len),
        Range::At(offset, n) => (offset.min(len), offset.saturating_add(n).min(len)),
        Range::Suffix(n) => (len.saturating_sub(n), len),
    }
}

impl Repository {
    /// Opens the repository in the directory `files`, and returns the `zarr.json` of its nodes by
    /// key. `None` when it has neither version's file naming the last commit (a server may answer
    /// other paths with a page).
    pub(super) fn open(files: Store, revision: Revision) -> Result<Option<(Self, HashMap<String, Value>)>> {
        // Read anew at every open: the file a commit changes.
        let snapshot = match files.get("repo", Range::Whole)?.filter(|repo| repo.starts_with(MAGIC)) {
            Some(repo) => listed_snapshot(&payload("repo", &repo, Kind::Repository)?, revision)?,
            None => match referenced_snapshot(&files, revision)? {
                Some(name) => name,
                None => return Ok(None),
            },
        };
        let name = format!("snapshots/{snapshot}");
        let (documents, arrays) = nodes(&name, &metadata(&files, &name, Kind::Snapshot)?)?;
        Ok(Some((
            Self {
                files: Box::new(files),
                arrays,
                manifests: Mutex::default(),
                #[cfg(remote)]
                context: crate::stac::AssetReadContext::capture(crate::stac::AssetReadPolicy::current()),
                #[cfg(remote)]
                fetchers: Mutex::default(),
                #[cfg(remote)]
                credentialed: std::sync::OnceLock::new(),
            },
            documents,
        )))
    }

    /// The directory the repository is in.
    pub(super) fn files(&self) -> &Store {
        &self.files
    }

    /// Reads a chunk of an array, or part of it: `None` when no manifest lists it, which makes it
    /// the array's fill value. A chunk that is listed and cannot be read is an error.
    pub(super) fn read(&self, key: &str, range: Range) -> Result<Option<Vec<u8>>> {
        let paths = std::iter::once(("", key)).chain(key.match_indices('/').map(|(i, _)| (&key[..i], &key[i + 1..])));
        let Some((array, rest)) = paths.into_iter().find_map(|(path, rest)| Some((self.arrays.get(path)?, rest))) else {
            return Ok(None);
        };
        // `c/1/2`, `c.1.2`, or `1.2`, as the array's chunk key encoding writes it.
        let rest = rest.strip_prefix('c').map_or(rest, |r| r.trim_start_matches(['/', '.']));
        let scalar = array.rank == 0 && matches!(rest, "" | "0");
        let index: Option<Vec<u32>> = if scalar { Some(Vec::new()) } else { rest.split(['/', '.']).map(|i| i.parse().ok()).collect() };
        // Another file that a store may have beside its chunks.
        let Some(index) = index.filter(|i| i.len() == array.rank) else { return Ok(None) };
        for (id, extents) in &array.manifests {
            if extents.iter().zip(&index).all(|(e, i)| e.contains(i)) {
                let name = format!("manifests/{}", file_name(id));
                let manifest = self.manifest(id, &name)?;
                if let Some(chunk) = find_chunk(&name, &manifest, &array.id, &index)? {
                    return self.chunk(&name, &chunk, range).map(Some);
                }
            }
        }
        Ok(None)
    }

    fn chunk(&self, manifest: &str, chunk: &Table, range: Range) -> Result<Vec<u8>> {
        if let Some(bytes) = chunk.bytes(slot::CHUNK_INLINE) {
            let (from, to) = within(range, bytes.len() as u64);
            return Ok(bytes[from as usize..to as usize].to_vec());
        }
        if let Some(id) = chunk.fixed(slot::CHUNK_ID) {
            let name = format!("chunks/{}", file_name(&id));
            let (from, to) = within(range, chunk.u64(slot::CHUNK_LENGTH));
            let offset = chunk.u64(slot::CHUNK_OFFSET).saturating_add(from);
            let bytes = self.files.get(&name, Range::At(offset, to - from))?.ok_or_else(|| bad(format!("{name} is missing")))?;
            if bytes.len() as u64 != to - from {
                return Err(bad(format!("{name} is cut short")));
            }
            return Ok(bytes);
        }
        let location = location(chunk).ok_or_else(|| damaged(manifest))?;
        let shown = crate::vsi::redact_diagnostic_location(&location);
        if !["s3://", "gs://", "az://", "http://", "https://"].iter().any(|scheme| location.starts_with(scheme)) {
            return Err(Error::Unsupported(format!(
                "Icechunk: a chunk is in '{shown}', outside the repository: only s3://, gs://, az:// and http(s):// files are read"
            )));
        }
        let (from, to) = within(range, chunk.u64(slot::CHUNK_LENGTH));
        let offset = chunk.u64(slot::CHUNK_OFFSET).saturating_add(from);
        let bytes = self.outside(chunk, &location, offset, to - from)?.ok_or_else(|| bad(format!("{shown} is missing")))?;
        if bytes.len() as u64 != to - from {
            return Err(bad(format!("{shown} is cut short")));
        }
        Ok(bytes)
    }

    /// `len` bytes at `offset` of the file at `location`, outside the repository: an error when it
    /// changed since the chunk was listed, if the manifest has what tells.
    #[cfg(remote)]
    fn outside(&self, chunk: &Table, location: &str, offset: u64, len: u64) -> Result<Option<Vec<u8>>> {
        // Caller-fetched stores (`SparseObjects`) stay on the caller's transport and never fall
        // back to terrio's own network client or derive asset-consent provenance from a display name.
        if self.files.is_sparse() {
            let shown = crate::vsi::redact_diagnostic_location(location);
            return Err(Error::Unsupported(format!(
                "Icechunk: a chunk is in '{shown}', outside the repository, which caller-fetched stores do not read"
            )));
        }
        // A weak `ETag` never matches in `If-Match`.
        let etag = chunk.bytes(slot::CHUNK_ETAG).filter(|etag| !etag.is_empty() && !etag.starts_with(b"W/"));
        let unchanged = if let Some(etag) = etag {
            let etag = String::from_utf8_lossy(etag);
            Some(("If-Match", if etag.ends_with('"') { etag.into_owned() } else { format!("\"{etag}\"") }))
        } else {
            let modified = chunk.fixed(slot::CHUNK_LAST_MODIFIED).map(u32::from_le_bytes).filter(|&time| time > 0);
            modified.map(|time| ("If-Unmodified-Since", crate::s3::http_date(time)))
        };
        // One per bucket or server: each learns the region of its bucket.
        let host = location.splitn(4, '/').take(3).collect::<Vec<_>>().join("/");
        // An S3 location is a URL, as Icechunk 2.4.2 reads it, where terrio's are the object's key as it is.
        let key = location
            .starts_with("s3://")
            .then(|| crate::vsi::listing::percent_decoded(location.split(['?', '#']).next().unwrap_or_default()));
        let read = || {
            let file = crate::vfs::Location::parse_unarchived(key.as_deref().unwrap_or(location)).remote();
            let file = file.ok_or_else(|| bad(format!("'{}' names no file", crate::vsi::redact_diagnostic_location(location))))?;
            let fetcher = {
                let mut fetchers = self.fetchers.lock().unwrap_or_else(PoisonError::into_inner);
                // With the options of the open, not those of the first thread that reads. A manifest lists
                // files that exist: a 403 is a refusal, not a missing file.
                let fetcher = || self.context.as_opened(crate::http::ObjectFetcher::of_written_objects);
                fetchers.entry(host).or_insert_with(|| Arc::new(fetcher())).clone()
            };
            let bytes = fetcher.get_unchanged(&file, crate::http::ByteRange::At(offset, len), unchanged);
            if let Some(policy) = crate::stac::AssetReadPolicy::current().filter(|p| p.is_credentialed()) {
                let _ = self.credentialed.set(Box::new(policy));
            }
            bytes
        };
        let _scope = self.context.enter_for_read()?;
        let policy = self.files.asset_policy()?;
        let _policy = policy.as_ref().map(crate::stac::AssetReadPolicy::enter).transpose()?;
        crate::stac::with_asset_read(&self.files.location(), location, read).map_err(|e| match e {
            Error::InvalidArgument(m) => Error::InvalidArgument(m.replacen("STAC: ", "Icechunk: ", 1)),
            e => e,
        })
    }

    /// Whether the chunks kept in memory may be given without asking for them again: not once the
    /// consent some were read with is withdrawn.
    pub(super) fn gives_kept_chunks(&self) -> bool {
        #[cfg(remote)]
        if let Some(policy) = self.credentialed.get() {
            return policy.check_consent().is_ok();
        }
        true
    }

    #[cfg(not(remote))]
    fn outside(&self, _: &Table, location: &str, _: u64, _: u64) -> Result<Option<Vec<u8>>> {
        let shown = crate::vsi::redact_diagnostic_location(location);
        Err(Error::Unsupported(format!("Icechunk: a chunk is in '{shown}', outside the repository, which this build does not read")))
    }

    /// A manifest, read once by the threads that need it at the same time.
    fn manifest(&self, id: &FileId, name: &str) -> Result<Arc<Vec<u8>>> {
        crate::par::fork_safe();
        #[cfg(not(target_family = "wasm"))]
        let forks = crate::par::fork_generation();
        #[cfg(target_family = "wasm")]
        let forks = 0;
        let slot = {
            let mut kept = self.manifests.lock().unwrap_or_else(PoisonError::into_inner);
            if kept.0 != forks {
                // A forked child: a slot held when the fork came is held by a thread it does not have.
                kept.0 = forks;
                kept.1.retain(|(_, slot, _)| slot.try_lock().is_ok());
            }
            let kept = &mut kept.1;
            let entry = match kept.iter().position(|(i, ..)| i == id) {
                Some(i) => kept.remove(i),
                None => (*id, Slot::default(), 0),
            };
            let slot = entry.1.clone();
            kept.push(entry);
            slot
        };
        let mut waited = 0u32;
        let mut held = loop {
            match slot.try_lock() {
                Ok(held) => break held,
                Err(std::sync::TryLockError::Poisoned(poisoned)) => break poisoned.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => {
                    // The thread fetching it may take long: a cancelled read does not wait for it.
                    #[cfg(remote)]
                    if crate::http::cancelled() {
                        return Err(Error::Cancelled);
                    }
                    // A read of a manifest kept holds the slot for an instant: yield, and sleep only for a fetch.
                    waited += 1;
                    if waited < 100 {
                        std::thread::yield_now();
                    } else {
                        std::thread::sleep(std::time::Duration::from_millis(2));
                    }
                }
            }
        };
        if let Some(manifest) = &*held {
            return Ok(manifest.clone());
        }
        let manifest = Arc::new(metadata(&self.files, name, Kind::Manifest)?);
        *held = Some(manifest.clone());
        drop(held);
        let mut kept = self.manifests.lock().unwrap_or_else(PoisonError::into_inner);
        let kept = &mut kept.1;
        if let Some(entry) = kept.iter_mut().find(|(i, ..)| i == id) {
            entry.2 = manifest.len();
        }
        while kept.len() > 1 && kept.iter().map(|(.., size)| size).sum::<usize>() > MAX_MANIFESTS {
            kept.remove(0);
        }
        Ok(manifest)
    }
}

#[cfg(test)]
mod tests {
    use super::super::zarr_store::Node;
    use super::*;
    use std::path::{Path, PathBuf};

    /// A repository written by Icechunk 2.4.2: two commits on `main` (the first of zeros), where
    /// `dem` has no chunk (1, 1), coordinates are kept in the manifests and `more/sharded` is sharded.
    /// The branch `old` and the tag `v1` are at the first; the tag `gone` was deleted.
    fn fixture(version: u8) -> PathBuf {
        std::path::absolute(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("data").join("icechunk").join(format!("v{version}")))
            .unwrap()
    }

    fn copy(from: &Path, to: &Path) {
        std::fs::create_dir_all(to).unwrap();
        for e in std::fs::read_dir(from).unwrap().flatten() {
            let to = to.join(e.file_name());
            if e.path().is_dir() { copy(&e.path(), &to) } else { std::fs::write(to, std::fs::read(e.path()).unwrap()).unwrap() }
        }
    }

    /// The pixels of the last commit: `hole` for `dem`, whose chunk (1, 1) is missing.
    fn pixels(hole: bool) -> Vec<f64> {
        let at = |y: usize, x: usize| if hole && y / 32 == 1 && x / 32 == 1 { 7.0 } else { ((y * 7919 + x * x * 31) % 65521) as f64 };
        (0..80 * 70).map(|i| at(i / 70, i % 70)).collect()
    }

    fn read(name: &str) -> crate::Result<Vec<f64>> {
        Ok(crate::LazyRaster::open(name)?.read()?.raster.data.to_f64_vec())
    }

    #[test]
    fn the_last_commit_of_main_is_read() {
        for version in [1, 2] {
            let path = fixture(version).display().to_string();
            assert_eq!(read(&path).unwrap(), pixels(true), "version {version}, by window");
            let whole = crate::open_raster(&path).unwrap();
            assert_eq!(whole.raster.data.to_f64_vec(), pixels(true), "version {version}, whole");
            assert_eq!(whole.geo_transform(), [500000.0, 10.0, 0.0, 4100000.0, 0.0, -10.0]);
            assert_eq!((whole.raster.nodata, whole.has_nodata), (7.0, true));
            assert_eq!(read(&format!("ZARR:\"{path}\":/more/sharded")).unwrap(), pixels(false), "version {version}, sharded");
            let x = crate::multidim::open(&path).unwrap().array("x").unwrap().read().unwrap().data().unwrap().to_f64_vec();
            assert_eq!(x, (0..70).map(|i| 500005.0 + 10.0 * i as f64).collect::<Vec<_>>(), "kept in the manifest");
        }
    }

    /// The commits of the fixtures: the first and the last.
    fn commits(version: u8) -> [&'static str; 2] {
        if version == 1 { ["DZXFYB36D230DVQ5ZZKG", "4H797F2Z2KV91GVJ2CAG"] } else { ["K605T345WYHRPDVZS240", "73ZMY9XHH6J6YZPX9T20"] }
    }

    #[test]
    fn a_branch_a_tag_or_a_commit_is_read() {
        let zeros = || vec![0.0; 80 * 70];
        for version in [1, 2] {
            let path = fixture(version).display().to_string();
            let [first, last] = commits(version);
            for (revision, expected) in [
                ("", pixels(true)),
                ("?branch=main", pixels(true)),
                ("?branch=old", zeros()),
                ("?tag=v1", zeros()),
                (&*format!("?snapshot={first}"), zeros()),
                (&*format!("?snapshot={last}"), pixels(true)),
            ] {
                for name in [
                    format!("ICECHUNK:{path}{revision}"),
                    format!("icechunk:{path}/{revision}"),
                    format!("ZARR:\"/vsiicechunk/{{{path}{revision}}}\""),
                    format!("ZARR:\"/vsiicechunk/{{{path}{revision}}}\":/dem"),
                    format!("ZARR:\"/vsiicechunk/{{ICECHUNK:{path}{revision}}}\":/dem"),
                ] {
                    assert_eq!(read(&name).unwrap(), expected, "version {version}, {name}");
                    assert_eq!(crate::open_raster(&name).unwrap().raster.data.to_f64_vec(), expected, "whole, {name}");
                }
                let dem = crate::multidim::open(&format!("ICECHUNK:{path}{revision}")).unwrap().array("dem").unwrap();
                assert_eq!(dem.read().unwrap().data().unwrap().to_f64_vec(), expected, "version {version}{revision}, multidimensional");
            }
        }
    }

    #[test]
    fn the_names_of_the_arrays_of_a_revision_keep_it() {
        for version in [1, 2] {
            let relative = format!("tests/data/icechunk/v{version}");
            let absolute = std::path::absolute(&relative).unwrap().display().to_string();
            let ds = crate::LazyRaster::open(&format!("ICECHUNK:{relative}?tag=v1")).unwrap();
            let names: Vec<_> = ds.subdatasets().into_iter().map(|s| s.name).collect();
            let array = |key: &str| format!("ZARR:\"/vsiicechunk/{{{absolute}?tag=v1}}\":/{key}");
            assert!(names.contains(&array("dem")) && names.contains(&array("more/sharded")), "{names:?}");
            for name in names {
                let expected = if name.ends_with("/dem") { vec![0.0; 80 * 70] } else { pixels(false) };
                assert_eq!(read(&name).unwrap(), expected, "{name}");
            }
            // What a binding reopens later, in another current directory perhaps.
            let reopened = |name: &str| crate::vfs::absolutize_reader_path(name);
            assert_eq!(reopened(&format!("ICECHUNK:{relative}?tag=v1")), (format!("ICECHUNK:{absolute}?tag=v1"), true));
            for prefix in ["", "ICECHUNK:"] {
                assert_eq!(reopened(&format!("ZARR:\"/vsiicechunk/{{{prefix}{relative}?tag=v1}}\":/dem")), (array("dem"), true));
            }
        }
        for name in ["ICECHUNK:s3://b/r?tag=v1", "ZARR:\"/vsiicechunk/{s3://b/r?tag=v1}\":/dem"] {
            assert_eq!(crate::vfs::absolutize_reader_path(name), (name.to_string(), true));
        }
        assert!(!crate::vfs::absolutize_reader_path("ICECHUNK:no/such?tag=v1").1);
    }

    /// A language binding reads with clones when reads overlap: they stay at the commit the raster was
    /// opened at, when the branch moves.
    #[test]
    fn overlapping_reads_are_of_one_commit() {
        let dir = tempfile::tempdir().unwrap();
        copy(&fixture(1), dir.path());
        let mut raster = crate::LazyRaster::open(&dir.path().display().to_string()).unwrap();
        let mut overlapping = raster.try_clone_pinned().unwrap();
        std::fs::copy(dir.path().join("refs/branch.old/ref.json"), dir.path().join("refs/branch.main/ref.json")).unwrap();
        for reader in [&mut raster, &mut overlapping] {
            assert_eq!(reader.read().unwrap().raster.data.to_f64_vec(), pixels(true));
        }
        assert_eq!(read(&dir.path().display().to_string()).unwrap(), vec![0.0; 80 * 70], "the branch moved");
    }

    #[test]
    fn a_revision_that_is_not_there_is_an_error() {
        let plain = tempfile::tempdir().unwrap();
        std::fs::write(plain.path().join("zarr.json"), r#"{"zarr_format":3,"node_type":"group"}"#).unwrap();
        assert!(read(&format!("ICECHUNK:{}", plain.path().display())).unwrap_err().to_string().contains("is not a repository"));
        for version in [1, 2] {
            let path = fixture(version).display().to_string();
            for (revision, message) in [
                ("?branch=none", "branch 'none'"),
                ("?tag=main", "tag 'main'"),
                ("?tag=gone", "tag 'gone'"),
                ("?snapshot=0000000000000000000G", "0000000000000000000G"),
                ("?snapshot=../repo", "snapshot '../repo'"),
                ("?tag=../branch.old", "tag '../branch.old'"),
                ("?tag=", "one of branch=name"),
                ("?tga=v1", "one of branch=name"),
                ("?v1", "one of branch=name"),
                ("?tag=v1&branch=old", "one of branch=name"),
                ("?tag=v1?", "one of branch=name"),
            ] {
                let error = read(&format!("ICECHUNK:{path}{revision}")).unwrap_err().to_string();
                assert!(error.contains(message), "version {version}, {revision}: {error}");
            }
            assert!(read(&format!("{path}?tag=v1")).is_err(), "without the prefix");
            assert!(read(&format!("ZARR:\"/vsiicechunk/{{{path}?tag=v1\"")).unwrap_err().to_string().contains("no '}'"));
        }
    }

    #[test]
    fn a_commit_is_seen_by_the_next_open() {
        for version in [1, 2] {
            let dir = tempfile::tempdir().unwrap();
            copy(&fixture(version), dir.path());
            let path = dir.path().display().to_string();
            let node = Node::directory(dir.path()).unwrap();
            assert_eq!((node.local_root(), node.source_directory(), node.is_remote()), (None, Some(dir.path()), false));
            let found = |key: &str| node.get(key, Range::Whole).unwrap().is_some();
            assert!(["dem/c/0/0", "dem/c.2.2", "dem/0.1", "spatial_ref/c", "spatial_ref/c/0"].iter().all(|k| found(k)));
            let missing = ["dem/c/1/1", "dem/c/3/0", "dem/c/0", "dem/pam.aux.xml", "spatial_ref/pam.aux.xml", "none/c/0/0", "dem"];
            assert!(!missing.iter().any(|k| found(k)));
            let mut open = crate::LazyRaster::open(&path).unwrap();
            let window = crate::Window { x: 3, y: 5, width: 9, height: 9 };
            let before = open.read_window(window, &Default::default()).unwrap();
            // `main` moved back to the commit of zeros, which the branch `old` is at.
            if version == 1 {
                std::fs::copy(dir.path().join("refs/branch.old/ref.json"), dir.path().join(MAIN_REF)).unwrap();
            } else {
                let mut states: Vec<_> = std::fs::read_dir(dir.path().join("overwritten")).unwrap().flatten().map(|e| e.path()).collect();
                states.sort();
                // Named by the time left to a far date: the latest first.
                std::fs::copy(&states[0], dir.path().join("repo")).unwrap();
            }
            assert_eq!(read(&path).unwrap(), vec![0.0; 80 * 70], "version {version}");
            let after = crate::LazyRaster::open(&path).unwrap().read_window(window, &Default::default()).unwrap();
            assert_eq!(after.raster.data.to_f64_vec(), vec![0.0; 81]);
            assert_eq!(
                open.read_window(window, &Default::default()).unwrap().raster.data.to_f64_vec(),
                before.raster.data.to_f64_vec(),
                "an open raster keeps its commit"
            );
        }
    }

    #[test]
    fn a_listed_chunk_that_cannot_be_read_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        copy(&fixture(2), dir.path());
        let path = dir.path().display().to_string();
        for e in std::fs::read_dir(dir.path().join("chunks")).unwrap().flatten() {
            let bytes = std::fs::read(e.path()).unwrap();
            std::fs::write(e.path(), &bytes[..bytes.len() - 1]).unwrap();
        }
        assert!(read(&path).unwrap_err().to_string().contains("is cut short"));
        std::fs::remove_dir_all(dir.path().join("chunks")).unwrap();
        assert!(read(&path).unwrap_err().to_string().contains("is missing"));
        std::fs::remove_dir_all(dir.path().join("manifests")).unwrap();
        assert!(read(&path).unwrap_err().to_string().contains("is missing"));
        std::fs::remove_dir_all(dir.path().join("snapshots")).unwrap();
        assert!(crate::open_raster(&path).unwrap_err().to_string().contains("is missing"));
    }

    #[test]
    fn a_relative_path_is_made_absolute() {
        // Tests run in the crate's directory. Chunks are read later, when it may no longer be the current one.
        let node = Node::directory(Path::new("tests/data/icechunk/v2")).unwrap();
        assert_eq!(node.source_directory(), Some(&*fixture(2)));
        assert_eq!(node.display(), fixture(2).display().to_string());
    }

    #[test]
    fn a_newer_version_is_refused_by_its_number() {
        let dir = tempfile::tempdir().unwrap();
        copy(&fixture(2), dir.path());
        let mut repo = std::fs::read(dir.path().join("repo")).unwrap();
        repo[MAGIC.len() + 24] = 3;
        std::fs::write(dir.path().join("repo"), repo).unwrap();
        let path = dir.path().display().to_string();
        for error in [crate::open_raster(&path).map(drop), crate::LazyRaster::open(&path).map(drop)] {
            assert!(error.unwrap_err().to_string().contains("format version 3"));
        }
    }

    /// A buffer with one table, of fields stored in it.
    fn table(fields: &[(usize, &[u8])]) -> Vec<u8> {
        let slots = fields.iter().map(|(s, _)| s + 1).max().unwrap();
        let vtable = 4 + 2 * slots;
        let mut offsets = vec![0u16; slots];
        let mut body = (vtable as i32).to_le_bytes().to_vec();
        for (slot, value) in fields {
            offsets[*slot] = body.len() as u16;
            body.extend_from_slice(value);
        }
        let mut out = (4 + vtable as u32).to_le_bytes().to_vec();
        out.extend([vtable as u16, body.len() as u16].iter().chain(&offsets).flat_map(|v| v.to_le_bytes()));
        out.extend(body);
        out
    }

    /// A repository of the first fixture, a manifest it lists, and that manifest's slot held as a
    /// thread fetching it holds it.
    fn repository_with_manifest_in_flight() -> (tempfile::TempDir, Repository, FileId, String, Slot) {
        let dir = tempfile::tempdir().unwrap();
        copy(&fixture(1), dir.path());
        let (repository, _) = Repository::open(Store::directory(dir.path()), MAIN).unwrap().unwrap();
        let id = repository.arrays.values().next().unwrap().manifests[0].0;
        let name = format!("manifests/{}", file_name(&id));
        let slot = Slot::default();
        repository.manifests.lock().unwrap().1.push((id, slot.clone(), 0));
        (dir, repository, id, name, slot)
    }

    /// A read that waits for the manifest another thread is fetching ends when it is cancelled,
    /// not when that fetch does.
    #[cfg(remote)]
    #[test]
    fn a_cancelled_read_does_not_wait_for_a_manifest_in_flight() {
        let (_dir, repository, id, name, slot) = repository_with_manifest_in_flight();
        let fetching = slot.lock().unwrap();
        let flag = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::scope(|s| {
            s.spawn(|| {
                let _scope = crate::http::ReadCancellation::capture_with(flag).enter();
                tx.send(repository.manifest(&id, &name).map(|_| ())).unwrap();
            });
            let answer = rx.recv_timeout(std::time::Duration::from_secs(5));
            // Let the waiting thread end, so that a failure is reported rather than hangs.
            drop(fetching);
            assert!(matches!(answer, Ok(Err(Error::Cancelled))), "{answer:?}");
        });
    }

    /// A child forked while another thread fetched a manifest reads it: that thread is not in the child.
    #[cfg(all(unix, not(target_family = "wasm")))]
    #[test]
    fn a_child_forked_during_a_manifest_fetch_reads_it() {
        crate::par::alone(60, || {
            crate::par::fork_safe();
            let (_dir, repository, id, name, slot) = repository_with_manifest_in_flight();
            let (held, release) = (std::sync::Barrier::new(2), std::sync::Barrier::new(2));
            std::thread::scope(|s| {
                s.spawn(|| {
                    let _fetching = slot.lock().unwrap();
                    held.wait();
                    release.wait();
                });
                held.wait();
                let exit = crate::par::in_child(10, || repository.manifest(&id, &name).is_ok());
                release.wait();
                assert_eq!(exit, Some(0), "the child reads the manifest (None: it waits for the thread of its parent)");
            });
            true
        });
    }

    #[test]
    fn a_chunk_is_a_part_of_its_file() {
        let dir = tempfile::tempdir().unwrap();
        copy(&fixture(1), dir.path());
        let id = [1u8; 12];
        std::fs::write(dir.path().join("chunks").join(file_name(&id)), (0..100).collect::<Vec<u8>>()).unwrap();
        let (repository, _) = Repository::open(Store::directory(dir.path()), MAIN).unwrap().unwrap();
        let native = |offset: u64, length: u64| {
            table(&[(slot::CHUNK_OFFSET, &offset.to_le_bytes()), (slot::CHUNK_LENGTH, &length.to_le_bytes()), (slot::CHUNK_ID, &id)])
        };
        let get = |buf: &[u8], range| repository.chunk("m", &Table::root(buf).unwrap(), range);
        let chunk = native(20, 50);
        for (range, expected) in [
            (Range::Whole, 20..70),
            (Range::At(10, 5), 30..35),
            (Range::At(45, 50), 65..70),
            (Range::At(60, 5), 70..70),
            (Range::Suffix(8), 62..70),
            (Range::Suffix(80), 20..70),
        ] {
            assert_eq!(get(&chunk, range).unwrap(), expected.collect::<Vec<u8>>());
        }
        assert!(get(&native(80, 50), Range::Whole).unwrap_err().to_string().contains("cut short"));
        assert!(get(&native(u64::MAX, 50), Range::Suffix(1)).is_err());
        assert!(matches!(get(&table(&[(slot::CHUNK_LENGTH, &[0; 8])]), Range::Whole), Err(Error::InvalidData(_))), "nowhere: not missing");
    }

    /// Cut at any length, a file is an error or gives what it gave whole; with any byte changed, it
    /// is read or not, without a panic.
    #[test]
    fn damaged_files_are_errors() {
        for dir in [fixture(1), fixture(2), fixture(2).with_file_name("virtual")] {
            for (folder, kind) in [("snapshots", Kind::Snapshot), ("manifests", Kind::Manifest), ("", Kind::Repository)] {
                let files = std::fs::read_dir(dir.join(folder)).unwrap().flatten().map(|e| e.path()).filter(|p| p.is_file());
                for path in files {
                    let name = path.file_name().unwrap().to_str().unwrap();
                    let file = std::fs::read(&path).unwrap();
                    let whole = payload(name, &file, kind).unwrap();
                    if !folder.is_empty() {
                        assert_eq!(file_name(&Table::root(&whole).unwrap().fixed(0).unwrap()), name, "the id, the first field");
                    }
                    let node = Table::root(&whole)
                        .and_then(|m| m.vector(slot::MANIFEST_ARRAYS, 4)?.table(0)?.fixed(slot::ARRAY_MANIFEST_NODE))
                        .unwrap_or_default();
                    let outcome = |buf: &[u8]| -> crate::Result<String> {
                        Ok(match kind {
                            Kind::Repository => listed_snapshot(buf, MAIN)?,
                            Kind::Snapshot => {
                                let (documents, arrays) = nodes(name, buf)?;
                                let mut all: Vec<_> = documents.into_iter().map(|(k, v)| format!("{k}{v}")).collect();
                                all.extend(arrays.into_iter().map(|(k, a)| format!("{k}{:?}{:?}", a.id, a.manifests)));
                                all.sort();
                                all.concat()
                            }
                            Kind::Manifest => {
                                let found = [&[0, 0][..], &[2, 2], &[9, 9], &[0]].map(|i| find_chunk(name, buf, &node, i));
                                let place = |t: Table| {
                                    let inside = t.bytes(slot::CHUNK_INLINE).is_some() || t.fixed::<12>(slot::CHUNK_ID).is_some();
                                    let outside = if inside { String::new() } else { location(&t).ok_or_else(|| damaged(name))? };
                                    Ok(format!("{}{outside}", t.pos))
                                };
                                found.into_iter().map(|f| f?.map_or(Ok(String::new()), place)).collect::<crate::Result<Vec<_>>>()?.concat()
                            }
                        })
                    };
                    for n in 0..file.len() {
                        assert!(payload(name, &file[..n], kind).and_then(|p| outcome(&p)).is_err(), "{name} cut at {n}");
                    }
                    let expected = outcome(&whole).unwrap();
                    let mut changed = whole.clone();
                    for n in 0..whole.len() {
                        if let Ok(found) = outcome(&whole[..n]) {
                            assert_eq!(found, expected, "{name} cut at {n}");
                        }
                        for value in [0, 0x7f, 0xff] {
                            changed[n] = value;
                            let _ = outcome(&changed);
                        }
                        changed[n] = whole[n];
                    }
                }
            }
        }
    }
}
