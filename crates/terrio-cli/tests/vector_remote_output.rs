//! Commands that refuse to replace an existing output look for an object in its store, also when
//! the credentials write but cannot read.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};

/// Every request line received.
type Requests = Arc<Mutex<Vec<String>>>;

/// The objects put, by path.
type Puts = Arc<Mutex<Vec<(String, Vec<u8>)>>>;

/// A store whose reads of objects are all answered 403, as for credentials that write but cannot read
/// (a listing is empty); the objects put are counted, by path.
fn write_only_store() -> (String, Puts, Requests) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let puts: Puts = Arc::default();
    let kept = puts.clone();
    let requests: Requests = Arc::default();
    let seen = requests.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let puts = kept.clone();
            let seen = seen.clone();
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut head = String::new();
                reader.read_line(&mut head).unwrap();
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if line.trim().is_empty() {
                        break;
                    }
                    if let Some((name, value)) = line.split_once(':').filter(|(n, _)| n.eq_ignore_ascii_case("content-length")) {
                        let _ = name;
                        length = value.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                let mut words = head.split_whitespace();
                let (method, path) = (words.next().unwrap(), words.next().unwrap());
                seen.lock().unwrap().push(format!("{method} {path}"));
                let mut out = "";
                let mut extra = "";
                let status = if method == "PUT" {
                    puts.lock().unwrap().push((path.to_string(), body));
                    "200 OK"
                } else if path.starts_with("/bucket/seen.") {
                    // An object that is there: its first byte, as a one-byte range asks.
                    out = "x";
                    extra = "Content-Range: bytes 0-0/1\r\n";
                    "206 Partial Content"
                } else if path.contains("list-type=2") {
                    out = "<ListBucketResult><IsTruncated>false</IsTruncated></ListBucketResult>";
                    "200 OK"
                } else {
                    "403 Forbidden"
                };
                let mut stream = stream;
                let _ = write!(stream, "HTTP/1.1 {status}\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{out}", out.len());
                let _ = method;
            });
        }
    });
    (endpoint, puts, requests)
}

fn terrio(endpoint: &str, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_terrio"))
        .args(args)
        .env("AWS_S3_ENDPOINT", endpoint)
        .env("AWS_ACCESS_KEY_ID", "TESTKEY")
        .env("AWS_SECRET_ACCESS_KEY", "secret")
        .env("AWS_REGION", "us-east-1")
        .env("AWS_VIRTUAL_HOSTING", "FALSE")
        .env_remove("AWS_PROFILE")
        .env_remove("AWS_NO_SIGN_REQUEST")
        .output()
        .unwrap()
}

/// With credentials that cannot read, the object cannot be told from none: `rename-layer` and `edit` send
/// nothing without `--overwrite`, and replace the object with it.
#[test]
fn an_object_that_cannot_be_read_is_replaced_only_with_overwrite() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.geojson");
    std::fs::write(&input, r#"{"type":"FeatureCollection","name":"zones","features":[{"type":"Feature","properties":{"a":1},"geometry":{"type":"Point","coordinates":[1,2]}}]}"#).unwrap();
    let input = input.to_str().unwrap();
    let (endpoint, puts, _) = write_only_store();
    let url = "s3://bucket/out.parquet";
    for args in [vec!["rename-layer", input, url, "--output-layer", "sites"], vec!["edit", input, url, "--crs", "EPSG:4326"]] {
        let refused = terrio(&endpoint, &args);
        let error = String::from_utf8_lossy(&refused.stderr).into_owned();
        assert!(!refused.status.success() && error.contains("cannot tell whether the file exists"), "{args:?}: {error}");
        assert!(puts.lock().unwrap().is_empty(), "{args:?} sent an object");
        let mut replacing = args.clone();
        replacing.push("--overwrite");
        let done = terrio(&endpoint, &replacing);
        assert!(done.status.success(), "{replacing:?}: {}", String::from_utf8_lossy(&done.stderr));
        assert_eq!(puts.lock().unwrap().drain(..).count(), 1, "{replacing:?}");
    }
}

/// The refusal to replace an existing output does not name the signed query of its URL.
#[test]
fn the_refusal_to_replace_an_object_does_not_name_its_credentials() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.geojson");
    std::fs::write(&input, r#"{"type":"FeatureCollection","name":"zones","features":[{"type":"Feature","properties":{"a":1},"geometry":{"type":"Point","coordinates":[1,2]}}]}"#).unwrap();
    let input = input.to_str().unwrap();
    let (endpoint, puts, _) = write_only_store();
    let url = "s3://bucket/seen.parquet?sv=1&sig=SECRET";
    for args in [vec!["rename-layer", input, url, "--output-layer", "sites"], vec!["edit", input, url, "--crs", "EPSG:4326"]] {
        let refused = terrio(&endpoint, &args);
        let error = String::from_utf8_lossy(&refused.stderr).into_owned();
        assert!(!refused.status.success() && error.contains("only local outputs"), "{args:?}: {error}");
        assert!(!error.contains("SECRET"), "{args:?}: {error}");
        assert!(puts.lock().unwrap().is_empty(), "{args:?} sent an object");
    }
}

/// A name no writer writes to (plain HTTP with a signed query) is not looked for, and an object named as a
/// Zarr store is one file for a vector output.
#[test]
fn only_the_names_of_writers_are_looked_for() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.geojson");
    std::fs::write(&input, r#"{"type":"FeatureCollection","name":"zones","features":[{"type":"Feature","properties":{"a":1},"geometry":{"type":"Point","coordinates":[1,2]}}]}"#).unwrap();
    let input = input.to_str().unwrap();
    let (endpoint, puts, requests) = write_only_store();
    let plain = format!("{endpoint}/x.parquet?sv=1&sig=SECRET");
    for args in [vec!["rename-layer", input, &plain, "--output-layer", "sites"], vec!["edit", input, &plain, "--crs", "EPSG:4326"]] {
        let refused = terrio(&endpoint, &args);
        let error = String::from_utf8_lossy(&refused.stderr).into_owned();
        assert!(!refused.status.success() && error.contains("only local outputs") && !error.contains("SECRET"), "{args:?}: {error}");
        assert!(requests.lock().unwrap().is_empty(), "{args:?} looked for it: {:?}", requests.lock().unwrap());
    }
    let zarr = "s3://bucket/seen.zarr";
    for args in [
        vec!["rename-layer", input, zarr, "-f", "Parquet", "--output-layer", "sites"],
        vec!["edit", input, zarr, "-f", "Parquet", "--crs", "EPSG:4326"],
    ] {
        let refused = terrio(&endpoint, &args);
        let error = String::from_utf8_lossy(&refused.stderr).into_owned();
        assert!(!refused.status.success() && error.contains("already exists"), "{args:?}: {error}");
        assert!(puts.lock().unwrap().is_empty(), "{args:?} sent an object");
    }
}

/// A local file whose name reads as an archive is looked for as a local file: `export-schema` does not
/// replace it without `--overwrite`.
#[test]
fn a_local_file_named_as_an_archive_is_not_replaced_without_overwrite() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.geojson");
    std::fs::write(&input, r#"{"type":"FeatureCollection","name":"zones","features":[{"type":"Feature","properties":{"a":1},"geometry":{"type":"Point","coordinates":[1,2]}}]}"#).unwrap();
    let input = input.to_str().unwrap();
    for name in ["backup.zip", "backup.tar", "backup.7z"] {
        let output = dir.path().join(name);
        std::fs::write(&output, "old").unwrap();
        let output = output.to_str().unwrap();
        let refused = terrio("http://127.0.0.1:9", &["export-schema", input, "-o", output]);
        let error = String::from_utf8_lossy(&refused.stderr).into_owned();
        assert!(!refused.status.success() && error.contains("already exists"), "{name}: {error}");
        assert_eq!(std::fs::read_to_string(output).unwrap(), "old", "{name}");
        let done = terrio("http://127.0.0.1:9", &["export-schema", input, "-o", output, "--overwrite"]);
        assert!(done.status.success(), "{name}: {}", String::from_utf8_lossy(&done.stderr));
        assert_ne!(std::fs::read_to_string(output).unwrap(), "old", "{name}");
    }
}
