//! "Copy link": makes a smaller copy of a clip (or of the part selected in trim) in a process of its
//! own, uploads it to the share server in parts, and puts the link on the clipboard. Also keeps the
//! server's storage numbers, which the UI shows against the free allowance. The server is
//! `share/worker.js`.
//!
//! A link's `source` is the clip's key, or for part of a clip the key, "@v2-" and the range in
//! milliseconds, so sharing the same part again reuses its link and a different part gets its own.

use std::collections::HashMap;
use std::future::Future;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::task::Poll;
use std::time::Duration;

use bytes::Bytes;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tauri::{AppHandle, Emitter, Manager};

use crate::commands;
use crate::cue::{self, Cue};
use crate::state::{JsonFile, Shared};
use crate::supervisor;

/// Waits before each retry of a part. Only failures that may pass are retried: no answer, or the
/// server's own trouble (5xx). A 4xx would only say the same again.
const RETRY_AFTER: [Duration; 3] = [Duration::from_secs(1), Duration::from_secs(4), Duration::from_secs(10)];
const CANCELLED: &str = "Cancelled.";

/// Set by `cancel_share`. Whatever the share is waiting on (a request, a wait before retrying)
/// stops on it straight away rather than at the next check.
#[derive(Default)]
struct Cancel {
    flag: AtomicBool,
    notify: tokio::sync::Notify,
}

impl Cancel {
    fn cancel(&self) {
        self.flag.store(true, Ordering::Relaxed);
        self.notify.notify_waiters();
    }

    fn is_set(&self) -> bool {
        self.flag.load(Ordering::Relaxed)
    }

    /// `work`'s result, or None once cancelled.
    async fn until<T>(&self, work: impl Future<Output = T>) -> Option<T> {
        let mut work = std::pin::pin!(work);
        let mut cancelled = std::pin::pin!(self.notify.notified());
        // Listening before looking at the flag, so a cancel in between isn't missed.
        cancelled.as_mut().enable();
        if self.is_set() {
            return None;
        }
        std::future::poll_fn(|cx| {
            if cancelled.as_mut().poll(cx).is_ready() {
                return Poll::Ready(None);
            }
            work.as_mut().poll(cx).map(Some)
        })
        .await
    }
}

/// A failed request, in words for the UI, and whether trying again could help.
struct Failure {
    message: String,
    retry: bool,
}

impl From<Failure> for String {
    fn from(failure: Failure) -> String {
        failure.message
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Link {
    pub id: String,
    pub url: String,
    pub name: String,
    /// The local clip's key, so the gallery can mark it and reuse the link.
    pub source: String,
    pub bytes: u64,
    pub seconds: f64,
    pub uploaded: u64,
    pub expires: u64,
}

/// What the share server holds, from `GET /api/usage`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Usage {
    pub used: u64,
    /// The free allowance, 10 GB on R2.
    pub free: u64,
    /// Where the server stops taking uploads, a little under `free`.
    pub cap: u64,
    pub link_days: u32,
    pub clips: Vec<Link>,
}

/// One clip on its way up, as the UI shows it.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Job {
    pub path: String,
    /// "converting", "uploading", "done" or "failed".
    pub stage: &'static str,
    pub progress: f64,
    pub url: Option<String>,
    pub error: Option<String>,
}

/// Usage belongs to one set of credentials. An HTTP response may arrive after
/// a switch, even after the user has switched back to the original server.
#[derive(Default)]
struct UsageCache {
    generation: u64,
    known: Option<Usage>,
}

impl UsageCache {
    fn forget(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.known = None;
    }

    fn current(&mut self, generation: u64) -> Result<&mut Option<Usage>, String> {
        if self.generation != generation {
            return Err("Sharing settings changed. Try again.".into());
        }
        Ok(&mut self.known)
    }
}

#[derive(Default)]
pub struct Shares {
    jobs: Mutex<HashMap<String, Job>>,
    usage: Mutex<UsageCache>,
    cancel: Mutex<Option<Arc<Cancel>>>,
    child: Mutex<Option<Child>>,
    /// Clip keys that changed since a link was made (a rename), old to new. The server keeps the
    /// key a link was made with, so its links are matched to clips through this.
    moved: Mutex<JsonFile<HashMap<String, String>>>,
}

impl Shares {
    pub fn load(app: &AppHandle) -> Shares {
        let moved = JsonFile::load(app.state::<Shared>().settings_path.with_file_name("links.json"));
        Shares { moved: Mutex::new(moved), ..Shares::default() }
    }
}

// A cancelled child can be killed midway through conversion or faststart. The
// parent owns the directory so all of that job's unfinished files go away together.
const JOB_PREFIX: &str = ".tape-share-";
const JOB_CHARS: usize = 12;

fn copy_workspace(dir: &Path) -> std::io::Result<tempfile::TempDir> {
    std::fs::create_dir_all(dir)?;
    tempfile::Builder::new().prefix(JOB_PREFIX).rand_bytes(JOB_CHARS).tempdir_in(dir)
}

pub(crate) fn is_copy_workspace(name: &str) -> bool {
    name.strip_prefix(JOB_PREFIX).is_some_and(|s| s.len() == JOB_CHARS && s.bytes().all(|b| b.is_ascii_alphanumeric()))
}

/// Where the smaller copies are made. Each is deleted once its share ends.
pub(crate) fn copies_folder(app: &AppHandle) -> Result<PathBuf, String> {
    Ok(app.path().app_cache_dir().map_err(|e| e.to_string())?.join("share"))
}

/// The clip key a link's source names, and the range after it, if any ("@v2-1000-5000" or legacy "@1000-5000").
fn split_source(source: &str) -> (&str, &str) {
    source.find('@').map_or((source, ""), |at| source.split_at(at))
}

/// The source for a share of `key`, of all of it or of a range in seconds.
/// A new selection must never reuse a legacy link that could include a
/// thumbnail from outside the selected range. Keep legacy links manageable.
fn source_for(key: &str, range: Option<(f64, f64)>) -> String {
    match range {
        Some((start, end)) => format!("{key}@v2-{}-{}", (start * 1000.0).round() as u64, (end * 1000.0).round() as u64),
        None => key.to_string(),
    }
}

/// The gallery JPEG may show a frame outside a selection. Only a whole-file share
/// can use it as the optional chat preview.
fn preview(dir: &Path, source: &str) -> Option<Vec<u8>> {
    let (key, range) = split_source(source);
    if !range.is_empty() {
        return None;
    }
    let (path, _) = commands::thumbnail(dir, key)?;
    let mut jpeg = Vec::new();
    std::fs::File::open(path).ok()?.take(commands::MAX_THUMBNAIL as u64 + 1).read_to_end(&mut jpeg).ok()?;
    (jpeg.len() <= commands::MAX_THUMBNAIL).then_some(jpeg)
}

/// Where a key ended up after any number of renames. A range after it comes along.
fn latest(moved: &HashMap<String, String>, source: &str) -> String {
    let (key, range) = split_source(source);
    format!("{}{range}", latest_key(moved, key))
}

fn latest_key(moved: &HashMap<String, String>, key: &str) -> String {
    let mut key = key;
    // Bounded: a rename back to an earlier name makes a loop.
    for _ in 0..32 {
        match moved.get(key) {
            Some(next) if next != key => key = next,
            _ => break,
        }
    }
    key.to_string()
}

/// Points each link at its clip's current key, and forgets moves no live link needs. True if
/// `moved` changed.
fn follow_moves(usage: &mut Usage, moved: &mut HashMap<String, String>) -> bool {
    let mut needed = std::collections::HashSet::new();
    for link in &mut usage.clips {
        let mut key = split_source(&link.source).0.to_string();
        for _ in 0..32 {
            match moved.get(&key) {
                Some(next) if needed.insert(key.clone()) => key = next.clone(),
                _ => break,
            }
        }
        link.source = latest(moved, &link.source);
    }
    let before = moved.len();
    moved.retain(|key, _| needed.contains(key));
    moved.len() != before
}

/// A clip's key changed from `old` to `new` (it was renamed), so its link should follow.
pub fn moved(app: &AppHandle, old: &str, new: &str) {
    if !set_up(app) || old == new {
        return;
    }
    let shares = app.state::<Shares>();
    {
        let mut moved = shares.moved.lock().unwrap();
        moved.value.insert(old.to_string(), new.to_string());
        moved.save();
    }
    let mut cache = shares.usage.lock().unwrap();
    let Some(usage) = cache.known.as_mut() else { return };
    let mut changed = false;
    for link in usage.clips.iter_mut().filter(|l| split_source(&l.source).0 == old) {
        link.source = format!("{new}{}", split_source(&link.source).1);
        changed = true;
    }
    if changed {
        let _ = app.emit("share-usage", &*usage);
    }
}

struct Server {
    generation: u64,
    url: String,
    key: String,
}

fn set_up(app: &AppHandle) -> bool {
    let shared = app.state::<Shared>();
    let settings = shared.settings.lock().unwrap();
    !settings.share_server.is_empty() && !settings.share_key.is_empty()
}

fn server(app: &AppHandle) -> Result<Server, String> {
    let shared = app.state::<Shared>();
    let settings = shared.settings.lock().unwrap();
    if settings.share_server.is_empty() || settings.share_key.is_empty() {
        return Err("Sharing isn't set up yet. Add the share server and upload key in Settings.".into());
    }
    if !private_address(&settings.share_server) {
        return Err("The share server has to be an https:// address, so the upload key isn't sent in the open.".into());
    }
    let generation = app.state::<Shares>().usage.lock().unwrap().generation;
    Ok(Server { generation, url: settings.share_server.clone(), key: settings.share_key.clone() })
}

/// Every request carries the upload key, so plain HTTP is only for a server on this PC (testing
/// the worker locally).
fn private_address(url: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(url) else { return false };
    match url.scheme() {
        "https" => true,
        "http" => matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]")),
        _ => false,
    }
}

fn client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        if rustls::crypto::CryptoProvider::get_default().is_none() {
            let _ = rustls::crypto::ring::default_provider().install_default();
        }
        reqwest::Client::builder()
            .user_agent(concat!("tape/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(10))
            .build()
            .expect("an HTTP client")
    })
}

/// A request to the server's API, with its error turned into words for the UI.
async fn call(server: &Server, method: reqwest::Method, path: &str, body: Option<reqwest::Body>, timeout: Duration) -> Result<Value, Failure> {
    let mut request = client().request(method, format!("{}{path}", server.url)).bearer_auth(&server.key).timeout(timeout);
    if let Some(body) = body {
        request = request.body(body);
    }
    let response = request
        .send()
        .await
        .map_err(|e| Failure { message: format!("Couldn't reach the share server: {}", plain(&e)), retry: true })?;
    let status = response.status();
    let value: Value = response.json().await.unwrap_or(Value::Null);
    if status == reqwest::StatusCode::UNAUTHORIZED {
        let message = "The share server turned down the upload key. Check it in Settings.".into();
        return Err(Failure { message, retry: false });
    }
    if !status.is_success() {
        let said = value.get("error").and_then(Value::as_str).map(str::to_string);
        let message = said.unwrap_or_else(|| format!("The share server answered {status}."));
        return Err(Failure { message, retry: status.is_server_error() });
    }
    Ok(value)
}

/// `call`, tried again after the waits in `RETRY_AFTER` when the failure may pass, and given up
/// on as soon as the share is cancelled. Each attempt shares the same immutable bytes.
async fn call_retrying(
    server: &Server,
    method: reqwest::Method,
    path: &str,
    body: Option<Bytes>,
    timeout: Duration,
    cancel: &Cancel,
) -> Result<Value, String> {
    let mut waits = RETRY_AFTER.iter();
    loop {
        let Some(result) = cancel.until(call(server, method.clone(), path, body.clone().map(Into::into), timeout)).await else {
            return Err(CANCELLED.into());
        };
        match result {
            Ok(value) => return Ok(value),
            Err(failure) if failure.retry => {
                let Some(wait) = waits.next() else { return Err(failure.message) };
                if cancel.until(tokio::time::sleep(*wait)).await.is_none() {
                    return Err(CANCELLED.into());
                }
            }
            Err(failure) => return Err(failure.message),
        }
    }
}

/// reqwest's errors read as a chain; the innermost cause is the useful part.
fn plain(error: &reqwest::Error) -> String {
    let mut source: &dyn std::error::Error = error;
    while let Some(next) = source.source() {
        source = next;
    }
    source.to_string()
}

fn cached_usage(app: &AppHandle, server: &Server) -> Result<Option<Usage>, String> {
    Ok(app.state::<Shares>().usage.lock().unwrap().current(server.generation)?.clone())
}

async fn fetch_usage(app: &AppHandle, server: &Server) -> Result<Usage, String> {
    let value = call(server, reqwest::Method::GET, "/api/usage", None, Duration::from_secs(20)).await?;
    let mut usage: Usage = serde_json::from_value(value).map_err(|e| format!("The share server sent something unexpected: {e}"))?;
    let shares = app.state::<Shares>();
    let mut cache = shares.usage.lock().unwrap();
    let known = cache.current(server.generation)?;
    {
        let mut moved = shares.moved.lock().unwrap();
        if follow_moves(&mut usage, &mut moved.value) {
            moved.save();
        }
    }
    *known = Some(usage.clone());
    let _ = app.emit("share-usage", &usage);
    Ok(usage)
}

fn set_job(app: &AppHandle, job: Job) {
    app.state::<Shares>().jobs.lock().unwrap().insert(job.path.clone(), job.clone());
    let _ = app.emit("share", job);
}

fn job(path: &str, stage: &'static str, progress: f64) -> Job {
    Job { path: path.to_string(), stage, progress, url: None, error: None }
}

/// Runs `tape --share-copy` and passes its progress on. Killed if the share is cancelled.
fn convert(app: &AppHandle, input: &Path, output: &Path, range: Option<(f64, f64)>) -> Result<(u32, u32, f64), String> {
    let shared = app.state::<Shared>();
    let mut process = supervisor::own_process().map_err(|e| e.to_string())?;
    process.arg("--share-copy").arg(input).arg(output).arg(&shared.log_path);
    if let Some((start, end)) = range {
        process.arg("--range").arg(start.to_string()).arg(end.to_string());
    }
    let mut child = process.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().map_err(|e| format!("Couldn't start the conversion: {e}"))?;
    supervisor::end_with_tape(&child);
    let stdout = child.stdout.take().unwrap();
    {
        let shares = app.state::<Shares>();
        let mut slot = shares.child.lock().unwrap();
        // A cancel that came before the child was stored had nothing to kill; it's this one.
        // `cancel_share` sets the flag before it looks here, so one of the two always catches it.
        if shares.cancel.lock().unwrap().as_ref().is_some_and(|c| c.is_set()) {
            let _ = child.kill();
        }
        *slot = Some(child);
    }
    let path = input.display().to_string();
    let mut result = Err("The conversion stopped without finishing.".to_string());
    for line in BufReader::new(stdout).lines().map_while(Result::ok) {
        let Ok(value) = serde_json::from_str::<Value>(&line) else { continue };
        if let Some(p) = value.get("progress").and_then(Value::as_f64) {
            set_job(app, job(&path, "converting", p));
        } else if let Some(done) = value.get("done") {
            let number = |k: &str| done.get(k).and_then(Value::as_f64).unwrap_or(0.0);
            result = Ok((number("width") as u32, number("height") as u32, number("seconds")));
        } else if let Some(error) = value.get("error").and_then(Value::as_str) {
            result = Err(format!("Couldn't convert the clip: {error}"));
        }
    }
    if let Some(mut child) = app.state::<Shares>().child.lock().unwrap().take() {
        let _ = child.wait();
    }
    result
}

fn read_part<R: Read>(mut reader: R, size: usize) -> std::io::Result<(R, Bytes)> {
    let mut chunk = Vec::with_capacity(size);
    (&mut reader).take(size as u64).read_to_end(&mut chunk)?;
    if chunk.len() != size {
        return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "The converted clip was cut short."));
    }
    Ok((reader, chunk.into()))
}

/// Sends the file in the parts the server asked for, retrying each (see `call_retrying`).
async fn upload(app: &AppHandle, server: &Server, path: &str, file: &Path, start: &Value, cancel: &Cancel) -> Result<(), String> {
    let id = start["id"].as_str().unwrap_or_default();
    let upload = start["upload"].as_str().unwrap_or_default();
    // R2's smallest part is 5 MiB; past 100 MiB a bad answer could take more memory than it should.
    // Out of range, the server refuses the part and the share fails instead of tape.
    let part_bytes = start["partBytes"].as_u64().unwrap_or(20 << 20).clamp(5 << 20, 100 << 20) as usize;
    let mut reader = std::fs::File::open(file).map_err(|e| e.to_string())?;
    let total = reader.metadata().map_err(|e| e.to_string())?.len();
    if total == 0 {
        return Err("The converted clip is empty.".into());
    }
    let mut parts = Vec::new();
    let mut sent = 0u64;
    for number in 1.. {
        if sent == total {
            break;
        }
        if cancel.is_set() {
            return Err(CANCELLED.into());
        }
        let size = (total - sent).min(part_bytes as u64);
        let (next, chunk) = tauri::async_runtime::spawn_blocking(move || read_part(reader, size as usize))
            .await.map_err(|e| e.to_string())?.map_err(|e| e.to_string())?;
        reader = next;
        let route = format!("/api/clips/{id}/parts/{number}?upload={upload}");
        let part = call_retrying(server, reqwest::Method::PUT, &route, Some(chunk), Duration::from_secs(600), cancel).await?;
        parts.push(json!({ "part": part["part"], "etag": part["etag"] }));
        sent += size;
        set_job(app, job(path, "uploading", sent as f64 / total as f64));
    }
    let route = format!("/api/clips/{id}/complete?upload={upload}");
    let body = json!({ "parts": parts }).to_string();
    call_retrying(server, reqwest::Method::POST, &route, Some(body.into()), Duration::from_secs(60), cancel).await?;
    Ok(())
}

/// The game a clip is filed under: its folder, unless it sits in the clips folder itself.
fn game_of(app: &AppHandle, path: &Path) -> String {
    let folder = app.state::<Shared>().folder();
    match path.parent() {
        Some(dir) if dir != folder => dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
        _ => String::new(),
    }
}

/// m:ss for a link's name.
fn clock(seconds: f64) -> String {
    let s = seconds.max(0.0) as u64;
    format!("{}:{:02}", s / 60, s % 60)
}

async fn share(app: &AppHandle, path: &str, range: Option<(f64, f64)>, cancel: &Cancel) -> Result<String, String> {
    let server = server(app)?;
    let input = PathBuf::from(path);
    let key = source_for(&commands::clip_key(&input).ok_or("That clip isn't there any more.")?, range);

    // Shared before and still live: the same link again, no upload.
    let known = cached_usage(app, &server)?;
    let cached = known.is_some();
    let mut usage = match known {
        Some(u) => u,
        None => cancel.until(fetch_usage(app, &server)).await.ok_or(CANCELLED)??,
    };
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as u64;
    if let Some(link) = usage.clips.iter().find(|l| l.source == key && l.expires > now + 3_600_000) {
        return Ok(link.url.clone());
    }
    if cached && usage.used >= usage.cap {
        // Those numbers can be days old, and links expire on their own.
        usage = cancel.until(fetch_usage(app, &server)).await.ok_or(CANCELLED)??;
    }
    if usage.used >= usage.cap {
        return Err("Cloud storage is full. Delete a shared link or wait for one to expire.".into());
    }

    if cancel.is_set() {
        return Err(CANCELLED.into());
    }
    set_job(app, job(path, "converting", 0.0));
    let workspace = copy_workspace(&copies_folder(app)?).map_err(|e| format!("Couldn't prepare the share copy: {e}"))?;
    let copy = workspace.path().join("clip.mp4");
    let converted = {
        let (app, input, copy) = (app.clone(), input.clone(), copy.clone());
        tauri::async_runtime::spawn_blocking(move || convert(&app, &input, &copy, range)).await.map_err(|e| e.to_string())?
    };
    let result = async {
        // Cancelling kills the conversion, which then reads as one that failed.
        if cancel.is_set() {
            return Err(CANCELLED.to_string());
        }
        let (width, height, seconds) = converted?;
        let bytes = std::fs::metadata(&copy).map_err(|e| e.to_string())?.len();
        let mut name = input.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        if let Some((start, end)) = range {
            // The part shared, before the ending the page leaves off.
            let ending = if name.to_lowercase().ends_with(".dvr.mp4") { 8 } else if name.to_lowercase().ends_with(".mp4") { 4 } else { 0 };
            name.insert_str(name.len() - ending, &format!(" ({} to {})", clock(start), clock(end)));
        }
        set_job(app, job(path, "uploading", 0.0));
        let game = game_of(app, &input);
        let info = json!({ "name": name, "bytes": bytes, "seconds": seconds, "width": width, "height": height, "source": key, "game": game });
        // Not retried: an answer lost on the way back would leave a second, empty upload behind.
        let starting = call(&server, reqwest::Method::POST, "/api/clips", Some(info.to_string().into()), Duration::from_secs(30));
        let start = cancel.until(starting).await.ok_or(CANCELLED)??;
        let id = start["id"].as_str().unwrap_or_default().to_string();
        if let Err(e) = upload(app, &server, path, &copy, &start, cancel).await {
            let route = format!("/api/clips/{id}?upload={}", start["upload"].as_str().unwrap_or_default());
            let _ = call(&server, reqwest::Method::DELETE, &route, None, Duration::from_secs(20)).await;
            return Err(e);
        }
        if let Some(jpeg) = preview(&app.state::<Shared>().thumbnails, &key) {
            let _ = call(&server, reqwest::Method::PUT, &format!("/api/clips/{id}/thumb"), Some(jpeg.into()), Duration::from_secs(30)).await;
        }
        Ok(start["url"].as_str().unwrap_or_default().to_string())
    }
    .await;
    drop(workspace);
    let _ = fetch_usage(app, &server).await;
    result
}

/// Shares a clip, or the part of it from `start` to `end` seconds, and copies its link. One at a
/// time: conversion uses the GPU beside a game.
#[tauri::command]
pub async fn share_clip(app: AppHandle, path: String, start: Option<f64>, end: Option<f64>) -> Result<String, String> {
    if commands::clip_file(&app, &path).is_none() {
        return Err("Only clips in the clips folder can be shared.".into());
    }
    let range = match (start, end) {
        (None, None) => None,
        (Some(start), Some(end)) if start.is_finite() && end.is_finite() && start >= 0.0 && end - start >= tape_core::mp4::trim::MIN_SECONDS => Some((start, end)),
        _ => return Err("That part is too short to share.".into()),
    };
    let cancel = Arc::new(Cancel::default());
    let busy = {
        let shares = app.state::<Shares>();
        let mut current = shares.cancel.lock().unwrap();
        let busy = current.is_some();
        if !busy {
            *current = Some(cancel.clone());
        }
        busy
    };
    if busy {
        return Err("Another clip is still being shared. Wait for it to finish.".into());
    }
    let mut result = share(&app, &path, range, &cancel).await;
    *app.state::<Shares>().cancel.lock().unwrap() = None;
    match &result {
        Ok(url) => {
            // The link is there either way, but whoever asked was promised it on the clipboard.
            let copied = copy_to_clipboard(url);
            set_job(&app, Job { url: Some(url.clone()), ..job(&path, "done", 1.0) });
            if !copied {
                result = Err(format!("The link is ready, but {NOT_COPIED} Use Copy link again: {url}"));
            }
        }
        Err(e) => set_job(&app, Job { error: Some(e.clone()), ..job(&path, "failed", 0.0) }),
    }
    app.state::<Shares>().jobs.lock().unwrap().remove(&path);
    result
}

/// Save requests from the save-and-share key whose clip is still being written, each with whether
/// sharing was set up when it was pressed.
static WAITING: Mutex<Vec<(u64, bool)>> = Mutex::new(Vec::new());
static NEXT_REQUEST: AtomicU64 = AtomicU64::new(1);
/// The save chime runs about half a second. A cue played sooner would cut it off.
const AFTER_CHIME: Duration = Duration::from_millis(600);

/// Saves a clip as the save key does, then shares it once the engine says it's written
/// (`clip_saved`). Not set up for sharing, the clip is still saved and the failure cue follows.
pub fn save_and_share(app: &AppHandle) {
    let request = NEXT_REQUEST.fetch_add(1, Ordering::Relaxed);
    WAITING.lock().unwrap().push((request, set_up(app)));
    // The main monitor's alone: one clip makes one link.
    crate::supervisor::save_clip(app, None, request, Vec::new());
}

#[tauri::command]
pub fn save_and_share_clip(app: AppHandle) {
    save_and_share(&app);
}

fn take_waiting(request: u64) -> Option<bool> {
    let mut waiting = WAITING.lock().unwrap();
    let at = waiting.iter().position(|(r, _)| *r == request && request != 0)?;
    Some(waiting.remove(at).1)
}

/// The save from `save_and_share` failed, which the engine's error already says.
pub fn save_failed(request: u64) {
    take_waiting(request);
}

/// The engine went away with saves unanswered, so none of them will be shared.
pub fn saves_lost() {
    WAITING.lock().unwrap().clear();
}

fn play_after_chime(app: &AppHandle, cue: Cue) {
    if !app.state::<Shared>().settings.lock().unwrap().sounds {
        return;
    }
    std::thread::spawn(move || {
        std::thread::sleep(AFTER_CHIME);
        cue::play(cue);
    });
}

/// A clip was saved. If it came from `save_and_share`, shares it as Copy link would, so the
/// gallery shows its progress, and plays the link cue once the link is on the clipboard. A share
/// already running is refused like a second Copy link, with the failure cue.
pub fn clip_saved(app: &AppHandle, request: u64, path: String) {
    let Some(ready) = take_waiting(request) else { return };
    if !ready {
        play_after_chime(app, Cue::Failed);
        let _ = app.emit("error", "Clip saved. Sharing isn't set up yet, so there's no link: add the share server and upload key in Settings.");
        return;
    }
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let result = share_clip(app.clone(), path, None, None).await;
        let sounds = app.state::<Shared>().settings.lock().unwrap().sounds;
        match result {
            Ok(url) => {
                if sounds {
                    cue::play(Cue::LinkCopied);
                }
                let _ = app.emit("link-copied", url);
            }
            Err(e) => {
                if sounds && e != CANCELLED {
                    cue::play(Cue::Failed);
                }
                let _ = app.emit("error", e);
            }
        }
    });
}

#[tauri::command]
pub fn cancel_share(app: AppHandle) {
    let shares = app.state::<Shares>();
    if let Some(cancel) = shares.cancel.lock().unwrap().as_ref() {
        cancel.cancel();
    }
    let mut child = shares.child.lock().unwrap();
    if let Some(child) = child.as_mut() {
        let _ = child.kill();
    }
}

/// Shares in progress, for a window opened partway through one.
#[tauri::command]
pub fn share_jobs(app: AppHandle) -> Vec<Job> {
    app.state::<Shares>().jobs.lock().unwrap().values().cloned().collect()
}

/// The last numbers, or fresh ones. None while sharing isn't set up.
#[tauri::command]
pub async fn share_usage(app: AppHandle, fresh: bool) -> Result<Option<Usage>, String> {
    if !set_up(&app) {
        return Ok(None);
    }
    let server = server(&app)?;
    let known = cached_usage(&app, &server)?;
    match known {
        Some(u) if !fresh => Ok(Some(u)),
        _ => fetch_usage(&app, &server).await.map(Some),
    }
}

/// Deletes a link before it expires, which frees its space straight away.
#[tauri::command]
pub async fn unshare(app: AppHandle, id: String) -> Result<Option<Usage>, String> {
    if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric()) {
        return Err("Not a link of this server.".into());
    }
    let server = server(&app)?;
    call(&server, reqwest::Method::DELETE, &format!("/api/clips/{id}"), None, Duration::from_secs(20)).await?;
    fetch_usage(&app, &server).await.map(Some)
}

/// Forgets the numbers when the server or key changes, so the next look asks the new one.
pub fn forget(app: &AppHandle) {
    app.state::<Shares>().usage.lock().unwrap().forget();
}

#[tauri::command]
pub fn copy_text(text: String) -> Result<(), String> {
    if copy_to_clipboard(&text) {
        Ok(())
    } else {
        Err(format!("Not copied: {NOT_COPIED} Try again."))
    }
}

const NOT_COPIED: &str = "another app is holding the clipboard.";

/// From Rust rather than the webview, which may not have focus when an upload finishes. False if
/// the text didn't get there.
#[cfg(windows)]
#[must_use]
fn copy_to_clipboard(text: &str) -> bool {
    use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL};
    use windows::Win32::System::DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData};
    use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
    const CF_UNICODETEXT: u32 = 13;
    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        // Another app can hold the clipboard for a moment.
        if !(0..10).any(|_| OpenClipboard(None).is_ok() || { std::thread::sleep(Duration::from_millis(20)); false }) {
            return false;
        }
        let mut copied = false;
        let _ = EmptyClipboard();
        if let Ok(memory) = GlobalAlloc(GMEM_MOVEABLE, wide.len() * 2) {
            let target = GlobalLock(memory) as *mut u16;
            if !target.is_null() {
                std::ptr::copy_nonoverlapping(wide.as_ptr(), target, wide.len());
                let _ = GlobalUnlock(memory);
                // The clipboard owns the memory once this succeeds.
                copied = SetClipboardData(CF_UNICODETEXT, Some(HANDLE(memory.0))).is_ok();
            }
            if !copied {
                let _ = GlobalFree(Some(HGLOBAL(memory.0)));
            }
        }
        let _ = CloseClipboard();
        copied
    }
}

#[cfg(not(windows))]
#[must_use]
fn copy_to_clipboard(text: &str) -> bool {
    // The Linux build is only for tests, which read the link from the job instead.
    let _ = text;
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::net::TcpListener;
    use std::sync::atomic::AtomicUsize;
    use std::time::Instant;

    /// A server on this PC that answers each request with the next status in `answers` (and
    /// never answers once they run out), counting what it got.
    fn server_answering(answers: Vec<u16>) -> (Server, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let count = Arc::new(AtomicUsize::new(0));
        let seen = count.clone();
        std::thread::spawn(move || {
            let mut answers = answers.into_iter();
            let mut held = Vec::new();
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                let mut request = [0u8; 4096];
                let _ = std::io::Read::read(&mut stream, &mut request);
                seen.fetch_add(1, Ordering::Relaxed);
                match answers.next() {
                    Some(code) => {
                        let body = r#"{"ok":true}"#;
                        let _ = write!(stream, "HTTP/1.1 {code} X\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len());
                    }
                    None => held.push(stream),
                }
            }
        });
        (Server { generation: 0, url, key: "k".into() }, count)
    }

    fn run<T>(work: impl Future<Output = T>) -> T {
        tauri::async_runtime::block_on(work)
    }

    #[test]
    fn cancelling_a_copy_removes_all_its_staging_files() {
        let root = tempfile::tempdir().unwrap();
        let job = copy_workspace(root.path()).unwrap();
        let path = job.path().to_owned();
        assert!(is_copy_workspace(path.file_name().unwrap().to_str().unwrap()));
        std::fs::write(path.join("partial.mp4"), b"video").unwrap();
        std::fs::write(path.join(".tape-abc.faststart.tmp"), b"index").unwrap();
        let other = copy_workspace(root.path()).unwrap();
        drop(job);
        assert!(!path.exists());
        assert!(other.path().is_dir());
    }

    #[test]
    fn late_usage_cannot_restore_links_after_a_credentials_change() {
        let mut cache = UsageCache::default();
        let old = cache.generation;
        *cache.current(old).unwrap() = Some(Usage { used: 1, ..Usage::default() });
        cache.forget();
        assert!(cache.known.is_none());
        cache.forget();
        *cache.current(cache.generation).unwrap() = Some(Usage { used: 2, ..Usage::default() });
        assert!(cache.current(old).is_err());
        assert_eq!(cache.known.unwrap().used, 2);
    }

    #[test]
    fn a_range_never_shares_a_frame_from_the_full_video() {
        let dir = std::env::temp_dir().join(format!("tape-preview-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let key = "1234567890abcdef";
        std::fs::write(dir.join(format!("{key}_10000.jpg")), b"full video frame").unwrap();
        assert_eq!(preview(&dir, &source_for(key, None)).unwrap(), b"full video frame");
        assert!(preview(&dir, &source_for(key, Some((6.0, 9.0)))).is_none());
        assert!(preview(&dir, &source_for(key, Some((0.0, 0.5)))).is_none());
        assert!(preview(&dir, &format!("{key}@6000-9000")).is_none());
        assert!(preview(&dir, "missing").is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn upload_parts_keep_their_boundaries_and_reject_truncation() {
        let (reader, first) = read_part(&b"abcde"[..], 3).unwrap();
        let (reader, last) = read_part(reader, 2).unwrap();
        assert_eq!(first, "abc");
        assert_eq!(last, "de");
        assert_eq!(read_part(reader, 1).unwrap_err().kind(), std::io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn server_trouble_is_tried_again_and_a_refusal_is_not() {
        let (server, count) = server_answering(vec![503, 200]);
        let cancel = Cancel::default();
        let got = run(call_retrying(&server, reqwest::Method::PUT, "/p", Some(Bytes::from_static(b"test")), Duration::from_secs(5), &cancel));
        assert_eq!(got.unwrap()["ok"], true);
        assert_eq!(count.load(Ordering::Relaxed), 2);

        let (server, count) = server_answering(vec![404, 200]);
        let got = run(call_retrying(&server, reqwest::Method::PUT, "/p", None, Duration::from_secs(5), &cancel));
        assert!(got.is_err());
        assert_eq!(count.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn cancel_stops_a_request_in_flight() {
        let (server, _) = server_answering(vec![]);
        let cancel = Arc::new(Cancel::default());
        let canceller = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            canceller.cancel();
        });
        let began = Instant::now();
        let got = run(call_retrying(&server, reqwest::Method::PUT, "/p", None, Duration::from_secs(60), &cancel));
        assert_eq!(got.unwrap_err(), CANCELLED);
        assert!(began.elapsed() < Duration::from_secs(5));
        // Already cancelled: nothing more is sent.
        assert!(run(cancel.until(async { 1 })).is_none());
    }

    #[test]
    fn only_the_save_and_share_request_is_shared_and_only_once() {
        WAITING.lock().unwrap().push((900, true));
        WAITING.lock().unwrap().push((901, false));
        assert_eq!(take_waiting(0), None, "an ordinary save");
        assert_eq!(take_waiting(901), Some(false));
        assert_eq!(take_waiting(900), Some(true));
        assert_eq!(take_waiting(900), None);
    }

    #[test]
    fn links_follow_renamed_clips() {
        let link = |source: &str| Link { source: source.into(), ..Link::default() };
        let mut usage = Usage { clips: vec![link("a"), link("x")], ..Usage::default() };
        let mut moved: HashMap<String, String> =
            [("a", "b"), ("b", "c"), ("gone", "d"), ("x", "y"), ("y", "x")].iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        assert!(follow_moves(&mut usage, &mut moved));
        assert_eq!(usage.clips[0].source, "c");
        // Renamed there and back: it ends somewhere rather than going round for ever.
        assert!(["x", "y"].contains(&usage.clips[1].source.as_str()));
        // Nothing points through "gone" any more.
        assert!(!moved.contains_key("gone"));
        assert_eq!(moved.len(), 4);
        // Again with the server's original keys: nothing more to forget.
        let mut again = Usage { clips: vec![link("a"), link("x")], ..Usage::default() };
        assert!(!follow_moves(&mut again, &mut moved));
        assert_eq!(again.clips[0].source, "c");
    }

    #[test]
    fn part_of_a_clip_is_its_own_link_and_follows_renames() {
        assert_eq!(source_for("abc", None), "abc");
        assert_eq!(source_for("abc", Some((1.5, 4.25))), "abc@v2-1500-4250");
        assert_ne!(source_for("abc", Some((1.5, 4.25))), source_for("abc", Some((1.5, 5.0))));
        let link = |source: &str| Link { source: source.into(), ..Link::default() };
        let mut usage = Usage { clips: vec![link("a"), link("a@0-2000"), link("a@v2-0-2000")], ..Usage::default() };
        let mut moved: HashMap<String, String> = [("a".to_string(), "b".to_string())].into();
        follow_moves(&mut usage, &mut moved);
        assert_eq!(usage.clips[0].source, "b");
        assert_eq!(usage.clips[1].source, "b@0-2000");
        assert_eq!(usage.clips[2].source, source_for("b", Some((0.0, 2.0))));
        assert!(moved.contains_key("a"), "still needed");
    }

    #[test]
    fn the_key_only_goes_over_https_or_to_this_pc() {
        assert!(private_address("https://share.example.com"));
        assert!(private_address("HTTPS://share.example.com:8443/base"));
        assert!(private_address("http://localhost:8787"));
        assert!(private_address("http://127.0.0.1"));
        assert!(private_address("http://[::1]:8787"));
        assert!(!private_address("http://share.example.com"));
        assert!(!private_address("http://localhost.example.com"));
        assert!(!private_address("http://localhost@example.com"));
        assert!(!private_address("ftp://share.example.com"));
        assert!(!private_address("share.example.com"));
    }
}
