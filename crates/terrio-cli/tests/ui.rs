//! `terrio ui` through the binary: a real server answering real HTTP.
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::process::{Child, Command, Stdio};

/// A running `terrio ui`, killed when dropped.
struct Ui {
    child: Child,
    addr: String,
    token: String,
    redirect_dir: Option<std::path::PathBuf>,
}

impl Drop for Ui {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(path) = self.redirect_dir.take() {
            let _ = std::fs::remove_dir_all(path);
        }
    }
}

fn start(cwd: &std::path::Path) -> Ui {
    let mut child = Command::new(env!("CARGO_BIN_EXE_terrio"))
        .args(["ui", "--no-open"])
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap()).read_line(&mut line).unwrap();
    let url = line.trim().strip_prefix("terrio ui: http://").unwrap_or_else(|| panic!("unexpected first line: {line}"));
    let (addr, token) = url.split_once("/#token=").unwrap();
    assert!(addr.starts_with("127.0.0.1:"), "listens on the loopback interface only: {addr}");
    assert_eq!(token.len(), 32);
    Ui { addr: addr.to_string(), token: token.to_string(), child, redirect_dir: None }
}

impl Ui {
    /// Sends a request with the given extra headers: the status, the raw head and the body.
    fn send(&self, method: &str, path: &str, headers: &str, body: &str) -> (u16, String, String) {
        let mut stream = TcpStream::connect(&self.addr).unwrap();
        write!(stream, "{method} {path} HTTP/1.1\r\nHost: {}\r\n{headers}Content-Length: {}\r\n\r\n{body}", self.addr, body.len()).unwrap();
        let mut reply = String::new();
        stream.read_to_string(&mut reply).unwrap();
        let (head, body) = reply.split_once("\r\n\r\n").unwrap();
        (head.split(' ').nth(1).unwrap().parse().unwrap(), head.to_string(), body.to_string())
    }

    fn api(&self, path: &str, body: Value) -> (u16, Value) {
        let token = format!("X-Terrio-Token: {}\r\n", self.token);
        let (status, _, reply) = self.send("POST", path, &token, &body.to_string());
        (status, serde_json::from_str(&reply).unwrap())
    }

    fn run(&self, name: &str, args: &[&str]) -> (u16, Value) {
        self.api("/api/run", json!({"name": name, "arguments": {"args": args}}))
    }
}

const POINTS: &str =
    r#"{"type":"FeatureCollection","features":[{"type":"Feature","properties":{"a":1},"geometry":{"type":"Point","coordinates":[1,2]}}]}"#;

#[test]
fn serves_the_page_without_the_token_and_the_api_only_with_it() {
    let dir = tempfile::tempdir().unwrap();
    let ui = start(dir.path());

    let (status, head, page) = ui.send("GET", "/", "", "");
    assert_eq!(status, 200);
    assert!(head.contains("Content-Security-Policy: default-src 'none'") && page.contains("<title>Terrio</title>"));
    assert!(!page.contains(&ui.token), "the page must not embed the secret");

    assert_eq!(ui.send("GET", "/api/catalog", "", "").0, 403);
    let (status, _, _) = ui.send("POST", "/api/run", "", &json!({"name": "formats"}).to_string());
    assert_eq!(status, 403);
    assert_eq!(ui.send("GET", "/missing", "", "").0, 404);
    assert_eq!(ui.send("DELETE", "/", "", "").0, 405);

    let token = format!("X-Terrio-Token: {}\r\n", ui.token);
    let (status, _, catalog) = ui.send("GET", "/api/catalog", &token, "");
    assert_eq!(status, 200);
    let catalog: Value = serde_json::from_str(&catalog).unwrap();
    assert_eq!(catalog["catalog"]["schema_version"], "0.1.30");
    let names: Vec<&str> =
        catalog["catalog"]["command"]["subcommands"].as_array().unwrap().iter().map(|c| c["name"].as_str().unwrap()).collect();
    assert!(names.contains(&"warp") && names.contains(&"vsi"));
    assert!(!names.contains(&"ui") && !names.contains(&"mcp"), "the servers are not commands to run from a form");
}

#[test]
fn runs_commands_and_reports_failures_as_results() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("points.geojson"), POINTS).unwrap();
    let ui = start(dir.path());

    // A relative path is taken from the directory `terrio ui` started in.
    let (status, reply) = ui.run("convert", &["points.geojson", "points.csv"]);
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["isError"], false, "{reply}");
    assert!(std::fs::read_to_string(dir.path().join("points.csv")).unwrap().contains('1'));

    let (status, reply) = ui.run("info", &["missing.tif"]);
    assert_eq!(status, 200);
    assert_eq!(reply["isError"], true);
    assert!(reply["content"][0]["text"].as_str().unwrap().contains("missing.tif"), "{reply}");

    // Nested commands take their path as the first arguments.
    let (status, reply) = ui.run("vsi", &["list", "."]);
    assert_eq!((status, &reply["isError"]), (200, &json!(false)), "{reply}");
    assert!(reply["content"][0]["text"].as_str().unwrap().contains("points.geojson"), "{reply}");

    for name in ["ui", "mcp", "not-a-command"] {
        let (status, reply) = ui.run(name, &[]);
        assert_eq!(status, 400, "{name}: {reply}");
    }
    assert_eq!(ui.send("POST", "/api/run", &format!("X-Terrio-Token: {}\r\n", ui.token), "not json").0, 400);
}

#[test]
fn survives_clients_that_leave_during_a_reply() {
    let dir = tempfile::tempdir().unwrap();
    let ui = start(dir.path());
    // The catalog outgrows the socket's buffers, so the server writes to a closed connection.
    for _ in 0..5 {
        let mut stream = TcpStream::connect(&ui.addr).unwrap();
        write!(stream, "GET /api/catalog HTTP/1.1\r\nHost: {}\r\nX-Terrio-Token: {}\r\n\r\n", ui.addr, ui.token).unwrap();
    }
    std::thread::sleep(std::time::Duration::from_millis(500));
    assert_eq!(ui.send("GET", "/", "", "").0, 200);
}

#[test]
fn lists_directories_for_the_file_picker() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("points.geojson"), POINTS).unwrap();
    let ui = start(dir.path());
    let (status, reply) = ui.api("/api/list", json!({}));
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["entries"][0]["name"], "points.geojson");
    assert_eq!(reply["entries"][0]["size"], POINTS.len());
    let (status, _) = ui.api("/api/list", json!({"path": dir.path().join("missing")}));
    assert_eq!(status, 400);
}

#[test]
fn open_view_accepts_global_threads_option() {
    let dir = tempfile::tempdir().unwrap();
    let grid = dir.path().join("grid.asc");
    std::fs::write(&grid, "ncols 2\nnrows 2\nxllcorner 0\nyllcorner 0\ncellsize 1\n1 2\n3 4\n").unwrap();
    let ui = start(dir.path());

    let (status, reply) = ui.api("/api/view", json!({"args": ["--threads=2", "grid.asc"]}));
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["width"], 2);
    assert_eq!(reply["height"], 2);
    let generation = reply["generation"].as_u64().unwrap();

    let mut stream = TcpStream::connect(&ui.addr).unwrap();
    write!(
        stream,
        "GET /api/tile?g={generation}&x=0&y=0&w=2&h=2&tw=2&th=2 HTTP/1.1\r\nHost: {}\r\nX-Terrio-Token: {}\r\n\r\n",
        ui.addr, ui.token
    )
    .unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).unwrap();
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = std::str::from_utf8(&raw[..split]).unwrap();
    assert!(head.starts_with("HTTP/1.1 200 OK"), "{head}");
    assert!(raw[split + 4..].starts_with(b"\x89PNG"));

    let (status, _) = ui.api("/api/view", json!({"args": ["--threads=0", "grid.asc"]}));
    assert_eq!(status, 400);
}

#[test]
fn is_not_in_the_catalog_and_a_metadata_request_does_not_start_it() {
    let output = Command::new(env!("CARGO_BIN_EXE_terrio")).args(["ui", "--json-usage"]).stdin(Stdio::null()).output().unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
}

/// Exercise both launch paths with an actual opener process, without starting a user's browser.
#[cfg(target_os = "linux")]
#[test]
fn browser_launches_use_private_files_for_ui_and_view() {
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, Instant};
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    let opener = bin.join("xdg-open");
    std::fs::write(&opener, "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$TERRIO_TEST_BROWSER_ARGS\"\n").unwrap();
    std::fs::set_permissions(&opener, std::fs::Permissions::from_mode(0o700)).unwrap();
    let points = dir.path().join("points.geojson");
    std::fs::write(&points, POINTS).unwrap();
    for map in [false, true] {
        let record = dir.path().join(if map { "view-args" } else { "ui-args" });
        let mut command = Command::new(env!("CARGO_BIN_EXE_terrio"));
        command.arg(if map { "view" } else { "ui" });
        if map {
            command.arg(&points);
        }
        let mut child =
            command.env("PATH", &bin).env("TERRIO_TEST_BROWSER_ARGS", &record).stdin(Stdio::null()).stdout(Stdio::piped()).spawn().unwrap();
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap()).read_line(&mut line).unwrap();
        let url = line.trim().split_once(": ").unwrap().1;
        let (address, token) = url.strip_prefix("http://").unwrap().split_once("#token=").unwrap();
        let mut ui = Ui { child, addr: address.split('/').next().unwrap().into(), token: token.into(), redirect_dir: None };
        let deadline = Instant::now() + Duration::from_secs(10);
        let arguments = loop {
            if let Ok(arguments) = std::fs::read_to_string(&record)
                && arguments.ends_with('\n')
            {
                break arguments;
            }
            assert!(Instant::now() < deadline, "the browser launcher did not run");
            std::thread::sleep(Duration::from_millis(10));
        };
        let path = std::path::Path::new(arguments.trim_end());
        let parent = path.parent().unwrap();
        assert_eq!(parent.parent(), Some(std::env::temp_dir().as_path()));
        assert!(parent.file_name().unwrap().to_string_lossy().starts_with("terrio-ui-"));
        ui.redirect_dir = Some(parent.to_path_buf());
        assert_eq!(arguments.lines().count(), 1);
        assert!(!arguments.contains(token) && !arguments.contains("#token="));
        assert!(std::fs::read_to_string(path).unwrap().contains(url));
        assert_eq!(std::fs::metadata(path).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::metadata(path.parent().unwrap()).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(ui.send("GET", if map { "/map" } else { "/" }, "", "").0, 200);
        // The child is killed without unwinding, so expire its token before removing its file.
        drop(ui);
        assert!(!parent.exists(), "the test server removes its redirect after shutdown");
    }
}
