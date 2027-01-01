//! `terrio mcp`: a Model Context Protocol server, so that an AI agent (Claude Code, Claude Desktop,
//! Cursor, VS Code…) can run terrio's commands. Each command is a tool whose arguments are its
//! command line, and whose description is its `--help`.
//!
//! [`Server::handle`] takes one JSON-RPC message and gives back the reply, so the stdio loop
//! ([`serve`]) and the tests drive the same code. A tool call runs the command in a child process
//! of terrio itself, on a thread of its own that sends the reply when the command is done: the
//! command's output is captured rather than written over the protocol on standard output, a crash
//! or an out-of-memory stays the child's, and the server keeps answering (`ping`, other calls)
//! meanwhile. A cancelled call (`notifications/cancelled`) kills its command, and so does the
//! client going away.

use crate::usage::commands;
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::ffi::OsString;
use std::io::{BufRead, Read, Write};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

/// The protocol versions this server speaks, newest first.
const VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];

/// The most bytes of a command's output (standard output and error together) returned to the
/// agent; the rest is read and dropped.
const MAX_OUTPUT: usize = 100_000;

/// What the model is told about the server when it connects.
const INSTRUCTIONS: &str = "terrio reads, writes and converts geospatial rasters, vector datasets and point clouds in pure Rust, with GDAL-style commands.\n\
- Each tool runs one `terrio` command; `args` is its command line after the command name, one argument per item, e.g. info with [\"dem.tif\", \"--json\"].\n\
- The tool's description is the command's --help: its arguments and options.\n\
- Inputs can be local paths, URLs, cloud objects (s3://, gs://, az://) or zip members; most commands write local output files, while `vsi`, and commands writing a raster to a GeoTIFF, a COG or a Zarr store (.zarr), or a vector layer to a GeoParquet file, can also write S3 and Azure objects. Use absolute paths for local files.\n\
- Start with info (--json) to see what a dataset holds; formats lists the formats terrio reads and writes.";

type RpcError = (i64, String);

const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;
const INTERNAL_ERROR: i64 = -32603;

/// The most tool calls the server runs at once, across both individual calls and batches.
const MAX_CONCURRENT_CALLS: usize = 8;

/// The largest JSON-RPC message line accepted from standard input (16 MiB).
const MAX_MESSAGE_BYTES: usize = 16 << 20;

/// A tool call to run: its request id, tool name and command-line arguments.
type ToolCall = (Value, String, Vec<OsString>);

type Job = Box<dyn FnOnce() + Send + 'static>;

struct QueueState {
    jobs: VecDeque<Job>,
    closed: bool,
}

struct WorkQueue {
    state: Mutex<QueueState>,
    ready: Condvar,
}

impl WorkQueue {
    fn new() -> Self {
        Self { state: Mutex::new(QueueState { jobs: VecDeque::new(), closed: false }), ready: Condvar::new() }
    }
}

/// The server.
pub struct Server {
    /// The command line that runs terrio: the binary, or a Python interpreter with `-m terrio`.
    terrio: Arc<Vec<OsString>>,
    /// Where the replies of tool calls go, one line of JSON each, once their command is done.
    send: Sender<String>,
    /// The tool calls running, by request id (as JSON), with the flag that cancels each.
    running: Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>,
    /// Shared queue and bounded worker pool for all tool calls (single and batched).
    queue: Arc<WorkQueue>,
    workers: Vec<JoinHandle<()>>,
}

impl Server {
    /// A server whose tools run `terrio` (the program and any arguments before the command), and
    /// send their replies to `send`.
    pub fn new(terrio: Vec<OsString>, send: Sender<String>) -> Self {
        Self { terrio: Arc::new(terrio), send, running: Arc::default(), queue: Arc::new(WorkQueue::new()), workers: Vec::new() }
    }

    /// Kills the commands still running, discards unstarted queued work, and joins the pool: the
    /// client has gone.
    pub fn shutdown(mut self) {
        for cancel in self.running.lock().unwrap().values() {
            cancel.store(true, Ordering::Relaxed);
        }
        {
            let mut state = self.queue.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.closed = true;
            state.jobs.clear();
            self.queue.ready.notify_all();
        }
        for w in self.workers.drain(..) {
            let _ = w.join();
        }
    }

    /// Enqueues a tool job on the server-wide bounded worker pool, starting workers lazily up to
    /// [`MAX_CONCURRENT_CALLS`].
    fn enqueue(&mut self, job: Job) {
        {
            let mut state = self.queue.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.jobs.push_back(job);
            self.queue.ready.notify_one();
        }
        if self.workers.len() < MAX_CONCURRENT_CALLS {
            let queue = self.queue.clone();
            self.workers.push(std::thread::spawn(move || {
                loop {
                    let job = {
                        let mut state = queue.state.lock().unwrap_or_else(PoisonError::into_inner);
                        loop {
                            if let Some(job) = state.jobs.pop_front() {
                                break Some(job);
                            }
                            if state.closed {
                                break None;
                            }
                            state = queue.ready.wait(state).unwrap_or_else(PoisonError::into_inner);
                        }
                    };
                    let Some(job) = job else { break };
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
                }
            }));
        }
    }

    /// Handles one message (a line of JSON): the reply to send, or `None` for a notification, a
    /// response, or a tool call, whose reply goes to the server's `send` once its command is done.
    pub fn handle(&mut self, message: &str) -> Option<String> {
        let msg: Value = match serde_json::from_str(message) {
            Ok(v) => v,
            Err(e) => return Some(error(&Value::Null, PARSE_ERROR, &format!("not JSON: {e}")).to_string()),
        };
        let reply = match &msg {
            // A batch (protocol 2025-03-26): one reply per request, none when all are notifications.
            Value::Array(batch) if batch.is_empty() => error(&Value::Null, INVALID_REQUEST, "empty batch"),
            // Its tool calls run on threads of their own, as single calls do, so that the server
            // keeps reading (a cancel, a ping, the client's exit); the batch's replies go back
            // together once they are done.
            Value::Array(batch) => {
                let (mut calls, mut ids) = (Vec::new(), std::collections::HashSet::new());
                let replies: Vec<Value> = batch.iter().filter_map(|m| self.handle_value(m, Some((&mut calls, &mut ids)))).collect();
                if !calls.is_empty() {
                    self.spawn_batch(replies, calls);
                    return None;
                }
                if replies.is_empty() {
                    return None;
                }
                Value::Array(replies)
            }
            _ => self.handle_value(&msg, None)?,
        };
        Some(reply.to_string())
    }

    /// The reply to `msg`; a tool call's runs on a thread of its own and is sent from there, or,
    /// in a batch, joins the batch's `calls`.
    fn handle_value(&mut self, msg: &Value, calls: Option<(&mut Vec<ToolCall>, &mut std::collections::HashSet<String>)>) -> Option<Value> {
        let Some(obj) = msg.as_object() else {
            return Some(error(&Value::Null, INVALID_REQUEST, "expected a JSON-RPC object"));
        };
        let id = obj.get("id").cloned();
        let Some(method) = obj.get("method").and_then(Value::as_str) else {
            // A response to a request of ours (we send none), or junk.
            return id
                .filter(|_| !obj.contains_key("result") && !obj.contains_key("error"))
                .map(|id| error(&id, INVALID_REQUEST, "expected a method"));
        };
        if method == "notifications/cancelled" {
            let request = obj.get("params").and_then(|p| p.get("requestId")).map(Value::to_string);
            if let Some(cancel) = request.and_then(|r| self.running.lock().unwrap().get(&r).cloned()) {
                cancel.store(true, Ordering::Relaxed);
            }
        }
        // Notifications (no id) get no reply.
        let id = id?;
        if !matches!(id, Value::String(_) | Value::Number(_)) {
            return Some(error(&Value::Null, INVALID_REQUEST, "id must be a string or a number"));
        }
        let params = obj.get("params").cloned().unwrap_or(Value::Null);
        let result = |r: Value| json!({"jsonrpc": "2.0", "id": id, "result": r});
        if method == "tools/call" {
            return Some(match tool_call(&params) {
                Err((code, message)) => error(&id, code, &message),
                Ok((name, args)) => {
                    // A call that took this id would leave the running one out of reach of a
                    // cancel and of the shutdown (JSON-RPC ids of pending requests are distinct).
                    if self.running.lock().unwrap().contains_key(&id.to_string()) {
                        return Some(error(&id, INVALID_REQUEST, "a request id already in use by a running call"));
                    }
                    match calls {
                        // JSON-RPC ids are distinct within a batch; a repeated one would leave the
                        // first call out of reach of a cancel and of the shutdown.
                        Some((calls, ids)) => {
                            if !ids.insert(id.to_string()) {
                                return Some(error(&id, INVALID_REQUEST, "a request id repeated within a batch"));
                            }
                            calls.push((id, name, args));
                        }
                        None => self.spawn(id, name, args),
                    }
                    return None;
                }
            });
        }
        Some(match self.call(method, &params) {
            Ok(r) => result(r),
            Err((code, message)) => error(&id, code, &message),
        })
    }

    /// Runs a tool call on the server-wide worker pool, sending its reply unless cancelled.
    fn spawn(&mut self, id: Value, name: String, args: Vec<OsString>) {
        let run = self.start((id, name, args));
        let send = self.send.clone();
        self.enqueue(Box::new(move || {
            if let Some(reply) = run() {
                let _ = send.send(reply.to_string());
            }
        }));
    }

    /// Runs a batch's tool calls on the shared server-wide worker pool (capped at
    /// [`MAX_CONCURRENT_CALLS`] across all single calls and batches), cancellable as single calls
    /// are. Sends their replies with the batch's other `replies` in one array once every call in
    /// the batch finishes. A cancelled call gets no reply (one cancelled while queued is never
    /// started); a batch left without any gets none.
    fn spawn_batch(&mut self, replies: Vec<Value>, calls: Vec<ToolCall>) {
        let runs: Vec<_> = calls.into_iter().map(|call| self.start(call)).collect();
        let batch = Arc::new(Mutex::new((runs.len(), replies)));
        for run in runs {
            let batch = batch.clone();
            let send = self.send.clone();
            self.enqueue(Box::new(move || {
                let reply = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run)).ok().flatten();
                let to_send = {
                    let mut state = batch.lock().unwrap_or_else(PoisonError::into_inner);
                    if let Some(reply) = reply {
                        state.1.push(reply);
                    }
                    state.0 -= 1;
                    if state.0 == 0 && !state.1.is_empty() { Some(std::mem::take(&mut state.1)) } else { None }
                };
                if let Some(replies) = to_send {
                    let _ = send.send(Value::Array(replies).to_string());
                }
            }));
        }
    }

    /// Registers a tool call as running, so that a cancel finds it, and returns what runs it: its
    /// reply, or `None` once it was cancelled.
    fn start(&mut self, (id, name, args): ToolCall) -> impl FnOnce() -> Option<Value> + Send + 'static + use<> {
        let key = id.to_string();
        let cancel = Arc::new(AtomicBool::new(false));
        let previous = self.running.lock().unwrap().insert(key.clone(), cancel.clone());
        debug_assert!(previous.is_none(), "a running call's id was reused");
        let (terrio, running) = (self.terrio.clone(), self.running.clone());
        move || {
            // A call cancelled while it waited for a worker (or by a shutdown) is not started.
            let reply = if cancel.load(Ordering::Relaxed) {
                None
            } else {
                // A panic is this call's error, not the loss of the other replies its worker holds.
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| call_tool(&terrio, &name, args, &cancel)))
                    .map(|r| r.map(|r| json!({"jsonrpc": "2.0", "id": id, "result": r})))
                    .unwrap_or_else(|_| Some(error(&id, INTERNAL_ERROR, "the tool call failed unexpectedly")))
            };
            // No other call holds the id while this one runs: `handle_value` refuses it.
            running.lock().unwrap_or_else(PoisonError::into_inner).remove(&key);
            reply
        }
    }

    fn call(&self, method: &str, params: &Value) -> Result<Value, RpcError> {
        match method {
            "initialize" => Ok(initialize(params)),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({"tools": tool_list()})),
            _ => Err((METHOD_NOT_FOUND, format!("unknown method '{method}'"))),
        }
    }
}

/// A tool call's name and command-line arguments.
pub(crate) fn tool_call(params: &Value) -> Result<(String, Vec<OsString>), RpcError> {
    let name = params.get("name").and_then(Value::as_str).ok_or((INVALID_PARAMS, "name is required".to_string()))?;
    if !commands().any(|c| c.get_name() == name) {
        return Err((INVALID_PARAMS, format!("unknown tool '{name}'")));
    }
    let args = match params.get("arguments").and_then(|a| a.get("args")) {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|v| v.as_str().map(OsString::from))
            .collect::<Option<Vec<_>>>()
            .ok_or((INVALID_PARAMS, "args must be an array of strings".to_string()))?,
        Some(_) => return Err((INVALID_PARAMS, "args must be an array of strings".into())),
    };
    Ok((name.to_string(), args))
}

/// Runs `terrio <name> <args>` as an MCP tool call (`TERRIO_MCP_TOOL=1`): the tool's result, or
/// `None` when `cancel` was set and the command killed. A failing command is a result the model
/// reads (`isError`), not a protocol error.
pub(crate) fn call_tool(terrio: &[OsString], name: &str, args: Vec<OsString>, cancel: &AtomicBool) -> Option<Value> {
    call_tool_with_env(terrio, name, args, cancel, false)
}

/// Runs `terrio <name> <args>` for the local, token-protected browser UI. It keeps the MCP tool
/// guards (`TERRIO_MCP_TOOL=1`: confined grid search paths, GDAL exit codes reported in the
/// result) and adds `TERRIO_UI_TOOL=1`, which only lets the command read `@FILE` and `--inputs`
/// lists, so the UI's user can name their own list files.
pub(crate) fn call_ui_tool(terrio: &[OsString], name: &str, args: Vec<OsString>, cancel: &AtomicBool) -> Option<Value> {
    call_tool_with_env(terrio, name, args, cancel, true)
}

fn call_tool_with_env(terrio: &[OsString], name: &str, args: Vec<OsString>, cancel: &AtomicBool, ui_tool: bool) -> Option<Value> {
    if name == "preview" {
        return call_preview(terrio, args, cancel, ui_tool);
    }
    call_command(terrio, name, args, cancel, ui_tool)
}

/// The largest PNG a tool result attaches, in bytes; its base64 form is about a third larger.
const MAX_IMAGE: u64 = 8 << 20;

/// Runs `terrio preview`, adding the PNG to its result as image content, so that a client can see
/// it. Without `-o` it is written to a private temporary directory and removed afterwards.
fn call_preview(terrio: &[OsString], mut args: Vec<OsString>, cancel: &AtomicBool, ui_tool: bool) -> Option<Value> {
    let parsed = crate::usage::preview_command().try_get_matches_from(&args);
    let Ok(matches) = parsed else {
        // Let the command word the usage error.
        return call_command(terrio, "preview", args, cancel, ui_tool);
    };
    if matches.get_flag("json_usage") || matches.get_one::<usize>("threads") == Some(&0) {
        return call_command(terrio, "preview", args, cancel, ui_tool);
    }
    let failed = |text: String| Some(json!({"content": [{"type": "text", "text": text}], "isError": true}));
    let (path, temporary) = match matches.get_one::<String>("output") {
        Some(output) if output == "-" => {
            return failed("preview cannot send PNG bytes as tool text: give -o FILE, or leave -o out to get the image".into());
        }
        Some(output) => (std::path::PathBuf::from(output), None),
        None => {
            if matches.get_one::<String>("display").is_some_and(|d| d != "auto") {
                return failed("--display draws in a terminal and cannot be used here: leave it out to receive the PNG image".into());
            }
            let directory = match tempfile_directory() {
                Ok(directory) => directory,
                Err(e) => return failed(format!("could not make a temporary directory: {e}")),
            };
            let path = directory.join("preview.png");
            // At the front, so that a caller's `--` does not turn them into positionals.
            args.splice(0..0, [OsString::from("-o"), path.clone().into_os_string()]);
            (path, Some(directory))
        }
    };
    let mut result = call_command(terrio, "preview", args, cancel, ui_tool);
    if let Some(result) = result.as_mut().filter(|r| r["isError"] == false) {
        let image = std::fs::metadata(&path).ok().filter(|m| m.len() <= MAX_IMAGE).and_then(|_| std::fs::read(&path).ok());
        let content = result["content"].as_array_mut().expect("tool results have content");
        match image {
            Some(png) => {
                let data = crate::cmd::preview::base64(&png);
                content.push(json!({"type": "image", "data": data, "mimeType": "image/png"}));
            }
            None => content.push(json!({"type": "text", "text": format!("The image is over {} MiB or unreadable, so it is not attached: ask for a smaller one.", MAX_IMAGE >> 20)})),
        }
    }
    if let Some(directory) = temporary {
        let _ = std::fs::remove_dir_all(directory);
    }
    result
}

/// A new directory only this user can reach.
fn tempfile_directory() -> std::io::Result<std::path::PathBuf> {
    let mut secret = [0u8; 16];
    getrandom::fill(&mut secret).map_err(|e| std::io::Error::other(e.to_string()))?;
    let name: String = secret.iter().map(|b| format!("{b:02x}")).collect();
    let path = std::env::temp_dir().join(format!("terrio-preview-{name}"));
    #[cfg(unix)]
    {
        let mut builder = std::fs::DirBuilder::new();
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(&path)?;
    }
    #[cfg(not(unix))]
    std::fs::DirBuilder::new().create(&path)?;
    Ok(path)
}

/// Runs a command as a tool: its text result, or `None` when it was cancelled.
fn call_command(terrio: &[OsString], name: &str, args: Vec<OsString>, cancel: &AtomicBool, ui_tool: bool) -> Option<Value> {
    let (text, failed) = match run(terrio, name, args, cancel, ui_tool) {
        Ok(None) => return None,
        Ok(Some((status, stdout, stderr))) => {
            // Standard error, which says why a command failed, first: standard output gets the room
            // it leaves.
            let stderr = clip(String::from_utf8_lossy(&stderr.0).into_owned(), stderr.1, MAX_OUTPUT);
            let room = MAX_OUTPUT.saturating_sub(stderr.len());
            let mut text = clip(String::from_utf8_lossy(&stdout.0).into_owned(), stdout.1, room);
            if !stderr.is_empty() {
                if !text.is_empty() && !text.ends_with('\n') {
                    text.push('\n');
                }
                text.push_str(&stderr);
            }
            let failed = !status.success();
            if failed {
                let code = status.code().map_or_else(|| "a signal".to_string(), |c| format!("exit code {c}"));
                text.push_str(&format!("\n(terrio {name} failed with {code})"));
            }
            if text.trim().is_empty() {
                text = format!("terrio {name} finished.");
            }
            (text, failed)
        }
        Err(e) => (format!("could not run terrio: {e}"), true),
    };
    Some(json!({"content": [{"type": "text", "text": text}], "isError": failed}))
}

/// A command's output: its first [`MAX_OUTPUT`] bytes, and how many it wrote.
type Output = (Vec<u8>, usize);

/// Runs the command, killing it if `cancel` is set (`None`): its exit status, standard output and
/// standard error.
fn run(
    terrio: &[OsString],
    name: &str,
    args: Vec<OsString>,
    cancel: &AtomicBool,
    ui_tool: bool,
) -> std::io::Result<Option<(ExitStatus, Output, Output)>> {
    let (program, before) = terrio.split_first().expect("the terrio command line has a program");
    let mut cmd = Command::new(program);
    cmd.args(before).arg(name).args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    cmd.env("TERRIO_MCP_TOOL", "1");
    // An MCP server started from a shell that sets `TERRIO_UI_TOOL` must not pass it on.
    if ui_tool {
        cmd.env("TERRIO_UI_TOOL", "1");
    } else {
        cmd.env_remove("TERRIO_UI_TOOL");
    }
    let mut child = cmd.spawn()?;
    // Both pipes are drained as the command writes, so that it never blocks on a full one.
    let stdout = read_bounded(child.stdout.take().expect("piped"));
    let stderr = read_bounded(child.stderr.take().expect("piped"));
    let started = std::time::Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(e);
            }
        }
        if cancel.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(None);
        }
        // Checks about every tenth of the time the command has run, 1 to 50 ms apart: a quick
        // command is answered within a millisecond or two, a long one costs a check every 50 ms,
        // and a cancel still kills within 50 ms.
        let elapsed = started.elapsed().as_millis() as u64;
        std::thread::sleep(Duration::from_millis((elapsed / 10).clamp(1, 50)));
    };
    let joined = |h: JoinHandle<Output>| h.join().unwrap_or_default();
    Ok(Some((status, joined(stdout), joined(stderr))))
}

/// Reads `r` to its end on a thread, keeping the first [`MAX_OUTPUT`] bytes.
fn read_bounded(mut r: impl Read + Send + 'static) -> JoinHandle<Output> {
    std::thread::spawn(move || {
        let (mut kept, mut total, mut buf) = (Vec::new(), 0, [0u8; 8192]);
        loop {
            let n = match r.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                // A signal: the pipe is still open, so keep draining it.
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            };
            let room = MAX_OUTPUT.saturating_sub(kept.len());
            kept.extend_from_slice(&buf[..n.min(room)]);
            total += n;
        }
        (kept, total)
    })
}

/// Result of reading one bounded newline-delimited JSON-RPC frame.
enum BoundedLine {
    Eof,
    Line(String),
    TooLarge,
    NotUtf8,
}

/// Reads one newline-delimited frame up to `max_bytes` bytes. A line longer than `max_bytes` is
/// drained to the next newline (or EOF) without buffering so the stream stays framed for later
/// messages. A line that is not valid UTF-8 is reported as `NotUtf8`, never decoded lossily.
fn read_bounded_line(reader: &mut impl BufRead, max_bytes: usize) -> std::io::Result<BoundedLine> {
    let mut buf = Vec::new();
    let mut too_large = false;
    let mut saw_any = false;
    loop {
        let available = match reader.fill_buf() {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if available.is_empty() {
            break;
        }
        saw_any = true;
        let (take, done) = match available.iter().position(|&b| b == b'\n') {
            Some(pos) => (pos + 1, true),
            None => (available.len(), false),
        };
        let chunk = if done { &available[..take - 1] } else { &available[..take] };
        if !too_large {
            if buf.len().saturating_add(chunk.len()) > max_bytes {
                too_large = true;
                buf.clear();
            } else {
                buf.extend_from_slice(chunk);
            }
        }
        reader.consume(take);
        if done {
            break;
        }
    }
    if !saw_any {
        return Ok(BoundedLine::Eof);
    }
    if too_large {
        return Ok(BoundedLine::TooLarge);
    }
    if buf.last() == Some(&b'\r') {
        buf.pop();
    }
    Ok(String::from_utf8(buf).map_or(BoundedLine::NotUtf8, BoundedLine::Line))
}

/// Serves newline-delimited JSON-RPC frames from `reader` up to `max_bytes` per message.
fn serve_reader(terrio: Vec<OsString>, mut reader: impl BufRead, send: Sender<String>, max_bytes: usize) -> std::io::Result<()> {
    let mut server = Server::new(terrio, send.clone());
    let read = (|| {
        loop {
            match read_bounded_line(&mut reader, max_bytes)? {
                BoundedLine::Eof => break,
                BoundedLine::TooLarge => {
                    let msg = format!("JSON-RPC message exceeds {max_bytes} bytes");
                    let _ = send.send(error(&Value::Null, INVALID_REQUEST, &msg).to_string());
                }
                BoundedLine::NotUtf8 => {
                    let _ = send.send(error(&Value::Null, PARSE_ERROR, "not JSON: the line is not valid UTF-8").to_string());
                }
                BoundedLine::Line(line) => {
                    if line.trim().is_empty() {
                        continue;
                    }
                    if let Some(reply) = server.handle(&line) {
                        let _ = send.send(reply);
                    }
                }
            }
        }
        Ok(())
    })();
    server.shutdown();
    read
}

/// Serves MCP over standard input and output, one JSON-RPC message per line, until the client
/// closes standard input.
pub fn serve(terrio: Vec<OsString>) -> std::io::Result<()> {
    let (send, replies) = std::sync::mpsc::channel::<String>();
    // One writer, so that replies from tool calls' threads never interleave.
    let writer = std::thread::spawn(move || -> std::io::Result<()> {
        let mut out = std::io::stdout().lock();
        for reply in replies {
            writeln!(out, "{reply}")?;
            out.flush()?;
        }
        Ok(())
    });
    let read = serve_reader(terrio, std::io::stdin().lock(), send.clone(), MAX_MESSAGE_BYTES);
    drop(send);
    writer.join().unwrap_or(Ok(())).and(read)
}

/// The command line that runs this terrio binary.
pub fn this_binary() -> std::io::Result<Vec<OsString>> {
    Ok(vec![std::env::current_exe()?.into_os_string()])
}

fn initialize(params: &Value) -> Value {
    // Speak the client's version when we know it, else our newest.
    let asked = params.get("protocolVersion").and_then(Value::as_str).unwrap_or("");
    let version = VERSIONS.iter().find(|v| **v == asked).copied().unwrap_or(VERSIONS[0]);
    json!({
        "protocolVersion": version,
        "capabilities": {"tools": {"listChanged": false}},
        "serverInfo": {"name": "terrio", "title": "terrio", "version": env!("CARGO_PKG_VERSION")},
        "instructions": INSTRUCTIONS,
    })
}

/// Whether the help of `c` or of one of its subcommands (`filter merge`) offers `@FILE` lists.
fn offers_file_lists(c: &mut clap::Command) -> bool {
    c.render_long_help().to_string().contains("`@FILE`") || c.get_subcommands_mut().any(offers_file_lists)
}

/// Append the help of every subcommand of `c`, at any depth, under its command path.
fn push_subcommand_help(description: &mut String, path: &str, c: &mut clap::Command) {
    for sub in c.get_subcommands_mut().filter(|s| s.get_name() != "help") {
        let path = format!("{path} {}", sub.get_name());
        let help = sub.render_long_help().to_string();
        description.push_str(&format!("\n\n`{path}`:\n{}", help.trim_end()));
        push_subcommand_help(description, &path, sub);
    }
}

fn tool_list() -> Vec<Value> {
    commands()
        .map(|mut c| {
            let name = c.get_name().to_string();
            let ro = crate::usage::command_writes_output(&c) == crate::usage::WritesOutput::Never;
            let mut description = c.render_long_help().to_string().trim_end().to_string();
            // A group of subcommands (`vsi list`, `vsi sozip create`...): each one's help too.
            push_subcommand_help(&mut description, &name, &mut c);
            if name == "zonal-stats" {
                description.push_str("\n\nOver MCP, `--inputs` tables are refused: pass each raster as a `--raster` argument.");
            }
            if name == "reclassify" {
                description.push_str("\n\nOver MCP, `--mapping @file` is refused: pass the mapping rules inline.");
            }
            if name == "preview" {
                description.push_str("\n\nOver MCP, omit `-o` to receive the PNG image directly; `--display` is for terminals only.");
            }
            if name == "stac" {
                description.push_str("\n\nOver MCP, `--check-links` and `--download-schemas` of `validate` are refused, and its errors do not quote the document.");
            }
            // The help offers `@FILE` input lists, which tool calls refuse (`expand_file_lists`).
            if offers_file_lists(&mut c) {
                description.push_str("\n\nOver MCP, `@FILE` lists are refused: pass each input as an item of `args`.");
            }
            json!({
                "name": name,
                "description": description,
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "args": {
                            "type": "array",
                            "items": {"type": "string"},
                            "description": format!("The command line after `terrio {name}`, one argument per item"),
                        }
                    },
                    "required": ["args"],
                },
                // Commands other than these write files, which can overwrite existing ones.
                "annotations": {"readOnlyHint": ro, "destructiveHint": !ro, "idempotentHint": ro, "openWorldHint": true},
            })
        })
        .collect()
}

/// `text`, cut to `max` bytes, saying so when it is or when the command wrote `total` bytes, more
/// than were kept.
fn clip(mut text: String, total: usize, max: usize) -> String {
    if text.len() <= max && total <= text.len() {
        return text;
    }
    let mut end = max.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    format!("{text}\n… (output cut at {end} of {} bytes)", total.max(text.len()))
}

fn error(id: &Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

#[cfg(test)]
mod tests {
    use super::*;

    // These calls run no command (tests/mcp.rs does, through the binary).
    fn server() -> Server {
        Server::new(vec!["terrio".into()], std::sync::mpsc::channel().0)
    }

    /// `Server::handle` on a thread with the stack of `run_as`. Building the command catalog (any
    /// tool call, `tools/list`) needs more than the 2 MiB default of a test thread, so this runs it
    /// on the production worker's stack.
    fn handle_on_big_stack(s: &mut Server, message: &str) -> Option<String> {
        std::thread::scope(|scope| {
            std::thread::Builder::new().stack_size(crate::STACK_SIZE).spawn_scoped(scope, || s.handle(message)).unwrap().join().unwrap()
        })
    }

    fn request(s: &mut Server, method: &str, params: Value) -> Value {
        let msg = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}).to_string();
        serde_json::from_str(&handle_on_big_stack(s, &msg).expect("a reply")).unwrap()
    }

    #[test]
    fn initializes_with_the_clients_version() {
        let r = request(&mut server(), "initialize", json!({"protocolVersion": "2025-03-26"}));
        assert_eq!(r["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(r["result"]["serverInfo"]["name"], "terrio");
        let r = request(&mut server(), "initialize", json!({"protocolVersion": "1999-01-01"}));
        assert_eq!(r["result"]["protocolVersion"], VERSIONS[0]);
    }

    #[test]
    fn tool_descriptions_include_the_help_of_nested_subcommands() {
        let r = request(&mut server(), "tools/list", json!({}));
        let tools = r["result"]["tools"].as_array().unwrap();
        let vsi = tools.iter().find(|t| t["name"] == "vsi").unwrap()["description"].as_str().unwrap();
        assert!(vsi.contains("`vsi sozip`:") && vsi.contains("`vsi sozip validate`:"));
        assert!(vsi.contains("Exits with status 1 when invalid"));
    }

    #[test]
    fn lists_every_command_but_the_servers() {
        let r = request(&mut server(), "tools/list", json!({}));
        let tools = r["result"]["tools"].as_array().unwrap();
        let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert!(names.contains(&"info") && names.contains(&"convert") && names.contains(&"filter"));
        for name in ["centroid", "singlepart", "vertices", "footprint", "sample", "contour", "zonal-stats", "sql"] {
            assert!(names.contains(&name), "missing processing command {name}");
        }
        assert!(!names.contains(&"mcp") && !names.contains(&"ui") && !names.contains(&"help"));
        for name in ["sample", "zonal-stats"] {
            let tool = tools.iter().find(|t| t["name"] == name).unwrap();
            let help = tool["description"].as_str().unwrap();
            assert!(help.contains("--t-srs") && help.contains("--decimal-places"));
        }
        let info = tools.iter().find(|t| t["name"] == "info").unwrap();
        assert!(info["description"].as_str().unwrap().contains("--json"));
        assert_eq!(info["annotations"]["readOnlyHint"], true);
        let convert = tools.iter().find(|t| t["name"] == "convert").unwrap();
        assert_eq!(convert["annotations"]["readOnlyHint"], false);
        assert_eq!(convert["annotations"]["idempotentHint"], false);
        let mut read_only: Vec<&str> =
            tools.iter().filter(|t| t["annotations"]["readOnlyHint"] == true).map(|t| t["name"].as_str().unwrap()).collect();
        read_only.sort();
        assert_eq!(
            read_only,
            [
                "check",
                "compare",
                "crs",
                "dataset-files",
                "formats",
                "gpkg-tables",
                "gpkg-validate",
                "hsextract",
                "hsinfo",
                "identify",
                "info",
                "list-crs",
                "mdinfo",
                "mdread",
                "validate-cog",
            ]
        );
        for grouped in ["vsi", "lineref", "stac"] {
            let tool = tools.iter().find(|t| t["name"] == grouped).unwrap();
            assert_eq!(tool["annotations"]["readOnlyHint"], false);
            assert_eq!(tool["annotations"]["idempotentHint"], false);
        }
    }

    #[test]
    fn rejects_bad_calls() {
        let s = &mut server();
        assert_eq!(request(s, "tools/call", json!({"name": "help", "arguments": {"args": []}}))["error"]["code"], INVALID_PARAMS);
        assert_eq!(request(s, "tools/call", json!({"name": "info", "arguments": {"args": [1]}}))["error"]["code"], INVALID_PARAMS);
        assert_eq!(request(s, "nope", json!({}))["error"]["code"], METHOD_NOT_FOUND);
        assert_eq!(serde_json::from_str::<Value>(&handle_on_big_stack(s, "{").unwrap()).unwrap()["error"]["code"], PARSE_ERROR);
        // Notifications get no reply.
        assert!(handle_on_big_stack(s, r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#).is_none());
    }

    /// A command that exits at once is answered at once, not at the next of a fixed series of
    /// checks.
    #[cfg(unix)]
    #[test]
    fn a_quick_command_is_answered_without_waiting_for_a_check() {
        let sh: Vec<OsString> = vec!["sh".into(), "-c".into(), "true".into()];
        let cancel = AtomicBool::new(false);
        let mut times: Vec<Duration> = (0..5)
            .map(|_| {
                let started = std::time::Instant::now();
                run(&sh, "info", vec![], &cancel, false).unwrap().unwrap();
                started.elapsed()
            })
            .collect();
        times.sort();
        // The old fixed 50 ms check put every call at 50 ms or more, so one call under it is
        // proof enough; a bound on the median failed on a loaded runner whose process starts took
        // 34 to 43 ms.
        assert!(times[0] < Duration::from_millis(50), "{times:?}");
    }

    /// A tool call runs while the server answers other requests, and a cancelled one is killed
    /// and gets no reply.
    #[cfg(unix)]
    #[test]
    fn answers_while_a_call_runs_and_cancels_it() {
        let (send, replies) = std::sync::mpsc::channel();
        // `sh -c 'sleep 30' info`: a command that takes a while.
        let mut s = Server::new(vec!["sh".into(), "-c".into(), "sleep 30".into()], send);
        let call = json!({"jsonrpc": "2.0", "id": "slow", "method": "tools/call", "params": {"name": "info", "arguments": {"args": []}}});
        assert!(handle_on_big_stack(&mut s, &call.to_string()).is_none());
        assert!(request(&mut s, "ping", json!({}))["result"].is_object());
        let started = std::time::Instant::now();
        handle_on_big_stack(
            &mut s,
            &json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": "slow"}}).to_string(),
        );
        s.shutdown();
        assert!(started.elapsed() < Duration::from_secs(10));
        assert!(replies.try_recv().is_err());
    }

    /// A batch's tool call runs as a single call does: the server answers while it runs, a cancel
    /// kills it, and its batch then gets no reply.
    #[cfg(unix)]
    #[test]
    fn answers_while_a_batched_call_runs_and_cancels_it() {
        let (send, replies) = std::sync::mpsc::channel();
        let mut s = Server::new(vec!["sh".into(), "-c".into(), "sleep 30".into()], send);
        let call = json!([{"jsonrpc": "2.0", "id": "slow", "method": "tools/call", "params": {"name": "info", "arguments": {"args": []}}}]);
        let started = std::time::Instant::now();
        assert!(handle_on_big_stack(&mut s, &call.to_string()).is_none());
        assert!(started.elapsed() < Duration::from_secs(10), "the batch ran on the reading thread");
        assert!(request(&mut s, "ping", json!({}))["result"].is_object());
        handle_on_big_stack(
            &mut s,
            &json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": "slow"}}).to_string(),
        );
        // The cancel itself stops the call, before any shutdown: it leaves the running calls.
        while !s.running.lock().unwrap().is_empty() {
            assert!(started.elapsed() < Duration::from_secs(10), "the cancelled call kept running");
            std::thread::sleep(Duration::from_millis(20));
        }
        s.shutdown();
        assert!(replies.try_recv().is_err());
    }

    /// A call cancelled while it waits for a worker never starts its command: the first
    /// [`MAX_CONCURRENT_CALLS`] calls are slow, the next one would leave a marker file.
    #[cfg(unix)]
    #[test]
    fn a_queued_call_cancelled_never_starts() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("started");
        let (send, replies) = std::sync::mpsc::channel();
        // `sh -c '...' info [marker]`: with an argument, leaves the marker; without, sleeps long
        // enough that no worker frees up before the cancel is handled (shutdown ends them).
        let script = r#"if [ -n "$1" ]; then touch "$1"; else sleep 30; fi"#;
        let mut s = Server::new(vec!["sh".into(), "-c".into(), script.into()], send);
        let call = |id: &str, args: Vec<&str>| json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": "info", "arguments": {"args": args}}});
        let mut batch: Vec<Value> = (0..MAX_CONCURRENT_CALLS).map(|i| call(&format!("slow{i}"), vec![])).collect();
        batch.push(call("queued", vec![marker.to_str().unwrap()]));
        assert!(handle_on_big_stack(&mut s, &Value::Array(batch).to_string()).is_none());
        handle_on_big_stack(
            &mut s,
            &json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": "queued"}}).to_string(),
        );
        s.shutdown();
        // Every call was cancelled (the slow ones by the shutdown): no reply at all.
        assert!(replies.try_recv().is_err(), "a cancelled call got a reply");
        assert!(!marker.exists(), "the cancelled call's command ran");
    }

    /// A batch of more tool calls than [`MAX_CONCURRENT_CALLS`] runs at most that many at once:
    /// each command records how many were running when it started, and twice the bound of
    /// one-second commands takes two seconds, not one.
    #[cfg(unix)]
    #[test]
    fn a_large_batch_runs_a_bounded_number_of_calls_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let (send, replies) = std::sync::mpsc::channel();
        let d = dir.path().to_str().unwrap();
        let script = format!(r#"touch "{d}/$$"; ls "{d}" | grep -c '^[0-9]' >> "{d}/counts.txt"; sleep 1; rm "{d}/$$""#);
        let mut s = Server::new(vec!["sh".into(), "-c".into(), script.into()], send);
        let batch: Vec<Value> = (0..2 * MAX_CONCURRENT_CALLS)
            .map(|i| json!({"jsonrpc": "2.0", "id": i, "method": "tools/call", "params": {"name": "info", "arguments": {"args": []}}}))
            .collect();
        let started = std::time::Instant::now();
        assert!(handle_on_big_stack(&mut s, &Value::Array(batch).to_string()).is_none());
        let reply: Value = serde_json::from_str(&replies.recv_timeout(Duration::from_secs(60)).unwrap()).unwrap();
        let took = started.elapsed();
        s.shutdown();
        assert_eq!(reply.as_array().unwrap().len(), 2 * MAX_CONCURRENT_CALLS);
        assert!(took >= Duration::from_millis(1900), "{took:?}: more than {MAX_CONCURRENT_CALLS} calls ran at once");
        let counts = std::fs::read_to_string(dir.path().join("counts.txt")).unwrap();
        let peak = counts.lines().filter_map(|l| l.trim().parse::<usize>().ok()).max().unwrap();
        assert!(peak <= MAX_CONCURRENT_CALLS, "{peak} calls ran at once");
    }

    /// A slow call holds back no other: with one call of five seconds and the bound's worth of
    /// three-second calls, the free workers run the rest while the slow one runs.
    #[cfg(unix)]
    #[test]
    fn a_slow_batched_call_holds_back_no_other() {
        let (send, replies) = std::sync::mpsc::channel();
        // `sh -c 'sleep "${1:-3}"' info [seconds]`.
        let mut s = Server::new(vec!["sh".into(), "-c".into(), "sleep \"${1:-3}\"".into()], send);
        let call = |i: usize, args: Vec<&str>| json!({"jsonrpc": "2.0", "id": i, "method": "tools/call", "params": {"name": "info", "arguments": {"args": args}}});
        let mut batch = vec![call(0, vec!["5"])];
        batch.extend((1..=MAX_CONCURRENT_CALLS).map(|i| call(i, vec![])));
        let started = std::time::Instant::now();
        assert!(handle_on_big_stack(&mut s, &Value::Array(batch).to_string()).is_none());
        let reply: Value = serde_json::from_str(&replies.recv_timeout(Duration::from_secs(60)).unwrap()).unwrap();
        let took = started.elapsed();
        s.shutdown();
        assert_eq!(reply.as_array().unwrap().len(), MAX_CONCURRENT_CALLS + 1);
        // A 5 s call and 8 of 3 s: the pool takes about 6 s (the eighth short call starts when
        // the first ones end), waves would take 5 + 3.
        assert!(took < Duration::from_millis(7500), "{took:?}");
    }

    /// A call whose id repeats an earlier one of its batch is refused, so that every running
    /// call stays reachable by a cancel and by the shutdown.
    #[cfg(unix)]
    #[test]
    fn a_batch_refuses_a_repeated_id() {
        let (send, replies) = std::sync::mpsc::channel();
        let mut s = Server::new(vec!["sh".into(), "-c".into(), "echo done".into()], send);
        let call = json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": {"name": "info", "arguments": {"args": []}}});
        assert!(handle_on_big_stack(&mut s, &json!([call.clone(), call]).to_string()).is_none());
        let reply: Value = serde_json::from_str(&replies.recv_timeout(Duration::from_secs(30)).unwrap()).unwrap();
        s.shutdown();
        let reply = reply.as_array().unwrap();
        assert_eq!(reply.len(), 2);
        assert_eq!(reply.iter().filter(|r| r["error"]["code"] == INVALID_REQUEST).count(), 1, "{reply:?}");
        assert_eq!(reply.iter().filter(|r| r["result"].is_object()).count(), 1, "{reply:?}");
    }

    /// A call that reuses the id of one still running is refused, alone or in a batch, so that a
    /// cancel and the shutdown still stop the first call.
    #[cfg(unix)]
    #[test]
    fn a_running_calls_id_is_refused() {
        let (send, replies) = std::sync::mpsc::channel();
        let mut s = Server::new(vec!["sh".into(), "-c".into(), "sleep 30".into()], send);
        let call = json!({"jsonrpc": "2.0", "id": "slow", "method": "tools/call", "params": {"name": "info", "arguments": {"args": []}}});
        let refused = |s: &mut Server| {
            let single: Value = serde_json::from_str(&handle_on_big_stack(s, &call.to_string()).expect("a refusal")).unwrap();
            assert_eq!(single["error"]["code"], INVALID_REQUEST, "{single}");
            let batch: Value = serde_json::from_str(&handle_on_big_stack(s, &json!([call]).to_string()).expect("a refusal")).unwrap();
            assert_eq!(batch[0]["error"]["code"], INVALID_REQUEST, "{batch}");
        };
        let started = std::time::Instant::now();
        assert!(handle_on_big_stack(&mut s, &call.to_string()).is_none());
        refused(&mut s);
        // The cancel reaches the first call.
        handle_on_big_stack(
            &mut s,
            &json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": "slow"}}).to_string(),
        );
        while !s.running.lock().unwrap().is_empty() {
            assert!(started.elapsed() < Duration::from_secs(10), "the cancel missed the first call");
            std::thread::sleep(Duration::from_millis(20));
        }
        // Once it is done, the id is free again; a batched call's id is held as well, and the
        // shutdown stops that call.
        assert!(handle_on_big_stack(&mut s, &json!([call]).to_string()).is_none());
        refused(&mut s);
        s.shutdown();
        assert!(started.elapsed() < Duration::from_secs(10), "the shutdown missed the first call");
        assert!(replies.try_recv().is_err(), "a cancelled call got a reply");
    }

    /// A tool call that panics gets an internal-error reply, alone or in a batch, without losing
    /// the batch's other replies, and leaves the running calls.
    #[test]
    fn a_panicking_call_gets_an_internal_error() {
        let (send, replies) = std::sync::mpsc::channel();
        // No command line at all: running the tool panics.
        let mut s = Server::new(Vec::new(), send);
        let call =
            |id: u32| json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": "info", "arguments": {"args": []}}});
        assert!(handle_on_big_stack(&mut s, &call(1).to_string()).is_none());
        let single: Value = serde_json::from_str(&replies.recv_timeout(Duration::from_secs(30)).unwrap()).unwrap();
        assert_eq!(single["error"]["code"], INTERNAL_ERROR, "{single}");
        let batch = json!([call(2), {"jsonrpc": "2.0", "id": 3, "method": "ping"}]);
        assert!(handle_on_big_stack(&mut s, &batch.to_string()).is_none());
        let reply: Value = serde_json::from_str(&replies.recv_timeout(Duration::from_secs(30)).unwrap()).unwrap();
        let reply = reply.as_array().unwrap();
        assert!(reply.iter().any(|r| r["id"] == 2 && r["error"]["code"] == INTERNAL_ERROR), "{reply:?}");
        assert!(reply.iter().any(|r| r["id"] == 3 && r["result"].is_object()), "{reply:?}");
        assert!(s.running.lock().unwrap().is_empty());
        s.shutdown();
    }

    /// A batch's replies go back together, its tool calls' with its other requests'.
    #[cfg(unix)]
    #[test]
    fn a_batch_replies_once_with_its_calls_and_requests() {
        let (send, replies) = std::sync::mpsc::channel();
        let mut s = Server::new(vec!["sh".into(), "-c".into(), "echo done".into()], send);
        let batch = json!([
            {"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "info", "arguments": {"args": []}}},
            {"jsonrpc": "2.0", "id": 2, "method": "ping"},
            {"jsonrpc": "2.0", "method": "notifications/initialized"},
        ]);
        assert!(handle_on_big_stack(&mut s, &batch.to_string()).is_none());
        let reply: Value = serde_json::from_str(&replies.recv_timeout(Duration::from_secs(30)).unwrap()).unwrap();
        let reply = reply.as_array().unwrap();
        assert_eq!(reply.len(), 2);
        assert!(reply.iter().any(|r| r["id"] == 2 && r["result"].is_object()));
        let call = reply.iter().find(|r| r["id"] == 1).unwrap();
        assert!(call["result"]["content"][0]["text"].as_str().unwrap().contains("done"), "{call}");
        // A batch of requests that run no tool is answered at once.
        let r = handle_on_big_stack(&mut s, &json!([{"jsonrpc": "2.0", "id": 3, "method": "ping"}]).to_string()).unwrap();
        assert_eq!(serde_json::from_str::<Value>(&r).unwrap()[0]["id"], 3);
        s.shutdown();
    }

    #[test]
    fn clips_long_output() {
        let long = "é".repeat(MAX_OUTPUT);
        let clipped = clip(long.clone(), long.len(), MAX_OUTPUT);
        assert!(clipped.len() < long.len() && clipped.ends_with(&format!("of {} bytes)", long.len())));
        // Output read only in part says how much there was.
        assert!(clip("abc".into(), MAX_OUTPUT + 1, MAX_OUTPUT).ends_with(&format!("of {} bytes)", MAX_OUTPUT + 1)));
        assert_eq!(clip("abc".into(), 3, MAX_OUTPUT), "abc");
        assert_eq!(clip("abc".into(), 3, 1), "a\n… (output cut at 1 of 3 bytes)");
    }

    #[test]
    fn preview_directory_is_created_private() {
        let path = tempfile_directory().unwrap();
        let is_dir = path.is_dir();
        #[cfg(unix)]
        let mode = std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(&path).unwrap().permissions()) & 0o777;
        std::fs::remove_dir(&path).unwrap();
        assert!(is_dir);
        #[cfg(unix)]
        assert_eq!(mode, 0o700);
    }

    #[cfg(unix)]
    #[test]
    fn panicked_query_tool_is_an_error() {
        let command = vec!["sh".into(), "-c".into(), "echo \"thread 'main' panicked at source.rs:1\" >&2; exit 101".into()];
        let result = call_tool(&command, "compare", Vec::new(), &AtomicBool::new(false)).unwrap();
        assert_eq!(result["isError"], true);
    }

    #[test]
    fn oversized_stdin_frames_are_refused_without_breaking_subsequent_messages() {
        let (send, replies) = std::sync::mpsc::channel();
        let huge = format!("{{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\",\"pad\":\"{}\"}}\n", "x".repeat(512));
        let ok = "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ping\"}\n";
        let input = format!("{huge}{ok}");
        std::thread::scope(|scope| {
            std::thread::Builder::new()
                .stack_size(crate::STACK_SIZE)
                .spawn_scoped(scope, || serve_reader(vec!["terrio".into()], std::io::Cursor::new(input), send, 128).unwrap())
                .unwrap()
                .join()
                .unwrap();
        });
        let first: Value = serde_json::from_str(&replies.recv().unwrap()).unwrap();
        assert_eq!(first["error"]["code"], INVALID_REQUEST);
        assert!(first["error"]["message"].as_str().unwrap().contains("exceeds 128 bytes"), "{first}");
        let second: Value = serde_json::from_str(&replies.recv().unwrap()).unwrap();
        assert_eq!(second["id"], 2);
        assert!(second["result"].is_object());
    }

    #[test]
    fn line_that_is_not_utf8_gets_a_parse_error_and_the_server_goes_on() {
        let (send, replies) = std::sync::mpsc::channel();
        let mut input = b"\xff\xfe\n".to_vec();
        input.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ping\"}\n");
        std::thread::scope(|scope| {
            std::thread::Builder::new()
                .stack_size(crate::STACK_SIZE)
                .spawn_scoped(scope, || serve_reader(vec!["terrio".into()], std::io::Cursor::new(input), send, 128).unwrap())
                .unwrap()
                .join()
                .unwrap();
        });
        let first: Value = serde_json::from_str(&replies.recv().unwrap()).unwrap();
        assert_eq!(first["error"]["code"], PARSE_ERROR);
        assert_eq!(first["id"], Value::Null);
        let second: Value = serde_json::from_str(&replies.recv().unwrap()).unwrap();
        assert_eq!(second["id"], 2);
        assert!(second["result"].is_object());
    }

    /// Individual `tools/call` requests and concurrent batches share the single server-wide
    /// concurrency limit (`MAX_CONCURRENT_CALLS`).
    #[cfg(unix)]
    #[test]
    fn single_calls_and_concurrent_batches_share_server_wide_cap() {
        let dir = tempfile::tempdir().unwrap();
        let (send, replies) = std::sync::mpsc::channel();
        let d = dir.path().to_str().unwrap();
        let script = format!(r#"touch "{d}/$$"; ls "{d}" | grep -c '^[0-9]' >> "{d}/counts.txt"; sleep 0.4; rm "{d}/$$""#);
        let mut s = Server::new(vec!["sh".into(), "-c".into(), script.into()], send);
        let call =
            |id: usize| json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": "info", "arguments": {"args": []}}});
        // 6 individual calls + 2 concurrent batches of 5 calls = 16 total calls.
        for i in 0..6 {
            assert!(handle_on_big_stack(&mut s, &call(i).to_string()).is_none());
        }
        let batch1: Vec<Value> = (6..11).map(call).collect();
        let batch2: Vec<Value> = (11..16).map(call).collect();
        assert!(handle_on_big_stack(&mut s, &Value::Array(batch1).to_string()).is_none());
        assert!(handle_on_big_stack(&mut s, &Value::Array(batch2).to_string()).is_none());
        // Expect 6 single replies + 2 batch array replies = 8 JSON lines.
        let mut received = 0;
        for _ in 0..8 {
            let line = replies.recv_timeout(Duration::from_secs(60)).unwrap();
            let v: Value = serde_json::from_str(&line).unwrap();
            received += if let Some(arr) = v.as_array() { arr.len() } else { 1 };
        }
        s.shutdown();
        assert_eq!(received, 16);
        let counts = std::fs::read_to_string(dir.path().join("counts.txt")).unwrap();
        let peak = counts.lines().filter_map(|l| l.trim().parse::<usize>().ok()).max().unwrap();
        assert!(peak <= MAX_CONCURRENT_CALLS, "{peak} calls ran at once across single + batched calls");
    }

    #[test]
    fn tools_list_documents_reclassify_and_preview_mcp_rules() {
        let r = request(&mut server(), "tools/list", json!({}));
        let tools = r["result"]["tools"].as_array().unwrap();
        let reclassify = tools.iter().find(|t| t["name"] == "reclassify").unwrap()["description"].as_str().unwrap();
        assert!(reclassify.contains("--mapping @file"), "{reclassify}");
        let preview = tools.iter().find(|t| t["name"] == "preview").unwrap()["description"].as_str().unwrap();
        assert!(preview.contains("--display"), "{preview}");
    }

    #[test]
    fn preview_display_without_output_returns_clear_mcp_error() {
        let result = call_preview(
            &[OsString::from("terrio")],
            vec![OsString::from("dem.tif"), OsString::from("--display"), OsString::from("blocks")],
            &AtomicBool::new(false),
            false,
        )
        .unwrap();
        assert_eq!(result["isError"], true);
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("--display") && text.contains("terminal") && !text.contains("-o"), "{text}");
    }

    /// A panicking pool job does not kill its worker thread or starve later work.
    #[test]
    fn panicking_pool_jobs_leave_workers_healthy() {
        let (send, _replies) = std::sync::mpsc::channel();
        let mut s = Server::new(Vec::new(), send);
        // Enqueue more panicking jobs than MAX_CONCURRENT_CALLS; if workers died on panic, the
        // entire pool would vanish and subsequent jobs would hang forever.
        for _ in 0..=MAX_CONCURRENT_CALLS {
            s.enqueue(Box::new(|| panic!("simulated worker panic")));
        }
        let (tx, rx) = std::sync::mpsc::channel();
        for i in 0..MAX_CONCURRENT_CALLS {
            let tx = tx.clone();
            s.enqueue(Box::new(move || {
                let _ = tx.send(i);
            }));
        }
        let mut seen = Vec::new();
        for _ in 0..MAX_CONCURRENT_CALLS {
            seen.push(rx.recv_timeout(Duration::from_secs(10)).expect("worker pool stayed alive"));
        }
        seen.sort_unstable();
        assert_eq!(seen, (0..MAX_CONCURRENT_CALLS).collect::<Vec<_>>());
        s.shutdown();
    }
}
