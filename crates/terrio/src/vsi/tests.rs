use super::*;
use std::fs;

/// `t/x.txt`, `t/a/y.txt`, `t/a/b/z.txt` under a temporary directory.
fn tree() -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let t = tmp.path().join("t");
    fs::create_dir_all(t.join("a/b")).unwrap();
    fs::write(t.join("x.txt"), "hello\n").unwrap();
    fs::write(t.join("a/y.txt"), "abc\n").unwrap();
    fs::write(t.join("a/b/z.txt"), "z\n").unwrap();
    (tmp, t)
}

fn names(entries: &[Entry]) -> Vec<String> {
    entries.iter().map(|e| e.name.clone()).collect()
}

/// Whether a move was refused for putting a directory where a file or link is.
fn refused_onto_file(r: Result<Report>) -> bool {
    matches!(r, Err(Error::InvalidArgument(m)) if m.contains("with a directory"))
}

fn s(p: &Path) -> String {
    p.display().to_string()
}

fn files_below(dir: &Path) -> Vec<String> {
    let entries = list(&s(dir), &ListOptions { recursive: true, ..Default::default() }).unwrap();
    entries.into_iter().filter(|e| !e.is_dir()).map(|e| e.name).collect()
}

#[test]
fn lists_local_directories() {
    let (_tmp, t) = tree();
    assert_eq!(names(&list(&s(&t), &ListOptions::default()).unwrap()), ["a", "x.txt"]);
    let all = list(&s(&t), &ListOptions { recursive: true, ..Default::default() }).unwrap();
    assert_eq!(names(&all), ["a", "a/b", "a/b/z.txt", "a/y.txt", "x.txt"]);
    let x = all.iter().find(|e| e.name == "x.txt").unwrap();
    assert_eq!((x.kind, x.size), (EntryKind::File, Some(6)));
    assert!(x.modified.is_some());
    assert_eq!(x.long_line().split_whitespace().nth(4), Some("6"));
    let depth1 = list(&s(&t), &ListOptions { recursive: true, depth: Some(1), ..Default::default() }).unwrap();
    assert_eq!(names(&depth1), ["a", "x.txt"]);
    let depth2 = list(&s(&t), &ListOptions { recursive: true, depth: Some(2), ..Default::default() }).unwrap();
    assert_eq!(names(&depth2), ["a", "a/b", "a/y.txt", "x.txt"]);
    let abs = list(&s(&t), &ListOptions { absolute: true, ..Default::default() }).unwrap();
    assert_eq!(abs[1].name, s(&std::path::absolute(t.join("x.txt")).unwrap()));
    // A file lists as itself.
    let file = list(&s(&t.join("x.txt")), &ListOptions::default()).unwrap();
    assert_eq!(names(&file), [s(&t.join("x.txt"))]);
    assert!(list(&s(&t.join("missing")), &ListOptions::default()).unwrap_err().to_string().contains("does not exist"));
}

#[test]
fn formats_times_as_gdal() {
    assert_eq!(format_time(0), "1970-01-01 00:00:00Z");
    assert_eq!(format_time(1_704_073_347), "2024-01-01 01:42:27Z");
    assert_eq!(crate::civil_time::unix_seconds(2024, 1, 1, 1, 42, 27), 1_704_073_347);
    let e = Entry { name: "a".into(), kind: EntryKind::Directory, size: Some(80), modified: Some(0), permissions: None, etag: None };
    assert_eq!(e.long_line(), "d--------- 1 unknown unknown           80 1970-01-01 00:00 a");
    let undated = Entry { modified: None, ..e };
    assert_eq!(undated.long_line(), format!("d--------- 1 unknown unknown           80 {:<16} a", "-"));
}

#[test]
fn copies_files_and_trees_as_gdal() {
    let (tmp, t) = tree();
    // A directory needs the recursive option.
    let o1 = tmp.path().join("o1");
    assert!(copy(&s(&t), &s(&o1), &CopyOptions::default()).is_err());
    // To a new name: the tree becomes it.
    let r = copy(&s(&t), &s(&o1), &CopyOptions { recursive: true, ..Default::default() }).unwrap();
    assert_eq!((r.copied, r.bytes), (3, 6 + 4 + 2));
    assert_eq!(files_below(&o1), ["a/b/z.txt", "a/y.txt", "x.txt"]);
    // Into an existing directory: below it, by name.
    let o2 = tmp.path().join("o2");
    fs::create_dir(&o2).unwrap();
    copy(&s(&t), &s(&o2), &CopyOptions { recursive: true, ..Default::default() }).unwrap();
    assert_eq!(files_below(&o2), ["t/a/b/z.txt", "t/a/y.txt", "t/x.txt"]);
    copy(&s(&t.join("x.txt")), &s(&o2), &CopyOptions::default()).unwrap();
    assert_eq!(fs::read_to_string(o2.join("x.txt")).unwrap(), "hello\n");
    copy(&s(&t.join("x.txt")), &s(&tmp.path().join("o4.txt")), &CopyOptions::default()).unwrap();
    assert!(tmp.path().join("o4.txt").is_file());
    // Not into itself, not onto itself.
    assert!(copy(&s(&t), &s(&t.join("a")), &CopyOptions { recursive: true, ..Default::default() }).is_err());
    assert!(copy(&s(&t.join("x.txt")), &s(&t.join("x.txt")), &CopyOptions::default()).is_err());
    assert_eq!(fs::read_to_string(t.join("x.txt")).unwrap(), "hello\n");
}

#[cfg(unix)]
#[test]
fn copy_failures_leave_the_target_and_skip_errors() {
    use std::os::unix::fs::PermissionsExt;
    let (tmp, t) = tree();
    let unreadable = t.join("a/secret.txt");
    fs::write(&unreadable, "s").unwrap();
    fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read(&unreadable).is_ok() {
        return; // Running as root: permissions are not enforced.
    }
    let out = tmp.path().join("out");
    assert!(copy(&s(&t), &s(&out), &CopyOptions { recursive: true, ..Default::default() }).is_err());
    let r = copy(&s(&t), &s(&out), &CopyOptions { recursive: true, skip_errors: true }).unwrap();
    assert_eq!(r.copied, 3);
    assert_eq!(r.errors.len(), 1, "{r:?}");
    // No partial file nor temporary file left for the failed one.
    assert!(!out.join("a/secret.txt").exists());
    assert!(fs::read_dir(out.join("a")).unwrap().all(|e| !e.unwrap().file_name().to_string_lossy().contains("terrio-partial")));
    // An existing target is kept when its replacement fails.
    fs::write(out.join("a/secret.txt"), "old").unwrap();
    assert!(copy(&s(&unreadable), &s(&out.join("a/secret.txt")), &CopyOptions::default()).is_err());
    assert_eq!(fs::read_to_string(out.join("a/secret.txt")).unwrap(), "old");
    fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o600)).unwrap();
}

#[test]
fn deletes_only_below_the_path() {
    let (tmp, t) = tree();
    // Siblings sharing the name as a prefix.
    let sibling = tmp.path().join("t2");
    fs::create_dir(&sibling).unwrap();
    fs::write(sibling.join("keep.txt"), "k").unwrap();
    fs::write(tmp.path().join("t.txt"), "k").unwrap();
    // A directory needs the recursive option, and is left intact without it.
    assert!(delete(&s(&t), false).is_err());
    assert!(t.join("a/b/z.txt").exists());
    let r = delete(&s(&t), true).unwrap();
    assert_eq!(r.deleted, 6);
    assert!(!t.exists());
    assert!(sibling.join("keep.txt").exists() && tmp.path().join("t.txt").exists());
    assert!(delete(&s(&t), true).unwrap_err().to_string().contains("does not exist"));
}

#[cfg(unix)]
#[test]
fn recursive_delete_does_not_follow_links() {
    let (tmp, t) = tree();
    let outside = tmp.path().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("precious.txt"), "p").unwrap();
    std::os::unix::fs::symlink(&outside, t.join("a/link")).unwrap();
    std::os::unix::fs::symlink(outside.join("precious.txt"), t.join("file_link")).unwrap();
    // Listing shows the links without descending into them.
    let all = names(&list(&s(&t), &ListOptions { recursive: true, ..Default::default() }).unwrap());
    assert!(all.contains(&"a/link".to_string()) && !all.iter().any(|n| n.contains("precious")), "{all:?}");
    delete(&s(&t), true).unwrap();
    assert!(!t.exists());
    assert_eq!(fs::read_to_string(outside.join("precious.txt")).unwrap(), "p");
    // A link given as the path: the link is deleted, not its target.
    std::os::unix::fs::symlink(&outside, tmp.path().join("l")).unwrap();
    delete(&s(&tmp.path().join("l")), true).unwrap();
    assert!(outside.join("precious.txt").exists());
}

#[test]
fn refuses_dangerous_targets() {
    for p in ["", "  ", "/", ".", "..", "/vsimem", "/vsimem/", "s3://bucket", "/vsis3/bucket/", "/vsizip/a.zip/x"] {
        let r = Node::parse(p).and_then(|n| check_deletable(p, &n, "delete"));
        assert!(r.is_err(), "'{p}' was accepted");
    }
    // The current directory and its parents, given absolutely.
    let cwd = std::env::current_dir().unwrap();
    for p in [cwd.clone(), cwd.parent().unwrap().to_path_buf()] {
        let n = Node::Local(p.clone());
        assert!(check_deletable(&s(&p), &n, "delete").is_err(), "{}", p.display());
    }
    if let Some(home) = std::env::var_os("HOME") {
        let home = s(Path::new(&home));
        assert!(check_deletable(&home, &Node::parse(&home).unwrap(), "delete").is_err());
    }
    #[cfg(remote)]
    {
        for p in ["https://example.com/a.tif", "/vsicurl/https://example.com/dir", "gs://bucket/key"] {
            assert!(check_deletable(p, &Node::parse(p).unwrap(), "delete").is_err(), "{p}");
        }
        assert!(check_deletable("az://account/container", &Node::parse("az://account/container").unwrap(), "delete").is_err());
        assert!(check_deletable("s3://bucket/key", &Node::parse("s3://bucket/key").unwrap(), "delete").is_ok());
    }
    assert!(delete("", true).is_err());
}

#[test]
fn moves_and_syncs_as_gdal() {
    let (tmp, t) = tree();
    let m1 = tmp.path().join("m1");
    copy(&s(&t), &s(&m1), &CopyOptions { recursive: true, ..Default::default() }).unwrap();
    let m2 = tmp.path().join("m2");
    fs::create_dir(&m2).unwrap();
    rename(&s(&m1), &s(&m2)).unwrap();
    assert!(!m1.exists());
    assert_eq!(files_below(&m2), ["m1/a/b/z.txt", "m1/a/y.txt", "m1/x.txt"]);
    rename(&s(&m2.join("m1/x.txt")), &s(&tmp.path().join("m3.txt"))).unwrap();
    assert!(tmp.path().join("m3.txt").is_file() && !m2.join("m1/x.txt").exists());
    assert!(rename(&s(&m2), &s(&m2.join("m1"))).is_err());
    // Not into itself through a target whose parents do not exist yet (nothing moved or lost).
    assert!(rename(&s(&m2), &s(&m2.join("new/deeper/still"))).is_err());
    assert!(copy(&s(&m2), &s(&m2.join("new/deeper")), &CopyOptions { recursive: true, ..Default::default() }).is_err());
    assert_eq!(files_below(&m2), ["m1/a/b/z.txt", "m1/a/y.txt"]);
    // A rename failing for another reason than crossing file systems is reported, not turned
    // into a copy and a deletion.
    let dir_target = tmp.path().join("occupied");
    fs::create_dir_all(dir_target.join("inner")).unwrap();
    fs::write(dir_target.join("inner/keep"), "k").unwrap();
    assert!(refused_onto_file(rename(&s(&m2.join("m1")), &s(&dir_target.join("inner/keep")))));
    assert!(m2.join("m1/a/y.txt").exists() && dir_target.join("inner/keep").exists());
    // Nor onto a link that does not resolve, which a stat of the target does not see.
    #[cfg(unix)]
    {
        let dangling = tmp.path().join("dangling");
        std::os::unix::fs::symlink(tmp.path().join("nowhere"), &dangling).unwrap();
        assert!(refused_onto_file(rename(&s(&m2.join("m1")), &s(&dangling))));
        assert!(m2.join("m1/a/y.txt").exists() && dangling.symlink_metadata().unwrap().file_type().is_symlink());
    }

    // Without a trailing slash, the directory itself; with one, its contents.
    let s1 = tmp.path().join("s1");
    let r = sync(&s(&t), &s(&s1), &SyncOptions::default()).unwrap();
    assert_eq!(r.copied, 1);
    assert_eq!(names(&list(&s(&s1), &ListOptions { recursive: true, ..Default::default() }).unwrap()), ["t", "t/a", "t/x.txt"]);
    let s3 = tmp.path().join("s3");
    let r = sync(&format!("{}/", s(&t)), &s(&s3), &SyncOptions { recursive: true, ..Default::default() }).unwrap();
    assert_eq!((r.copied, r.unchanged), (3, 0));
    assert_eq!(files_below(&s3), ["a/b/z.txt", "a/y.txt", "x.txt"]);
    // Again: nothing to copy; with overwrite, everything.
    let r = sync(&format!("{}/", s(&t)), &s(&s3), &SyncOptions { recursive: true, ..Default::default() }).unwrap();
    assert_eq!((r.copied, r.unchanged), (0, 3));
    let r = sync(&format!("{}/", s(&t)), &s(&s3), &SyncOptions { recursive: true, strategy: SyncStrategy::Overwrite }).unwrap();
    assert_eq!(r.copied, 3);
    // A changed size is copied; extra target files are kept.
    fs::write(t.join("a/y.txt"), "abcdef\n").unwrap();
    fs::write(s3.join("extra.txt"), "e").unwrap();
    let r = sync(&format!("{}/", s(&t)), &s(&s3), &SyncOptions { recursive: true, strategy: SyncStrategy::ETag }).unwrap();
    assert_eq!((r.copied, r.unchanged), (1, 2));
    assert_eq!(fs::read_to_string(s3.join("a/y.txt")).unwrap(), "abcdef\n");
    assert!(s3.join("extra.txt").exists());
    assert!("bogus".parse::<SyncStrategy>().is_err());
    assert_eq!("etag".parse::<SyncStrategy>().unwrap(), SyncStrategy::ETag);
}

#[test]
fn memory_files() {
    write("/vsimem/vsi_test/a/b.txt", b"bee").unwrap();
    write("/vsimem/vsi_test/c.txt", b"sea").unwrap();
    let all = list("/vsimem/vsi_test", &ListOptions { recursive: true, ..Default::default() }).unwrap();
    assert_eq!(names(&all), ["a", "a/b.txt", "c.txt"]);
    copy("/vsimem/vsi_test", "/vsimem/vsi_test2", &CopyOptions { recursive: true, ..Default::default() }).unwrap();
    assert_eq!(read("/vsimem/vsi_test2/a/b.txt").unwrap(), b"bee");
    rename("/vsimem/vsi_test2/c.txt", "/vsimem/vsi_test2/d.txt").unwrap();
    assert!(stat("/vsimem/vsi_test2/c.txt").unwrap().is_none());
    assert_eq!(delete("/vsimem/vsi_test2", true).unwrap().deleted, 2);
    assert!(stat("/vsimem/vsi_test2").unwrap().is_none());
    assert!(stat("/vsimem/vsi_test/a").unwrap().unwrap().is_dir());
    // A directory is not moved onto a file, here no more than on a local disk.
    assert!(refused_onto_file(rename("/vsimem/vsi_test/a", "/vsimem/vsi_test/c.txt")));
    assert_eq!(read("/vsimem/vsi_test/c.txt").unwrap(), b"sea");
    assert_eq!(read("/vsimem/vsi_test/a/b.txt").unwrap(), b"bee");
    delete("/vsimem/vsi_test", true).unwrap();
}

#[test]
fn lists_and_extracts_archives() {
    let (tmp, t) = tree();
    let zip_path = tmp.path().join("t.zip");
    {
        let mut zip = zip::ZipWriter::new(fs::File::create(&zip_path).unwrap());
        let opts = zip::write::SimpleFileOptions::default();
        zip.add_directory("a/", opts).unwrap();
        zip.start_file("x.txt", opts).unwrap();
        zip.write_all(b"hello\n").unwrap();
        // No explicit entry for `a/b/`: implied.
        zip.start_file("a/b/z.txt", opts).unwrap();
        zip.write_all(b"z\n").unwrap();
        zip.finish().unwrap();
    }
    let root = format!("/vsizip/{}", s(&zip_path));
    let all = list(&root, &ListOptions { recursive: true, ..Default::default() }).unwrap();
    assert_eq!(names(&all), ["a", "a/b", "a/b/z.txt", "x.txt"]);
    assert_eq!(all[2].size, Some(2));
    assert_eq!(names(&list(&format!("{root}/a"), &ListOptions::default()).unwrap()), ["b"]);
    assert_eq!(read(&format!("{root}/a/b/z.txt")).unwrap(), b"z\n");
    let out = tmp.path().join("unzipped");
    copy(&root, &s(&out), &CopyOptions { recursive: true, ..Default::default() }).unwrap();
    assert_eq!(files_below(&out), ["a/b/z.txt", "x.txt"]);
    // Read only.
    assert!(delete(&format!("{root}/x.txt"), false).is_err());
    assert!(copy(&s(&t.join("x.txt")), &format!("{root}/new.txt"), &CopyOptions::default()).is_err());
    assert!(zip_path.is_file());

    #[cfg(not(target_family = "wasm"))]
    {
        let tar_path = tmp.path().join("t.tar");
        let mut builder = tar::Builder::new(fs::File::create(&tar_path).unwrap());
        builder.append_dir_all("./", &t).unwrap();
        builder.finish().unwrap();
        drop(builder);
        let root = format!("/vsitar/{}", s(&tar_path));
        let all = list(&root, &ListOptions { recursive: true, ..Default::default() }).unwrap();
        assert_eq!(names(&all), ["a", "a/b", "a/b/z.txt", "a/y.txt", "x.txt"]);
        assert_eq!(read(&format!("{root}/a/y.txt")).unwrap(), b"abc\n");
        let gz_path = tmp.path().join("t.tar.gz");
        let mut gz = flate2::write::GzEncoder::new(fs::File::create(&gz_path).unwrap(), flate2::Compression::fast());
        gz.write_all(&fs::read(&tar_path).unwrap()).unwrap();
        gz.finish().unwrap();
        let root = format!("/vsitar/{}", s(&gz_path));
        assert_eq!(names(&list(&root, &ListOptions { recursive: true, ..Default::default() }).unwrap()).len(), 5);
        assert_eq!(read(&format!("{root}/a/b/z.txt")).unwrap(), b"z\n");
        let extracted = tmp.path().join("extracted-gzip");
        assert_eq!(copy(&root, &s(&extracted), &CopyOptions { recursive: true, ..Default::default() }).unwrap().copied, 3);
        assert_eq!(fs::read(extracted.join("a/b/z.txt")).unwrap(), b"z\n");
    }
}

#[test]
fn parses_locations() {
    assert_eq!(Node::parse("/vsimem//a/./b/").unwrap(), Node::Mem("/vsimem/a/b".into()));
    assert_eq!(
        Node::parse("/vsizip/{d/a.zip}/x/y").unwrap(),
        Node::Archive { archive: Box::new(Node::Local("d/a.zip".into())), kind: ArchiveKind::Zip, inner: "x/y".into() }
    );
    assert!(matches!(Node::parse("/vsitar/a.tgz").unwrap(), Node::Archive { kind: ArchiveKind::TarGz, .. }));
    assert_eq!(Node::parse("/vsis3/b/k/").unwrap(), Node::S3 { bucket: "b".into(), key: "k".into() });
    assert_eq!(Node::parse("https://h.org/d/?sig=1").unwrap(), Node::Url { base: "https://h.org/d".into(), query: "sig=1".into() });
    // A plain zip path is the file itself.
    assert_eq!(Node::parse("a.zip").unwrap(), Node::Local("a.zip".into()));
    assert!(Node::parse("/vsigzip/a.gz").is_err());
    assert_eq!(Node::parse("s3://b").unwrap().join("x").unwrap().join("y").unwrap(), Node::S3 { bucket: "b".into(), key: "x/y".into() });
    assert!(matches!(Node::parse("/vsisubfile/0_4,a.bin").unwrap().join("x"), Err(Error::Unsupported(_))));
}

/// Catches an S3 object or directory whose key holds a `?` named, in an error or a copy report's
/// entry, with what follows the `?`, which terrio's other messages leave out of its name, while
/// operational dataset paths (`child`, `sibling`) still preserve the full S3 key for I/O.
#[test]
fn s3_nodes_are_named_without_what_follows_a_query_in_their_key() {
    let node = |key: &str| Node::S3 { bucket: "bucket".into(), key: key.into() };
    assert_eq!(display_node(&node("dir?X-Amz-Signature=FAKE/sub")), "s3://bucket/dir?<redacted>");
    assert_eq!(display_node(&node("dir/a b.tif")), "s3://bucket/dir/a b.tif");
    assert_eq!(dataset::child("s3://bucket/dir?v=1", "zarr.json").unwrap(), "s3://bucket/dir?v=1/zarr.json");
    assert_eq!(dataset::sibling("s3://bucket/dir?v=1/a.tif", "a.tfw").unwrap(), "s3://bucket/dir?v=1/a.tfw");
}

#[cfg(unix)]
#[test]
fn portable_moves_refuse_links_and_non_utf8_without_deleting_source() {
    use std::os::unix::{ffi::OsStringExt, fs::symlink};
    let (tmp, source) = tree();
    symlink(source.join("a"), source.join("link")).unwrap();
    assert!(rename(&s(&source), "/vsimem/refused-link-move").is_err());
    assert!(source.join("a/y.txt").exists());
    fs::remove_file(source.join("link")).unwrap();
    let odd = source.join(std::ffi::OsString::from_vec(vec![0xff]));
    // APFS/HFS+ may reject these names; keep other Unix checks unconditional.
    if fs::write(&odd, "keep").is_ok() {
        assert!(list(&s(&source), &ListOptions { recursive: true, ..Default::default() }).is_err());
        assert!(rename(&s(&source), "/vsimem/refused-name-move").is_err());
        assert_eq!(fs::read(odd).unwrap(), b"keep");
    }
    let alias = tmp.path().join("home-link");
    symlink(std::env::current_dir().unwrap(), &alias).unwrap();
    delete(&s(&alias), false).unwrap();
    assert!(std::env::current_dir().unwrap().exists());
}

#[cfg(remote)]
#[test]
fn failing_operation_drops_html_listing_cache() {
    HTML_PAGE.with(|page| *page.borrow_mut() = Some(("https://example.test/stale".into(), Some(Vec::new()))));
    assert!(copy("/vsimem/no-such-source-cache-test", "/vsimem/cache-output", &Default::default()).is_err());
    assert!(HTML_PAGE.with(|page| page.borrow().is_none()));
}

#[cfg(unix)]
#[test]
fn atomic_copy_follows_destination_links_keeps_modes_and_handles_long_names() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let tmp = tempfile::tempdir().unwrap();
    let input = tmp.path().join("input");
    fs::write(&input, "new").unwrap();
    let output = tmp.path().join("output");
    fs::write(&output, "old").unwrap();
    fs::set_permissions(&output, fs::Permissions::from_mode(0o640)).unwrap();
    let link = tmp.path().join("link");
    symlink(&output, &link).unwrap();
    copy(&s(&input), &s(&link), &Default::default()).unwrap();
    assert!(fs::symlink_metadata(link).unwrap().file_type().is_symlink());
    assert_eq!(fs::read(&output).unwrap(), b"new");
    assert_eq!(fs::metadata(output).unwrap().permissions().mode() & 0o777, 0o640);
    let long = tmp.path().join("x".repeat(250));
    copy(&s(&input), &s(&long), &Default::default()).unwrap();
    assert_eq!(fs::read(long).unwrap(), b"new");
}

/// While it is written, the new version of a file is closed to others, whatever the old one's mode;
/// it gets that mode at the end. A new file has the usual permissions throughout.
#[cfg(unix)]
#[test]
fn a_file_is_private_while_it_replaces_another() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let mode = |m: fs::Metadata| m.permissions().mode() & 0o777;
    let usual = tmp.path().join("usual");
    fs::write(&usual, "").unwrap();
    let usual = mode(fs::metadata(usual).unwrap());
    let path = tmp.path().join("out");
    for (old, during, after) in
        [(None, usual, usual), (Some(0o600), 0o600, 0o600), (Some(0o640), 0o600, 0o640), (Some(0o666), 0o600, 0o666)]
    {
        let _ = fs::remove_file(&path);
        if let Some(old) = old {
            fs::write(&path, "old").unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(old)).unwrap();
        }
        super::write_local_atomic(&path, |file| {
            assert_eq!(mode(file.metadata()?), during, "{old:?}: while written");
            Ok(std::io::Write::write_all(file, b"new")?)
        })
        .unwrap();
        assert_eq!((fs::read(&path).unwrap(), mode(fs::metadata(&path).unwrap())), (b"new".to_vec(), after), "{old:?}");
    }
}

#[cfg(not(target_family = "wasm"))]
#[test]
fn tar_tree_extraction_reads_the_archive_once() {
    use std::io::{Cursor, Read};
    struct Counted {
        inner: Cursor<Vec<u8>>,
        bytes: usize,
    }
    impl Read for Counted {
        fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
            let n = self.inner.read(out)?;
            self.bytes += n;
            Ok(n)
        }
    }
    let mut builder = tar::Builder::new(Vec::new());
    for i in 0..32 {
        let mut header = tar::Header::new_gnu();
        header.set_size(1024);
        header.set_mode(0o644);
        header.set_cksum();
        builder.append_data(&mut header, format!("files/{i}.bin"), &[i as u8; 1024][..]).unwrap();
    }
    let bytes = builder.into_inner().unwrap();
    let len = bytes.len();
    let mut reader = Counted { inner: Cursor::new(bytes), bytes: 0 };
    let tmp = tempfile::tempdir().unwrap();
    let mut report = Report::default();
    copy_tar_reader(&mut reader, "files", "files", &Node::Local(tmp.path().join("out")), false, None, &mut report).unwrap();
    assert_eq!(report.copied, 32);
    assert_eq!(report.bytes, 32 * 1024);
    assert!(reader.bytes <= len);
    assert_eq!(fs::read(tmp.path().join("out/31.bin")).unwrap(), vec![31; 1024]);
    reader.inner.set_position(0);
    reader.bytes = 0;
    let mut unchanged = Report::default();
    copy_tar_reader(
        &mut reader,
        "files",
        "files",
        &Node::Local(tmp.path().join("out")),
        false,
        Some(&SyncOptions { recursive: true, ..Default::default() }),
        &mut unchanged,
    )
    .unwrap();
    assert_eq!(unchanged.copied, 0);
    assert_eq!(unchanged.unchanged, 32);
    assert!(reader.bytes <= reader.inner.get_ref().len());
}

#[cfg(not(target_family = "wasm"))]
#[test]
fn tar_copy_reports_links_and_syncs_untimed_memory_by_content() {
    let mut builder = tar::Builder::new(Vec::new());
    let mut file = tar::Header::new_gnu();
    file.set_size(4);
    file.set_mode(0o644);
    file.set_mtime(1);
    file.set_cksum();
    builder.append_data(&mut file, "file.txt", &b"data"[..]).unwrap();
    let mut link = tar::Header::new_gnu();
    link.set_entry_type(tar::EntryType::Symlink);
    link.set_size(0);
    link.set_mode(0o777);
    link.set_mtime(1);
    builder.append_link(&mut link, "link.txt", "file.txt").unwrap();
    let bytes = builder.into_inner().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let target = Node::Local(tmp.path().join("out"));
    let mut report = Report::default();
    let error = copy_tar_reader(&mut &bytes[..], "", "t.tar", &target, false, None, &mut report).unwrap_err();
    assert!(error.to_string().contains("tar links"));
    let mut report = Report::default();
    copy_tar_reader(&mut &bytes[..], "", "t.tar", &target, true, None, &mut report).unwrap();
    assert_eq!(report.copied, 1);
    assert_eq!(report.errors.len(), 1);
    assert_eq!(report.errors[0].0, "link.txt");
    assert!(!tmp.path().join("out/link.txt").exists());

    let memory = Node::Mem(format!("/vsimem/tar-sync-{}", tmp.path().file_name().unwrap().to_string_lossy()));
    let options = SyncOptions { recursive: true, ..Default::default() };
    for (copied, unchanged) in [(1, 0), (0, 1)] {
        let mut report = Report::default();
        copy_tar_reader(&mut &bytes[..], "", "t.tar", &memory, true, Some(&options), &mut report).unwrap();
        assert_eq!((report.copied, report.unchanged), (copied, unchanged));
        assert_eq!(report.errors.len(), 1);
    }
    let Ok(Node::Mem(key)) = memory.join("file.txt") else { unreachable!() };
    crate::memfs::write(Path::new(&key), b"edit").unwrap();
    let mut report = Report::default();
    copy_tar_reader(&mut &bytes[..], "", "t.tar", &memory, true, Some(&options), &mut report).unwrap();
    assert_eq!((report.copied, report.unchanged), (1, 0));
    assert_eq!(crate::memfs::read(Path::new(&key)).unwrap(), b"data");
    let Node::Mem(root) = memory else { unreachable!() };
    delete(&root, true).unwrap();
}

#[cfg(not(target_family = "wasm"))]
#[test]
fn tar_member_metadata_stops_early_and_plain_reads_seek_over_payloads() {
    use std::io::{Cursor, Seek, SeekFrom};
    struct Counted {
        inner: Cursor<Vec<u8>>,
        bytes: usize,
    }
    impl Read for Counted {
        fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
            let n = self.inner.read(out)?;
            self.bytes += n;
            Ok(n)
        }
    }
    impl Seek for Counted {
        fn seek(&mut self, offset: SeekFrom) -> std::io::Result<u64> {
            self.inner.seek(offset)
        }
    }
    let mut builder = tar::Builder::new(Vec::new());
    for (name, bytes) in [("first.txt", vec![1; 4]), ("large.bin", vec![2; 1024 * 1024]), ("last.txt", vec![3; 4])] {
        let mut header = tar::Header::new_gnu();
        header.set_size(bytes.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder.append_data(&mut header, name, &bytes[..]).unwrap();
    }
    let mut reader = Counted { inner: Cursor::new(builder.into_inner().unwrap()), bytes: 0 };
    {
        let mut archive = tar::Archive::new(&mut reader);
        let stat = tar_stat_entries(archive.entries().unwrap(), "first.txt").unwrap().unwrap();
        assert_eq!(stat.size, Some(4));
    }
    assert_eq!(reader.bytes, 512, "metadata must stop before reading the first member's payload");
    reader.inner.set_position(0);
    reader.bytes = 0;
    let mut out = Memory::default();
    {
        let mut archive = tar::Archive::new(&mut reader);
        copy_tar_entries(archive.entries_with_seek().unwrap(), "last.txt", &mut out).unwrap();
    }
    assert_eq!(out.0, [3; 4]);
    assert!(reader.bytes < 4096, "plain tar member reads must seek over earlier payloads");
}

#[test]
fn missing_copy_destination_directory_is_named() {
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("source.txt");
    fs::write(&source, b"source").unwrap();
    let target = format!("{}/missing-output-directory/", tmp.path().display());
    let error = copy(&s(&source), &target, &CopyOptions::default()).unwrap_err();
    assert!(error.to_string().contains("missing-output-directory"));
    assert_eq!(fs::read(&source).unwrap(), b"source");
}

#[test]
fn archive_copy_refuses_parent_traversal() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("unsafe.zip");
    let mut zip = zip::ZipWriter::new(fs::File::create(&path).unwrap());
    zip.start_file("../escape.txt", zip::write::SimpleFileOptions::default()).unwrap();
    zip.write_all(b"do not write outside").unwrap();
    zip.finish().unwrap();
    let source = format!("/vsizip/{}", s(&path));
    let result = copy(&source, &s(&tmp.path().join("out")), &CopyOptions { recursive: true, ..Default::default() });
    assert!(result.is_err());
    assert!(!tmp.path().join("escape.txt").exists());
}

#[cfg(unix)]
#[test]
fn archive_extraction_does_not_follow_links_outside_output() {
    use std::os::unix::fs::symlink;
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("safe.zip");
    let mut zip = zip::ZipWriter::new(fs::File::create(&path).unwrap());
    zip.start_file("nested/file.txt", zip::write::SimpleFileOptions::default()).unwrap();
    zip.write_all(b"stay inside").unwrap();
    zip.finish().unwrap();
    let root = tmp.path().join("out");
    let outside = tmp.path().join("outside");
    fs::create_dir(&root).unwrap();
    fs::create_dir(&outside).unwrap();
    fs::create_dir(root.join("safe.zip")).unwrap();
    symlink(&outside, root.join("safe.zip/nested")).unwrap();
    let result = copy(&format!("/vsizip/{}", s(&path)), &s(&root), &CopyOptions { recursive: true, ..Default::default() });
    assert!(result.is_err());
    assert!(!outside.join("file.txt").exists());
}

#[test]
fn move_replaces_an_existing_file_as_gdal_does() {
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("source");
    let target = tmp.path().join("target");
    fs::write(&source, "new").unwrap();
    fs::write(&target, "old").unwrap();
    rename(&s(&source), &s(&target)).unwrap();
    assert!(!source.exists());
    assert_eq!(fs::read(target).unwrap(), b"new");
}

#[test]
fn object_names_encode_url_delimiters_and_windows_traversal_is_refused() {
    let node = Node::Url { base: "https://storage.googleapis.com/bucket".into(), query: String::new() };
    assert_eq!(
        node.join("x#y?a% b.tif").unwrap(),
        Node::Url { base: "https://storage.googleapis.com/bucket/x%23y%3Fa%25%20b.tif".into(), query: String::new() }
    );
    let html = Node::Url { base: "https://example.com/files".into(), query: String::new() };
    assert_eq!(html.join("a%20b.tif").unwrap(), Node::Url { base: "https://example.com/files/a%20b.tif".into(), query: String::new() });
    for name in ["..\\escape", "nested/..\\escape", "C:escape", "\\absolute"] {
        assert!(unsafe_relative(name));
    }
}

#[cfg(unix)]
#[test]
fn copying_directory_links_reports_an_error() {
    use std::os::unix::fs::symlink;
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("source");
    let outside = tmp.path().join("outside");
    fs::create_dir(&source).unwrap();
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("data.txt"), "preserve").unwrap();
    symlink(&outside, source.join("link")).unwrap();
    let out = tmp.path().join("out");
    assert!(copy(&s(&source), &s(&out), &CopyOptions { recursive: true, ..Default::default() }).is_err());
    let result = copy(&s(&source), &s(&tmp.path().join("skip")), &CopyOptions { recursive: true, skip_errors: true }).unwrap();
    assert_eq!(result.errors.len(), 1);
}

#[cfg(unix)]
#[test]
fn deleting_a_directory_symlink_with_a_trailing_slash_preserves_its_target() {
    use std::os::unix::fs::symlink;
    let tmp = tempfile::tempdir().unwrap();
    let target = tmp.path().join("target");
    fs::create_dir(&target).unwrap();
    fs::write(target.join("keep.txt"), "keep").unwrap();
    for suffix in ["/", "/."] {
        let link = tmp.path().join("link");
        symlink(&target, &link).unwrap();
        delete(&(s(&link) + suffix), true).unwrap();
        assert!(!link.exists());
        assert_eq!(fs::read(target.join("keep.txt")).unwrap(), b"keep");
    }
}

#[test]
fn credential_queries_are_redacted_in_refusals_and_public_names() {
    let path = "https://account.blob.core.windows.net/container?sig=test-signature";
    let error = delete(path, true).unwrap_err().to_string();
    assert!(!error.contains("test-signature"));
    assert!(error.contains("redacted"));
    let node = Node::parse(path).unwrap();
    assert_eq!(absolute_name(path, &node, "item.tif"), "https://account.blob.core.windows.net/container/item.tif?<redacted>");
    for url in
        ["https://storage.googleapis.com/bucket", "https://account.blob.core.windows.net/container", "https://bucket.s3.amazonaws.com/"]
    {
        assert!(listing::Api::for_url(url).is_root());
    }
}

#[test]
fn opaque_entity_tags_use_timestamp_without_hashing_local_data() {
    let mut source = super::Stat::file(4).entry("local".into());
    source.modified = Some(1);
    let mut target = super::Stat::file(4).entry("remote".into());
    target.modified = Some(2);
    target.etag = Some("0x8DAZURETAG".into());
    assert!(
        super::up_to_date(
            &super::Node::Mem("missing".into()),
            &source,
            &super::Node::Mem("also-missing".into()),
            &target,
            super::SyncStrategy::ETag
        )
        .unwrap()
    );
}

#[test]
fn local_path_edge_spaces_are_not_removed_before_deletion() {
    // Windows itself strips trailing spaces from file names, so both paths name one file there.
    #[cfg(not(windows))]
    {
        let tmp = tempfile::tempdir().unwrap();
        let plain = tmp.path().join("report.txt");
        let spaced = tmp.path().join("report.txt ");
        fs::write(&plain, b"keep").unwrap();
        fs::write(&spaced, b"remove").unwrap();
        let entry = stat(&s(&spaced)).unwrap().unwrap();
        assert_eq!(entry.name, s(&spaced));
        assert_eq!(list(&s(&spaced), &Default::default()).unwrap()[0].name, s(&spaced));
        let copied = tmp.path().join("copied.txt");
        copy(&entry.name, &s(&copied), &Default::default()).unwrap();
        assert_eq!(fs::read(copied).unwrap(), b"remove");
        delete(&entry.name, false).unwrap();
        assert!(!spaced.exists());
        assert_eq!(fs::read(plain).unwrap(), b"keep");
    }
    assert!(matches!(Node::parse(" leading.txt").unwrap(), Node::Local(p) if p == Path::new(" leading.txt")));
    assert!(Node::parse("  ").is_err());
}

#[test]
fn differing_multipart_tags_override_older_timestamps() {
    let mut source = Stat::file(4).entry("source".into());
    source.modified = Some(1);
    source.etag = Some("first-2".into());
    let mut target = Stat::file(4).entry("target".into());
    target.modified = Some(2);
    target.etag = Some("second-2".into());
    let node = Node::Mem("not-read".into());
    assert!(!up_to_date(&node, &source, &node, &target, SyncStrategy::ETag).unwrap());
    target.etag = source.etag.clone();
    assert!(up_to_date(&node, &source, &node, &target, SyncStrategy::ETag).unwrap());
}

#[test]
fn atomic_directory_move_does_not_report_inode_bytes_as_copied_data() {
    let (tmp, source) = tree();
    let target = tmp.path().join("moved");
    let report = rename(&s(&source), &s(&target)).unwrap();
    assert_eq!((report.copied, report.bytes), (0, 0));
    assert!(!source.exists());
    assert_eq!(files_below(&target), ["a/b/z.txt", "a/y.txt", "x.txt"]);
}

#[test]
fn repeated_memory_sync_skips_unchanged_content_and_detects_same_size_edits() {
    let source = "/vsimem/sync-clockless-source";
    let target = "/vsimem/sync-clockless-target";
    write(source, b"first").unwrap();
    assert_eq!(sync(source, target, &Default::default()).unwrap().copied, 1);
    assert_eq!(sync(source, target, &Default::default()).unwrap().unchanged, 1);
    write(source, b"other").unwrap();
    assert_eq!(sync(source, target, &Default::default()).unwrap().copied, 1);
    assert_eq!(read(target).unwrap(), b"other");
    delete(source, false).unwrap();
    delete(target, false).unwrap();
}

#[test]
fn memory_root_cannot_be_replaced_by_a_file() {
    for path in ["/vsimem", "/vsimem/", "/vsimem//./"] {
        assert!(write(path, b"not a root file").is_err());
        assert!(stat(path).unwrap().unwrap().is_dir());
    }
}

#[test]
fn archive_urls_keep_queries_out_of_member_paths() {
    for prefix in ["/vsizip/", "/vsitar/"] {
        let ext = if prefix == "/vsizip/" { "zip" } else { "tar.gz" };
        let url = format!("https://example.com/data.{ext}?sig=example/test&token=value");
        for (path, expected_inner) in
            [(format!("{prefix}{{/vsicurl/{url}}}/member.tif"), "member.tif"), (format!("{prefix}/vsicurl/{url}"), "")]
        {
            let Node::Archive { archive, inner, .. } = Node::parse(&path).unwrap() else { panic!("not an archive") };
            assert_eq!(
                *archive,
                Node::Url { base: format!("https://example.com/data.{ext}"), query: "sig=example/test&token=value".into() }
            );
            assert_eq!(inner, expected_inner);
            assert!(!display_node(&archive).contains("example/test"));
        }
    }
}

#[cfg(unix)]
#[test]
fn local_copy_and_sync_preserve_unix_colons_and_backslashes() {
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("source");
    fs::create_dir(&source).unwrap();
    for name in ["a:b.txt", r"a\..\b.txt"] {
        fs::write(source.join(name), name).unwrap();
    }
    for sync_mode in [false, true] {
        let dst = tmp.path().join(if sync_mode { "sync" } else { "copy" });
        if sync_mode {
            sync(&format!("{}/", s(&source)), &s(&dst), &SyncOptions { recursive: true, ..Default::default() }).unwrap();
        } else {
            copy(&s(&source), &s(&dst), &CopyOptions { recursive: true, ..Default::default() }).unwrap();
        }
        for name in ["a:b.txt", r"a\..\b.txt"] {
            assert_eq!(fs::read(dst.join(name)).unwrap(), name.as_bytes());
        }
    }
}

#[cfg(remote)]
#[test]
fn native_cloud_depth_walk_keeps_space_prefixes_raw() {
    use std::io::{BufRead, BufReader};
    for azure in [false, true] {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let mut requests = Vec::new();
            for (i, stream) in listener.incoming().take(2).enumerate() {
                let mut stream = stream.unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                requests.push(line.clone());
                loop {
                    line.clear();
                    reader.read_line(&mut line).unwrap();
                    if line == "\r\n" || line.is_empty() {
                        break;
                    }
                }
                let body = match (azure, i) {
                    (false, 0) => "<ListBucketResult><CommonPrefixes><Prefix>root/a b/</Prefix></CommonPrefixes></ListBucketResult>",
                    (false, _) => "<ListBucketResult><Contents><Key>root/a b/x.tif</Key><Size>7</Size></Contents></ListBucketResult>",
                    (true, 0) => "<EnumerationResults><Blobs><BlobPrefix><Name>root/a b/</Name></BlobPrefix></Blobs></EnumerationResults>",
                    (true, _) => {
                        "<EnumerationResults><Blobs><Blob><Name>root/a b/x.tif</Name><Properties><Content-Length>7</Content-Length></Properties></Blob></Blobs></EnumerationResults>"
                    }
                };
                write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            }
            requests
        });
        let api = if azure {
            listing::Api::Azure { base, prefix: "root/".into(), sas: "sig=example".into() }
        } else {
            listing::Api::Url { base, prefix: "root/".into() }
        };
        let entries = remote_read_dir_api(api, 2).unwrap();
        assert_eq!(names(&entries), ["a b", "a b/x.tif"]);
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests[1].contains("prefix=root%2Fa%20b%2F"), "{}", requests[1]);
        assert!(!requests[1].contains("%2520"));
        assert!(requests.iter().all(|request| request.contains("delimiter=")));
        if azure {
            assert!(requests.iter().all(|request| request.contains("sig=example")));
        }
    }
}

#[cfg(unix)]
#[test]
fn recursive_delete_keeps_outside_files_during_symlink_replacement() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    let tmp = tempfile::tempdir().unwrap();
    let outside = tmp.path().join("outside");
    fs::create_dir(&outside).unwrap();
    let sentinel = outside.join("keep");
    fs::write(&sentinel, "outside contents").unwrap();
    for index in 0..64 {
        let root = tmp.path().join(format!("root{index}"));
        let child = root.join("child");
        let parked = tmp.path().join(format!("parked{index}"));
        fs::create_dir_all(&child).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let target = outside.clone();
        let writer = std::thread::spawn(move || {
            while !flag.load(Ordering::Relaxed) {
                if fs::rename(&child, &parked).is_ok() {
                    if std::os::unix::fs::symlink(&target, &child).is_ok() {
                        let _ = fs::remove_file(&child);
                    }
                    let _ = fs::rename(&parked, &child);
                }
            }
        });
        // Concurrent mutation can make deletion fail. Neither outcome may delete outside.
        let _ = delete(&s(&root), true);
        stop.store(true, Ordering::Relaxed);
        writer.join().unwrap();
        assert_eq!(fs::read_to_string(&sentinel).unwrap(), "outside contents");
    }
}

#[cfg(remote)]
#[test]
fn nested_http_listing_failure_redacts_query_credentials() {
    use std::io::{BufRead, BufReader};
    let _cache = OperationScope::new();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/root", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        for (index, stream) in listener.incoming().take(2).enumerate() {
            let mut stream = stream.unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            loop {
                line.clear();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" || line.is_empty() {
                    break;
                }
            }
            let body = if index == 0 { "<title>Index of /root/</title><a href='sub/'>sub</a>" } else { "<html>ordinary page</html>" };
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
    });
    let error = remote_read_dir(&Node::Url { base, query: "sig=PRIVATE_TEST_SIGNATURE".into() }, 2).unwrap_err().to_string();
    server.join().unwrap();
    assert!(error.contains("not a listable directory"));
    assert!(error.contains("<redacted>"));
    assert!(!error.contains("PRIVATE_TEST_SIGNATURE"));
}

#[test]
fn html_listing_keeps_query_out_of_subdirectory_urls() {
    use std::io::{BufRead, BufReader};
    let _cache = OperationScope::new();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/root", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        let mut targets = Vec::new();
        for stream in listener.incoming().take(2) {
            let mut stream = stream.unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request = String::new();
            reader.read_line(&mut request).unwrap();
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" || line.is_empty() {
                    break;
                }
            }
            let target = request.split_whitespace().nth(1).unwrap_or("").to_string();
            let body = if target.starts_with("/root/sub/?") {
                "<title>Index of /root/sub/</title><a href='child.tif'>child.tif</a>"
            } else {
                "<title>Index of /root/</title><a href='sub/'>sub</a>"
            };
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
            targets.push(target);
        }
        targets
    });
    let entries = remote_read_dir(&Node::Url { base, query: "sig=TEST_QUERY".into() }, 2).unwrap();
    let targets = server.join().unwrap();
    assert_eq!(targets, ["/root/?sig=TEST_QUERY", "/root/sub/?sig=TEST_QUERY"]);
    assert!(names(&entries).contains(&"sub/child.tif".to_string()), "{:?}", names(&entries));
}

#[test]
fn recursive_copy_preserves_filesystem_error_kind() {
    let (tmp, source) = tree();
    let destination = tmp.path().join("out");
    fs::create_dir_all(destination.join("t/x.txt")).unwrap();
    let error = copy(&s(&source), &s(&destination), &CopyOptions { recursive: true, ..Default::default() }).unwrap_err();
    assert!(matches!(error, Error::Io(_)), "{error:?}");
    assert!(destination.join("t/x.txt").is_dir());
    assert_eq!(fs::read_to_string(source.join("x.txt")).unwrap(), "hello\n");
}

#[cfg(unix)]
#[test]
fn uploads_preserve_colons_and_remote_backslashes() {
    let (tmp, source) = tree();
    fs::write(source.join("a:b.txt"), "colon").unwrap();
    let remote = Node::S3 { bucket: "example".into(), key: "prefix".into() };
    assert!(checked_child_target(&remote, r"literal\..\name.txt", false).is_ok());
    let target = "/vsimem/terrio-vsi-upload-names";
    copy(&s(&source), target, &CopyOptions { recursive: true, ..Default::default() }).unwrap();
    assert_eq!(
        names(&list(target, &ListOptions { recursive: true, ..Default::default() }).unwrap()),
        vec!["a", "a/b", "a/b/z.txt", "a/y.txt", "a:b.txt", "x.txt"]
    );
    delete(target, true).unwrap();
    let missing_parent = source.join("missing/../nested");
    assert!(copy(&s(&source), &s(&missing_parent), &CopyOptions { recursive: true, ..Default::default() }).is_err());
    assert!(rename(&s(&source), &s(&missing_parent)).is_err());
    assert!(source.join("x.txt").exists());
    assert!(!source.join("nested").exists());
    drop(tmp);
}

#[test]
fn memory_paths_refuse_parent_segments() {
    for p in ["/vsimem/a/../b", "/vsimem/../b", "/vsimem/a/..", "/vsimem/a\\..\\b", "/vsimem/a/..\\b"] {
        assert!(Node::parse(p).is_err(), "{p}");
    }
    assert!(matches!(Node::parse("/vsimem/a/./b"), Ok(Node::Mem(k)) if k == "/vsimem/a/b"));
}

#[test]
fn mounts_are_out_of_reach_of_vsi() {
    let mount = crate::memfs::Mount::new([("a/file".to_string(), b"mounted".to_vec())]).unwrap();
    let inside = format!("{}/a/file", mount.path().display());
    // Neither written, copied over, moved, deleted nor listed through `vsi`.
    assert!(write(&inside, b"user").unwrap_err().to_string().contains("reserved"));
    assert!(delete(&mount.path().display().to_string(), true).unwrap_err().to_string().contains("reserved"));
    assert!(read(&inside).is_err());
    assert_eq!(crate::memfs::read(Path::new(&inside)).unwrap(), b"mounted");
    write("/vsimem/vsi-mounts-test/keep", b"user").unwrap();
    let names: Vec<String> =
        list("/vsimem", &ListOptions { recursive: true, ..Default::default() }).unwrap().into_iter().map(|e| e.name).collect();
    assert!(names.iter().any(|n| n == "vsi-mounts-test/keep"), "{names:?}");
    assert!(names.iter().all(|n| !n.starts_with(".terrio-mounts")), "{names:?}");
    // A user file under a name like the mounts' survives a mount being dropped.
    write("/vsimem/terrio/1/user", b"user").unwrap();
    drop(mount);
    assert_eq!(read("/vsimem/terrio/1/user").unwrap(), b"user");
    delete("/vsimem/vsi-mounts-test", true).unwrap();
    delete("/vsimem/terrio", true).unwrap();
}

#[test]
fn recursive_memory_delete_refuses_dot_segments_before_mutation() {
    let root = "/vsimem/terrio-vsi-delete-dot";
    crate::memfs::write(Path::new("/vsimem/terrio-vsi-delete-dot/safe.txt"), b"keep").unwrap();
    crate::memfs::write(Path::new("/vsimem/terrio-vsi-delete-dot/nested/../outside.txt"), b"keep").unwrap();
    assert!(delete(root, true).unwrap_err().to_string().contains("dot segments"));
    assert!(stat(&format!("{root}/safe.txt")).unwrap().is_some());
    crate::memfs::remove_file(Path::new("/vsimem/terrio-vsi-delete-dot/safe.txt"));
    crate::memfs::remove_file(Path::new("/vsimem/terrio-vsi-delete-dot/nested/../outside.txt"));
}

#[cfg(unix)]
#[test]
fn recursive_copy_reports_special_files_without_opening_them() {
    let (tmp, source) = tree();
    let pipe = source.join("pipe");
    assert!(std::process::Command::new("mkfifo").arg(&pipe).status().unwrap().success());
    let target = tmp.path().join("target");
    let report = copy(&s(&source), &s(&target), &CopyOptions { recursive: true, skip_errors: true }).unwrap();
    assert_eq!(report.copied, 3);
    assert_eq!(report.errors.len(), 1);
    assert!(report.errors[0].1.contains("regular files"));
    assert!(!target.join("pipe").exists());
    assert!(check_copy_move_source(&Node::Local(source.clone())).unwrap_err().to_string().contains("regular files"));
    assert!(source.join("x.txt").is_file());
}

#[test]
#[cfg(unix)]
fn writes_and_moves_preserve_special_destinations() {
    use std::os::unix::fs::{FileTypeExt, symlink};
    let tmp = tempfile::tempdir().unwrap();
    let pipe = tmp.path().join("pipe");
    assert!(std::process::Command::new("mkfifo").arg(&pipe).status().unwrap().success());
    let source = tmp.path().join("source");
    fs::write(&source, b"payload").unwrap();
    assert!(copy(&s(&source), &s(&pipe), &CopyOptions::default()).is_err());
    assert!(rename(&s(&source), &s(&pipe)).is_err());
    assert!(fs::metadata(&pipe).unwrap().file_type().is_fifo());
    assert_eq!(fs::read(&source).unwrap(), b"payload");
    let link = tmp.path().join("pipe-link");
    symlink(&pipe, &link).unwrap();
    assert!(copy(&s(&source), &s(&link), &CopyOptions::default()).is_err());
    assert!(fs::metadata(&pipe).unwrap().file_type().is_fifo());
    let socket = tmp.path().join("socket");
    let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    assert!(copy(&s(&source), &s(&socket), &CopyOptions::default()).is_err());
    assert!(rename(&s(&source), &s(&socket)).is_err());
    assert!(fs::metadata(&socket).unwrap().file_type().is_socket());
}

/// Runs `f` with the options set (the thread's own scope).
fn with_options<T>(options: &[(&str, &str)], f: impl FnOnce() -> T) -> T {
    crate::config::push_scope(options.iter().map(|(k, v)| (k.to_string(), Some(v.to_string()))).collect());
    let out = f();
    crate::config::pop_scope();
    out
}

/// The archive limits of a raster open hold for every function that lists or reads a zip
/// archive's members, with the raster open's messages, and a refused copy writes nothing:
/// `TERRIO_ZIP_MAX_ENTRIES` from the end record before the directory is read,
/// `TERRIO_ZIP_MAX_RATIO` and `TERRIO_ZIP_MAX_SIZE` before a member is read, and, for a copy of
/// a directory, the sizes of its members together before any is read.
#[test]
fn zip_archive_limits_hold_for_every_function() {
    let tmp = tempfile::tempdir().unwrap();
    let zip_path = tmp.path().join("t.zip");
    {
        let mut zip = zip::ZipWriter::new(fs::File::create(&zip_path).unwrap());
        let stored = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        let deflated = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        for (name, bytes, options) in [
            ("a.bin", vec![1u8; 2000], stored),
            ("b.bin", b"b".to_vec(), stored),
            ("d/c.bin", b"c".to_vec(), stored),
            ("d/z.bin", vec![0u8; 1 << 20], deflated),
        ] {
            zip.start_file(name, options).unwrap();
            zip.write_all(&bytes).unwrap();
        }
        zip.finish().unwrap();
    }
    let root = format!("/vsizip/{}", s(&zip_path));
    let raster = |path: &str| crate::vfs::resolve(path).unwrap_err().to_string();
    let out = tmp.path().join("out");
    fs::create_dir_all(&out).unwrap();
    let recursive = CopyOptions { recursive: true, ..Default::default() };
    let sync_all = SyncOptions { recursive: true, ..Default::default() };

    // Entries: every function that reads the directory, the raster open's message.
    let entries = [("TERRIO_ZIP_MAX_ENTRIES", "3")];
    let expected = with_options(&entries, || raster(&format!("{root}/a.bin")));
    assert_eq!(expected, "zip: the archive lists 4 entries, more than the 3 allowed (TERRIO_ZIP_MAX_ENTRIES)");
    with_options(&entries, || {
        assert_eq!(list(&root, &ListOptions::default()).unwrap_err().to_string(), expected);
        assert_eq!(stat(&format!("{root}/a.bin")).unwrap_err().to_string(), expected);
        assert_eq!(read(&format!("{root}/b.bin")).unwrap_err().to_string(), expected);
        assert_eq!(copy(&format!("{root}/b.bin"), &s(&out), &CopyOptions::default()).unwrap_err().to_string(), expected);
        assert_eq!(copy(&root, &s(&out.join("tree")), &recursive).unwrap_err().to_string(), expected);
        assert_eq!(sync(&format!("{root}/"), &s(&out), &sync_all).unwrap_err().to_string(), expected);
    });
    with_options(&[("TERRIO_ZIP_MAX_ENTRIES", "4")], || assert_eq!(read(&format!("{root}/b.bin")).unwrap(), b"b"));

    // A member's size, before it is read: listing and describing it read no member.
    let size = [("TERRIO_ZIP_MAX_SIZE", "1999")];
    let expected = with_options(&size, || raster(&format!("{root}/a.bin")));
    assert_eq!(expected, "zip: 'a.bin' and its files hold more than the 1999 bytes allowed (TERRIO_ZIP_MAX_SIZE)");
    with_options(&size, || {
        assert_eq!(read(&format!("{root}/a.bin")).unwrap_err().to_string(), expected);
        assert_eq!(copy(&format!("{root}/a.bin"), &s(&out), &CopyOptions::default()).unwrap_err().to_string(), expected);
        assert_eq!(copy(&format!("{root}/a.bin"), "/vsimem/zip_limits/a.bin", &CopyOptions::default()).unwrap_err().to_string(), expected);
        assert_eq!(sync(&format!("{root}/a.bin"), &s(&out), &SyncOptions::default()).unwrap_err().to_string(), expected);
        assert_eq!(read(&format!("{root}/b.bin")).unwrap(), b"b");
        assert_eq!(stat(&format!("{root}/a.bin")).unwrap().unwrap().size, Some(2000));
        assert_eq!(list(&root, &ListOptions { recursive: true, ..Default::default() }).unwrap().len(), 5);
    });
    with_options(&[("TERRIO_ZIP_MAX_SIZE", "2000")], || assert_eq!(read(&format!("{root}/a.bin")).unwrap(), vec![1u8; 2000]));

    // A member's ratio, before it is read.
    let ratio = [("TERRIO_ZIP_MAX_RATIO", "100")];
    let expected = with_options(&ratio, || raster(&format!("{root}/d/z.bin")));
    assert!(expected.starts_with("zip: 'd/z.bin' declares 1048576 bytes compressed to "), "{expected}");
    assert!(expected.ends_with(", a ratio above the 100 allowed (TERRIO_ZIP_MAX_RATIO)"), "{expected}");
    with_options(&ratio, || {
        assert_eq!(read(&format!("{root}/d/z.bin")).unwrap_err().to_string(), expected);
        assert_eq!(copy(&format!("{root}/d/z.bin"), &s(&out), &CopyOptions::default()).unwrap_err().to_string(), expected);
        assert_eq!(copy(&format!("{root}/d"), &s(&out.join("tree")), &recursive).unwrap_err().to_string(), expected);
        assert_eq!(read(&format!("{root}/b.bin")).unwrap(), b"b");
    });

    // A directory's members together, before any is read, as a raster open of the directory.
    let total = [("TERRIO_ZIP_MAX_SIZE", "1048576")];
    let expected = with_options(&total, || raster(&format!("{root}/d")));
    assert_eq!(expected, "zip: 'd' and its files hold more than the 1048576 bytes allowed (TERRIO_ZIP_MAX_SIZE)");
    with_options(&total, || {
        assert_eq!(copy(&format!("{root}/d"), &s(&out.join("tree")), &recursive).unwrap_err().to_string(), expected);
        assert_eq!(sync(&format!("{root}/d"), &s(&out), &sync_all).unwrap_err().to_string(), expected);
        assert_eq!(read(&format!("{root}/d/z.bin")).unwrap().len(), 1 << 20);
        let whole = copy(&root, &s(&out.join("tree")), &recursive).unwrap_err().to_string();
        assert_eq!(whole, "zip: 't.zip' and its files hold more than the 1048576 bytes allowed (TERRIO_ZIP_MAX_SIZE)");
    });
    assert!(files_below(&out).is_empty(), "{:?}", files_below(&out));
    assert!(stat("/vsimem/zip_limits/a.bin").unwrap().is_none());
    with_options(&[("TERRIO_ZIP_MAX_SIZE", "1048577")], || {
        let report = copy(&format!("{root}/d"), &s(&out.join("tree")), &recursive).unwrap();
        assert_eq!((report.copied, report.bytes), (2, 1 + (1 << 20)));
    });
}

/// The same limits on a tar archive (plain and gzipped), whose entries are known only as they are
/// read: the entries past the number allowed, a member's size (its header's) and the members
/// read together are refused before the member's bytes are read.
#[test]
fn tar_archive_limits_hold_for_every_function() {
    let tmp = tempfile::tempdir().unwrap();
    let tar_path = tmp.path().join("t.tar");
    {
        let mut builder = tar::Builder::new(fs::File::create(&tar_path).unwrap());
        for (name, bytes) in [("b.bin", b"b".to_vec()), ("a.bin", vec![1u8; 2000]), ("d/c.bin", b"c".to_vec())] {
            let mut header = tar::Header::new_gnu();
            header.set_size(bytes.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder.append_data(&mut header, name, &bytes[..]).unwrap();
        }
        builder.finish().unwrap();
    }
    let gz_path = tmp.path().join("t.tar.gz");
    let mut gz = flate2::write::GzEncoder::new(fs::File::create(&gz_path).unwrap(), flate2::Compression::fast());
    gz.write_all(&fs::read(&tar_path).unwrap()).unwrap();
    gz.finish().unwrap();
    let recursive = CopyOptions { recursive: true, ..Default::default() };
    for (archive, name) in [(&tar_path, "t.tar"), (&gz_path, "t.tar.gz")] {
        let root = format!("/vsitar/{}", s(archive));
        let out = tmp.path().join(format!("out-{name}"));
        let entries = "tar: the archive lists more than the 2 entries allowed (TERRIO_ZIP_MAX_ENTRIES)";
        with_options(&[("TERRIO_ZIP_MAX_ENTRIES", "2")], || {
            assert_eq!(list(&root, &ListOptions { recursive: true, ..Default::default() }).unwrap_err().to_string(), entries);
            assert_eq!(stat(&format!("{root}/d/c.bin")).unwrap_err().to_string(), entries);
            assert_eq!(read(&format!("{root}/d/c.bin")).unwrap_err().to_string(), entries);
            // Streamed: the members before the third entry are copied, and read, as before.
            assert_eq!(copy(&root, &s(&out.join("entries")), &recursive).unwrap_err().to_string(), entries);
            assert!(out.join("entries/a.bin").exists() && !out.join("entries/d/c.bin").exists());
            assert_eq!(read(&format!("{root}/a.bin")).unwrap(), vec![1u8; 2000]);
        });
        let size = "tar: 'a.bin' and its files hold more than the 1999 bytes allowed (TERRIO_ZIP_MAX_SIZE)";
        with_options(&[("TERRIO_ZIP_MAX_SIZE", "1999")], || {
            assert_eq!(read(&format!("{root}/a.bin")).unwrap_err().to_string(), size);
            assert_eq!(copy(&format!("{root}/a.bin"), &s(&out.join("single.bin")), &CopyOptions::default()).unwrap_err().to_string(), size);
            assert_eq!(read(&format!("{root}/b.bin")).unwrap(), b"b");
            assert_eq!(stat(&format!("{root}/a.bin")).unwrap().unwrap().size, Some(2000));
        });
        assert!(!out.join("single.bin").exists());
        let total = format!("tar: '{name}' and its files hold more than the 2001 bytes allowed (TERRIO_ZIP_MAX_SIZE)");
        with_options(&[("TERRIO_ZIP_MAX_SIZE", "2001")], || {
            assert_eq!(copy(&root, &s(&out.join("total")), &recursive).unwrap_err().to_string(), total);
            assert!(out.join("total/a.bin").exists() && !out.join("total/d/c.bin").exists());
        });
        with_options(&[("TERRIO_ZIP_MAX_SIZE", "2002"), ("TERRIO_ZIP_MAX_ENTRIES", "3")], || {
            assert_eq!(copy(&root, &s(&tmp.path().join(format!("all-{name}"))), &recursive).unwrap().bytes, 2002);
        });
    }
}

/// A zip archive of one stored member of 10 bytes whose central directory declares
/// `declared` bytes (zip64).
fn zip64_member(declared: u64) -> Vec<u8> {
    zip64_holding(declared, b"0123456789")
}

/// A zip archive of one stored member, `big.bin`, holding `data`, whose central directory
/// declares `declared` bytes (zip64).
fn zip64_holding(declared: u64, data: &[u8]) -> Vec<u8> {
    let crc = {
        let mut c = flate2::Crc::new();
        c.update(data);
        c.sum()
    };
    let name = b"big.bin";
    let zip64 =
        |size: u64| [&1u16.to_le_bytes()[..], &16u16.to_le_bytes(), &size.to_le_bytes(), &(data.len() as u64).to_le_bytes()].concat();
    let mut out = Vec::new();
    out.extend_from_slice(&zipdir::LOCAL.to_le_bytes());
    out.extend_from_slice(&45u16.to_le_bytes());
    out.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0x21, 0]);
    out.extend_from_slice(&crc.to_le_bytes());
    out.extend_from_slice(&[0xFF; 8]);
    out.extend_from_slice(&(name.len() as u16).to_le_bytes());
    out.extend_from_slice(&20u16.to_le_bytes());
    out.extend_from_slice(name);
    out.extend_from_slice(&zip64(data.len() as u64));
    out.extend_from_slice(data);
    let directory = out.len() as u32;
    out.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
    out.extend_from_slice(&[45, 0, 45, 0, 0, 0, 0, 0, 0, 0, 0x21, 0]);
    out.extend_from_slice(&crc.to_le_bytes());
    out.extend_from_slice(&[0xFF; 8]);
    out.extend_from_slice(&(name.len() as u16).to_le_bytes());
    out.extend_from_slice(&20u16.to_le_bytes());
    out.extend_from_slice(&[0; 10]);
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(name);
    out.extend_from_slice(&zip64(declared));
    let size = out.len() as u32 - directory;
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&[0, 0, 0, 0, 1, 0, 1, 0]);
    out.extend_from_slice(&size.to_le_bytes());
    out.extend_from_slice(&directory.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

/// A member read into memory is refused before anything is allocated when the size it declares
/// is more than the process can use (the limits raised past it), not allocated and aborted on;
/// copied to a file, it is not held in memory.
#[test]
fn a_member_larger_than_the_memory_is_refused_unallocated() {
    if crate::usable_memory().is_none() {
        return; // Nothing to refuse against: `usable_memory` is unknown here.
    }
    let tmp = tempfile::tempdir().unwrap();
    let zip_path = tmp.path().join("big.zip");
    fs::write(&zip_path, zip64_member(1 << 50)).unwrap();
    let member = format!("/vsizip/{}/big.bin", s(&zip_path));
    assert_eq!(stat(&member).unwrap().unwrap().size, Some(1 << 50));
    let err = read(&member).unwrap_err().to_string();
    assert_eq!(
        err,
        "zip: 'big.bin' declares 1125899906842624 bytes compressed to 10, a ratio above the 1032 allowed (TERRIO_ZIP_MAX_RATIO)"
    );
    let unlimited = [("TERRIO_ZIP_MAX_RATIO", "18446744073709551615"), ("TERRIO_ZIP_MAX_SIZE", "18446744073709551615")];
    with_options(&unlimited, || {
        let most = crate::usable_memory().unwrap();
        let refusal = format!(
            "a file read into memory is too large to allocate: 1125899906842624 bytes, more than the {most} bytes of memory the process can use"
        );
        let err = read(&member).unwrap_err().to_string();
        assert!(err.ends_with(&refusal), "{err}");
        let err = copy(&member, "/vsimem/zip_limits/big.bin", &CopyOptions::default()).unwrap_err().to_string();
        assert!(err.ends_with(&refusal), "{err}");
        // To a file, the member's bytes are streamed: its 10 bytes are not what it declares.
        let err = copy(&member, &s(&tmp.path().join("big.bin")), &CopyOptions::default()).unwrap_err().to_string();
        assert!(err.contains("corrupt member"), "{err}");
    });
    // Declared as what it holds, it is read.
    fs::write(&zip_path, zip64_member(10)).unwrap();
    assert_eq!(read(&member).unwrap(), b"0123456789");
}

/// Remote files are read through the range reader, as a raster open reads them: a server that
/// ignores `Range` is refused after its first response for a file more than ten times the first
/// read, never read whole, by `read`, `copy` and `sync` as by a raster open.
#[cfg(remote)]
#[test]
fn remote_reads_refuse_a_server_that_ignores_ranges() {
    let body = vec![7u8; 12 * crate::http::FIRST_READ as usize];
    let (base, seen) = crate::http::test_routes(vec![("/big.bin".into(), 200, Vec::new(), body)]);
    let url = format!("{base}/big.bin");
    let raster = crate::vfs::resolve(&url).unwrap_err().to_string();
    assert!(raster.contains("range downloading not supported by this server"), "{raster}");
    let range = |requests: &[(String, Vec<(String, String)>)]| -> Vec<Option<String>> {
        requests.iter().map(|(_, headers)| headers.iter().find(|(k, _)| k == "range").map(|(_, v)| v.clone())).collect()
    };
    assert_eq!(range(&seen.lock().unwrap()), [Some("bytes=0-16383".to_string())], "the raster open");
    seen.lock().unwrap().clear();
    let err = read(&url).unwrap_err().to_string();
    assert_eq!(err, raster);
    assert_eq!(range(&seen.lock().unwrap()), [Some("bytes=0-16383".to_string())], "read");
    let tmp = tempfile::tempdir().unwrap();
    for target in [tmp.path().join("copied.bin"), tmp.path().join("synced.bin")] {
        seen.lock().unwrap().clear();
        let err = if target.ends_with("copied.bin") {
            copy(&url, &s(&target), &CopyOptions::default()).unwrap_err().to_string()
        } else {
            sync(&url, &s(&target), &SyncOptions::default()).unwrap_err().to_string()
        };
        assert_eq!(err, raster);
        assert!(!target.exists());
        // The read itself asked for the first range only.
        let gets: Vec<_> = seen.lock().unwrap().iter().filter(|(line, _)| line.starts_with("GET ")).cloned().collect();
        assert_eq!(range(&gets).last(), Some(&Some("bytes=0-16383".to_string())), "{gets:?}");
    }
}

/// A loopback server of a file it declares to hold `len` bytes, of which it sends at most 16,384
/// at a time: a range request is answered 206 with the declared total, a `HEAD` with the length,
/// anything else 404. Returns its base URL and each request's method, path and `Range`.
#[cfg(remote)]
#[allow(clippy::type_complexity)]
fn declaring_server(len: u64) -> (String, std::sync::Arc<std::sync::Mutex<Vec<(String, String, Option<String>)>>>) {
    use std::io::{BufRead, BufReader};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let record = seen.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request = String::new();
            let _ = reader.read_line(&mut request);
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
            let mut words = request.split_whitespace();
            let (method, path) = (words.next().unwrap_or("").to_string(), words.next().unwrap_or("").to_string());
            record.lock().unwrap().push((method.clone(), path, range.clone()));
            let first = range.as_deref().and_then(|r| r.strip_prefix("bytes=")?.split_once('-')?.0.parse::<u64>().ok());
            let response = match (method.as_str(), first) {
                ("HEAD", _) => format!("HTTP/1.1 200 OK\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n").into_bytes(),
                ("GET", Some(a)) if a < len => {
                    let end = len.min(a + 16_384);
                    let head = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {a}-{}/{len}\r\nConnection: close\r\n\r\n",
                        end - a,
                        end - 1
                    );
                    [head.into_bytes(), vec![0u8; (end - a) as usize]].concat()
                }
                _ => b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
            };
            let _ = stream.write_all(&response);
        }
    });
    (base, seen)
}

/// A remote file read whole into memory is refused, as a local one is and with its error, when the
/// length its first response declares is more than the process can use: before its buffer is
/// reserved and before anything more is requested, by `read`, a copy and a sync to `/vsimem/`.
#[cfg(remote)]
#[test]
fn a_remote_file_larger_than_the_memory_is_refused_after_its_first_response() {
    if crate::usable_memory().is_none() {
        return; // Nothing to refuse against: `usable_memory` is unknown here.
    }
    let declared = 1u64 << 50;
    let local = Memory::default().expect(declared).unwrap_err().to_string();
    assert!(local.starts_with("a file read into memory is too large to allocate: 1125899906842624 bytes, more than the "), "{local}");
    let (base, seen) = declaring_server(declared);
    let ranged = |path: &str| -> Vec<Option<String>> {
        seen.lock().unwrap().iter().filter(|(m, p, r)| m == "GET" && p == path && r.is_some()).map(|(_, _, r)| r.clone()).collect()
    };
    assert_eq!(read(&format!("{base}/read.bin")).unwrap_err().to_string(), local);
    assert_eq!(ranged("/read.bin"), [Some("bytes=0-16383".to_string())]);
    // A copy describes its source first (`bytes=0-0`), then reads it.
    let first = [Some("bytes=0-0".to_string()), Some("bytes=0-16383".to_string())];
    let copied = copy(&format!("{base}/copy.bin"), "/vsimem/declared/copy.bin", &CopyOptions::default());
    assert_eq!(copied.unwrap_err().to_string(), local);
    assert_eq!(ranged("/copy.bin"), first);
    let synced = sync(&format!("{base}/sync.bin"), "/vsimem/declared/sync.bin", &SyncOptions::default());
    assert_eq!(synced.unwrap_err().to_string(), local);
    assert_eq!(ranged("/sync.bin"), first);
    assert!(stat("/vsimem/declared").unwrap().is_none());
    // Declared within the memory, it is read as before.
    let (base, _) = declaring_server(10_000);
    assert_eq!(read(&format!("{base}/small.bin")).unwrap(), vec![0u8; 10_000]);
}

/// Sets the calling process's soft limit `resource` to `bytes`, its hard limit kept: a process may
/// not raise a finite hard limit (`prlimit --as`, `ulimit -v`), which asking for none would do.
#[cfg(target_os = "linux")]
pub(crate) fn set_limit(resource: libc::__rlimit_resource_t, bytes: u64) {
    let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    // SAFETY: `limit` is a valid rlimit, written by the first call and read by the second.
    assert_eq!(unsafe { libc::getrlimit(resource, &mut limit) }, 0);
    limit.rlim_cur = bytes;
    // SAFETY: as above.
    assert_eq!(unsafe { libc::setrlimit(resource, &limit) }, 0, "a soft limit of {bytes} bytes under a hard limit of {}", limit.rlim_max);
}

/// The calling process's resident-set soft limit, set for as long as the guard lives and restored
/// to what it was when it drops, a failed assertion included.
#[cfg(target_os = "linux")]
pub(crate) struct RssLimit(libc::rlim_t);

#[cfg(target_os = "linux")]
impl RssLimit {
    pub(crate) fn set(bytes: u64) -> Self {
        let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        // SAFETY: `limit` is a valid rlimit, written by the call.
        assert_eq!(unsafe { libc::getrlimit(libc::RLIMIT_RSS, &mut limit) }, 0);
        set_limit(libc::RLIMIT_RSS, bytes);
        Self(limit.rlim_cur)
    }
}

#[cfg(target_os = "linux")]
impl Drop for RssLimit {
    fn drop(&mut self) {
        set_limit(libc::RLIMIT_RSS, self.0);
    }
}

/// The address space the calling process has mapped (`VmSize`).
#[cfg(target_os = "linux")]
fn mapped_bytes() -> u64 {
    let status = fs::read_to_string("/proc/self/status").unwrap();
    let kb = status.lines().find_map(|l| l.strip_prefix("VmSize:")).and_then(|v| v.trim().strip_suffix("kB")?.trim().parse::<u64>().ok());
    kb.unwrap() * 1024
}

/// A local file read whole into memory is told its size and refused, unread, when the process
/// cannot hold it. In a process of its own whose resident-set limit (which the usable memory counts,
/// and Linux does not enforce) is 64 MiB: a file of 128 MiB refused by `read` and a copy to
/// `/vsimem/`, one of 32 MiB read.
#[cfg(target_os = "linux")]
#[test]
fn a_local_file_larger_than_the_usable_memory_is_refused_unread() {
    crate::par::alone(120, || {
        set_limit(libc::RLIMIT_RSS, 64 << 20);
        assert_eq!(crate::usable_memory(), Some(64 << 20));
        let tmp = tempfile::tempdir().unwrap();
        let (big, small) = (tmp.path().join("big.bin"), tmp.path().join("small.bin"));
        fs::File::create(&big).unwrap().set_len(128 << 20).unwrap();
        fs::File::create(&small).unwrap().set_len(32 << 20).unwrap();
        let refusal =
            "a file read into memory is too large to allocate: 134217728 bytes, more than the 67108864 bytes of memory the process can use";
        assert_eq!(read(&s(&big)).unwrap_err().to_string(), refusal);
        assert_eq!(copy(&s(&big), "/vsimem/alone/big.bin", &CopyOptions::default()).unwrap_err().to_string(), refusal);
        assert!(stat("/vsimem/alone/big.bin").unwrap().is_none());
        assert_eq!(read(&s(&small)).unwrap().len(), 32 << 20);
        true
    });
}

/// A file read whole into memory is reserved fallibly. In a process of its own whose address-space
/// limit leaves 64 MiB unmapped, a file of the size the process may use (the limit, which counts
/// what is mapped already) passes the usable-memory check and its reservation fails: an error, not
/// an abort.
#[cfg(target_os = "linux")]
#[test]
fn a_file_read_into_memory_is_reserved_fallibly() {
    crate::par::alone(120, || {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("file.bin");
        let file = fs::File::create(&path).unwrap();
        set_limit(libc::RLIMIT_AS, mapped_bytes() + (64 << 20));
        let most = crate::usable_memory().unwrap();
        file.set_len(most).unwrap();
        assert_eq!(read(&s(&path)).unwrap_err().to_string(), format!("cannot allocate {most} bytes for a file read into memory"));
        true
    });
}

/// Bytes past the size a source declares grow its buffer in memory fallibly. In a process of its own
/// whose address-space limit leaves 32 MiB unmapped, a zip member declaring 24 MiB and holding one
/// byte more is reserved, and the growth its last byte asks for fails: an error, not an abort.
#[cfg(target_os = "linux")]
#[test]
fn a_buffer_in_memory_grows_fallibly_past_the_declared_size() {
    crate::par::alone(120, || {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("longer.zip");
        fs::write(&path, zip64_holding(24 << 20, &vec![0u8; (24 << 20) + 1])).unwrap();
        let member = format!("/vsizip/{}/big.bin", s(&path));
        assert!(read(&member).unwrap_err().to_string().contains("corrupt member"), "without a limit, the size mismatch");
        set_limit(libc::RLIMIT_AS, mapped_bytes() + (32 << 20));
        let err = read(&member).unwrap_err().to_string();
        assert!(err.starts_with("cannot allocate ") && err.ends_with(" bytes for a file read into memory"), "{err}");
        true
    });
}

/// A local HTTP server of `files` (path, bytes, `Content-Type`), keeping connections alive and
/// honoring single byte ranges unless `ranges` is false. A directory `/d/` that is served is
/// redirected to from `/d`, as web servers do. Every request is logged as `GET /path [range]`.
#[cfg(remote)]
struct FileServer {
    base: String,
    log: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    connections: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

#[cfg(remote)]
impl FileServer {
    fn start(files: Vec<(&str, Vec<u8>, Option<&str>)>, ranges: bool) -> Self {
        use std::io::{BufRead, BufReader};
        use std::sync::atomic::Ordering;
        let files: std::collections::HashMap<String, (Vec<u8>, Option<String>)> =
            files.into_iter().map(|(p, b, t)| (p.to_string(), (b, t.map(str::to_string)))).collect();
        let files = std::sync::Arc::new(files);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let connections = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (shared_log, counted) = (log.clone(), connections.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                counted.fetch_add(1, Ordering::Relaxed);
                let (files, log) = (files.clone(), shared_log.clone());
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 {
                            return;
                        }
                        let path = line.split_whitespace().nth(1).unwrap_or("/").split('?').next().unwrap_or("/").to_string();
                        let mut range = None;
                        loop {
                            let mut h = String::new();
                            if reader.read_line(&mut h).unwrap_or(0) == 0 || h.trim().is_empty() {
                                break;
                            }
                            if let Some((k, v)) = h.split_once(':')
                                && k.eq_ignore_ascii_case("range")
                            {
                                range = Some(v.trim().to_string());
                            }
                        }
                        log.lock().unwrap().push(format!("GET {path}{}", range.as_ref().map(|r| format!(" {r}")).unwrap_or_default()));
                        let (status, mut extra, body) = match files.get(&path) {
                            None if files.contains_key(&format!("{path}/")) => {
                                ("301 Moved Permanently", format!("Location: {path}/\r\n"), Vec::new())
                            }
                            None => ("404 Not Found", String::new(), Vec::new()),
                            Some((data, kind)) => {
                                let kind = kind.as_ref().map(|t| format!("Content-Type: {t}\r\n")).unwrap_or_default();
                                let len = data.len();
                                let wanted = range.filter(|_| ranges && len > 0).and_then(|r| {
                                    let (a, b) = r.strip_prefix("bytes=")?.split_once('-')?;
                                    Some(match (a.parse::<usize>().ok(), b.parse::<usize>().ok()) {
                                        (Some(a), Some(b)) => (a, b.min(len - 1)),
                                        (Some(a), None) => (a, len - 1),
                                        (None, Some(n)) => (len.saturating_sub(n), len - 1),
                                        (None, None) => return None,
                                    })
                                });
                                match wanted {
                                    Some((a, b)) => (
                                        "206 Partial Content",
                                        format!("{kind}Content-Range: bytes {a}-{b}/{len}\r\n"),
                                        data[a..=b].to_vec(),
                                    ),
                                    None => ("200 OK", kind, data.clone()),
                                }
                            }
                        };
                        extra += &format!("Content-Length: {}\r\n", body.len());
                        // One write, so that the body does not wait for the head's acknowledgement.
                        let mut response = format!("HTTP/1.1 {status}\r\n{extra}\r\n").into_bytes();
                        response.extend_from_slice(&body);
                        if stream.write_all(&response).is_err() {
                            return;
                        }
                    }
                });
            }
        });
        Self { base, log, connections }
    }

    /// The requests logged since the last call.
    fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.log.lock().unwrap())
    }
}

#[cfg(remote)]
#[test]
fn plain_http_files_are_stated_without_an_index_probe() {
    let index = b"<html><title>Index of /dir/</title><a href='a.tif'>a.tif</a></html>".to_vec();
    let data = vec![7u8; 100_000];
    for ranges in [true, false] {
        let server = FileServer::start(
            vec![
                ("/data.tif", data.clone(), Some("image/tiff")),
                ("/page.html", b"<html><a href='x'>x</a></html>".to_vec(), Some("text/html; charset=utf-8")),
                ("/untyped", b"bytes".to_vec(), None),
                ("/dir/", index.clone(), Some("text/html")),
                ("/dir/a.tif", data.clone(), Some("image/tiff")),
            ],
            ranges,
        );
        let base = &server.base;
        let one = " bytes=0-0";
        // A typed file: one request, and the payload for a copy (before: an index probe of
        // `data.tif/` first, so 2 and 3).
        let entry = stat(&format!("{base}/data.tif")).unwrap().unwrap();
        assert_eq!((entry.is_dir(), entry.size), (false, Some(data.len() as u64)));
        assert_eq!(server.take(), [format!("GET /data.tif{one}")]);
        let tmp = tempfile::tempdir().unwrap();
        let out = tmp.path().join("copied.tif");
        assert_eq!(copy(&format!("{base}/data.tif"), &s(&out), &CopyOptions::default()).unwrap().bytes, data.len() as u64);
        assert_eq!(fs::read(&out).unwrap(), data);
        // The payload is read by range, as terrio reads every remote file (`http::download_to`
        // through `RangeReader`): its first 16 KiB, then the rest, which a server that ignores
        // ranges sends with the first.
        let payload = if ranges {
            vec!["GET /data.tif bytes=0-16383", "GET /data.tif bytes=16384-99999"]
        } else {
            vec!["GET /data.tif bytes=0-16383"]
        };
        let expected: Vec<String> = std::iter::once(format!("GET /data.tif{one}")).chain(payload.into_iter().map(String::from)).collect();
        assert_eq!(server.take(), expected);
        // HTML and untyped responses may be index pages: probed as before.
        for name in ["page.html", "untyped"] {
            assert!(!stat(&format!("{base}/{name}")).unwrap().unwrap().is_dir());
            assert_eq!(server.take(), [format!("GET /{name}{one}"), format!("GET /{name}/")]);
        }
        // Directories: listing (and a trailing slash) fetch the index page first, once.
        assert_eq!(names(&list(&format!("{base}/dir"), &ListOptions::default()).unwrap()), ["a.tif"]);
        assert_eq!(server.take(), ["GET /dir/"]);
        assert!(stat(&format!("{base}/dir/")).unwrap().unwrap().is_dir());
        assert_eq!(server.take(), ["GET /dir/"]);
        // Without the slash, the redirect is followed to an HTML page, then probed.
        assert!(stat(&format!("{base}/dir")).unwrap().unwrap().is_dir());
        assert_eq!(server.take(), [format!("GET /dir{one}"), format!("GET /dir/{one}"), "GET /dir/".to_string()]);
        assert!(stat(&format!("{base}/missing")).unwrap().is_none());
        assert_eq!(server.take(), [format!("GET /missing{one}"), "GET /missing/".to_string()]);
    }
}

#[cfg(remote)]
#[test]
fn remote_zip_members_are_read_through_one_reader() {
    let tmp = tempfile::tempdir().unwrap();
    let mut bytes = Vec::new();
    {
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(&mut bytes));
        for i in 0..20 {
            zip.start_file(format!("m{i:02}.txt"), zip::write::SimpleFileOptions::default()).unwrap();
            zip.write_all(format!("member {i}\n").repeat(100).as_bytes()).unwrap();
        }
        zip.finish().unwrap();
    }
    let server = FileServer::start(vec![("/a.zip", bytes, Some("application/zip"))], true);
    let root = format!("/vsizip//vsicurl/{}/a.zip", server.base);
    let out = tmp.path().join("out");
    let report = copy(&root, &s(&out), &CopyOptions { recursive: true, ..Default::default() }).unwrap();
    assert_eq!(report.copied, 20);
    assert_eq!(fs::read_to_string(out.join("m07.txt")).unwrap(), "member 7\n".repeat(100));
    let log = server.take();
    // The archive's stat, the central directory by 16 KiB blocks, then one block that holds every
    // member (rather than one per member, 20). terrio's readers start with GDAL's 16 KiB block
    // (`CPL_VSIL_CURL_CHUNK_SIZE`) whatever their block size, so the payload's first block is
    // 16 KiB too.
    let payload = log.iter().filter(|l| l.ends_with("bytes=0-16383")).count();
    assert_eq!(payload, 2, "{log:?}");
    assert!(log.len() <= 4, "{log:?}");
    // All of it over one connection.
    assert_eq!(server.connections.load(std::sync::atomic::Ordering::Relaxed), 1);
}

#[test]
fn memory_archives_and_moves_do_not_copy_bytes() {
    let mut bytes = Vec::new();
    {
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(&mut bytes));
        for name in ["a.txt", "b/c.txt"] {
            zip.start_file(name, zip::write::SimpleFileOptions::default()).unwrap();
            zip.write_all(name.repeat(1000).as_bytes()).unwrap();
        }
        zip.finish().unwrap();
    }
    write("/vsimem/vsi_nocopy/a.zip", &bytes).unwrap();
    crate::memfs::COPIED.with(|c| c.set(0));
    let root = "/vsizip//vsimem/vsi_nocopy/a.zip";
    assert_eq!(names(&list(root, &ListOptions { recursive: true, ..Default::default() }).unwrap()), ["a.txt", "b", "b/c.txt"]);
    assert_eq!(read(&format!("{root}/b/c.txt")).unwrap(), "b/c.txt".repeat(1000).as_bytes());
    copy(root, "/vsimem/vsi_nocopy/out", &CopyOptions { recursive: true, ..Default::default() }).unwrap();
    assert_eq!(read("/vsimem/vsi_nocopy/out/a.txt").unwrap(), "a.txt".repeat(1000).as_bytes());
    // The archive is read in place (before: copied for the listing and for each member).
    assert_eq!(crate::memfs::COPIED.with(|c| c.get()), 0);
    // A move re-keys the bytes (before: read, written and removed, two copies).
    let before = crate::memfs::read_shared(Path::new("/vsimem/vsi_nocopy/a.zip")).unwrap();
    let report = rename("/vsimem/vsi_nocopy/a.zip", "/vsimem/vsi_nocopy/moved.zip").unwrap();
    assert_eq!((report.copied, report.bytes), (1, bytes.len() as u64));
    let after = crate::memfs::read_shared(Path::new("/vsimem/vsi_nocopy/moved.zip")).unwrap();
    assert_eq!(before.as_ref().as_ptr(), after.as_ref().as_ptr());
    assert!(stat("/vsimem/vsi_nocopy/a.zip").unwrap().is_none());
    assert_eq!(crate::memfs::COPIED.with(|c| c.get()), 0);
    delete("/vsimem/vsi_nocopy", true).unwrap();
}

#[test]
fn memory_filenames_keep_edge_spaces_without_aliasing_another_object() {
    let root = "/vsimem/vsi-space-identity";
    let spaced = format!("{root}/source.txt ");
    let plain = format!("{root}/source.txt");
    let copied = format!("{root}/copy.txt ");
    write(&spaced, b"spaced").unwrap();
    write(&plain, b"plain").unwrap();
    assert_eq!(read(&spaced).unwrap(), b"spaced");
    assert_eq!(read(&plain).unwrap(), b"plain");
    copy(&spaced, &copied, &CopyOptions::default()).unwrap();
    assert_eq!(read(&copied).unwrap(), b"spaced");
    delete(&spaced, false).unwrap();
    assert_eq!(read(&plain).unwrap(), b"plain");
    delete(root, true).unwrap();
}

#[test]
#[cfg(not(target_family = "wasm"))]
fn limited_reads_bound_local_memory_and_decompressed_archive_members() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("payload.txt");
    let bytes = vec![b'a'; 16_384];
    fs::write(&path, &bytes).unwrap();
    let memory = "/vsimem/vsi-limited-payload.txt";
    write(memory, &bytes).unwrap();
    let archive = temp.path().join("payload.zip");
    let mut zip = zip::ZipWriter::new(fs::File::create(&archive).unwrap());
    zip.start_file("payload.txt", zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated)).unwrap();
    zip.write_all(&bytes).unwrap();
    zip.finish().unwrap();
    for path in [s(&path), memory.into(), format!("/vsizip/{}/payload.txt", archive.display())] {
        assert_eq!(read_limited(&path, bytes.len()).unwrap(), bytes);
        assert!(matches!(read_limited(&path, bytes.len() - 1), Err(Error::DecodedLimitExceeded { resource: "VSI file", .. })));
        assert!(matches!(read_limited(&path, 0), Err(Error::DecodedLimitExceeded { .. })));
    }
    delete(memory, false).unwrap();
    fs::write(&path, []).unwrap();
    assert_eq!(read_limited(&s(&path), 0).unwrap(), Vec::<u8>::new());
    assert!(matches!(read_limited(&s(&temp.path().join("missing")), 0), Err(Error::Io(_))));
}

#[test]
fn memory_path_reports_preserve_edge_spaces_and_select_the_same_file() {
    let root = "/vsimem/vsi-space-report";
    let plain = format!("{root}/report.txt");
    let spaced = format!("{root}/report.txt ");
    write(&plain, b"keep").unwrap();
    write(&spaced, b"selected").unwrap();
    let entry = stat(&spaced).unwrap().unwrap();
    assert_eq!(entry.name, spaced);
    assert_eq!(list(&spaced, &Default::default()).unwrap()[0].name, spaced);
    let copied = format!("{root}/copied.txt ");
    copy(&entry.name, &copied, &Default::default()).unwrap();
    assert_eq!(read(&copied).unwrap(), b"selected");
    delete(&entry.name, false).unwrap();
    assert_eq!(read(&plain).unwrap(), b"keep");
    delete(root, true).unwrap();
}

#[test]
fn subfile_stat_read_and_write_refusal() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("blob,1.bin");
    fs::write(&path, b"0123456789abcdefghij").unwrap();
    let p = s(&path);
    let sub = format!("/vsisubfile/5_4,{p}");
    assert_eq!(stat(&sub).unwrap().unwrap().size, Some(4));
    assert_eq!(read(&sub).unwrap(), b"5678");
    assert_eq!(read(&format!("/vsisubfile/5,{p}")).unwrap(), b"56789abcdefghij");
    assert_eq!(read(&format!("/vsisubfile/5_100,{p}")).unwrap(), b"56789abcdefghij");
    assert_eq!(read(&format!("/vsisubfile/2_8,/vsisubfile/5_12,{p}")).unwrap(), b"789abcde");
    assert_eq!(read_limited(&sub, 4).unwrap(), b"5678");
    assert!(matches!(read_limited(&sub, 3), Err(Error::DecodedLimitExceeded { resource: "VSI file", .. })));
    assert!(matches!(read(&format!("/vsisubfile/25_5,{p}")), Err(Error::InvalidArgument(_))));
    assert!(matches!(write(&sub, b"x"), Err(Error::Unsupported(_))));
    assert!(matches!(delete(&sub, false), Err(Error::InvalidArgument(_))));
    // Nested empty range (`/vsisubfile/4_2,/vsisubfile/2_4,...`) returns 0 bytes, never past offset 6.
    let nested_empty = format!("/vsisubfile/4_2,/vsisubfile/2_4,{p}");
    assert_eq!(stat(&nested_empty).unwrap().unwrap().size, Some(0));
    assert_eq!(read(&nested_empty).unwrap(), b"");
    // Excessive nesting depth is rejected without stack overflow.
    let deep = format!("{}{p}", "/vsisubfile/0,".repeat(100));
    assert!(matches!(read(&deep), Err(Error::InvalidArgument(_))));
    // Also works on `/vsimem/` targets (including empty nested ranges).
    let mem = "/vsimem/vsi-subfile-test.bin";
    write(mem, b"0123456789").unwrap();
    assert_eq!(read(&format!("/vsisubfile/3_4,{mem}")).unwrap(), b"3456");
    assert_eq!(stat(&format!("/vsisubfile/3_4,{mem}")).unwrap().unwrap().size, Some(4));
    assert_eq!(read(&format!("/vsisubfile/4_2,/vsisubfile/2_4,{mem}")).unwrap(), b"");
    assert_eq!(stat(&format!("/vsisubfile/4_2,/vsisubfile/2_4,{mem}")).unwrap().unwrap().size, Some(0));
    delete(mem, false).unwrap();
}

#[test]
fn subfile_dataset_file_list_and_zip_seekable() {
    let temp = tempfile::tempdir().unwrap();
    let tif_path = temp.path().join("inner.tif");
    let cfg = crate::raster::RasterConfig {
        cols: 4,
        rows: 4,
        bands: 1,
        x_min: 0.0,
        y_min: 0.0,
        cell_size: 1.0,
        data_type: crate::raster::DataType::U8,
        crs: crate::crs::SpatialRef::from_epsg(4326).unwrap().to_crs_info(),
        ..Default::default()
    };
    let raster = crate::raster::Raster::from_data_native(cfg, crate::raster::RasterData::U8(vec![7u8; 16])).unwrap();
    crate::write_raster(&raster, tif_path.to_str().unwrap(), &crate::RasterWriteOptions::default()).unwrap();
    let tif_bytes = fs::read(&tif_path).unwrap();

    // Embedded GeoTIFF in a local container: `dataset_files::file_list` succeeds without sibling errors.
    let container = temp.path().join("container.bin");
    let mut blob = vec![b'P'; 512];
    blob.extend_from_slice(&tif_bytes);
    blob.extend_from_slice(&vec![b'S'; 256]);
    fs::write(&container, &blob).unwrap();
    let sub = format!("/vsisubfile/512_{},{}", tif_bytes.len(), s(&container));
    let files = crate::dataset_files::file_list(&sub, None).unwrap();
    assert_eq!(files.driver, "GTiff");
    assert_eq!(files.files, vec![sub.clone()]);
    assert!(!files.directory);

    // Embedded GeoTIFF inside a ZIP archive member: `with_seekable` / `file_list` works without
    // materializing the whole slice into memory.
    let zip_path = temp.path().join("pack.zip");
    {
        let file = fs::File::create(&zip_path).unwrap();
        let mut writer = zip::ZipWriter::new(file);
        writer
            .start_file("payload.bin", zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored))
            .unwrap();
        std::io::Write::write_all(&mut writer, &blob).unwrap();
        writer.finish().unwrap();
    }
    let zip_sub = format!("/vsisubfile/512_{},/vsizip/{}/payload.bin", tif_bytes.len(), s(&zip_path));
    assert!(dataset::tiff_has_transform(&zip_sub).unwrap());
    let zip_files = crate::dataset_files::file_list(&zip_sub, None).unwrap();
    assert_eq!(zip_files.driver, "GTiff");
    assert_eq!(zip_files.files, vec![zip_sub]);
    // Nested empty range over ZIP member returns 0 bytes, never past offset 6.
    assert_eq!(read(&format!("/vsisubfile/4_2,/vsisubfile/2_4,/vsizip/{}/payload.bin", s(&zip_path))).unwrap(), b"");
}

#[cfg(unix)]
#[test]
fn subfile_refuses_fifo_in_prefix_and_with_seekable() {
    let temp = tempfile::tempdir().unwrap();
    let fifo = temp.path().join("pipe.fifo");
    let status = std::process::Command::new("mkfifo").arg(&fifo).status().unwrap();
    assert!(status.success());
    let sub = format!("/vsisubfile/0_4,{}", s(&fifo));
    assert!(dataset::prefix(&sub, 4).is_err());
    assert!(dataset::with_seekable(&sub, |_| Ok(())).is_err());
}
