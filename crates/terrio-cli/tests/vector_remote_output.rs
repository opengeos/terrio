//! Commands that refuse to replace an existing output look for an object in its store, also when
//! the credentials write but cannot read.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};

/// The objects put, by path.
type Puts = Arc<Mutex<Vec<(String, Vec<u8>)>>>;

/// A store whose reads of objects are all answered 403, as for credentials that write but cannot read
/// (a listing is empty); the objects put are counted, by path.
fn write_only_store() -> (String, Puts) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let puts: Puts = Arc::default();
    let kept = puts.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let puts = kept.clone();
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
                let mut out = "";
                let mut extra = "";
                let status = if method == "PUT" {
                    puts.lock().unwrap().push((path.to_string(), body));
                    "200 OK"
                } else if path.starts_with("/bucket/seen.parquet") {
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
    (endpoint, puts)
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
    let (endpoint, puts) = write_only_store();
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
    let (endpoint, puts) = write_only_store();
    let url = "s3://bucket/seen.parquet?sv=1&sig=SECRET";
    for args in [vec!["rename-layer", input, url, "--output-layer", "sites"], vec!["edit", input, url, "--crs", "EPSG:4326"]] {
        let refused = terrio(&endpoint, &args);
        let error = String::from_utf8_lossy(&refused.stderr).into_owned();
        assert!(!refused.status.success() && error.contains("already exists"), "{args:?}: {error}");
        assert!(!error.contains("SECRET"), "{args:?}: {error}");
        assert!(puts.lock().unwrap().is_empty(), "{args:?} sent an object");
    }
}
