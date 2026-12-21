//! Where a Zarr store is written: a directory, on disk or in memory, or a prefix of an object store.

use super::super::zarr_store;
use crate::config::{ThreadOptions, with_thread_options};
use crate::vsi::Node;
use crate::{Error, Result, memfs};
use std::collections::HashSet;
use std::hash::{BuildHasher, BuildHasherDefault, DefaultHasher};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// A file or directory of a store being written. Object stores have no directories: a "directory"
/// there is the prefix of its objects, so nothing is created for it.
#[derive(Clone)]
pub(super) enum Destination {
    Local(PathBuf),
    /// An object, or a prefix of objects, of S3 or Azure Blob Storage.
    Remote {
        node: Node,
        /// What the writer of the store did, shared by every destination in it.
        writer: Arc<Mutex<Remote>>,
    },
}

#[derive(Default)]
pub(super) struct Remote {
    /// The objects sent, as hashes of their names.
    sent: HashSet<u64>,
    /// The metadata documents, to send after the chunks ([`Destination::take_documents`]).
    documents: Vec<(Node, Vec<u8>)>,
    /// The options (the credentials and endpoint) of the thread that made the store: its blocks may be
    /// written from other threads, which have none of its scopes.
    options: ThreadOptions,
}

fn locked(writer: &Mutex<Remote>) -> std::sync::MutexGuard<'_, Remote> {
    writer.lock().unwrap_or_else(|e| e.into_inner())
}

/// As messages name it: the name of an Azure blob holds its SAS token.
impl std::fmt::Debug for Destination {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Destination").field(&self.shown()).finish()
    }
}

fn id(node: &Node) -> u64 {
    BuildHasherDefault::<DefaultHasher>::default().hash_one(node)
}

/// The number of the next temporary file of [`replace_file`].
static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Writes `bytes` to a file next to `path`, then renames it over `path`, which a failed write leaves as it was
/// (a killed process, a full disk). Unlike `gtiff_update::replace_file` it syncs nothing: a chunk is small and
/// written often, and syncing each slowed a region write by a third.
fn replace_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    // A file this process may not write (read-only, another user's) is refused as the in-place write refused it:
    // a rename would replace it.
    std::fs::OpenOptions::new().write(true).open(path)?;
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    // A new file only: a name already taken (a link, or one left by a killed process of the same id, as in a
    // container) is neither written through nor removed; the next is tried.
    let mut tries = 0;
    let (temporary, opened) = loop {
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let temporary = path.with_file_name(format!(".{name}.terrio-{}-{n}.tmp", crate::process_id()));
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&temporary) {
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && tries < 1024 => tries += 1,
            opened => break (temporary, opened),
        }
    };
    let made = opened.is_ok();
    let created = opened.and_then(|mut f| std::io::Write::write_all(&mut f, bytes).map(|()| f));
    match created {
        // A folder that takes no new file: written in place, as `gtiff_update::stage_existing` does.
        Err(e) if matches!(e.kind(), std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem) => {
            std::fs::write(path, bytes)
        }
        written => {
            let written = written
                .and_then(|f| crate::vsi::keep_permissions(&f, std::fs::metadata(path)?.permissions()))
                .and_then(|()| std::fs::rename(&temporary, path));
            if written.is_err() && made {
                let _ = std::fs::remove_file(&temporary);
            }
            written
        }
    }
}

impl Destination {
    /// The place `path` names: an object store's prefix when terrio writes there, or else a local path
    /// (a caller taking names from users refuses the other locations first, as
    /// [`crate::dataset::ensure_writable_location`] does).
    pub(super) fn new(path: &Path) -> Self {
        match path.to_str().and_then(Node::writable_prefix) {
            Some(node) => {
                let writer = Remote { options: ThreadOptions::capture(), ..Default::default() };
                Self::Remote { node, writer: Arc::new(Mutex::new(writer)) }
            }
            None => Self::Local(path.to_path_buf()),
        }
    }

    pub(super) fn is_remote(&self) -> bool {
        matches!(self, Self::Remote { .. })
    }

    /// The place `rel` (`/`-separated) below this one.
    pub(super) fn join(&self, rel: &str) -> Result<Self> {
        Ok(match self {
            Self::Local(p) => Self::Local(rel.split('/').fold(p.clone(), |p, name| p.join(name))),
            Self::Remote { node, writer } => Self::Remote { node: node.join(rel)?, writer: writer.clone() },
        })
    }

    /// The name of the array of a raster written to this store: the store's stem, or `data`.
    pub(super) fn array_name(&self) -> String {
        let name = match self {
            Self::Local(p) => p.clone(),
            // [`Node::join`] encodes it again.
            Self::Remote { node: node @ Node::Url { .. }, .. } => crate::vsi::listing::uri_decode(&node.file_name()).into(),
            Self::Remote { node, .. } => node.file_name().into(),
        };
        // `...zarr` has the stem `..`, and `..zarr` the stem `.`: arrays outside the store, or the store itself.
        let stem = name.file_stem().and_then(|s| s.to_str()).filter(|s| !matches!(*s, "." | ".."));
        stem.unwrap_or("data").to_string()
    }

    /// The name messages give it, without credentials.
    pub(super) fn shown(&self) -> String {
        match self {
            Self::Local(p) => p.display().to_string(),
            Self::Remote { node, .. } => node.shown(),
        }
    }

    /// Whether anything is there.
    ///
    /// # Errors
    /// When an object store does not list the prefix: what it holds would be mixed with the new store.
    pub(super) fn exists(&self) -> Result<bool> {
        match self {
            Self::Local(p) => Ok(memfs::exists(p)),
            Self::Remote { node, .. } => node.has_entries()?.ok_or_else(|| {
                Error::Unsupported(format!(
                    "cannot write to '{}': its objects cannot be listed, to check that there are none",
                    node.shown()
                ))
            }),
        }
    }

    pub(super) fn create_dir(&self) -> Result<()> {
        match self {
            Self::Local(p) => Ok(memfs::create_dir_all(p)?),
            Self::Remote { .. } => Ok(()),
        }
    }

    /// Creates the directory a file is in.
    pub(super) fn create_parent(&self) -> Result<()> {
        match self {
            Self::Local(p) => p.parent().map_or(Ok(()), |parent| Ok(memfs::create_dir_all(parent)?)),
            Self::Remote { .. } => Ok(()),
        }
    }

    pub(super) fn write(&self, bytes: Vec<u8>) -> Result<()> {
        match self {
            // A file already there is replaced by a renamed one, so that a write that fails (a full disk, a
            // process killed) leaves the old file, not a truncated one.
            Self::Local(p) if !memfs::is_virtual(p) && std::fs::symlink_metadata(p).is_ok_and(|m| m.is_file()) => {
                Ok(replace_file(p, &bytes)?)
            }
            Self::Local(p) => Ok(memfs::write(p, bytes)?),
            Self::Remote { node, writer } => {
                // Before it is sent: a failed request may have left the object.
                let options = {
                    let mut writer = locked(writer);
                    writer.sent.insert(id(node));
                    writer.options.clone()
                };
                with_thread_options(options, || node.put(bytes))
            }
        }
    }

    /// Writes a metadata document; in an object store, keeps it until its store's documents are taken:
    /// terrio and other readers open an array by its own document, which would give one whose write
    /// stopped as a whole one, the chunks it lacks read as the fill value.
    pub(super) fn write_document(&self, doc: &serde_json::Value) -> Result<()> {
        let bytes = serde_json::to_string_pretty(doc).unwrap_or_default().into_bytes();
        match self {
            Self::Local(_) => self.write(bytes),
            Self::Remote { node, writer } => {
                locked(writer).documents.push((node.clone(), bytes));
                Ok(())
            }
        }
    }

    /// The documents kept ([`Destination::write_document`]), in the order they were written.
    pub(super) fn take_documents(&self) -> Vec<(Self, Vec<u8>)> {
        match self {
            Self::Local(_) => Vec::new(),
            Self::Remote { writer, .. } => {
                let documents = std::mem::take(&mut locked(writer).documents);
                documents.into_iter().map(|(node, bytes)| (Self::Remote { node, writer: writer.clone() }, bytes)).collect()
            }
        }
    }

    /// Removes a file if there is one. The store is new, so an object its writer did not send is not there:
    /// no request is made for it.
    pub(super) fn remove_file(&self) -> Result<()> {
        match self {
            Self::Local(p) if memfs::is_virtual(p) => {
                memfs::remove_file(p);
                Ok(())
            }
            Self::Local(p) => match std::fs::remove_file(p) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
                _ => Ok(()),
            },
            Self::Remote { node, writer } => {
                let writer = locked(writer);
                if !writer.sent.contains(&id(node)) {
                    return Ok(());
                }
                let options = writer.options.clone();
                drop(writer);
                with_thread_options(options, || node.delete())
            }
        }
    }

    /// Removes the directory and what it holds. The objects of an object store are left, which is the error.
    pub(super) fn remove_all(&self) -> Result<()> {
        match self {
            Self::Local(p) => Ok(memfs::remove_dir_all(p)?),
            Self::Remote { .. } => {
                Err(std::io::Error::other("terrio deletes no objects it wrote: delete them before writing there again").into())
            }
        }
    }

    /// Whether an object was sent from this place or one joined to it.
    pub(super) fn sent_any(&self) -> bool {
        matches!(self, Self::Remote { writer, .. } if !locked(writer).sent.is_empty())
    }

    /// Warns that the objects of a store whose write stopped are left.
    pub(super) fn warn_of_objects_left(&self) {
        crate::warnings::warn(format!(
            "the incomplete Zarr store {} was not removed: delete its objects before writing there again",
            self.shown()
        ));
    }

    /// The array there, to read; in an object store, described by its metadata among the `documents` to send.
    #[cfg_attr(not(remote), allow(unused_variables))]
    pub(super) fn reader(&self, documents: &[(Self, Vec<u8>)]) -> Result<zarr_store::Node> {
        match self {
            Self::Local(p) => Ok(zarr_store::Node::local(p)),
            #[cfg(remote)]
            Self::Remote { node, .. } => {
                let mut held = std::collections::HashMap::new();
                for name in [".zarray", ".zattrs", "zarr.json"] {
                    let file = node.join(name)?;
                    let document = documents.iter().find(|(d, _)| matches!(d, Self::Remote { node, .. } if *node == file));
                    if let Some((_, bytes)) = document {
                        held.insert(name.to_string(), serde_json::from_slice(bytes).map_err(|e| Error::InvalidData(e.to_string()))?);
                    }
                }
                zarr_store::Node::unpublished(node, held)
            }
            #[cfg(not(remote))]
            Self::Remote { .. } => Err(Error::Unsupported("remote locations need the `remote` feature".into())),
        }
    }

    /// Runs `f` with the options (credentials, endpoint) of the thread that created the writer.
    pub(super) fn with_options<T>(&self, f: impl FnOnce() -> T) -> T {
        match self {
            Self::Local(_) => f(),
            Self::Remote { writer, .. } => {
                let options = locked(writer).options.clone();
                with_thread_options(options, f)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::raster::{DataType, Raster, RasterConfig, RasterData};
    use crate::{RasterDataset, RasterWriteOptions, ZarrWriter};

    /// A file already there is replaced by a renamed one, and a link is written through, as before.
    #[test]
    #[cfg(unix)]
    fn a_file_is_replaced_by_a_renamed_one_and_a_link_is_written_through() {
        let dir = tempfile::tempdir().unwrap();
        let (file, target, link) = (dir.path().join("a"), dir.path().join("t"), dir.path().join("l"));
        std::fs::write(&file, b"old").unwrap();
        std::fs::write(&target, b"old").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let inode = |p: &std::path::Path| std::os::unix::fs::MetadataExt::ino(&std::fs::metadata(p).unwrap());
        let before = inode(&file);
        super::Destination::Local(file.clone()).write(b"new".to_vec()).unwrap();
        super::Destination::Local(link.clone()).write(b"new".to_vec()).unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"new");
        assert_ne!(inode(&file), before);
        assert!(std::fs::symlink_metadata(&link).unwrap().is_symlink());
        assert_eq!(std::fs::read(&target).unwrap(), b"new");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 3);
    }

    /// A temporary name made in advance as a link is not written through.
    #[test]
    #[cfg(unix)]
    fn a_temporary_name_taken_by_a_link_is_not_written_through() {
        let dir = tempfile::tempdir().unwrap();
        let (file, target) = (dir.path().join("0.0"), dir.path().join("elsewhere"));
        std::fs::write(&file, b"old").unwrap();
        std::fs::write(&target, b"theirs").unwrap();
        let next = super::NEXT.load(std::sync::atomic::Ordering::Relaxed);
        for n in next..next + 256 {
            let name = format!(".0.0.terrio-{}-{n}.tmp", crate::process_id());
            std::os::unix::fs::symlink(&target, dir.path().join(name)).unwrap();
        }
        let _ = super::Destination::Local(file.clone()).write(b"new".to_vec());
        assert_eq!(std::fs::read(&target).unwrap(), b"theirs");
    }

    /// Names left by a killed process of the same id are skipped and kept, and the write goes through.
    #[test]
    #[cfg(unix)]
    fn temporary_names_left_by_a_killed_process_are_skipped_and_kept() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("0.0");
        std::fs::write(&file, b"old").unwrap();
        let next = super::NEXT.load(std::sync::atomic::Ordering::Relaxed);
        let left: Vec<_> = (next..next + 256).map(|n| dir.path().join(format!(".0.0.terrio-{}-{n}.tmp", crate::process_id()))).collect();
        for p in &left {
            std::fs::write(p, b"left").unwrap();
        }
        super::Destination::Local(file.clone()).write(b"new".to_vec()).unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"new");
        assert!(left.iter().all(|p| std::fs::read(p).unwrap() == b"left"));
    }

    /// A file this process may not write is refused, as an in-place write refuses it, not replaced.
    #[test]
    #[cfg(unix)]
    fn a_read_only_file_is_refused_not_replaced() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("0.0");
        std::fs::write(&file, b"old").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o444)).unwrap();
        // Root writes a read-only file anyway; the case does not arise.
        if std::fs::OpenOptions::new().write(true).open(&file).is_ok() {
            return;
        }
        assert!(super::Destination::Local(file.clone()).write(b"new".to_vec()).is_err());
        assert_eq!(std::fs::read(&file).unwrap(), b"old");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    /// A file in a folder that takes no new file is written in place, as before the renamed one.
    #[test]
    #[cfg(unix)]
    fn a_file_in_a_folder_that_takes_no_new_file_is_written_in_place() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("c");
        std::fs::create_dir(&folder).unwrap();
        let file = folder.join("0.0");
        std::fs::write(&file, b"old").unwrap();
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o555)).unwrap();
        // Root creates files anyway; the case does not arise.
        let root = std::fs::write(folder.join("probe"), b"").is_ok();
        let written = super::Destination::Local(file.clone()).write(b"new".to_vec());
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o755)).unwrap();
        if root {
            return;
        }
        written.unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"new");
        assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 1);
    }

    /// A store named with dots only before its extension keeps its array in it, beside its metadata, written
    /// whole or by blocks, with overviews or not, and reads back.
    #[test]
    fn a_store_named_with_dots_writes_nothing_beside_it() {
        let config = RasterConfig { cols: 70, rows: 50, bands: 1, data_type: DataType::U16, ..Default::default() };
        let values = RasterData::U16((0..3500).collect());
        let source = RasterDataset::new(Raster::from_data_native(config, values.clone()).unwrap(), false);
        for (name, format) in ["...zarr", "..zarr"].into_iter().flat_map(|n| [(n, "ZARR_V2"), (n, "ZARR_V3")]) {
            for overviews in ["NONE", "2"] {
                for blocks in [false, true] {
                    let what = format!("{name} {format} {overviews} {blocks}");
                    let co = [("FORMAT", format), ("OVERVIEW_LEVELS", overviews)];
                    let options = RasterWriteOptions {
                        creation_options: co.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
                        ..Default::default()
                    };
                    let dir = tempfile::tempdir().unwrap();
                    let path = dir.path().join(name);
                    let path = path.to_str().unwrap();
                    if blocks {
                        let writer = ZarrWriter::create(path, &source, &options).unwrap();
                        writer.write_block([0, 0, 0], [1, 50, 70], &values).unwrap();
                        writer.finish().unwrap();
                    } else {
                        crate::write_raster_dataset(&source, path, &options).unwrap();
                    }
                    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1, "{what}");
                    assert!(std::path::Path::new(path).join("data").is_dir(), "{what}");
                    let read = crate::open_raster(path).unwrap();
                    assert!(matches!((&read.raster.data, &values), (RasterData::U16(a), RasterData::U16(b)) if a == b), "{what}");
                }
            }
        }
    }
}

#[cfg(all(test, remote))]
pub(crate) mod remote_tests {
    use super::*;
    use crate::raster::{DataType, Raster, RasterConfig, RasterData};
    use crate::{RasterDataset, RasterWriteOptions, ZarrWriter};
    use std::collections::{BTreeMap, HashMap, HashSet};
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{TcpListener, TcpStream};

    type Files = BTreeMap<String, Vec<u8>>;

    /// An S3 service in memory, for path-style requests without signatures.
    #[derive(Default)]
    pub(crate) struct Bucket {
        /// The objects, by `/bucket/key`.
        pub(crate) objects: Files,
        /// The method and path of each request, in order.
        pub(crate) requests: Vec<(String, String)>,
        /// Paths whose next upload is answered 503.
        pub(crate) busy: HashSet<String>,
        /// Paths whose uploads are answered 403, or with the start of a query, the requests that have it.
        pub(crate) refused: HashSet<String>,
        /// The status of these answers, when it is not 403.
        pub(crate) refusal: Option<&'static str>,
        /// The parts (blocks) of the uploads that are not complete, by `path` then by number (id).
        pub(crate) parts: HashMap<String, HashMap<String, Vec<u8>>>,
        /// Whether a completed upload in parts is answered 200 with an error, and not written.
        pub(crate) incomplete: bool,
        /// Whether listings are answered 403.
        pub(crate) unlisted: bool,
        /// The status every read of an object is answered with, existing or not.
        pub(crate) unreadable: Option<&'static str>,
        /// How long an upload that is not refused, or the completion of one in parts, takes, and how many
        /// are being received, now and at most.
        pub(crate) upload_time: std::time::Duration,
        pub(crate) uploads: (usize, usize),
    }

    fn answer(bucket: &Mutex<Bucket>, mut stream: TcpStream) -> Option<()> {
        let mut reader = BufReader::new(stream.try_clone().ok()?);
        let mut head = Vec::new();
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).ok()?;
            if line.trim().is_empty() {
                break;
            }
            head.push(line.trim().to_string());
        }
        let header =
            |name: &str| head.iter().find_map(|l| l.split_once(':').filter(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.trim()));
        let mut body = vec![0; header("content-length").map_or(0, |n| n.parse().unwrap())];
        reader.read_exact(&mut body).ok()?;
        let mut request = head.first()?.split_whitespace();
        let (method, target) = (request.next()?, request.next()?);
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        // A refusal is answered in a third of the time, while the uploads sent with it are being received.
        if method == "PUT" && bucket.lock().unwrap().refused.iter().any(|r| target.starts_with(r.as_str())) {
            let time = bucket.lock().unwrap().upload_time / 3;
            std::thread::sleep(time);
        } else if method == "PUT" || (method == "POST" && query.contains("uploadId=")) {
            // An upload, or the completion of one in parts.
            let time = {
                let mut b = bucket.lock().unwrap();
                b.uploads = (b.uploads.0 + 1, b.uploads.1.max(b.uploads.0 + 1));
                b.upload_time
            };
            std::thread::sleep(time);
            bucket.lock().unwrap().uploads.0 -= 1;
        }
        let mut b = bucket.lock().unwrap();
        b.requests.push((method.into(), target.into()));
        let (mut status, mut extra, mut out) = ("200 OK", String::new(), Vec::new());
        let field = |name: &str| query.split('&').find_map(|f| f.split_once('=').filter(|(k, _)| *k == name)).map(|(_, v)| v);
        let exists = header("if-none-match") == Some("*") && b.objects.contains_key(path);
        let refused = b.refused.contains(path) || b.refused.iter().any(|r| r.contains('?') && target.starts_with(r.as_str()));
        if let Some(id) = field("partNumber").or(field("blockid"))
            && !refused
            && !b.busy.remove(target)
        {
            assert!(method == "PUT" && field("uploadId").is_none_or(|upload| upload == "id%2F1"));
            extra = format!("ETag: \"tag{id}\"\r\n");
            b.parts.entry(path.into()).or_default().insert(id.into(), body);
        } else if query == "uploads" && !refused {
            b.parts.insert(path.into(), HashMap::new());
            out = "<InitiateMultipartUploadResult><UploadId>id/1</UploadId></InitiateMultipartUploadResult>".into();
        } else if (method == "POST" && field("uploadId").is_some()) || field("comp") == Some("blocklist") {
            let list = String::from_utf8(body).unwrap();
            let tags = crate::vsi::listing::xml_elements(&list, "ETag");
            let mut ids = crate::vsi::listing::xml_elements(&list, "PartNumber");
            assert!(ids.iter().zip(&tags).all(|(id, tag)| *tag == format!("\"tag{id}\"")) && ids.len() == tags.len());
            ids.extend(crate::vsi::listing::xml_elements(&list, "Latest"));
            if exists {
                status = if method == "POST" { "412 Precondition Failed" } else { "409 Conflict" };
            } else if b.incomplete {
                out = "<Error><Code>InternalError</Code></Error>".into();
            } else if method == "POST" && !b.parts.contains_key(path) {
                // An upload aborted before its completion arrived.
                status = "404 Not Found";
                out = "<Error><Code>NoSuchUpload</Code></Error>".into();
            } else {
                let parts = b.parts.remove(path).unwrap_or_default();
                // Azure drops the blocks of other uploads.
                assert!(parts.len() == ids.len() || method == "PUT");
                let object = ids.iter().flat_map(|id| parts[*id].clone()).collect();
                b.objects.insert(path.into(), object);
                out = "<CompleteMultipartUploadResult></CompleteMultipartUploadResult>".into();
            }
        } else if method == "DELETE" && field("uploadId").is_some() {
            if b.busy.remove(target) {
                status = "503 Slow Down";
            } else {
                b.parts.remove(path);
                status = "204 No Content";
            }
        } else if refused && (method == "PUT" || method == "POST") {
            status = b.refusal.unwrap_or("403 Forbidden");
        } else if method == "PUT" {
            if b.busy.remove(path) || field("partNumber").is_some() {
                status = "503 Slow Down";
            } else if exists {
                status = "412 Precondition Failed";
            } else {
                b.objects.insert(path.into(), body);
            }
        } else if method == "DELETE" {
            b.objects.remove(path);
            status = "204 No Content";
        } else if query.contains("list-type=2") {
            let decoded = crate::vfs::decode_query_component(query).into_owned();
            let prefix = decoded.split('&').find_map(|p| p.strip_prefix("prefix=")).unwrap_or("");
            let root = format!("{}/", path.trim_end_matches('/'));
            let mut entries = std::collections::BTreeSet::new();
            for key in b.objects.keys().filter_map(|k| k.strip_prefix(&root)) {
                let key = key.replace("%20", " ");
                entries.extend(key.strip_prefix(prefix).map(|rest| match rest.split_once('/') {
                    Some((dir, _)) => format!("<CommonPrefixes><Prefix>{prefix}{dir}/</Prefix></CommonPrefixes>"),
                    None => format!("<Contents><Key>{key}</Key><Size>1</Size></Contents>"),
                }));
            }
            let entries = entries.into_iter().collect::<String>();
            out = format!("<?xml version=\"1.0\"?><ListBucketResult><IsTruncated>false</IsTruncated>{entries}</ListBucketResult>").into();
            if b.unlisted {
                status = "403 Forbidden";
            }
        } else if let Some(refusal) = b.unreadable {
            status = refusal;
        } else if let Some(object) = b.objects.get(path) {
            out = object.clone();
            if let Some((from, to)) = header("range").and_then(|r| r.strip_prefix("bytes=")).and_then(|r| r.split_once('-')) {
                let size = object.len();
                let range = match from.parse::<usize>() {
                    Ok(from) => from..to.parse().map_or(size, |to: usize| (to + 1).min(size)),
                    Err(_) => size - to.parse::<usize>().unwrap().min(size)..size,
                };
                extra = format!("Content-Range: bytes {}-{}/{size}\r\n", range.start, range.end - 1);
                out = object[range].to_vec();
                status = "206 Partial Content";
            }
        } else {
            status = "404 Not Found";
        }
        drop(b);
        let head = format!("HTTP/1.1 {status}\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n", out.len());
        stream.write_all(head.as_bytes()).ok()?;
        if method != "HEAD" {
            stream.write_all(&out).ok()?;
        }
        Some(())
    }

    /// Runs `f` with `s3://` names answered by a [`Bucket`].
    pub(crate) fn with_bucket(f: impl FnOnce(&Mutex<Bucket>)) {
        // Writes forget what the process-wide cache holds: not while a test that relies on it runs.
        let _cache = crate::http::cache_eviction_test_guard();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let bucket = Arc::new(Mutex::new(Bucket::default()));
        let served = bucket.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let served = served.clone();
                std::thread::spawn(move || answer(&served, stream));
            }
        });
        crate::config::with_options(
            &[
                ("AWS_S3_ENDPOINT", &endpoint),
                ("AWS_VIRTUAL_HOSTING", "FALSE"),
                ("AWS_NO_SIGN_REQUEST", "YES"),
                ("GDAL_HTTP_MAX_RETRY", "2"),
                ("GDAL_HTTP_RETRY_DELAY", "0"),
            ],
            || f(&bucket),
        );
    }

    /// 70 by 50 pixels in UTM 31N, nodata 0, its first 16 rows and columns all nodata.
    pub(crate) fn raster(bands: usize) -> RasterDataset {
        let (cols, rows) = (70, 50);
        let values =
            (0..bands * rows * cols).map(|i| if i / cols % rows < 16 && i % cols < 16 { 0 } else { (i * 7 % 1000 + 1) as u16 }).collect();
        let config = RasterConfig { cols, rows, bands, data_type: DataType::U16, nodata: 0.0, cell_size: 10.0, ..Default::default() };
        let mut raster = Raster::from_data_native(config, RasterData::U16(values)).unwrap();
        raster.crs = crate::crs::SpatialRef::from_epsg(32631).unwrap().to_crs_info();
        RasterDataset::new(raster, true)
    }

    /// Whether an object is a metadata document, by which readers open an array or a group.
    fn is_document(path: &str) -> bool {
        path.ends_with("zarr.json") || path.rsplit('/').next().unwrap().starts_with(".z")
    }

    /// The samples of a UInt16 raster.
    fn samples(ds: &RasterDataset) -> Vec<u16> {
        let RasterData::U16(v) = &ds.raster.data else { panic!("{:?}", ds.raster.data_type) };
        v.clone()
    }

    fn options(co: &[(&str, &str)]) -> RasterWriteOptions {
        RasterWriteOptions { creation_options: co.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(), ..Default::default() }
    }

    fn files(dir: &Path, prefix: &str, out: &mut Files) {
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let name = format!("{prefix}/{}", entry.file_name().to_str().unwrap());
            if entry.path().is_dir() {
                files(&entry.path(), &name, out)
            } else {
                drop(out.insert(name, std::fs::read(entry.path()).unwrap()))
            }
        }
    }

    /// A store written to S3 holds the files of the one written to disk, over the formats, codecs,
    /// shards, bands, conventions and layouts, written whole or a strip at a time: each sent once, the
    /// documents readers open it by last, nothing deleted and nothing sent for a chunk of nodata. It reads
    /// back with the same pixels in the same process, whose check found the prefix empty before.
    #[test]
    fn a_store_written_to_s3_holds_the_files_of_the_local_one() {
        with_bucket(|bucket| {
            let dir = tempfile::tempdir().unwrap();
            let mut n = 0;
            for (format, shard) in [("ZARR_V2", ""), ("ZARR_V3", ""), ("ZARR_V3", "32")] {
                for compress in ["NONE", "ZSTD", "BLOSC"] {
                    for (bands, block) in [(1, "16,16"), (3, "1,16,16")] {
                        for (convention, layout, levels) in [
                            ("GDAL", "GDAL", "NONE"),
                            ("CF", "GDAL", "2,4"),
                            ("SPATIAL_PROJ", "LEVEL_GROUPS", "NONE"),
                            ("SPATIAL_PROJ", "LEVEL_GROUPS", "2,4"),
                        ] {
                            let o = options(&[
                                ("FORMAT", format),
                                ("SHARD_SIZE", shard),
                                ("COMPRESS", compress),
                                ("BLOCKSIZE", block),
                                ("GEOREFERENCING_CONVENTION", convention),
                                ("MULTISCALES_LAYOUT", layout),
                                ("OVERVIEW_LEVELS", levels),
                                ("OVERVIEW_RESAMPLING", "AVERAGE"),
                            ]);
                            let what = format!("{format} {shard} {compress} {bands} {convention} {layout} {levels}");
                            let source = raster(bands);
                            let local = dir.path().join(format!("{n}/dem.zarr"));
                            std::fs::create_dir(local.parent().unwrap()).unwrap();
                            crate::write_raster_dataset(&source, local.to_str().unwrap(), &o).unwrap();
                            for blocks in [false, true] {
                                n += 1;
                                let url = format!("s3://bucket/a b/{n}/dem.zarr");
                                if blocks {
                                    let w = ZarrWriter::create(&url, &source, &o).unwrap();
                                    let [_, rows, _] = w.block_shape();
                                    let v = samples(&source);
                                    for y in (0..50).step_by(rows) {
                                        let h = rows.min(50 - y);
                                        let data = (0..bands).flat_map(|b| v[(b * 50 + y) * 70..][..h * 70].to_vec()).collect();
                                        // From a thread without the options of this one.
                                        let write = || w.write_block([0, y, 0], [bands, h, 70], &RasterData::U16(data)).unwrap();
                                        std::thread::scope(|s| s.spawn(write).join().unwrap());
                                    }
                                    let documents = bucket.lock().unwrap().requests.iter().any(|(_, path)| is_document(path));
                                    assert!(!documents, "{what}: opened before `finish`");
                                    w.finish().unwrap();
                                } else {
                                    crate::write_raster_dataset(&source, &url, &o).unwrap();
                                }
                                let root = format!("/bucket/a%20b/{n}/dem.zarr");
                                let mut expected = Files::new();
                                files(&local, &root, &mut expected);
                                let (written, requests) = {
                                    let mut b = bucket.lock().unwrap();
                                    (b.objects.clone(), std::mem::take(&mut b.requests))
                                };
                                let written: Files = written.into_iter().filter(|(k, _)| k.starts_with(&format!("{root}/"))).collect();
                                assert_eq!(written.keys().collect::<Vec<_>>(), expected.keys().collect::<Vec<_>>(), "{what}");
                                assert!(written == expected, "{what}: other bytes");
                                // One listing, then the uploads, and the chunks overviews are computed from read back.
                                assert!(requests[0].0 == "GET" && requests[0].1.contains("list-type=2"), "{what}: {:?}", requests[0]);
                                let (sent, read): (Vec<_>, Vec<_>) = requests[1..].iter().partition(|(method, _)| method == "PUT");
                                assert_eq!(sent.len(), expected.len(), "{what}: each once");
                                assert!(read.iter().all(|(method, path)| method == "GET" && !is_document(path)), "{what}: {read:?}");
                                assert_eq!(!read.is_empty(), blocks && levels != "NONE", "{what}: {read:?}");
                                let first = requests[1..].iter().position(|(_, path)| is_document(path)).unwrap();
                                assert!(requests[1 + first..].iter().all(|(_, path)| is_document(path)), "{what}: {requests:?}");
                                let last = format!("{root}/{}", if format == "ZARR_V2" { ".zmetadata" } else { "zarr.json" });
                                assert_eq!(requests.last().unwrap().1, last, "{what}");
                                let back = crate::open_raster(&url).unwrap();
                                assert_eq!(samples(&back), samples(&source), "{what}");
                                bucket.lock().unwrap().requests.clear();
                            }
                        }
                    }
                }
            }
        });
    }

    /// A file converted to an S3 store with its overviews, through the strips `terrio convert` and `translate` write.
    #[test]
    fn a_file_is_converted_to_an_s3_store() {
        with_bucket(|_| {
            let dir = tempfile::tempdir().unwrap();
            let tif = dir.path().join("in.tif");
            crate::write_raster_dataset(&raster(3), tif.to_str().unwrap(), &Default::default()).unwrap();
            let mut source = crate::open_raster_lazy(tif.to_str().unwrap()).unwrap();
            crate::ops::translate::translate_lazy_to_file(
                &mut source,
                &Default::default(),
                crate::ops::overview::OverviewSelection::None,
                "/vsis3/bucket/out.zarr",
                &options(&[("OVERVIEW_LEVELS", "2")]),
            )
            .unwrap();
            assert_eq!(samples(&crate::open_raster("s3://bucket/out.zarr").unwrap()), samples(&raster(3)));
            let level = crate::open_raster("s3://bucket/out.zarr/ovr_2x/out").unwrap();
            assert_eq!((level.raster.cols, level.raster.rows, level.raster.bands), (35, 25, 3));
        });
    }

    /// An upload the service asks to send again is; one it refuses fails the write, which says that the
    /// objects sent are left, and the store is not one.
    #[test]
    fn uploads_are_retried_and_a_failed_store_is_left_without_its_root() {
        with_bucket(|bucket| {
            bucket.lock().unwrap().busy.insert("/bucket/busy.zarr/busy/0.1".into());
            let o = options(&[("BLOCKSIZE", "16,16")]);
            crate::write_raster_dataset(&raster(1), "s3://bucket/busy.zarr", &o).unwrap();
            assert_eq!(samples(&crate::open_raster("s3://bucket/busy.zarr").unwrap()), samples(&raster(1)));

            bucket.lock().unwrap().refused.insert("/bucket/no.zarr/no/0.1".into());
            let left = "the incomplete Zarr store s3://bucket/no.zarr was not removed: delete its objects before writing there again";
            let _ = crate::warnings::take();
            crate::write_raster_dataset(&raster(1), "s3://bucket/no.zarr", &o).unwrap_err();
            assert_eq!(crate::warnings::take(), [left]);
            crate::open_raster("s3://bucket/no.zarr").unwrap_err();
            crate::open_raster("s3://bucket/no.zarr/no").unwrap_err();
            assert!(bucket.lock().unwrap().requests.iter().all(|(method, _)| method != "DELETE"));

            // A writer dropped before `finish` says so too; one that is removed returns it.
            let writer = |url: &str| ZarrWriter::create(url, &raster(1), &o).unwrap();
            let dropped = writer("s3://bucket/dropped.zarr");
            dropped.write_block([0, 0, 0], [1, 50, 70], &raster(1).raster.data).unwrap();
            drop(dropped);
            crate::open_raster("s3://bucket/dropped.zarr").unwrap_err();
            assert_eq!(crate::warnings::take(), [left.replace("no.zarr", "dropped.zarr")]);
            let removed = writer("s3://bucket/removed.zarr");
            assert!(removed.remove().unwrap_err().to_string().contains("terrio deletes no objects"));
            drop(removed);
            assert!(crate::warnings::take().is_empty());
        });
    }

    /// Two chunks, or two shards (fewer than most machines have cores), are sent at the same time, and a
    /// finished store, which readers open, takes no more blocks.
    #[test]
    fn a_block_is_sent_several_objects_at_once_and_none_after_finish() {
        with_bucket(|bucket| {
            bucket.lock().unwrap().upload_time = std::time::Duration::from_millis(300);
            for (name, shard, block) in [("chunks", "", "32,32"), ("shards", "32", "16,16")] {
                let o = options(&[("FORMAT", "ZARR_V3"), ("SHARD_SIZE", shard), ("BLOCKSIZE", block)]);
                let w = ZarrWriter::create(&format!("s3://bucket/{name}.zarr"), &raster(1), &o).unwrap();
                bucket.lock().unwrap().uploads.1 = 0;
                let write = || w.write_block([0, 0, 0], [1, 32, 64], &RasterData::U16(vec![1; 2048]));
                write().unwrap();
                assert_eq!(bucket.lock().unwrap().uploads.1, 2, "{name}");
                w.finish().unwrap();
                let sent = bucket.lock().unwrap().requests.len();
                assert!(write().unwrap_err().to_string().contains("once `finish` was called"), "{name}");
                assert_eq!(bucket.lock().unwrap().requests.len(), sent, "{name}");
            }
        });
    }

    /// `finish` called while another thread writes a block waits for it, and one that failed takes no more
    /// blocks (a document it sent may open the store) but can be called again.
    #[test]
    fn finish_sends_the_documents_after_the_blocks_being_written() {
        with_bucket(|bucket| {
            bucket.lock().unwrap().upload_time = std::time::Duration::from_millis(300);
            let w = ZarrWriter::create("s3://bucket/dem.zarr", &raster(1), &options(&[("BLOCKSIZE", "16,16")])).unwrap();
            let write = || w.write_block([0, 0, 0], [1, 50, 70], &raster(1).raster.data);
            bucket.lock().unwrap().requests.clear();
            bucket.lock().unwrap().refused.insert("/bucket/dem.zarr/.zgroup".into());
            std::thread::scope(|s| {
                let block = s.spawn(write);
                while bucket.lock().unwrap().uploads.0 == 0 {
                    std::thread::yield_now();
                }
                w.finish().unwrap_err();
                block.join().unwrap().unwrap();
            });
            write().unwrap_err();
            bucket.lock().unwrap().refused.clear();
            w.finish().unwrap();
            let b = std::mem::take(&mut bucket.lock().unwrap().requests);
            let first = b.iter().position(|(_, path)| is_document(path)).unwrap();
            assert!(b[first..].iter().all(|(_, path)| is_document(path)), "{b:?}");
            assert_eq!(samples(&crate::open_raster("s3://bucket/dem.zarr").unwrap()), samples(&raster(1)));
        });
    }

    /// A chunk written again with only nodata reads as nodata: the object sent before is deleted.
    #[test]
    fn a_chunk_written_again_with_nodata_is_deleted() {
        with_bucket(|bucket| {
            for (format, shard, name) in [("ZARR_V2", "", "v2"), ("ZARR_V3", "", "v3"), ("ZARR_V3", "32", "sharded")] {
                let o = options(&[("FORMAT", format), ("SHARD_SIZE", shard), ("BLOCKSIZE", "16,16")]);
                let url = format!("s3://bucket/{name}.zarr");
                let w = ZarrWriter::create(&url, &raster(1), &o).unwrap();
                w.write_block([0, 0, 0], [1, 50, 70], &raster(1).raster.data).unwrap();
                w.write_block([0, 32, 64], [1, 18, 6], &RasterData::U16(vec![0; 108])).unwrap();
                w.finish().unwrap();
                let mut expected = samples(&raster(1));
                (32..50).for_each(|y| expected[y * 70 + 64..(y + 1) * 70].fill(0));
                assert_eq!(samples(&crate::open_raster(&url).unwrap()), expected, "{name}");
                assert!(bucket.lock().unwrap().requests.iter().any(|(method, _)| method == "DELETE"), "{name}");
                bucket.lock().unwrap().requests.clear();
            }
        });
    }

    /// Refused before anything is sent: a prefix that holds objects, and one that cannot be listed.
    #[test]
    fn a_store_is_written_only_to_an_empty_prefix() {
        with_bucket(|bucket| {
            bucket.lock().unwrap().objects.insert("/bucket/full.zarr/c/0/0".into(), vec![1]);
            let refused = |url: &str, o: &RasterWriteOptions, reason: &str| {
                for error in [crate::write_raster_dataset(&raster(1), url, o).err(), ZarrWriter::create(url, &raster(1), o).err()] {
                    let error = error.unwrap().to_string();
                    assert!(error.contains(reason), "{error}");
                }
            };
            refused("s3://bucket/full.zarr", &options(&[]), "s3://bucket/full.zarr already exists");
            bucket.lock().unwrap().unlisted = true;
            refused("s3://bucket/new.zarr", &options(&[]), "cannot be listed");
            assert!(bucket.lock().unwrap().requests.iter().all(|(method, _)| method == "GET"));
            assert!(crate::warnings::take().iter().all(|w| !w.contains("not removed")));
        });
    }

    /// An Azure store's objects keep the SAS token after their names, and messages leave it out. Names
    /// terrio does not write to are no remote place.
    #[test]
    fn places_are_joined_before_the_query_and_shown_without_it() {
        let sas = [("AZURE_STORAGE_ACCOUNT", "account"), ("AZURE_STORAGE_SAS_TOKEN", "sv=1&sig=SECRET")];
        crate::config::with_options(&sas, || {
            let place = Destination::new(Path::new("az://container/dir/x.zarr"));
            assert_eq!(place.array_name(), "x");
            let Destination::Remote { node, .. } = place.join("x").unwrap().join("c/0/1").unwrap() else { panic!("{place:?}") };
            let url = "https://account.blob.core.windows.net/container/dir/x.zarr/x/c/0/1";
            assert_eq!(node, Node::Url { base: url.into(), query: "sv=1&sig=SECRET".into() });
            assert_eq!(node.shown(), url);
            assert!(!format!("{place:?}").contains("SECRET"));
            let encoded = Path::new("https://account.blob.core.windows.net/container/my%20dem.zarr");
            assert_eq!(Destination::new(encoded).array_name(), "my dem");
            assert_eq!(Destination::new(Path::new("s3://bucket/a/...zarr")).array_name(), "data");
        });
        for name in [
            "x.zarr",
            "/vsimem/x.zarr",
            "gs://bucket/x.zarr",
            "https://example.com/x.zarr",
            "s3://user:SECRET@bucket/x.zarr",
            "s3://bucket/x.zarr?X-Amz-Signature=SECRET",
            "s3://bucket/x.zip!y.zarr",
            "/vsizip//vsis3/bucket/x.zip/y.zarr",
            "S3://bucket/x.zarr",
            "s3://bucket/a/../x.zarr",
            "/vsis3/bucket/./x.zarr",
            "https://account.blob.core.windows.net/container/a/%2e%2e/x.zarr",
            "https://account.blob.core.windows.net/container/x.zarr#part",
            "https://account.blob.core.windows.net/container/x.zarr?sig=SECRET#part",
            "https://user:SECRET@account.blob.core.windows.net/container/x.zarr",
            "https://account.blob.core.windows.net/container/x%3Fy.zarr",
            "https://account.blob.core.windows.net/container/x%23y.zarr",
            "http://account.blob.core.windows.net/container/x.zarr?sig=SECRET",
        ] {
            assert!(!Destination::new(Path::new(name)).is_remote(), "{name}");
        }
    }

    /// A copy to a remote location from a source that is not local goes through a temporary file in
    /// the directory `TERRIO_TMPDIR` names, not the system's (a server whose `/tmp` is memory).
    #[test]
    fn a_copy_to_a_remote_location_spools_in_the_configured_directory() {
        with_bucket(|bucket| {
            crate::memfs::write(Path::new("/vsimem/spool-dir-source.bin"), b"spooled bytes").unwrap();
            let copy = || crate::vsi::copy("/vsimem/spool-dir-source.bin", "s3://bucket/copied.bin", &Default::default());
            let spool = tempfile::tempdir().unwrap();
            let missing = spool.path().join("missing");
            // A directory that does not exist fails the copy, naming it (the system's would not).
            let error = crate::config::with_options(&[("TERRIO_TMPDIR", missing.to_str().unwrap())], copy).unwrap_err();
            assert!(error.to_string().contains("missing"), "{error}");
            assert!(bucket.lock().unwrap().objects.is_empty());
            // One that exists is used, and the file is gone once the copy is.
            std::fs::create_dir(&missing).unwrap();
            crate::config::with_options(&[("TERRIO_TMPDIR", missing.to_str().unwrap())], copy).unwrap();
            assert_eq!(bucket.lock().unwrap().objects["/bucket/copied.bin"], b"spooled bytes");
            assert_eq!(std::fs::read_dir(&missing).unwrap().count(), 0);
        });
    }
}
