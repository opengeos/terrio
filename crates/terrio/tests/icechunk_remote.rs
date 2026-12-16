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

fn fixture(version: u8) -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("tests/data/icechunk/v{version}"))
}

fn pixels(name: &str) -> terrio::Result<Vec<f64>> {
    Ok(LazyRaster::open(name)?.read()?.raster.data.to_f64_vec())
}

#[test]
fn a_repository_is_read_as_the_local_one() {
    for version in [1, 2] {
        let dir = tempfile::tempdir().unwrap();
        copy(&fixture(version), &dir.path().join("a.icechunk"));
        copy(&fixture(version), &dir.path().join("plain/name"));
        let (url, ..) = serve(dir.path().to_path_buf());
        let local = fixture(version).display().to_string();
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
    for (version, first) in [(1, "DZXFYB36D230DVQ5ZZKG"), (2, "K605T345WYHRPDVZS240")] {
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
    copy(&fixture(1), &repo);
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
        copy(&fixture(2), &repo);
        copy(&repo.join(folder), &aside);
        for e in std::fs::read_dir(repo.join(folder)).unwrap().flatten() {
            std::fs::write(e.path(), "<html>busy</html>").unwrap();
        }
        let (url, ..) = serve(dir.path().to_path_buf());
        let name = format!("{url}/a.icechunk");
        assert_eq!(LazyRaster::open(&name).is_ok(), opens);
        assert!(pixels(&name).is_err());
        copy(&aside, &repo.join(folder));
        assert_eq!(pixels(&name).unwrap(), pixels(&fixture(2).display().to_string()).unwrap(), "{folder}");
    }
}

#[test]
fn what_cannot_be_read_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    copy(&fixture(2), &dir.path().join("a.icechunk"));
    std::fs::remove_dir_all(dir.path().join("a.icechunk/chunks")).unwrap();
    let (url, ..) = serve(dir.path().to_path_buf());
    assert!(pixels(&format!("{url}/a.icechunk")).unwrap_err().to_string().contains("is missing"));
    for name in ["none.icechunk", "none"] {
        let error = LazyRaster::open(&format!("ZARR:\"{url}/{name}\"")).map(drop).unwrap_err().to_string();
        assert!(error.contains("no Zarr metadata"), "{error}");
    }
}
