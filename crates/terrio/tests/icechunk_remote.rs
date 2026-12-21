// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! Icechunk repositories on a server: what is read, and the requests it takes.

#![cfg(all(not(target_family = "wasm"), feature = "remote", feature = "zarr"))]

#[path = "common/serve.rs"]
mod serve;
use serve::serve;
use std::path::Path;
use std::sync::atomic::Ordering;
use terrio::{LazyRaster, Window};

fn copy(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap().flatten() {
        let to = to.join(e.file_name());
        if e.path().is_dir() { copy(&e.path(), &to) } else { std::fs::write(to, std::fs::read(e.path()).unwrap()).unwrap() }
    }
}

fn fixture(name: impl std::fmt::Display) -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("tests/data/icechunk/{name}"))
}

fn pixels(name: &str) -> terrio::Result<Vec<f64>> {
    Ok(LazyRaster::open(name)?.read()?.raster.data.to_f64_vec())
}

#[test]
fn a_repository_is_read_as_the_local_one() {
    for version in [1, 2] {
        let dir = tempfile::tempdir().unwrap();
        copy(&fixture(format!("v{version}")), &dir.path().join("a.icechunk"));
        copy(&fixture(format!("v{version}")), &dir.path().join("plain/name"));
        let (url, ..) = serve(dir.path().to_path_buf());
        let local = fixture(format!("v{version}")).display().to_string();
        let expected = pixels(&local).unwrap();
        let sharded = pixels(&format!("ZARR:\"{local}\":/more/sharded")).unwrap();
        for store in [format!("{url}/a.icechunk"), format!("{url}/plain/name")] {
            assert_eq!(pixels(&format!("ZARR:\"{store}\"")).unwrap(), expected, "version {version}, {store}");
            assert_eq!(pixels(&format!("ZARR:\"{store}\":/more/sharded")).unwrap(), sharded, "version {version}, {store}");
        }
        assert_eq!(pixels(&format!("{url}/a.icechunk")).unwrap(), expected, "version {version}, by its name");
        assert_eq!(pixels(&format!("{url}/a.icechunk/more/sharded")).unwrap(), sharded, "version {version}, an array by its path");
        assert_eq!(terrio::open_raster(&format!("{url}/a.icechunk")).unwrap().raster.data.to_f64_vec(), expected);
    }
}

#[test]
fn a_branch_a_tag_or_a_commit_is_read() {
    for (version, first) in [("v1", "DZXFYB36D230DVQ5ZZKG"), ("v2", "K605T345WYHRPDVZS240")] {
        let dir = tempfile::tempdir().unwrap();
        copy(&fixture(version), &dir.path().join("a.icechunk"));
        let (url, ..) = serve(dir.path().to_path_buf());
        let last = pixels(&fixture(version).display().to_string()).unwrap();
        // Signed, its own query goes to the server, before the revision.
        for store in [format!("{url}/a.icechunk"), format!("{url}/a.icechunk?sig=SECRET")] {
            assert_eq!(pixels(&format!("ICECHUNK:{store}?branch=main")).unwrap(), last, "version {version}");
            for revision in ["branch=old", "tag=v1", &*format!("snapshot={first}")] {
                assert_eq!(pixels(&format!("ICECHUNK:{store}?{revision}")).unwrap(), vec![0.0; 80 * 70], "version {version}, {revision}");
                let array = format!("ZARR:\"/vsiicechunk/{{{store}?{revision}}}\":/dem");
                assert_eq!(pixels(&array).unwrap(), vec![0.0; 80 * 70], "version {version}, {array}");
            }
            for revision in ["branch=none", "tag=gone", "tga=v1", "snapshot=0000000000000000000G"] {
                let error = pixels(&format!("ICECHUNK:{store}?{revision}")).unwrap_err().to_string();
                assert!(error.contains("Icechunk: ") && !error.contains("SECRET"), "version {version}, {revision}: {error}");
            }
        }
        // The names of the arrays keep the revision, and not the signature.
        let signed = LazyRaster::open(&format!("ICECHUNK:{url}/a.icechunk?sig=SECRET?tag=v1")).unwrap();
        let arrays: Vec<_> = signed.subdatasets().into_iter().map(|s| s.name).collect();
        assert!(arrays.contains(&format!("ZARR:\"/vsiicechunk/{{{url}/a.icechunk?tag=v1}}\":/dem")), "{arrays:?}");
        assert!(!arrays.concat().contains("SECRET"));
        // Without the prefix, a server would ignore the revision.
        for query in ["?tag=v1", "?branch=old", "?sig=SECRET?tag=v1"] {
            let name = format!("ZARR:\"{url}/a.icechunk{query}\":/dem");
            assert!(pixels(&name).unwrap_err().to_string().contains("starts with ICECHUNK:"), "{query}");
        }
        for name in [format!("{url}/a.icechunk?tag=v1"), format!("{url}/a.icechunk?sig=SECRET?snapshot={first}")] {
            let error = pixels(&name).unwrap_err().to_string();
            assert!(error.contains("starts with ICECHUNK:"), "{error}");
        }
    }
}

#[test]
fn a_window_requests_its_chunks_and_a_commit_is_seen_by_the_next_open() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("a.icechunk");
    copy(&fixture("v1"), &repo);
    let (url, requests, _) = serve(dir.path().to_path_buf());
    let name = format!("{url}/a.icechunk");
    let mut raster = LazyRaster::open(&name).unwrap();
    let window = Window { x: 2, y: 3, width: 10, height: 10 };
    let before = requests.load(Ordering::SeqCst);
    let first = raster.read_window(window, &Default::default()).unwrap().raster.data.to_f64_vec();
    assert_eq!(requests.load(Ordering::SeqCst) - before, 2, "the manifest and the chunk");
    // `main` moved back to the commit of zeros.
    std::fs::copy(repo.join("refs/branch.old/ref.json"), repo.join("refs/branch.main/ref.json")).unwrap();
    let mut next = LazyRaster::open(&name).unwrap();
    assert_eq!(next.read_window(window, &Default::default()).unwrap().raster.data.to_f64_vec(), vec![0.0; 100]);
    assert_eq!(raster.read_window(window, &Default::default()).unwrap().raster.data.to_f64_vec(), first);
}

#[test]
fn a_page_sent_in_place_of_a_file_is_not_kept() {
    for (folder, opens) in [("snapshots", false), ("manifests", true)] {
        let dir = tempfile::tempdir().unwrap();
        let (repo, aside) = (dir.path().join("a.icechunk"), dir.path().join("aside"));
        copy(&fixture("v2"), &repo);
        copy(&repo.join(folder), &aside);
        for e in std::fs::read_dir(repo.join(folder)).unwrap().flatten() {
            std::fs::write(e.path(), "<html>busy</html>").unwrap();
        }
        let (url, ..) = serve(dir.path().to_path_buf());
        let name = format!("{url}/a.icechunk");
        assert_eq!(LazyRaster::open(&name).is_ok(), opens);
        assert!(pixels(&name).is_err());
        copy(&aside, &repo.join(folder));
        assert_eq!(pixels(&name).unwrap(), pixels(&fixture("v2").display().to_string()).unwrap(), "{folder}");
    }
}

#[test]
fn what_cannot_be_read_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    copy(&fixture("v2"), &dir.path().join("a.icechunk"));
    std::fs::remove_dir_all(dir.path().join("a.icechunk/chunks")).unwrap();
    let (url, ..) = serve(dir.path().to_path_buf());
    assert!(pixels(&format!("{url}/a.icechunk")).unwrap_err().to_string().contains("is missing"));
    for name in ["none.icechunk", "none"] {
        let error = LazyRaster::open(&format!("ZARR:\"{url}/{name}\"")).map(drop).unwrap_err().to_string();
        assert!(error.contains("no Zarr metadata"), "{error}");
    }
}

/// Serves `virtual`, a repository whose arrays are parts of files outside it, and the files: `cloud`'s
/// in a bucket of the server's, their names compressed in the manifest, and `web`'s at `web`, or at the
/// server itself. Of three chunks, one has the `ETag` of its file, one a date and one nothing; the last of
/// `web` has a weak `ETag`, which no server matches.
fn serve_virtual(dir: &Path, web: Option<&str>) -> String {
    copy(&fixture("virtual"), &dir.join("a.icechunk"));
    for (file, height, width) in [("bucket/files/cloud.bin", 16, 14), ("files/web.zip", 40, 35)] {
        let mut bytes = b"HDR".to_vec();
        for (row, column) in (0..80 / height).flat_map(|r| (0..70 / width).map(move |c| (r, c))) {
            for (y, x) in (0..height).flat_map(|y| (0..width).map(move |x| (y, x))) {
                bytes.extend(value(row * height + y, column * width + x).to_le_bytes());
            }
        }
        std::fs::create_dir_all(dir.join(file).parent().unwrap()).unwrap();
        std::fs::write(dir.join(file), bytes).unwrap();
    }
    let (url, ..) = serve(dir.to_path_buf());
    // A part of an archive's bytes is read as that of any file.
    edit_manifests(dir, "http://127.0.0.1:00000/files/web.bin", &format!("{}/files/web.zip", web.unwrap_or(&url)));
    url
}

/// Puts `to` in place of `from`, of the same length, in the manifests of the repository in `dir`.
fn edit_manifests(dir: &Path, from: &str, to: &str) {
    assert_eq!(from.len(), to.len());
    for e in std::fs::read_dir(dir.join("a.icechunk/manifests")).unwrap().flatten() {
        let file = std::fs::read(e.path()).unwrap();
        let (header, body) = file.split_at(39);
        let mut manifest = zrip::decompress(body).unwrap();
        while let Some(at) = manifest.windows(from.len()).position(|w| w == from.as_bytes()) {
            manifest[at..at + from.len()].copy_from_slice(to.as_bytes());
        }
        std::fs::write(e.path(), [header, &zrip::compress(&manifest, 3).unwrap()].concat()).unwrap();
    }
}

fn value(y: usize, x: usize) -> u16 {
    ((y * 7919 + x * x * 31) % 65521) as u16
}

/// The options of this test's thread: the server as the object store, and `more`.
fn options(url: &str, more: &[(&str, &str)]) {
    let store = [("AWS_S3_ENDPOINT", url), ("AWS_VIRTUAL_HOSTING", "NO"), ("AWS_REGION", "us-east-1"), ("AWS_NO_SIGN_REQUEST", "YES")];
    terrio::config::push_scope(store.iter().chain(more).map(|(k, v)| (k.to_string(), Some(v.to_string()))).collect());
}

/// The pixels of chunk `column` of the first row of `cloud`'s chunks.
fn cloud_chunk(store: &str, column: usize) -> terrio::Result<Vec<f64>> {
    let window = Window { x: 14 * column, y: 0, width: 14, height: 16 };
    let mut raster = LazyRaster::open(&format!("ZARR:\"{store}\":/cloud"))?;
    Ok(raster.read_window(window, &Default::default())?.raster.data.to_f64_vec())
}

#[test]
fn chunks_in_files_outside_the_repository_are_read() {
    let dir = tempfile::tempdir().unwrap();
    let url = serve_virtual(dir.path(), None);
    options(&url, &[]);
    let expected: Vec<f64> = (0..80).flat_map(|y| (0..70).map(move |x| value(y, x).into())).collect();
    for store in [dir.path().join("a.icechunk").display().to_string(), format!("{url}/a.icechunk")] {
        for array in ["cloud", "web"] {
            let name = format!("ZARR:\"{store}\":/{array}");
            assert_eq!(pixels(&name).unwrap(), expected, "{name}");
            let window = Window { x: 30, y: 37, width: 9, height: 12 };
            let read = LazyRaster::open(&name).unwrap().read_window(window, &Default::default()).unwrap().raster.data.to_f64_vec();
            let part: Vec<f64> = (37..49).flat_map(|y| (30..39).map(move |x| value(y, x).into())).collect();
            assert_eq!(read, part, "{name}");
        }
        for array in ["refused0", "refused1"] {
            let error = pixels(&format!("ZARR:\"{store}\":/{array}")).unwrap_err().to_string();
            assert!(error.contains("outside the repository: only s3://"), "{error}");
        }
    }
}

#[test]
fn a_file_that_changed_since_the_commit_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let url = serve_virtual(dir.path(), None);
    options(&url, &[]);
    let (store, file) = (format!("{url}/a.icechunk"), dir.path().join("bucket/files/cloud.bin"));
    let changed = |column| match cloud_chunk(&store, column) {
        Ok(_) => false,
        Err(e) => e.to_string().contains("changed since") || panic!("{e}"),
    };
    assert_eq!([0, 1, 2].map(changed), [false; 3]);
    let year_2105 = std::time::UNIX_EPOCH + std::time::Duration::from_secs(135 * 31_556_952 + 86_400);
    std::fs::File::options().write(true).open(&file).unwrap().set_modified(year_2105).unwrap();
    assert_eq!([0, 1, 2].map(changed), [false, true, false]);
    std::fs::write(&file, [std::fs::read(&file).unwrap(), vec![0]].concat()).unwrap();
    assert_eq!([0, 1, 2].map(changed), [true, false, false]);
    std::fs::write(&file, [0; 1000]).unwrap();
    assert!(cloud_chunk(&store, 2).unwrap_err().to_string().contains("cut short"));
    std::fs::remove_file(&file).unwrap();
    assert!(cloud_chunk(&store, 2).unwrap_err().to_string().contains("is missing"));
}

/// A file that its server refuses (403) is an error that says so, not a missing file, in a bucket or on a
/// server.
#[test]
fn a_file_its_server_refuses_is_not_called_missing() {
    let dir = tempfile::tempdir().unwrap();
    let url = serve_virtual(dir.path(), None);
    options(&url, &[]);
    for (array, file) in [("cloud", "bucket/files/cloud.bin"), ("web", "files/web.zip")] {
        std::fs::write(dir.path().join(format!("{file}.denied")), b"").unwrap();
        let error = pixels(&format!("ZARR:\"{url}/a.icechunk\":/{array}")).unwrap_err().to_string();
        assert!(error.contains("status 403") && !error.contains("is missing"), "{array}: {error}");
    }
}

/// The location of a file in S3 is a URL, as Icechunk reads it: `%20` is a space of the name.
#[test]
fn the_name_of_an_s3_file_is_decoded_once() {
    let dir = tempfile::tempdir().unwrap();
    let url = serve_virtual(dir.path(), None);
    options(&url, &[]);
    edit_manifests(dir.path(), &format!("{url}/files/web.zip"), "s3://bucket/files/a%20b%23c%2525d.zp");
    // The file whose name is asked as that.
    std::fs::rename(dir.path().join("files/web.zip"), dir.path().join("bucket/files/a%20b%23c%2525d.zp")).unwrap();
    let expected: Vec<f64> = (0..80).flat_map(|y| (0..70).map(move |x| value(y, x).into())).collect();
    assert_eq!(pixels(&format!("ZARR:\"{url}/a.icechunk\":/web")).unwrap(), expected);
}

/// The first read does not choose the options of the next ones.
#[test]
fn the_options_of_a_read_are_not_kept_for_the_next() {
    let dir = tempfile::tempdir().unwrap();
    let url = serve_virtual(dir.path(), None);
    options(&url, &[]);
    let mut opened = LazyRaster::open(&format!("ZARR:\"{url}/a.icechunk\":/web")).unwrap();
    // No answer is that fast.
    options(&url, &[("GDAL_HTTP_TIMEOUT", "0.000001"), ("GDAL_HTTP_MAX_RETRY", "0")]);
    let _ = opened.read();
    terrio::config::pop_scope();
    opened.read().unwrap();
}

/// Who wrote a repository on a server does not choose where the user's credentials go.
#[test]
fn credentials_are_sent_outside_a_repository_on_a_server_only_with_consent() {
    let (dir, other) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let elsewhere = serve_virtual(other.path(), None);
    let url = serve_virtual(dir.path(), Some(&elsewhere));
    let keys = [("AWS_NO_SIGN_REQUEST", "NO"), ("AWS_ACCESS_KEY_ID", "KEY"), ("AWS_SECRET_ACCESS_KEY", "SECRET")];
    let header = [("GDAL_HTTP_HEADERS", "Authorization: Bearer SECRET")];
    let consent = ("TERRIO_STAC_ALLOW_CREDENTIALED_ASSETS", "YES");
    let (local, served) = (dir.path().join("a.icechunk").display().to_string(), format!("{url}/a.icechunk"));
    for (credentials, array) in [(&keys[..], "cloud"), (&header[..], "web")] {
        options(&url, credentials);
        assert!(pixels(&format!("ZARR:\"{local}\":/{array}")).is_ok(), "{array}: a local repository is the user's");
        let error = pixels(&format!("ZARR:\"{served}\":/{array}")).unwrap_err().to_string();
        assert!(error.contains("Icechunk: ") && error.contains(consent.0) && !error.contains("SECRET"), "{error}");
        options(&url, &[credentials, &[consent]].concat());
        assert!(pixels(&format!("ZARR:\"{served}\":/{array}")).is_ok(), "{array}: with consent");
        // Each read asks for it, not the open.
        let mut opened = LazyRaster::open(&format!("ZARR:\"{served}\":/{array}")).unwrap();
        options(&url, &[credentials, &[(consent.0, "NO")]].concat());
        let error = opened.read().map(|_| ()).unwrap_err().to_string();
        assert!(error.contains("Icechunk: ") && error.contains(consent.0), "{array}: {error}");
        // Also for the chunks that an earlier read, with it, left in memory.
        let window = Window { x: 1, y: 1, width: 2, height: 2 };
        options(&url, &[credentials, &[consent]].concat());
        opened.read_window(window, &Default::default()).unwrap();
        options(&url, &[credentials, &[(consent.0, "NO")]].concat());
        let error = opened.read_window(window, &Default::default()).map(|_| ()).unwrap_err().to_string();
        assert!(error.contains("Icechunk: ") && error.contains(consent.0), "{array}: {error}");
        for _ in 0..5 {
            terrio::config::pop_scope();
        }
    }
    // The files of the repository's own server get the header that the repository's do.
    options(&elsewhere, &header);
    assert!(pixels(&format!("ZARR:\"{elsewhere}/a.icechunk\":/web")).is_ok());
    // Not when that server sends the reader to a repository of another one, which chooses the files.
    std::fs::write(other.path().join("moved-to"), format!("{url}/a.icechunk")).unwrap();
    let error = pixels(&format!("ZARR:\"{elsewhere}/moved.icechunk\":/web")).unwrap_err().to_string();
    assert!(error.contains(consent.0), "{error}");
}
