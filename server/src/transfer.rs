//! Resumable file transfers between the phone and this machine.
//!
//! Up (phone → PC): the phone names an upload with its own id and asks where
//! to start (`POST /transfer/up`), then streams the rest (`PUT
//! /transfer/up/:id?offset=N`). Bytes land in a `.part` file in the state
//! dir; a pause or a dropped connection keeps them, and the next PUT carries
//! on from there. When the last byte arrives the file moves to
//! ~/hyprhand-drop.
//!
//! Down (PC → phone): `hyprhand send FILE` writes an outbox entry. The phone
//! sees it in the deck state, fetches `GET /transfer/out/:id` (with
//! `Range: bytes=N-` to resume) and confirms with `POST
//! /transfer/out/:id/done`.
//!
//! The server keeps a live list in `transfers.json` in the state dir, which
//! `hyprhand transfers` reads. Nothing here has a size limit.

use std::{
    collections::{HashMap, HashSet},
    io::SeekFrom,
    path::{Path as FsPath, PathBuf},
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use axum::{
    body::Body,
    extract::{Path, Query},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use futures_util::StreamExt;
use protocol::OutboxItem;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

use crate::{daemon, state::AppState};

// ── Paths ─────────────────────────────────────────────────────────────────────

fn root() -> PathBuf {
    daemon::state_dir().join("transfers")
}
fn up_dir() -> PathBuf {
    root().join("up")
}
fn out_dir() -> PathBuf {
    root().join("out")
}
fn status_path() -> PathBuf {
    daemon::state_dir().join("transfers.json")
}
fn drop_dir() -> PathBuf {
    dirs::home_dir().unwrap_or_else(|| PathBuf::from(".")).join("hyprhand-drop")
}

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Ids name files on disk: keep them to a safe alphabet.
fn valid_id(s: &str) -> bool {
    (8..=64).contains(&s.len()) && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn bad(status: StatusCode, msg: &str) -> Response {
    (status, Json(json!({ "ok": false, "error": msg }))).into_response()
}

// ── Live progress ─────────────────────────────────────────────────────────────

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Live {
    pub id: String,
    /// "up" (phone → PC) or "down" (PC → phone).
    pub dir: String,
    pub name: String,
    pub size: u64,
    pub done: u64,
    /// queued, active, paused, done, cancelled
    pub state: String,
    /// Bytes per second, smoothed.
    pub rate: f64,
    pub updated: u64,
    #[serde(skip)]
    last: Option<Instant>,
    #[serde(skip)]
    last_done: u64,
}

fn reg() -> &'static Mutex<HashMap<String, Live>> {
    static R: OnceLock<Mutex<HashMap<String, Live>>> = OnceLock::new();
    R.get_or_init(Default::default)
}

fn progress(dir: &str, id: &str, name: &str, size: u64, done: u64) {
    let mut r = reg().lock().unwrap();
    let e = r.entry(format!("{dir}:{id}")).or_insert_with(|| Live {
        id: id.into(),
        dir: dir.into(),
        name: name.into(),
        size,
        done,
        state: "active".into(),
        rate: 0.0,
        updated: now_secs(),
        last: None,
        last_done: done,
    });
    let now = Instant::now();
    match e.last {
        None => {
            e.last = Some(now);
            e.last_done = done;
        }
        Some(t) => {
            let dt = now.duration_since(t).as_secs_f64();
            if dt >= 0.25 {
                let inst = done.saturating_sub(e.last_done) as f64 / dt;
                e.rate = if e.rate == 0.0 { inst } else { e.rate * 0.6 + inst * 0.4 };
                e.last = Some(now);
                e.last_done = done;
            }
        }
    }
    e.done = done;
    e.size = size;
    e.state = if done >= size { "done" } else { "active" }.into();
    e.updated = now_secs();
}

fn set_state(dir: &str, id: &str, state: &str) {
    if let Some(e) = reg().lock().unwrap().get_mut(&format!("{dir}:{id}")) {
        e.state = state.into();
        e.rate = 0.0;
        e.updated = now_secs();
        if state == "done" {
            e.done = e.size;
        }
    }
}

/// Everything known: live transfers, plus what's on disk but idle (queued
/// sends, half-done uploads from before a restart).
pub fn snapshot() -> Vec<Live> {
    let mut out: HashMap<String, Live> = HashMap::new();
    for o in read_outbox() {
        out.insert(
            format!("down:{}", o.id),
            Live {
                id: o.id,
                dir: "down".into(),
                name: o.name,
                size: o.size,
                done: 0,
                state: "queued".into(),
                rate: 0.0,
                updated: o.queued_at,
                last: None,
                last_done: 0,
            },
        );
    }
    for (id, meta) in read_uploads() {
        if meta.saved_as.is_some() {
            continue;
        }
        let done = std::fs::metadata(up_dir().join(format!("{id}.part"))).map(|m| m.len()).unwrap_or(0);
        out.insert(
            format!("up:{id}"),
            Live {
                id,
                dir: "up".into(),
                name: meta.name,
                size: meta.size,
                done,
                state: "paused".into(),
                rate: 0.0,
                updated: 0,
                last: None,
                last_done: 0,
            },
        );
    }
    for (k, v) in reg().lock().unwrap().iter() {
        let mut v = v.clone();
        // Nothing for a while: the phone paused, or lost the connection.
        if v.state == "active" && v.last.map_or(true, |t| t.elapsed() > Duration::from_secs(3)) {
            v.state = "paused".into();
            v.rate = 0.0;
        }
        out.insert(k.clone(), v);
    }
    let mut v: Vec<_> = out.into_values().collect();
    v.sort_by(|a, b| b.updated.cmp(&a.updated).then(a.name.cmp(&b.name)));
    v
}

/// Writes `transfers.json` for the CLI twice a second, and forgets finished
/// transfers after ten minutes.
pub async fn status_loop() {
    let mut last = String::new();
    let mut ticks = 0u32;
    loop {
        tokio::time::sleep(Duration::from_millis(500)).await;
        if ticks % 7200 == 0 {
            sweep();
        }
        ticks = ticks.wrapping_add(1);
        {
            let cutoff = now_secs().saturating_sub(600);
            reg().lock().unwrap().retain(|_, l| {
                !(matches!(l.state.as_str(), "done" | "cancelled") && l.updated < cutoff)
            });
        }
        let body = json!({ "transfers": snapshot() }).to_string();
        if body == last {
            continue;
        }
        let tmp = status_path().with_extension("json.tmp");
        if std::fs::create_dir_all(daemon::state_dir()).is_ok()
            && std::fs::write(&tmp, &body).is_ok()
            && std::fs::rename(&tmp, status_path()).is_ok()
        {
            last = body;
        }
    }
}

/// Forgets finished uploads after a day and half-done ones after a week
/// without a byte (the phone gave up on them).
fn sweep() {
    let Ok(rd) = std::fs::read_dir(up_dir()) else { return };
    let age = |p: &FsPath| {
        std::fs::metadata(p)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .unwrap_or_default()
    };
    for e in rd.flatten() {
        let n = e.file_name().to_string_lossy().to_string();
        let Some(id) = n.strip_suffix(".json") else { continue };
        let Some(m) = read_meta(id) else { continue };
        let stale = match m.saved_as {
            Some(_) => age(&e.path()) > Duration::from_secs(86_400),
            None => age(&part_path(id)) > Duration::from_secs(7 * 86_400),
        };
        if stale {
            let _ = std::fs::remove_file(part_path(id));
            let _ = std::fs::remove_file(e.path());
        }
    }
}

// ── Up: phone → PC ────────────────────────────────────────────────────────────

#[derive(Serialize, Deserialize, Clone)]
struct UpMeta {
    name: String,
    size: u64,
    #[serde(default)]
    saved_as: Option<String>,
}

fn meta_path(id: &str) -> PathBuf {
    up_dir().join(format!("{id}.json"))
}
fn part_path(id: &str) -> PathBuf {
    up_dir().join(format!("{id}.part"))
}

fn read_meta(id: &str) -> Option<UpMeta> {
    serde_json::from_slice(&std::fs::read(meta_path(id)).ok()?).ok()
}

fn read_uploads() -> Vec<(String, UpMeta)> {
    let Ok(rd) = std::fs::read_dir(up_dir()) else { return vec![] };
    rd.flatten()
        .filter_map(|e| {
            let n = e.file_name().to_string_lossy().to_string();
            let id = n.strip_suffix(".json")?.to_string();
            Some((id.clone(), read_meta(&id)?))
        })
        .collect()
}

fn up_reply(id: &str, m: &UpMeta) -> Json<serde_json::Value> {
    let offset = match &m.saved_as {
        Some(_) => m.size,
        None => std::fs::metadata(part_path(id)).map(|x| x.len()).unwrap_or(0),
    };
    Json(json!({
        "ok": true,
        "id": id,
        "offset": offset,
        "size": m.size,
        "done": m.saved_as.is_some(),
        "saved_as": m.saved_as,
    }))
}

#[derive(Deserialize)]
pub struct UpStart {
    id: String,
    name: String,
    size: u64,
}

/// Starts an upload, or says how far an earlier one with this id got.
pub async fn up_start(Json(b): Json<UpStart>) -> Response {
    if !valid_id(&b.id) {
        return bad(StatusCode::BAD_REQUEST, "bad id");
    }
    if let Some(m) = read_meta(&b.id) {
        return up_reply(&b.id, &m).into_response();
    }
    let name = FsPath::new(&b.name)
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .filter(|n| !n.is_empty() && n != "." && n != "..")
        .unwrap_or_else(|| "upload".into());
    let m = UpMeta { name, size: b.size, saved_as: None };
    let made = std::fs::create_dir_all(up_dir())
        .and_then(|_| std::fs::write(part_path(&b.id), b""))
        .and_then(|_| std::fs::write(meta_path(&b.id), serde_json::to_vec(&m).unwrap()));
    if let Err(e) = made {
        return bad(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
    }
    up_reply(&b.id, &m).into_response()
}

pub async fn up_status(Path(id): Path<String>) -> Response {
    match valid_id(&id).then(|| read_meta(&id)).flatten() {
        Some(m) => up_reply(&id, &m).into_response(),
        None => bad(StatusCode::NOT_FOUND, "no such upload"),
    }
}

/// One PUT per upload at a time; a second would interleave bytes.
fn inflight() -> &'static Mutex<HashSet<String>> {
    static S: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    S.get_or_init(Default::default)
}
struct Busy(String);
impl Busy {
    fn take(key: String) -> Option<Self> {
        inflight().lock().unwrap().insert(key.clone()).then_some(Busy(key))
    }
}
impl Drop for Busy {
    fn drop(&mut self) {
        inflight().lock().unwrap().remove(&self.0);
    }
}

#[derive(Deserialize)]
pub struct Offset {
    #[serde(default)]
    offset: u64,
}

/// Appends the request body at `offset`. A body that stops early (pause,
/// dropped connection) keeps what arrived; the reply says where to go on.
pub async fn up_put(Path(id): Path<String>, Query(q): Query<Offset>, body: Body) -> Response {
    if !valid_id(&id) {
        return bad(StatusCode::BAD_REQUEST, "bad id");
    }
    let Some(mut m) = read_meta(&id) else {
        return bad(StatusCode::NOT_FOUND, "no such upload; start it first");
    };
    if m.saved_as.is_some() {
        return up_reply(&id, &m).into_response();
    }
    let Some(_busy) = Busy::take(format!("up:{id}")) else {
        return bad(StatusCode::CONFLICT, "this upload is already being sent");
    };
    let path = part_path(&id);
    let have = tokio::fs::metadata(&path).await.map(|x| x.len()).unwrap_or(0);
    if q.offset > have {
        return (StatusCode::CONFLICT, Json(json!({ "ok": false, "error": "gap", "offset": have })))
            .into_response();
    }
    let mut f = match tokio::fs::OpenOptions::new().write(true).open(&path).await {
        Ok(f) => f,
        Err(e) => return bad(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    };
    // Going back is allowed: whatever came after `offset` is resent.
    if f.set_len(q.offset).await.is_err() || f.seek(SeekFrom::Start(q.offset)).await.is_err() {
        return bad(StatusCode::INTERNAL_SERVER_ERROR, "cannot rewind the upload");
    }
    let mut done = q.offset;
    progress("up", &id, &m.name, m.size, done);
    let mut stream = body.into_data_stream();
    while let Some(chunk) = stream.next().await {
        let Ok(bytes) = chunk else { break }; // the phone went away
        if done + bytes.len() as u64 > m.size {
            let _ = f.set_len(done).await;
            return bad(StatusCode::BAD_REQUEST, "more bytes than the upload's size");
        }
        if let Err(e) = f.write_all(&bytes).await {
            return bad(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
        }
        done += bytes.len() as u64;
        progress("up", &id, &m.name, m.size, done);
    }
    let _ = f.flush().await;
    drop(f);
    if done < m.size {
        set_state("up", &id, "paused");
        return up_reply(&id, &m).into_response();
    }
    // Complete: move it where people look for it.
    let _ = tokio::fs::create_dir_all(drop_dir()).await;
    let dest = crate::grab::unique_path(&drop_dir().join(&m.name));
    if tokio::fs::rename(&path, &dest).await.is_err() {
        // Different filesystems: copy, then let the part go.
        if let Err(e) = tokio::fs::copy(&path, &dest).await {
            return bad(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
        }
        let _ = tokio::fs::remove_file(&path).await;
    }
    m.saved_as = dest.file_name().map(|n| n.to_string_lossy().to_string());
    let _ = std::fs::write(meta_path(&id), serde_json::to_vec(&m).unwrap());
    set_state("up", &id, "done");
    tracing::info!("received {} ({} bytes)", dest.display(), m.size);
    up_reply(&id, &m).into_response()
}

pub async fn up_cancel(Path(id): Path<String>) -> Response {
    if !valid_id(&id) {
        return bad(StatusCode::BAD_REQUEST, "bad id");
    }
    let _ = std::fs::remove_file(part_path(&id));
    let _ = std::fs::remove_file(meta_path(&id));
    set_state("up", &id, "cancelled");
    Json(json!({ "ok": true })).into_response()
}

// ── Down: PC → phone ──────────────────────────────────────────────────────────

#[derive(Serialize, Deserialize, Clone)]
struct OutEntry {
    id: String,
    path: PathBuf,
    name: String,
    size: u64,
    queued_at: u64,
}

fn read_outbox() -> Vec<OutEntry> {
    let Ok(rd) = std::fs::read_dir(out_dir()) else { return vec![] };
    let mut v: Vec<OutEntry> = rd
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .filter_map(|e| serde_json::from_slice(&std::fs::read(e.path()).ok()?).ok())
        .collect();
    v.sort_by_key(|e| e.queued_at);
    v
}

fn out_entry(id: &str) -> Option<OutEntry> {
    if !valid_id(id) {
        return None;
    }
    serde_json::from_slice(&std::fs::read(out_dir().join(format!("{id}.json"))).ok()?).ok()
}

pub fn outbox_items() -> Vec<OutboxItem> {
    read_outbox()
        .into_iter()
        .map(|e| OutboxItem { id: e.id, name: e.name, size: e.size })
        .collect()
}

/// Puts the outbox in the deck state, so a connected phone starts fetching
/// within a second of `hyprhand send`.
pub async fn outbox_loop(st: Arc<AppState>) {
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let items = outbox_items();
        if st.current_state().outbox != items {
            let mut s = st.current_state().as_ref().clone();
            s.outbox = items;
            st.publish(s);
        }
    }
}

pub async fn out_list() -> Json<Vec<OutboxItem>> {
    Json(outbox_items())
}

/// Serves a queued file; `Range: bytes=N-` resumes from N.
pub async fn out_get(Path(id): Path<String>, headers: HeaderMap) -> Response {
    let Some(e) = out_entry(&id) else {
        return bad(StatusCode::NOT_FOUND, "nothing queued with that id");
    };
    let mut f = match tokio::fs::File::open(&e.path).await {
        Ok(f) => f,
        Err(err) => return bad(StatusCode::GONE, &format!("{}: {err}", e.path.display())),
    };
    let size = f.metadata().await.map(|m| m.len()).unwrap_or(e.size);
    let start = headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("bytes="))
        .and_then(|v| v.split('-').next())
        .and_then(|v| v.trim().parse::<u64>().ok());
    if let Some(s) = start {
        if s >= size && size > 0 {
            return (
                StatusCode::RANGE_NOT_SATISFIABLE,
                [(header::CONTENT_RANGE, format!("bytes */{size}"))],
            )
                .into_response();
        }
    }
    let from = start.unwrap_or(0);
    if f.seek(SeekFrom::Start(from)).await.is_err() {
        return bad(StatusCode::INTERNAL_SERVER_ERROR, "cannot seek");
    }
    progress("down", &id, &e.name, size, from);
    let name = e.name.clone();
    let stream = futures_util::stream::unfold((f, from, false), move |(mut f, pos, end)| {
        let (id, name) = (id.clone(), name.clone());
        async move {
            if end {
                return None;
            }
            let mut buf = vec![0u8; 64 * 1024];
            match f.read(&mut buf).await {
                Ok(0) => None,
                Ok(n) => {
                    buf.truncate(n);
                    progress("down", &id, &name, size, pos + n as u64);
                    Some((Ok::<_, std::io::Error>(buf), (f, pos + n as u64, false)))
                }
                Err(err) => Some((Err(err), (f, pos, true))),
            }
        }
    });
    let mut r = Response::new(Body::from_stream(stream));
    let h = r.headers_mut();
    h.insert(header::CONTENT_TYPE, "application/octet-stream".parse().unwrap());
    h.insert(header::ACCEPT_RANGES, "bytes".parse().unwrap());
    h.insert(header::CONTENT_LENGTH, (size - from).into());
    if let Ok(v) = format!("attachment; filename=\"{}\"", e.name.replace('"', "")).parse() {
        h.insert(header::CONTENT_DISPOSITION, v);
    }
    if start.is_some() {
        if let Ok(v) = format!("bytes {from}-{}/{size}", size.saturating_sub(1)).parse() {
            h.insert(header::CONTENT_RANGE, v);
        }
        *r.status_mut() = StatusCode::PARTIAL_CONTENT;
    }
    r
}

/// The phone has the whole file: take it off the outbox.
pub async fn out_done(Path(id): Path<String>) -> Response {
    let Some(e) = out_entry(&id) else {
        return Json(json!({ "ok": true })).into_response(); // already gone
    };
    let _ = std::fs::remove_file(out_dir().join(format!("{id}.json")));
    progress("down", &id, &e.name, e.size, e.size);
    set_state("down", &id, "done");
    tracing::info!("sent {} to the phone", e.path.display());
    Json(json!({ "ok": true })).into_response()
}

/// The phone declined or cancelled it.
pub async fn out_cancel(Path(id): Path<String>) -> Response {
    if out_entry(&id).is_some() {
        let _ = std::fs::remove_file(out_dir().join(format!("{id}.json")));
    }
    set_state("down", &id, "cancelled");
    Json(json!({ "ok": true })).into_response()
}

// ── CLI ───────────────────────────────────────────────────────────────────────

fn human(n: f64) -> String {
    let units = ["B", "KB", "MB", "GB", "TB"];
    let mut v = n;
    let mut u = 0;
    while v >= 1024.0 && u < units.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 { format!("{v:.0} {}", units[u]) } else { format!("{v:.1} {}", units[u]) }
}

/// `hyprhand send FILE...`: queue files for the phone.
pub fn send(files: &[PathBuf]) -> anyhow::Result<()> {
    use rand::Rng;
    std::fs::create_dir_all(out_dir())?;
    let mut queued = 0;
    for p in files {
        let path = match std::fs::canonicalize(p) {
            Ok(p) if p.is_file() => p,
            _ => {
                eprintln!("skipped {}: not a file", p.display());
                continue;
            }
        };
        let size = std::fs::metadata(&path)?.len();
        let id: String = (0..16).map(|_| format!("{:x}", rand::thread_rng().gen_range(0..16))).collect();
        let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "file".into());
        let e = OutEntry { id: id.clone(), path, name: name.clone(), size, queued_at: now_secs() };
        std::fs::write(out_dir().join(format!("{id}.json")), serde_json::to_vec(&e)?)?;
        println!("queued {name} ({}) for the phone", human(size as f64));
        queued += 1;
    }
    if queued == 0 {
        anyhow::bail!("nothing to send");
    }
    if !daemon::is_running() {
        println!("hyprhand isn't running: start it (`hyprhand start`) and the phone will fetch it.");
    } else {
        println!("The phone fetches it as soon as the app is connected. Watch with `hyprhand transfers -w`.");
    }
    Ok(())
}

fn read_status() -> Vec<Live> {
    if daemon::is_running() {
        if let Ok(b) = std::fs::read(status_path()) {
            if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&b) {
                if let Ok(t) = serde_json::from_value(v["transfers"].clone()) {
                    return t;
                }
            }
        }
    }
    snapshot() // server down: what's on disk
}

fn render(list: &[Live]) -> String {
    if list.is_empty() {
        return "No transfers.\n".into();
    }
    let mut s = String::new();
    for t in list {
        let arrow = if t.dir == "up" { "↑ phone → pc" } else { "↓ pc → phone" };
        let pct = if t.size == 0 { 100.0 } else { t.done as f64 * 100.0 / t.size as f64 };
        let filled = (pct / 5.0).round() as usize;
        let bar = format!("{}{}", "█".repeat(filled.min(20)), "░".repeat(20 - filled.min(20)));
        let speed = if t.state == "active" && t.rate > 0.0 {
            let left = (t.size.saturating_sub(t.done)) as f64 / t.rate;
            format!("  {}/s  {}s left", human(t.rate), left.round())
        } else {
            String::new()
        };
        s += &format!(
            "{arrow}  {name}\n  {bar} {pct:5.1}%  {done} / {size}  {state}{speed}\n",
            name = t.name,
            done = human(t.done as f64),
            size = human(t.size as f64),
            state = t.state,
        );
    }
    s
}

/// `hyprhand transfers [--watch]`: what's moving, and how far along it is.
pub fn show(watch: bool) -> anyhow::Result<()> {
    if !daemon::is_running() {
        println!("hyprhand isn't running; showing what's queued or half done on disk.\n");
    }
    if !watch {
        print!("{}", render(&read_status()));
        return Ok(());
    }
    loop {
        // Home the cursor and clear, then redraw.
        print!("\x1b[H\x1b[2J{}\n(Ctrl-C to stop watching)\n", render(&read_status()));
        use std::io::Write;
        let _ = std::io::stdout().flush();
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// One line for `hyprhand status`, if anything is going on.
pub fn summary() -> Option<String> {
    let list = read_status();
    let count = |s: &str| list.iter().filter(|t| t.state == s).count();
    let (a, q, p) = (count("active"), count("queued"), count("paused"));
    (a + q + p > 0).then(|| format!("{a} active, {q} queued, {p} paused"))
}
