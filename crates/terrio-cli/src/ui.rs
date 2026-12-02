//! `terrio ui`: a form for every command, in the browser, served from this machine.
//!
//! The page is generated in the browser from the same catalog as `--json-usage`, so a new command
//! or option gets its form without a change here, and runs commands exactly as MCP does: each one
//! in a child process of terrio ([`crate::mcp::call_tool`]). Closing the connection, which is how
//! the page cancels a run, kills the command.
//!
//! The server runs commands as the user, so a web page or another local user must not reach it.
//! It listens on the loopback interface only; every API request needs the session's random token
//! in a header, which a cross-site page cannot send without a preflight this server never grants;
//! and the `Host` and `Origin` headers must name this server, which stops DNS rebinding. The token
//! travels in the URL's fragment, which browsers do not send to servers or in `Referer` headers.
//! Browser launchers receive a private redirect file's path, never the token URL.

use crate::cmd::preview::Style;
use crate::mcp;
use serde_json::{Value, json};
use std::ffi::OsString;
use std::io::{ErrorKind, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::{MAIN_SEPARATOR_STR, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use terrio::Window;
use terrio::ops::render::Renderer;

/// The page: one file with no external resources, so that it works offline.
const PAGE: &str = include_str!("ui.html");
/// The map, one file likewise.
const MAP_PAGE: &str = include_str!("map.html");
/// The longest side of a map tile, in pixels.
const MAX_TILE: usize = 1024;
/// The longest request head accepted, in bytes.
const MAX_HEAD: usize = 64 << 10;
/// The longest request body accepted, in bytes.
const MAX_BODY: usize = 1 << 20;
/// The most connections handled at once; more are dropped, which bounds threads and memory. A
/// local process without the token can still fill the slots, each for up to [`REQUEST_TIMEOUT`],
/// and so block the page while it does: a nuisance on the user's own computer, not a way in. A
/// browser keeps few open, plus one per running command.
const MAX_CONNECTIONS: usize = 64;
/// How long a client may take to send its whole request.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// How often a run checks whether its command is done and its client still there.
const POLL: Duration = Duration::from_millis(50);
/// Arguments of `terrio ui`.
#[derive(clap::Args)]
pub struct Args {
    /// The port to listen on, on 127.0.0.1. 0 picks a free one.
    #[arg(long, default_value_t = 0)]
    port: u16,
    /// Print the address without opening a browser.
    #[arg(long)]
    no_open: bool,
}

/// What every connection needs.
struct Session {
    /// The command line that runs terrio.
    terrio: Vec<OsString>,
    /// The secret every API request must carry.
    token: String,
    /// The port listened on, which `Host` and `Origin` headers must name.
    port: u16,
    /// The `--json-usage` catalog, as JSON.
    catalog: String,
    /// The page, whose script carries this session's nonce.
    page: String,
    /// The map page, whose script carries the same nonce.
    map_page: String,
    /// The `Content-Security-Policy` header, which allows only that script.
    security_policy: String,
    /// What the map draws, if anything has been opened.
    view: Mutex<Option<View>>,
    /// `terrio view`: serve the map alone, not the forms that run commands.
    map_only: bool,
}

/// The dataset on the map.
struct View {
    /// Its name, as given.
    name: String,
    /// Which opening this is, so that a map page still showing an earlier dataset is told.
    generation: u64,
    /// Its own lock, so that a tile being drawn does not hold up the session's other requests.
    /// Tiles are still drawn one at a time: the reader is not shared between threads.
    renderer: Arc<Mutex<Renderer>>,
    /// Per-view thread limit requested via `--threads` when opening the map, if any.
    threads: Option<usize>,
}

/// Arguments of `terrio view`.
#[derive(clap::Args)]
pub struct ViewArgs {
    /// Input raster or vector dataset (local, remote or archive member).
    input: String,
    #[command(flatten)]
    style: Style,
    /// The port to listen on, on 127.0.0.1. 0 picks a free one.
    #[arg(long, default_value_t = 0)]
    port: u16,
    /// Print the address without opening a browser.
    #[arg(long)]
    no_open: bool,
    /// Print what the map needs to know of the dataset, as JSON, instead of serving it. For the
    /// browser build (terrio.dev/web), which draws the map without a server.
    #[arg(long, hide = true, conflicts_with = "tiles")]
    info_json: bool,
    /// Draw these tiles instead of serving the map: `x,y,w,h,tw,th` (the source window and the
    /// tile's size in pixels), separated by `;`. Each is written to standard output as a PNG
    /// preceded by its length (32 bits, little-endian), or a length of 0 for a tile that failed,
    /// whose error goes to standard error. For the browser build, which runs one command per batch.
    #[arg(long, hide = true, value_name = "TILES")]
    tiles: Option<String>,
}

/// Serves a map of a dataset until the process is stopped.
pub fn view(args: ViewArgs) -> terrio::Result<()> {
    let mut renderer = crate::cmd::preview::renderer(&args.input, &args.style)?;
    if args.info_json {
        println!("{}", view_json(&args.input, 1, &renderer));
        return Ok(());
    }
    if let Some(tiles) = &args.tiles {
        return draw_tiles(&mut renderer, tiles, &mut std::io::stdout().lock());
    }
    let listener = TcpListener::bind(("127.0.0.1", args.port))?;
    let mut session = session(Vec::new(), listener.local_addr()?.port())?;
    session.map_only = true;
    *lock(&session.view) = Some(View { name: args.input, generation: 1, renderer: Arc::new(Mutex::new(renderer)), threads: None });
    let url = format!("http://127.0.0.1:{}/map#token={}", session.port, session.token);
    let mut out = std::io::stdout();
    let _ = writeln!(out, "terrio view: {url}\nPress Ctrl-C to stop.");
    let _ = out.flush();
    let _redirect = if args.no_open { None } else { open_browser(&url) };
    accept(&listener, &Arc::new(session));
    Ok(())
}

/// The value behind a mutex, also after a panic on another connection's thread.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Serves the page until the process is stopped.
pub fn serve(args: Args, terrio: Vec<OsString>) -> std::io::Result<()> {
    let listener = TcpListener::bind(("127.0.0.1", args.port))?;
    let session = session(terrio, listener.local_addr()?.port())?;
    let url = format!("http://127.0.0.1:{}/#token={}", session.port, session.token);
    let mut out = std::io::stdout();
    let _ = writeln!(out, "terrio ui: {url}\nPress Ctrl-C to stop.");
    let _ = out.flush();
    let _redirect = if args.no_open { None } else { open_browser(&url) };
    accept(&listener, &Arc::new(session));
    Ok(())
}

/// A session with a new token.
fn session(terrio: Vec<OsString>, port: u16) -> std::io::Result<Session> {
    let token = random_hex()?;
    let nonce = random_hex()?;
    let script = format!("<script nonce=\"{nonce}\">");
    let page = PAGE.replacen("<script>", &script, 1);
    let map_page = MAP_PAGE.replacen("<script>", &script, 1);
    let security_policy = format!(
        "default-src 'none'; script-src 'nonce-{nonce}'; style-src 'unsafe-inline'; img-src data:; connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'"
    );
    let catalog = crate::usage::requested(&["terrio".into(), "--json-usage".into()]).expect("the root catalog").to_string();
    Ok(Session { terrio, token, port, catalog, page, map_page, security_policy, view: Mutex::new(None), map_only: false })
}

/// 128 random bits, in hexadecimal.
fn random_hex() -> std::io::Result<String> {
    let mut secret = [0u8; 16];
    getrandom::fill(&mut secret).map_err(|e| std::io::Error::other(format!("no random numbers for the session: {e}")))?;
    Ok(secret.iter().map(|b| format!("{b:02x}")).collect())
}

/// Spawns a connection worker with the CLI stack size, propagating any active scoped thread limit
/// from the calling thread without changing the uncapped path.
fn spawn_connection<F>(closed: Closed, f: F)
where
    F: FnOnce() + Send + 'static,
{
    let inherited = terrio::__private::scoped_thread_limit();
    // The stack of `run_as`: checking a command's name builds the command catalog. A thread
    // that cannot start drops its connection, and the server carries on.
    let _ = std::thread::Builder::new().stack_size(crate::STACK_SIZE).spawn(move || {
        let _closed = closed;
        match inherited {
            Some(limit) => terrio::with_thread_limit(limit, f),
            None => f(),
        }
    });
}

/// Answers connections, each on a thread of its own, since a run lasts as long as its command.
fn accept(listener: &TcpListener, session: &Arc<Session>) {
    let open = Arc::new(AtomicUsize::new(0));
    for stream in listener.incoming() {
        let Ok(stream) = stream else {
            // Out of file descriptors, say: do not spin until some are free.
            std::thread::sleep(POLL);
            continue;
        };
        if open.load(Ordering::Relaxed) >= MAX_CONNECTIONS {
            continue;
        }
        open.fetch_add(1, Ordering::Relaxed);
        let closed = Closed(open.clone());
        let session = session.clone();
        spawn_connection(closed, move || connection(stream, &session));
    }
}

/// Counts a connection as closed when dropped, whichever way its thread ends or fails to start.
struct Closed(Arc<AtomicUsize>);

impl Drop for Closed {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// A private HTML file that redirects to the session URL. Kept alive for the server's lifetime
/// because launchers can return before the browser has read it. The server's accept loop
/// has no graceful return, so successful launches leave the directory behind after process
/// termination, containing an expired session token.
fn browser_redirect(url: &str) -> std::io::Result<tempfile::TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix("terrio-ui-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    let directory = builder.tempdir()?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(directory.path().join("open.html"))?;
    let escaped = url.replace('&', "&amp;").replace('"', "&quot;").replace('<', "&lt;").replace('>', "&gt;");
    write!(
        file,
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>Terrio</title>\
        <meta http-equiv=\"refresh\" content=\"0;url={escaped}\"></head>\
        <body><a href=\"{escaped}\">Open Terrio</a></body></html>"
    )?;
    Ok(directory)
}

/// The browser launcher, with a file path rather than a secret in its arguments.
fn browser_command(path: &Path) -> Command {
    let mut command = if cfg!(target_os = "macos") {
        Command::new("open")
    } else if cfg!(windows) {
        // Not `cmd /c start`, whose parser would reinterpret the path.
        let mut c = Command::new("rundll32");
        c.arg("url.dll,FileProtocolHandler");
        c
    } else {
        Command::new("xdg-open")
    };
    command.arg(path).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    command
}

/// Opens a private redirect file in the default browser. On failure the printed address is
/// available to paste manually; never fall back to putting its token in process arguments.
fn open_browser(url: &str) -> Option<tempfile::TempDir> {
    let directory = match browser_redirect(url) {
        Ok(directory) => directory,
        Err(error) => {
            eprintln!("Could not prepare the browser launch: {error}. Open the printed address manually.");
            return None;
        }
    };
    match browser_command(&directory.path().join("open.html")).spawn() {
        Ok(mut child) => {
            std::thread::spawn(move || child.wait());
            Some(directory)
        }
        Err(error) => {
            eprintln!("Could not launch the browser: {error}. Open the printed address manually.");
            None
        }
    }
}

/// A request's parts that matter here.
#[derive(Debug)]
struct Request {
    method: String,
    path: String,
    /// What follows `?` in the request target, if anything.
    query: String,
    /// Header names in lower case, with their values.
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
    }
}

/// Reads one request; a malformed or oversized one is an error whose text goes to the client.
fn read_request(stream: &mut impl Read) -> Result<Request, String> {
    let (mut data, mut buf) = (Vec::new(), [0u8; 8192]);
    let head_end = loop {
        if let Some(end) = data.windows(4).position(|w| w == b"\r\n\r\n") {
            if end > MAX_HEAD {
                return Err("request head too long".into());
            }
            break end;
        }
        if data.len() > MAX_HEAD {
            return Err("request head too long".into());
        }
        match stream.read(&mut buf) {
            Ok(0) => return Err("connection closed during the request".into()),
            Ok(n) => data.extend_from_slice(&buf[..n]),
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(e.to_string()),
        }
    };
    let head = std::str::from_utf8(&data[..head_end]).map_err(|_| "request head is not UTF-8")?;
    let mut lines = head.split("\r\n");
    let mut start = lines.next().unwrap_or_default().split(' ');
    let (method, target) = (start.next().unwrap_or_default().to_string(), start.next().ok_or("malformed request line")?);
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let (path, query) = (path.to_string(), query.to_string());
    let headers: Vec<(String, String)> =
        lines.filter_map(|l| l.split_once(':')).map(|(n, v)| (n.trim().to_ascii_lowercase(), v.trim().to_string())).collect();
    let length = headers.iter().find(|(n, _)| n == "content-length").map_or(Ok(0), |(_, v)| v.parse::<usize>());
    let length = length.map_err(|_| "bad content length")?;
    if length > MAX_BODY {
        return Err("request body too long".into());
    }
    let mut body = data[head_end + 4..].to_vec();
    while body.len() < length {
        match stream.read(&mut buf) {
            Ok(0) => return Err("connection closed during the request".into()),
            Ok(n) => body.extend_from_slice(&buf[..n]),
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(e.to_string()),
        }
    }
    body.truncate(length);
    Ok(Request { method, path, query, headers, body })
}

/// Reads a socket until a deadline shared by all its reads, so that a client sending a byte now
/// and then cannot hold its connection for longer.
struct UntilDeadline<'a> {
    stream: &'a TcpStream,
    deadline: Instant,
}

impl Read for UntilDeadline<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let remaining = self.deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(std::io::Error::new(ErrorKind::TimedOut, "request took too long"));
        }
        self.stream.set_read_timeout(Some(remaining))?;
        let mut stream = self.stream;
        stream.read(buf)
    }
}

/// Handles one connection, which carries one request.
fn connection(mut stream: TcpStream, session: &Session) {
    let _ = stream.set_write_timeout(Some(REQUEST_TIMEOUT));
    let request = read_request(&mut UntilDeadline { stream: &stream, deadline: Instant::now() + REQUEST_TIMEOUT });
    let reply = match request {
        Ok(request) if session.map_only && !map_route(&request) => failure(404, "not found: terrio view serves the map alone"),
        Ok(request) => match check(&request, session) {
            Ok(()) if request.method == "POST" && request.path == "/api/run" => match parse_run(&request) {
                Ok((name, args)) => match run_until_client_leaves(&stream, session, &name, args) {
                    Some(result) => (200, "application/json", result.to_string()),
                    None => return,
                },
                Err(message) => failure(400, &message),
            },
            Ok(()) if request.path == "/api/tile" && request.method == "GET" => match tile(&request.query, session) {
                Ok(png) => {
                    respond_bytes(&mut stream, (200, "image/png"), &png, &session.security_policy);
                    return;
                }
                Err(reply) => reply,
            },
            Ok(()) => route(&request, session),
            Err(reply) => reply,
        },
        Err(message) => failure(400, &message),
    };
    respond(&mut stream, reply, &session.security_policy);
}

/// Whether a request is one `terrio view` answers: the map page, the dataset's description and
/// its tiles. Opening another dataset and running commands are for `terrio ui`.
fn map_route(request: &Request) -> bool {
    request.method == "GET" && matches!(request.path.as_str(), "/map" | "/api/view" | "/api/tile")
}

/// A reply's status, content type and body.
type Reply = (u16, &'static str, String);

fn failure(status: u16, message: &str) -> Reply {
    (status, "application/json", json!({"error": message}).to_string())
}

/// Refuses a request not meant for this server, or an API request without the token.
fn check(request: &Request, session: &Session) -> Result<(), Reply> {
    let mut hosts = vec![format!("127.0.0.1:{}", session.port), format!("localhost:{}", session.port)];
    if session.port == 80 {
        hosts.push("127.0.0.1".to_string());
        hosts.push("localhost".to_string());
    }
    if !request.header("host").is_some_and(|h| hosts.iter().any(|a| a == h)) {
        return Err(failure(403, "wrong Host header"));
    }
    if request.header("origin").is_some_and(|o| !o.strip_prefix("http://").is_some_and(|h| hosts.iter().any(|a| a == h))) {
        return Err(failure(403, "wrong Origin header"));
    }
    if request.path.starts_with("/api/") && !request.header("x-terrio-token").is_some_and(|t| same_secret(t, &session.token)) {
        return Err(failure(403, "missing or wrong session token: open the address `terrio ui` printed"));
    }
    Ok(())
}

/// Compares secrets in a time that does not depend on where they differ.
fn same_secret(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0, |diff, (x, y)| diff | (x ^ y)) == 0
}

/// Every request but a run, which needs the connection.
fn route(request: &Request, session: &Session) -> Reply {
    match (request.method.as_str(), request.path.as_str()) {
        ("GET", "/") => (200, "text/html; charset=utf-8", session.page.clone()),
        ("GET", "/api/catalog") => {
            let cwd = std::env::current_dir().map(|p| p.display().to_string()).unwrap_or_default();
            let catalog = format!("{{\"cwd\":{},\"separator\":{},\"catalog\":{}}}", json!(cwd), json!(MAIN_SEPARATOR_STR), session.catalog);
            (200, "application/json", catalog)
        }
        ("GET", "/map") => (200, "text/html; charset=utf-8", session.map_page.clone()),
        ("GET", "/api/view") => view_info(session),
        ("POST", "/api/view") => match open_view(&request.body, session) {
            Ok(()) => view_info(session),
            Err(reply) => reply,
        },
        ("POST", "/api/list") => match list_directory(&request.body) {
            Ok(listing) => (200, "application/json", listing.to_string()),
            Err(message) => failure(400, &message),
        },
        (_, "/" | "/map" | "/api/catalog" | "/api/list" | "/api/run" | "/api/view") => failure(405, "method not allowed"),
        _ => failure(404, "not found"),
    }
}

/// What the map page needs to know of the dataset on the map.
fn view_info(session: &Session) -> Reply {
    // The session's lock is let go before the renderer's, which a tile being drawn may hold.
    let opened = lock(&session.view).as_ref().map(|v| (v.name.clone(), v.generation, v.renderer.clone()));
    match opened {
        None => failure(404, "no dataset is open: run preview from a form and choose Open map"),
        Some((name, generation, renderer)) => (200, "application/json", view_json(&name, generation, &lock(&renderer)).to_string()),
    }
}

/// What the map page needs to know of the dataset on the map.
fn view_json(name: &str, generation: u64, renderer: &Renderer) -> Value {
    let (width, height) = renderer.size();
    json!({
        "name": name,
        "generation": generation,
        "width": width,
        "height": height,
        "kind": renderer.kind(),
        "geoTransform": renderer.geo_transform(),
    })
}

/// `terrio view --tiles`: each tile of `spec` as a length-prefixed PNG (see [`ViewArgs::tiles`]).
/// A malformed list is refused before anything is drawn; a tile that fails to draw is reported and
/// the others are still drawn, so that one bad part does not blank the map.
fn draw_tiles(renderer: &mut Renderer, spec: &str, out: &mut impl Write) -> terrio::Result<()> {
    let bad = |message: String| terrio::Error::InvalidArgument(format!("--tiles: {message}"));
    let mut tiles = Vec::new();
    for item in spec.split(';').map(str::trim).filter(|s| !s.is_empty()) {
        let numbers = item
            .split(',')
            .map(|n| n.trim().parse::<usize>())
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| bad(format!("'{item}' is not six whole numbers")))?;
        let [x, y, w, h, tw, th] = numbers[..] else {
            return Err(bad(format!("'{item}' is not six whole numbers x,y,w,h,tw,th")));
        };
        if tw > MAX_TILE || th > MAX_TILE {
            return Err(bad(format!("'{item}': a tile is at most {MAX_TILE} pixels on a side")));
        }
        tiles.push((Window::new(x, y, w, h), tw, th));
    }
    let mut failed = 0;
    for (i, (window, tw, th)) in tiles.into_iter().enumerate() {
        match renderer.region(window, tw, th).and_then(|image| image.to_png()) {
            Ok(png) => {
                let length = u32::try_from(png.len()).map_err(|_| bad("a tile's PNG is too large".into()))?;
                out.write_all(&length.to_le_bytes())?;
                out.write_all(&png)?;
            }
            Err(e) => {
                failed += 1;
                eprintln!("terrio: tile {i}: {e}");
                out.write_all(&0u32.to_le_bytes())?;
            }
        }
    }
    out.flush()?;
    if failed > 0 {
        crate::cmd::set_exit_code(1);
    }
    Ok(())
}

/// Opens the dataset named by a `preview` command line (`{"args": […]}`) for the map, replacing any.
fn open_view(body: &[u8], session: &Session) -> Result<(), Reply> {
    use clap::FromArgMatches as _;
    let bad = |message: String| failure(400, &message);
    let params: Value = serde_json::from_slice(body).map_err(|e| bad(e.to_string()))?;
    let args: Vec<String> = params
        .get("args")
        .and_then(|a| serde_json::from_value(a.clone()).ok())
        .ok_or_else(|| bad("args must be an array of strings".into()))?;
    let matches = crate::usage::preview_command().try_get_matches_from(&args).map_err(|e| bad(e.to_string()))?;
    if matches.get_flag("json_usage") {
        return Err(bad("JSON usage is not available for this command".into()));
    }
    let threads = matches.get_one::<usize>("threads").copied();
    if threads == Some(0) {
        return Err(bad("--threads must be at least 1".into()));
    }
    let parsed = crate::cmd::preview::Args::from_arg_matches(&matches).map_err(|e| bad(e.to_string()))?;
    let renderer = match threads {
        Some(limit) => terrio::with_thread_limit(limit, || crate::cmd::preview::renderer(&parsed.input, &parsed.style)),
        None => crate::cmd::preview::renderer(&parsed.input, &parsed.style),
    }
    .map_err(|e| render_failure(&e))?;
    let mut view = lock(&session.view);
    let generation = view.as_ref().map_or(1, |v| v.generation + 1);
    *view = Some(View { name: parsed.input, generation, renderer: Arc::new(Mutex::new(renderer)), threads });
    Ok(())
}

/// A map tile: the PNG of the query's source window `x,y,w,h` at `tw` by `th` pixels, of the
/// opening `g`.
fn tile(query: &str, session: &Session) -> Result<Vec<u8>, Reply> {
    let number = |name: &str| -> Result<u64, Reply> {
        query
            .split('&')
            .find_map(|pair| pair.strip_prefix(name).and_then(|rest| rest.strip_prefix('=')))
            .and_then(|v| v.parse().ok())
            .ok_or_else(|| failure(400, &format!("the tile query needs a number {name}")))
    };
    let size = |value: u64| usize::try_from(value).map_err(|_| failure(400, "the tile query's numbers are too large"));
    let window = Window::new(size(number("x")?)?, size(number("y")?)?, size(number("w")?)?, size(number("h")?)?);
    let (tw, th) = (size(number("tw")?)?, size(number("th")?)?);
    if tw > MAX_TILE || th > MAX_TILE {
        return Err(failure(400, "the tile is too large"));
    }
    let generation = number("g")?;
    let (renderer, threads) = match &*lock(&session.view) {
        None => return Err(failure(404, "no dataset is open")),
        Some(view) if view.generation != generation => return Err(failure(409, "another dataset has been opened: reload this page")),
        Some(view) => (view.renderer.clone(), view.threads),
    };
    let draw = || lock(&renderer).region(window, tw, th).and_then(|image| image.to_png());
    let png = match threads {
        Some(limit) => terrio::with_thread_limit(limit, draw),
        None => draw(),
    };
    png.map_err(|e| render_failure(&e))
}

/// A request asked for wrongly, or a raster that needs overviews to be drawn, is the page's
/// error; anything else, a read failing, is the server's.
fn render_failure(e: &terrio::Error) -> Reply {
    match e {
        terrio::Error::InvalidArgument(_) | terrio::Error::Unsupported(_) => failure(400, &e.to_string()),
        _ => failure(500, &e.to_string()),
    }
}

/// A run's command and arguments: `{"name": …, "arguments": {"args": […]}}`, as an MCP tool call.
fn parse_run(request: &Request) -> Result<(String, Vec<OsString>), String> {
    let params: Value = serde_json::from_slice(&request.body).map_err(|e| e.to_string())?;
    mcp::tool_call(&params).map_err(|(_, message)| message)
}

/// Runs a command: its result, or `None` when the client closed the connection, which kills it.
/// A client that only shuts down its writing side counts as gone too: browsers do not do that.
fn run_until_client_leaves(stream: &TcpStream, session: &Session, name: &str, args: Vec<OsString>) -> Option<Value> {
    let cancel = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let run = scope.spawn(|| mcp::call_ui_tool(&session.terrio, name, args, &cancel));
        let watching = stream.set_nonblocking(true).is_ok();
        let mut buf = [0u8; 1];
        while !run.is_finished() {
            if watching {
                let gone = match stream.peek(&mut buf) {
                    Ok(n) => n == 0,
                    Err(e) => !matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted),
                };
                if gone {
                    cancel.store(true, Ordering::Relaxed);
                }
            }
            std::thread::sleep(POLL);
        }
        let _ = stream.set_nonblocking(false);
        run.join()
            .unwrap_or_else(|_| Some(json!({"content": [{"type": "text", "text": "the command's thread panicked"}], "isError": true})))
    })
}

/// The entries of the directory named in the request (`{"path": …}`; the working directory when
/// empty), directories first. Names that are not valid Unicode are left out, since the page could
/// not send them back, and so are names with line breaks, which its lists of paths separate by.
///
/// Windows has one tree per drive, so a directory without a parent there (`C:\`, or the root of a
/// network share) reports `"drives": true`, and `{"drives": true}` in the request lists the drives
/// in place of a directory: an empty `path`, and each drive's root as an entry.
fn list_directory(body: &[u8]) -> Result<Value, String> {
    let params: Value = serde_json::from_slice(body).map_err(|e| e.to_string())?;
    if params.get("drives").and_then(Value::as_bool) == Some(true) {
        let entries: Vec<Value> = drives().into_iter().map(|name| json!({"name": name, "dir": true, "size": null})).collect();
        return Ok(json!({"path": "", "parent": null, "drives": false, "entries": entries}));
    }
    let path = match params.get("path").and_then(Value::as_str) {
        Some(p) if !p.is_empty() => PathBuf::from(p),
        _ => std::env::current_dir().map_err(|e| e.to_string())?,
    };
    let path = std::path::absolute(&path).map_err(|e| e.to_string())?;
    let mut entries: Vec<(bool, String, Option<u64>)> = std::fs::read_dir(&path)
        .map_err(|e| format!("{}: {e}", path.display()))?
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok().filter(|name| !name.contains(['\n', '\r']))?;
            // Follows symbolic links, so that a link to a directory can be opened.
            let metadata = std::fs::metadata(entry.path()).ok();
            let is_dir = metadata.as_ref().is_some_and(|m| m.is_dir());
            Some((is_dir, name, metadata.filter(|m| m.is_file()).map(|m| m.len())))
        })
        .collect();
    entries.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.to_lowercase().cmp(&b.1.to_lowercase())));
    let entries: Vec<Value> = entries.into_iter().map(|(dir, name, size)| json!({"name": name, "dir": dir, "size": size})).collect();
    let parent = path.parent();
    let above_drives = parent.is_none() && !drives().is_empty();
    Ok(json!({"path": display(&path), "parent": parent.map(display), "drives": above_drives, "entries": entries}))
}

/// The root of each drive (`C:\`), in letter order; none where the file system is a single tree.
#[cfg(windows)]
fn drives() -> Vec<String> {
    // SAFETY: the call takes no arguments and returns a bit per drive letter, bit 0 for `A:`.
    let letters = unsafe { windows_sys::Win32::Storage::FileSystem::GetLogicalDrives() };
    (0..26u8).filter(|bit| letters & (1 << bit) != 0).map(|bit| format!("{}:\\", char::from(b'A' + bit))).collect()
}

/// The root of each drive (`C:\`), in letter order; none where the file system is a single tree.
#[cfg(not(windows))]
fn drives() -> Vec<String> {
    Vec::new()
}

fn display(path: &Path) -> String {
    path.display().to_string()
}

fn respond(stream: &mut TcpStream, (status, content_type, body): Reply, security_policy: &str) {
    respond_bytes(stream, (status, content_type), body.as_bytes(), security_policy);
}

fn respond_bytes(stream: &mut TcpStream, (status, content_type): (u16, &str), body: &[u8], security_policy: &str) {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        500 => "Internal Server Error",
        _ => "Error",
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\nContent-Security-Policy: {security_policy}\r\nReferrer-Policy: no-referrer\r\nX-Content-Type-Options: nosniff\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes()).and_then(|()| stream.write_all(body));
    let _ = stream.shutdown(Shutdown::Write);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_launch_arguments_do_not_contain_the_token() {
        let token = "browser-launch-secret";
        let url = format!("http://127.0.0.1:1234/map#token={token}");
        let directory = browser_redirect(&url).unwrap();
        let path = directory.path().join("open.html");
        let html = std::fs::read_to_string(&path).unwrap();
        assert!(html.contains(&format!("content=\"0;url={url}\"")));
        let command = browser_command(&path);
        assert_eq!(command.get_args().last(), Some(path.as_os_str()));
        assert!(command.get_args().all(|arg| !arg.to_string_lossy().contains(token)));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(directory.path()).unwrap().permissions().mode() & 0o777, 0o700);
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        drop(directory);
        assert!(!path.exists());
    }

    /// Serves a session on a free port, with `terrio` as its command line.
    #[cfg(unix)]
    fn start(terrio: Vec<OsString>) -> (std::net::SocketAddr, Arc<Session>) {
        std::thread::scope(|scope| {
            std::thread::Builder::new()
                .stack_size(crate::STACK_SIZE)
                .spawn_scoped(scope, || {
                    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
                    let addr = listener.local_addr().unwrap();
                    let session = Arc::new(session(terrio, addr.port()).unwrap());
                    let serving = session.clone();
                    std::thread::spawn(move || accept(&listener, &serving));
                    (addr, session)
                })
                .unwrap()
                .join()
                .unwrap()
        })
    }

    fn request(session: &Session, method: &str, path: &str, body: &str) -> Request {
        Request {
            method: method.into(),
            path: path.into(),
            query: String::new(),
            headers: vec![("host".into(), format!("127.0.0.1:{}", session.port)), ("x-terrio-token".into(), session.token.clone())],
            body: body.as_bytes().to_vec(),
        }
    }

    fn test_session() -> Session {
        Session {
            terrio: vec![],
            token: "secret".into(),
            port: 8000,
            catalog: "{}".into(),
            page: String::new(),
            map_page: String::new(),
            security_policy: String::new(),
            view: Mutex::new(None),
            map_only: false,
        }
    }

    #[test]
    fn refuses_foreign_hosts_origins_and_missing_tokens() {
        let s = test_session();
        assert!(check(&request(&s, "GET", "/api/catalog", ""), &s).is_ok());

        // DNS rebinding: the attacker's name resolves to 127.0.0.1, but the header names it.
        let mut r = request(&s, "GET", "/", "");
        r.headers[0].1 = "evil.example:8000".into();
        assert_eq!(check(&r, &s).unwrap_err().0, 403);
        // The right name on another port is another server.
        let mut r = request(&s, "GET", "/", "");
        r.headers[0].1 = "127.0.0.1:8001".into();
        assert_eq!(check(&r, &s).unwrap_err().0, 403);

        let mut r = request(&s, "POST", "/api/run", "");
        r.headers.push(("origin".into(), "https://evil.example".into()));
        assert_eq!(check(&r, &s).unwrap_err().0, 403);
        let mut r = request(&s, "POST", "/api/run", "");
        r.headers.push(("origin".into(), "http://localhost:8000".into()));
        assert!(check(&r, &s).is_ok());

        let mut r = request(&s, "POST", "/api/run", "");
        r.headers[1].1 = "wrong!".into();
        assert_eq!(check(&r, &s).unwrap_err().0, 403);
        let mut r = request(&s, "POST", "/api/run", "");
        r.headers.truncate(1);
        assert_eq!(check(&r, &s).unwrap_err().0, 403);
        // The page holds no secret, so it needs no token.
        let mut r = request(&s, "GET", "/", "");
        r.headers.truncate(1);
        assert!(check(&r, &s).is_ok());
    }

    #[test]
    fn reads_a_request_sent_in_pieces_and_refuses_oversized_ones() {
        let raw = b"POST /api/list?x=1 HTTP/1.1\r\nHost: a\r\nContent-Length: 5\r\n\r\nhelloEXTRA";
        let r = read_request(&mut &raw[..]).unwrap();
        assert_eq!((r.method.as_str(), r.path.as_str(), r.header("host"), &r.body[..]), ("POST", "/api/list", Some("a"), &b"hello"[..]));

        let raw = format!("POST / HTTP/1.1\r\nContent-Length: {}\r\n\r\n", MAX_BODY + 1);
        assert!(read_request(&mut raw.as_bytes()).unwrap_err().contains("too long"));
        // A head that ends in the read that takes it over the limit.
        let raw = format!("GET / HTTP/1.1\r\nX: {}\r\n\r\n", "a".repeat(MAX_HEAD));
        assert!(read_request(&mut raw.as_bytes()).unwrap_err().contains("too long"));
        let raw = vec![b'a'; MAX_HEAD + 8193];
        assert!(read_request(&mut &raw[..]).unwrap_err().contains("too long"));
        assert!(read_request(&mut &b"GET"[..]).is_err());
        assert!(read_request(&mut &b"POST / HTTP/1.1\r\nContent-Length: x\r\n\r\n"[..]).unwrap_err().contains("content length"));
    }

    #[test]
    fn lists_a_directory_with_folders_first() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.tif"), b"12345").unwrap();
        std::fs::create_dir(dir.path().join("z")).unwrap();
        let body = json!({"path": dir.path().to_str().unwrap()}).to_string();
        let listing = list_directory(body.as_bytes()).unwrap();
        assert_eq!(listing["entries"], json!([{"name": "z", "dir": true, "size": null}, {"name": "a.tif", "dir": false, "size": 5}]));
        assert_eq!(listing["parent"], json!(dir.path().parent().unwrap().to_str().unwrap()));

        let missing = json!({"path": dir.path().join("missing").to_str().unwrap()}).to_string();
        assert!(list_directory(missing.as_bytes()).unwrap_err().contains("missing"));
    }

    /// A drive's root has no parent, so the page goes up from it to the list of drives.
    #[test]
    #[cfg(windows)]
    fn lists_the_drives_above_a_drive_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().ancestors().last().unwrap().to_str().unwrap();
        let listing = list_directory(json!({"path": root}).to_string().as_bytes()).unwrap();
        assert_eq!((&listing["parent"], &listing["drives"]), (&Value::Null, &json!(true)));
        let below = list_directory(json!({"path": dir.path().to_str().unwrap()}).to_string().as_bytes()).unwrap();
        assert_eq!(below["drives"], json!(false));

        let drives = list_directory(br#"{"drives": true}"#).unwrap();
        assert_eq!((&drives["path"], &drives["parent"], &drives["drives"]), (&json!(""), &Value::Null, &json!(false)));
        let names: Vec<&str> = drives["entries"].as_array().unwrap().iter().map(|entry| entry["name"].as_str().unwrap()).collect();
        assert!(names.contains(&root), "{root} is among {names:?}");
        assert!(names.iter().all(|name| name.len() == 3 && name.ends_with(":\\")), "{names:?}");
        assert!(drives["entries"].as_array().unwrap().iter().all(|entry| entry["dir"] == json!(true) && entry["size"].is_null()));
    }

    /// A single tree has nothing above its root.
    #[test]
    #[cfg(not(windows))]
    fn a_single_tree_has_no_drives() {
        let listing = list_directory(br#"{"path": "/"}"#).unwrap();
        assert_eq!((&listing["parent"], &listing["drives"]), (&Value::Null, &json!(false)));
        assert_eq!(list_directory(br#"{"drives": true}"#).unwrap()["entries"], json!([]));
    }

    #[test]
    fn a_trickling_client_does_not_outlast_the_deadline() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        std::thread::spawn(move || {
            while client.write_all(b"a").is_ok() {
                std::thread::sleep(Duration::from_millis(20));
            }
        });
        let (server, _) = listener.accept().unwrap();
        let started = Instant::now();
        let mut reader = UntilDeadline { stream: &server, deadline: started + Duration::from_millis(200) };
        // Whether the deadline passes between reads or during one, the request fails in time.
        assert!(read_request(&mut reader).is_err());
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    #[cfg(unix)]
    fn leaves_out_names_with_line_breaks() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("two\nlines.tif"), b"").unwrap();
        let body = json!({"path": dir.path().to_str().unwrap()}).to_string();
        assert_eq!(list_directory(body.as_bytes()).unwrap()["entries"], json!([]));
    }

    /// `terrio view --tiles`: each tile as a length-prefixed PNG of its size, a failed tile as a
    /// zero length, and a malformed list refused before anything is drawn.
    #[test]
    fn view_tiles_are_length_prefixed_pngs() {
        use clap::{Args as _, FromArgMatches as _};
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../terrio/tests/data/user_crs/robin.tif");
        let matches = Style::augment_args(clap::Command::new("view")).no_binary_name(true).get_matches_from(Vec::<String>::new());
        let style = Style::from_arg_matches(&matches).unwrap();
        let mut renderer = crate::cmd::preview::renderer(path, &style).unwrap();
        let (width, height) = renderer.size();
        let info = view_json(path, 1, &renderer);
        assert_eq!((info["width"].as_u64(), info["kind"].as_str()), (Some(width as u64), Some("raster")));

        let mut out = Vec::new();
        let spec = format!("0,0,{width},{height},64,32; {},0,10,10,8,8", width + 100);
        draw_tiles(&mut renderer, &spec, &mut out).unwrap();
        assert_eq!(crate::cmd::take_exit_code(), 1, "a tile off the raster fails");
        let length = u32::from_le_bytes(out[..4].try_into().unwrap()) as usize;
        let png = &out[4..4 + length];
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        // The IHDR chunk's width and height.
        assert_eq!((u32::from_be_bytes(png[16..20].try_into().unwrap()), u32::from_be_bytes(png[20..24].try_into().unwrap())), (64, 32));
        assert_eq!(&out[4 + length..], &0u32.to_le_bytes());

        for spec in ["0,0,1,1", "0,0,1,1,2000,2000", "a,b,c,d,e,f"] {
            let mut out = Vec::new();
            assert!(draw_tiles(&mut renderer, spec, &mut out).is_err(), "{spec}");
            assert!(out.is_empty(), "{spec}");
        }
    }

    #[test]
    fn terrio_view_serves_the_map_alone() {
        for (method, path, answered) in [
            ("GET", "/map", true),
            ("GET", "/api/view", true),
            ("GET", "/api/tile", true),
            ("GET", "/", false),
            ("GET", "/api/catalog", false),
            ("POST", "/api/run", false),
            ("POST", "/api/view", false),
            ("POST", "/api/list", false),
        ] {
            let request = Request { method: method.into(), path: path.into(), query: String::new(), headers: vec![], body: vec![] };
            assert_eq!(map_route(&request), answered, "{method} {path}");
        }
    }

    #[test]
    fn keeps_the_query_apart_from_the_path() {
        let request = read_request(&mut "GET /api/tile?g=1&x=2 HTTP/1.1\r\nHost: h\r\n\r\n".as_bytes()).unwrap();
        assert_eq!((request.path.as_str(), request.query.as_str()), ("/api/tile", "g=1&x=2"));
    }

    #[test]
    fn the_map_draws_tiles_of_the_open_dataset_only() {
        let s = test_session();
        assert_eq!(route(&request(&s, "GET", "/api/view", ""), &s).0, 404);
        assert!(tile("g=1&x=0&y=0&w=2&h=2&tw=2&th=2", &s).is_err());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("grid.asc");
        std::fs::write(&path, "ncols 2\nnrows 2\nxllcorner 0\nyllcorner 0\ncellsize 1\n1 2\n3 4\n").unwrap();
        let body = json!({"args": [path.to_str().unwrap(), "-c", "viridis"]}).to_string();
        let opened = route(&request(&s, "POST", "/api/view", &body), &s);
        assert_eq!(opened.0, 200, "{}", opened.2);
        let info: Value = serde_json::from_str(&opened.2).unwrap();
        assert_eq!((info["width"].as_u64(), info["height"].as_u64(), info["generation"].as_u64()), (Some(2), Some(2), Some(1)));
        let png = tile("g=1&x=0&y=0&w=2&h=2&tw=2&th=2", &s).unwrap();
        assert!(png.starts_with(b"\x89PNG"));
        for (query, status) in [
            ("g=2&x=0&y=0&w=2&h=2&tw=2&th=2", 409),
            ("g=1&x=1&y=1&w=2&h=2&tw=2&th=2", 400),
            ("g=1&x=0&y=0&w=2&h=2&tw=9999&th=2", 400),
            ("g=1&x=0", 400),
        ] {
            assert_eq!(tile(query, &s).unwrap_err().0, status, "{query}");
        }
        let refused = json!({"args": [path.to_str().unwrap(), "-c", "nope"]}).to_string();
        assert_eq!(route(&request(&s, "POST", "/api/view", &refused), &s).0, 400);

        let with_threads = json!({"args": ["--threads=2", path.to_str().unwrap()]}).to_string();
        let opened = route(&request(&s, "POST", "/api/view", &with_threads), &s);
        assert_eq!(opened.0, 200, "{}", opened.2);
        assert_eq!(lock(&s.view).as_ref().and_then(|v| v.threads), Some(2));
        let png = tile("g=2&x=0&y=0&w=2&h=2&tw=2&th=2", &s).unwrap();
        assert!(png.starts_with(b"\x89PNG"));

        let zero_threads = json!({"args": ["--threads=0", path.to_str().unwrap()]}).to_string();
        assert_eq!(route(&request(&s, "POST", "/api/view", &zero_threads), &s).0, 400);
    }

    #[test]
    fn connection_threads_propagate_scoped_thread_limit_when_active() {
        let caller = std::thread::current().id();
        let observe = || {
            let open = Arc::new(AtomicUsize::new(1));
            let (tx, rx) = std::sync::mpsc::channel();
            spawn_connection(Closed(open.clone()), move || {
                let _ = tx.send((std::thread::current().id(), terrio::__private::scoped_thread_limit()));
            });
            rx.recv_timeout(Duration::from_secs(5)).expect("connection thread ran")
        };

        let (worker, limit) = observe();
        assert_ne!(worker, caller);
        assert_eq!(limit, None);

        terrio::with_thread_limit(1, || {
            let (worker, limit) = observe();
            assert_ne!(worker, caller);
            assert_eq!(limit, Some(1));
        });

        terrio::with_thread_limit(2, || {
            let (worker, limit) = observe();
            assert_ne!(worker, caller);
            assert_eq!(limit, Some(2));
        });
    }

    #[test]
    fn the_only_script_allowed_is_the_pages() {
        let s = std::thread::scope(|scope| {
            std::thread::Builder::new()
                .stack_size(crate::STACK_SIZE)
                .spawn_scoped(scope, || session(vec![], 1).unwrap())
                .unwrap()
                .join()
                .unwrap()
        });
        let nonce = s.security_policy.split("'nonce-").nth(1).unwrap().split('\'').next().unwrap();
        assert!(s.page.contains(&format!("<script nonce=\"{nonce}\">")));
        assert_eq!(s.page.matches("<script").count(), 1);
        assert!(s.map_page.contains(&format!("<script nonce=\"{nonce}\">")));
        assert_eq!(s.map_page.matches("<script").count(), 1);
        assert!(!s.security_policy.contains("script-src 'unsafe-inline'") && nonce != s.token);
    }

    #[test]
    #[cfg(unix)]
    fn closing_the_connection_kills_the_command() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("pid");
        let script = format!("echo $$ > '{}'; exec sleep 30", pid_file.display());
        let (addr, session) = start(vec!["sh".into(), "-c".into(), script.into()]);
        let body = json!({"name": "info", "arguments": {"args": []}}).to_string();
        let mut client = TcpStream::connect(addr).unwrap();
        write!(
            client,
            "POST /api/run HTTP/1.1\r\nHost: {addr}\r\nX-Terrio-Token: {}\r\nContent-Length: {}\r\n\r\n{body}",
            session.token,
            body.len()
        )
        .unwrap();

        let started = std::time::Instant::now();
        let pid = loop {
            if let Some(pid) = std::fs::read_to_string(&pid_file).ok().and_then(|p| p.trim().parse::<i32>().ok()) {
                break pid;
            }
            assert!(started.elapsed() < Duration::from_secs(20), "the command did not start");
            std::thread::sleep(POLL);
        };
        // SAFETY: signal 0 only asks whether the process exists.
        assert_eq!(unsafe { libc::kill(pid, 0) }, 0, "the command is running");
        drop(client);
        // SAFETY: as above.
        while unsafe { libc::kill(pid, 0) } == 0 {
            assert!(started.elapsed() < Duration::from_secs(20), "the command outlived its client");
            std::thread::sleep(POLL);
        }
    }

    #[test]
    fn port_80_accepts_default_port_host_and_origin() {
        let s = std::thread::scope(|scope| {
            std::thread::Builder::new()
                .stack_size(crate::STACK_SIZE)
                .spawn_scoped(scope, || session(vec![], 80).unwrap())
                .unwrap()
                .join()
                .unwrap()
        });
        let req = Request {
            method: "GET".into(),
            path: "/".into(),
            query: String::new(),
            headers: vec![("host".into(), "127.0.0.1".into()), ("origin".into(), "http://127.0.0.1".into())],
            body: Vec::new(),
        };
        assert!(check(&req, &s).is_ok());
    }
}
