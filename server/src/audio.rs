//! Audio: pactl/wpctl/playerctl wrappers for volume, mute, sink selection, and MPRIS.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

use protocol::{AudioDevice, AudioState, NowPlaying, PlayerInfo};

// ── Helpers ───────────────────────────────────────────────────────────────────

async fn cmd_out(args: &[&str]) -> String {
    if args.is_empty() { return String::new(); }
    let out = tokio::process::Command::new(args[0])
        .args(&args[1..])
        .output()
        .await
        .ok();
    match out {
        Some(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).into_owned(),
        _ => String::new(),
    }
}

async fn cmd_fire(args: &[&str]) -> bool {
    if args.is_empty() { return false; }
    tokio::process::Command::new(args[0])
        .args(&args[1..])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .await
        .map(|s| s.success())
        .unwrap_or(false)
}

// ── PipeWire device enumeration ───────────────────────────────────────────────

/// Represents a PipeWire audio node from `pw-dump`.
struct PwNode {
    id: u32,
    name: String,
    desc: String,
    is_source: bool,
}

const DECK_CAPTURE: &[&str] = &["parec", "pacat", "pw-record", "pw-cat"];

async fn pw_audio_nodes() -> (Vec<PwNode>, Vec<PwNode>) {
    let raw = cmd_out(&["pw-dump"]).await;
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return (vec![], vec![]);
    };
    let Some(arr) = val.as_array() else { return (vec![], vec![]); };

    let mut sinks = vec![];
    let mut sources = vec![];

    for obj in arr {
        let ty = obj["type"].as_str().unwrap_or("");
        if ty != "PipeWire:Interface:Node" { continue; }
        let props = &obj["info"]["props"];
        let media_class = props["media.class"].as_str().unwrap_or("");
        if media_class != "Audio/Sink" && media_class != "Audio/Source" { continue; }
        let id = obj["id"].as_u64().unwrap_or(0) as u32;
        let name = props["node.name"].as_str().unwrap_or("").to_string();
        let desc = props["node.description"]
            .as_str()
            .or_else(|| props["node.nick"].as_str())
            .unwrap_or(&name)
            .to_string();
        let node = PwNode { id, name, desc, is_source: media_class == "Audio/Source" };
        if node.is_source {
            sources.push(node);
        } else {
            sinks.push(node);
        }
    }
    (sinks, sources)
}

/// (volume %, muted) per PipeWire node id, from `pactl -f json`.
async fn device_levels(kind: &str) -> HashMap<u32, (i32, bool)> {
    let raw = cmd_out(&["pactl", "-f", "json", "list", kind]).await;
    let Ok(serde_json::Value::Array(arr)) = serde_json::from_str(&raw) else {
        return HashMap::new();
    };
    arr.iter()
        .filter_map(|d| {
            let id = d["properties"]["object.id"].as_str()?.parse().ok()?;
            let pct = d["volume"]
                .as_object()?
                .values()
                .filter_map(|c| c["value_percent"].as_str()?.trim_end_matches('%').parse::<i32>().ok())
                .max()?;
            Some((id, (pct, d["mute"].as_bool().unwrap_or(false))))
        })
        .collect()
}

async fn recording_apps() -> Vec<String> {
    // Use pactl list source-outputs to find apps reading the mic
    let raw = cmd_out(&["pactl", "list", "source-outputs"]).await;
    let mut apps = vec![];
    let mut app_name = String::new();
    let mut binary = String::new();
    for line in raw.lines() {
        let s = line.trim();
        if s.starts_with("Source Output #") {
            if !app_name.is_empty() || !binary.is_empty() {
                let ident = if !binary.is_empty() { binary.clone() } else { app_name.clone() };
                if !ident.is_empty() && !DECK_CAPTURE.contains(&ident.as_str()) {
                    apps.push(ident);
                }
            }
            app_name.clear(); binary.clear();
        } else if s.starts_with("application.process.binary") {
            binary = s.split('=').nth(1).unwrap_or("").trim().trim_matches('"').to_string();
        } else if s.starts_with("application.name") {
            app_name = s.split('=').nth(1).unwrap_or("").trim().trim_matches('"').to_string();
        }
    }
    let ident = if !binary.is_empty() { binary } else { app_name };
    if !ident.is_empty() && !DECK_CAPTURE.contains(&ident.as_str()) {
        apps.push(ident);
    }
    let seen: HashSet<_> = apps.into_iter().collect();
    seen.into_iter().collect()
}

// ── MPRIS / playerctl ─────────────────────────────────────────────────────────

const BROWSER_PREFIXES: &[&str] = &[
    "chromium", "chrome", "brave", "firefox", "vivaldi", "opera", "edge", "microsoft-edge",
];

/// One MPRIS player as `playerctl -a metadata` reports it.
struct Track {
    name: String,
    status: String,
    title: String,
    art_url: String,
    position_us: Option<i64>,
    duration_us: Option<i64>,
}

/// The player picked on a client; wins over the automatic choice while it exists.
static CHOSEN: Mutex<Option<String>> = Mutex::new(None);
/// art key → art URL for every player in the last snapshot.
static ART_URLS: Mutex<Option<HashMap<String, String>>> = Mutex::new(None);

/// Every player worth showing, sorted by name, in one playerctl call.
async fn tracks() -> Vec<Track> {
    let raw = cmd_out(&[
        "playerctl", "-a", "metadata", "--format",
        "{{playerInstance}}\t{{status}}\t{{artist}} - {{title}}\t{{mpris:artUrl}}\t{{position}}\t{{mpris:length}}",
    ])
    .await;
    let mut all: Vec<Track> = raw
        .lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.splitn(6, '\t').collect();
            if f.len() < 6 || f[0].is_empty() { return None; }
            Some(Track {
                name: f[0].to_string(),
                status: f[1].to_string(),
                title: f[2].trim_matches(|c| c == ' ' || c == '-').to_string(),
                art_url: f[3].trim().to_string(),
                position_us: f[4].trim().parse().ok(),
                duration_us: f[5].trim().parse::<i64>().ok().filter(|&v| v >= 0),
            })
        })
        .collect();
    let has_plasma = all.iter().any(|t| t.name.starts_with("plasma-browser-integration"));
    let keep = |n: &str| -> bool {
        if n.starts_with("playerctld") { return false; }
        if has_plasma && BROWSER_PREFIXES.iter().any(|p| n.starts_with(p)) { return false; }
        true
    };
    if all.iter().any(|t| keep(&t.name)) {
        all.retain(|t| keep(&t.name));
    }
    all.sort_by(|a, b| a.name.cmp(&b.name));
    all
}

/// The chosen player if it is still around, else the playing one, else the paused one.
fn current(ts: &[Track]) -> Option<&Track> {
    let chosen = CHOSEN.lock().unwrap().clone();
    if let Some(t) = chosen.and_then(|c| ts.iter().find(|t| t.name == c)) {
        return Some(t);
    }
    for want in ["Playing", "Paused"] {
        if let Some(t) = ts.iter().find(|t| t.status == want) {
            return Some(t);
        }
    }
    ts.first()
}

async fn current_name() -> Option<String> {
    current(&tracks().await).map(|t| t.name.clone())
}

fn art_key(url: &str) -> String {
    if url.is_empty() { String::new() } else { format!("{:x}", md5_short(url)) }
}

// ── Public snapshot ───────────────────────────────────────────────────────────

pub async fn snapshot() -> AudioState {
    let vol_raw = cmd_out(&["pactl", "get-sink-volume", "@DEFAULT_SINK@"]).await;
    let volume = vol_raw
        .split('%')
        .next()
        .and_then(|s| s.split_whitespace().last())
        .and_then(|s| s.parse::<i32>().ok());

    let sink_muted = cmd_out(&["pactl", "get-sink-mute", "@DEFAULT_SINK@"]).await.contains("yes");
    let mic_muted = cmd_out(&["pactl", "get-source-mute", "@DEFAULT_SOURCE@"]).await.contains("yes");

    let default_sink = cmd_out(&["pactl", "get-default-sink"]).await.trim().to_string();
    let default_source = cmd_out(&["pactl", "get-default-source"]).await.trim().to_string();

    let (pw_sinks, pw_sources) = pw_audio_nodes().await;
    let (sink_levels, source_levels) =
        tokio::join!(device_levels("sinks"), device_levels("sources"));
    let device = |n: &PwNode, default: &str, levels: &HashMap<u32, (i32, bool)>| {
        let level = levels.get(&n.id);
        AudioDevice {
            id: n.id,
            name: n.desc.clone(),
            active: n.name == default,
            volume: level.map(|l| l.0),
            muted: level.is_some_and(|l| l.1),
        }
    };
    let sinks = pw_sinks.iter().map(|n| device(n, &default_sink, &sink_levels)).collect();
    let sources = pw_sources.iter().map(|n| device(n, &default_source, &source_levels)).collect();

    let ts = tracks().await;
    *ART_URLS.lock().unwrap() = Some(
        ts.iter().filter(|t| !t.art_url.is_empty()).map(|t| (art_key(&t.art_url), t.art_url.clone())).collect(),
    );
    let now = current(&ts);
    let players = ts
        .iter()
        .map(|t| PlayerInfo {
            name: t.name.clone(),
            status: t.status.clone(),
            title: t.title.clone(),
            art_key: art_key(&t.art_url),
        })
        .collect();

    let recording = recording_apps().await;

    AudioState {
        volume,
        sink_muted,
        mic_muted,
        sinks,
        sources,
        recording,
        now_playing: now
            .map(|t| NowPlaying {
                status: t.status.clone(),
                title: t.title.clone(),
                player: t.name.clone(),
                art_key: art_key(&t.art_url),
                position_us: t.position_us,
                duration_us: t.duration_us,
            })
            .unwrap_or_default(),
        players,
    }
}

// ── Controls ──────────────────────────────────────────────────────────────────

pub async fn set_volume(pct: i32) -> bool {
    let pct = pct.clamp(0, 150);
    cmd_fire(&["pactl", "set-sink-volume", "@DEFAULT_SINK@", &format!("{pct}%")]).await
}

pub async fn toggle_mute(target: &str) -> bool {
    if target == "mic" {
        cmd_fire(&["pactl", "set-source-mute", "@DEFAULT_SOURCE@", "toggle"]).await
    } else {
        cmd_fire(&["pactl", "set-sink-mute", "@DEFAULT_SINK@", "toggle"]).await
    }
}

pub async fn set_sink(node_id: u32) -> bool {
    cmd_fire(&["wpctl", "set-default", &node_id.to_string()]).await
}

pub async fn set_source(node_id: u32) -> bool {
    cmd_fire(&["wpctl", "set-default", &node_id.to_string()]).await
}

pub async fn set_device_volume(node_id: u32, pct: i32) -> bool {
    let pct = pct.clamp(0, 150);
    cmd_fire(&["wpctl", "set-volume", &node_id.to_string(), &format!("{pct}%")]).await
}

pub async fn toggle_device_mute(node_id: u32) -> bool {
    cmd_fire(&["wpctl", "set-mute", &node_id.to_string(), "toggle"]).await
}

/// Makes `name` the player the deck shows and controls.
pub async fn choose_player(name: &str) -> bool {
    if !tracks().await.iter().any(|t| t.name == name) { return false; }
    *CHOSEN.lock().unwrap() = Some(name.to_string());
    true
}

pub async fn media_action(action: &str) -> bool {
    if !["play-pause", "next", "previous"].contains(&action) { return false; }
    let mut args = vec!["playerctl"];
    let player = current_name().await;
    if let Some(ref p) = player { args.extend_from_slice(&["-p", p]); }
    args.push(action);
    cmd_fire(&args).await
}

pub async fn seek_position(position_us: i64) -> bool {
    let player = current_name().await;
    let secs = format!("{:.6}", (position_us as f64) / 1_000_000.0);
    let mut args = vec!["playerctl"];
    if let Some(ref p) = player { args.extend_from_slice(&["-p", p]); }
    args.extend_from_slice(&["position", &secs]);
    cmd_fire(&args).await
}

// ── Cover art ─────────────────────────────────────────────────────────────────

fn image_type(data: &[u8]) -> Option<&'static str> {
    if data.starts_with(&[0xff, 0xd8, 0xff]) { return Some("image/jpeg"); }
    if data.starts_with(b"\x89PNG\r\n\x1a\n") { return Some("image/png"); }
    if data.starts_with(b"GIF8") { return Some("image/gif"); }
    if data.starts_with(b"RIFF") && data.get(8..12) == Some(b"WEBP") { return Some("image/webp"); }
    None
}

/// Cover art for the player whose art key is `key`, else the current player's.
pub async fn art(key: Option<&str>) -> Option<(String, Vec<u8>)> {
    let known = key.and_then(|k| ART_URLS.lock().unwrap().as_ref()?.get(k).cloned());
    let url = match known {
        Some(u) => u,
        None => {
            let ts = tracks().await;
            current(&ts)?.art_url.clone()
        }
    };
    if url.is_empty() { return None; }

    let data = if let Some(path) = url.strip_prefix("file://") {
        let path = urlencoding::decode(path).ok()?.into_owned();
        tokio::fs::read(&path).await.ok()?
    } else if url.starts_with("http://") || url.starts_with("https://") {
        // Use curl as a simple HTTP client (avoids reqwest dependency)
        let out = tokio::process::Command::new("curl")
            .args(["-s", "--max-filesize", "5000000", "-L", &url])
            .output()
            .await
            .ok()?;
        if out.status.success() { out.stdout } else { return None }
    } else {
        return None;
    };

    let ct = image_type(&data)?;
    Some((ct.to_string(), data))
}

// ── Utility ───────────────────────────────────────────────────────────────────

fn md5_short(s: &str) -> u64 {
    // Simple FNV-1a for a short hash key (not cryptographic)
    let mut hash = 14695981039346656037u64;
    for b in s.bytes() {
        hash ^= b as u64;
        hash = hash.wrapping_mul(1099511628211);
    }
    hash
}

// urlencoding: simple percent-decode
mod urlencoding {
    pub fn decode(s: &str) -> Result<std::borrow::Cow<'_, str>, ()> {
        if !s.contains('%') { return Ok(s.into()); }
        let mut out = String::with_capacity(s.len());
        let bytes = s.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'%' && i + 2 < bytes.len() {
                let hi = from_hex(bytes[i + 1])?;
                let lo = from_hex(bytes[i + 2])?;
                out.push((hi << 4 | lo) as char);
                i += 3;
            } else {
                out.push(bytes[i] as char);
                i += 1;
            }
        }
        Ok(out.into())
    }
    fn from_hex(b: u8) -> Result<u8, ()> {
        match b {
            b'0'..=b'9' => Ok(b - b'0'),
            b'a'..=b'f' => Ok(b - b'a' + 10),
            b'A'..=b'F' => Ok(b - b'A' + 10),
            _ => Err(()),
        }
    }
}
