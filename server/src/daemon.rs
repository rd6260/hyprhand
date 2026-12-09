//! Background control: `hyprhand start | stop | restart | status | log`.
//!
//! A running server holds an exclusive `flock` on its pid file for its whole
//! life, so "running" means "the lock is held". A pid file left by a crash
//! can't fool it, and a server started in the foreground (e.g. `exec-once`)
//! is found and controlled the same way.

use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Seek, Write},
    os::unix::{fs::MetadataExt, io::AsRawFd, process::CommandExt},
    path::PathBuf,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use anyhow::{bail, Context};

use crate::config;

/// Set on the server `start` launches, so it knows its output is the log.
const BACKGROUND_ENV: &str = "HYPRHAND_BACKGROUND";

/// The log is rotated to `.1` at start once it passes this.
const LOG_ROTATE: u64 = 5 * 1024 * 1024;

pub fn state_dir() -> PathBuf {
    dirs::state_dir()
        .map(|d| d.join("hyprhand"))
        .unwrap_or_else(config::config_dir)
}

fn pid_path() -> PathBuf {
    state_dir().join("hyprhand.pid")
}

pub fn log_path() -> PathBuf {
    state_dir().join("hyprhand.log")
}

fn try_lock(f: &File) -> bool {
    // SAFETY: flock on a descriptor we own.
    unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) == 0 }
}

/// Held by the running server; the lock goes when the process does.
pub struct Lock(#[allow(dead_code)] File);

/// Claims the pid file for this process, or explains who has it.
pub fn acquire() -> anyhow::Result<Lock> {
    fs::create_dir_all(state_dir())?;
    let mut f = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(pid_path())
        .with_context(|| format!("cannot open {}", pid_path().display()))?;
    if !try_lock(&f) {
        let pid = read_pid(&mut f).map(|p| format!(" (pid {p})")).unwrap_or_default();
        bail!("hyprhand is already running{pid}. Use `hyprhand restart` to restart it.");
    }
    let mode = if std::env::var_os(BACKGROUND_ENV).is_some() { "background" } else { "foreground" };
    f.set_len(0)?;
    write!(f, "{}\n{mode}\n", std::process::id())?;
    f.flush()?;
    Ok(Lock(f))
}

fn read_pid(f: &mut File) -> Option<i32> {
    let mut s = String::new();
    f.rewind().ok()?;
    f.read_to_string(&mut s).ok()?;
    s.lines().next()?.trim().parse().ok()
}

struct Running {
    pid: i32,
    background: bool,
    since: i64,
}

pub fn is_running() -> bool {
    running().is_some()
}

fn running() -> Option<Running> {
    let mut f = File::open(pid_path()).ok()?;
    if try_lock(&f) {
        return None; // nobody holds it; dropping `f` lets it go again
    }
    let pid = read_pid(&mut f)?;
    let mut s = String::new();
    let _ = f.rewind().and_then(|_| f.read_to_string(&mut s));
    Some(Running {
        pid,
        background: s.lines().nth(1) == Some("background"),
        since: f.metadata().map(|m| m.mtime()).unwrap_or(0),
    })
}

fn address() -> String {
    match config::load_or_create() {
        Ok(c) => format!("http://{}:{}", c.server.bind, c.server.port),
        Err(_) => "(config unreadable)".into(),
    }
}

/// Waits for the server to accept connections, or to die trying.
fn wait_listening(child: &mut std::process::Child) -> anyhow::Result<bool> {
    let cfg = config::load_or_create()?;
    let host = match cfg.server.bind.as_str() {
        "0.0.0.0" | "::" | "" => "127.0.0.1".to_string(),
        h => h.to_string(),
    };
    let addr = format!("{host}:{}", cfg.server.port);
    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline {
        if child.try_wait()?.is_some() {
            return Ok(false);
        }
        // The lock check makes sure it's our server answering, not something
        // else already on the port (which would make ours fail to bind).
        let ours = running().is_some_and(|r| r.pid as u32 == child.id());
        if ours && std::net::TcpStream::connect(&addr).is_ok() {
            std::thread::sleep(Duration::from_millis(200));
            return Ok(child.try_wait()?.is_none());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Ok(child.try_wait()?.is_none())
}

/// Outside a Hyprland session (a TTY, SSH) the instance signature isn't set:
/// pick the newest live instance so the server can still reach Hyprland.
fn hyprland_env(cmd: &mut Command) {
    if std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some() {
        return;
    }
    let runtime = std::env::var("XDG_RUNTIME_DIR")
        .unwrap_or_else(|_| format!("/run/user/{}", unsafe { libc::getuid() }));
    let newest = fs::read_dir(format!("{runtime}/hypr"))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().join(".socket.sock").exists())
        .max_by_key(|e| e.metadata().and_then(|m| m.modified()).ok());
    match newest {
        Some(e) => {
            cmd.env("HYPRLAND_INSTANCE_SIGNATURE", e.file_name());
            cmd.env("XDG_RUNTIME_DIR", &runtime);
        }
        None => eprintln!("warning: no running Hyprland found; Hyprland controls won't work"),
    }
}

pub fn start() -> anyhow::Result<()> {
    if let Some(r) = running() {
        println!("hyprhand is already running (pid {}) on {}", r.pid, address());
        return Ok(());
    }
    fs::create_dir_all(state_dir())?;
    let log = log_path();
    if fs::metadata(&log).map(|m| m.len() > LOG_ROTATE).unwrap_or(false) {
        let _ = fs::rename(&log, log.with_extension("log.1"));
    }
    let out = OpenOptions::new().create(true).append(true).open(&log)?;
    let mut cmd = Command::new(std::env::current_exe()?);
    cmd.arg("run")
        .env(BACKGROUND_ENV, "1")
        .stdin(Stdio::null())
        .stdout(out.try_clone()?)
        .stderr(out);
    hyprland_env(&mut cmd);
    // SAFETY: setsid is async-signal-safe; it detaches the server from this
    // terminal so closing it (or Ctrl-C here) doesn't take the server along.
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let mut child = cmd.spawn().context("cannot launch the server")?;
    if !wait_listening(&mut child)? {
        eprintln!("hyprhand failed to start. Last lines of {}:\n", log.display());
        let _ = Command::new("tail").arg("-n15").arg(&log).status();
        std::process::exit(1);
    }
    println!("hyprhand started (pid {}) on {}", child.id(), address());
    println!("logs: {}", log.display());
    Ok(())
}

pub fn stop() -> anyhow::Result<()> {
    let Some(r) = running() else {
        println!("hyprhand is not running");
        return Ok(());
    };
    let gone = |within: Duration| {
        let deadline = Instant::now() + within;
        while Instant::now() < deadline {
            if running().is_none() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        false
    };
    // SAFETY: plain kill(2) on the pid the lock holder wrote.
    unsafe { libc::kill(r.pid, libc::SIGTERM) };
    if !gone(Duration::from_secs(5)) {
        unsafe { libc::kill(r.pid, libc::SIGKILL) };
        if !gone(Duration::from_secs(2)) {
            bail!("pid {} would not stop", r.pid);
        }
    }
    println!("hyprhand stopped (pid {})", r.pid);
    Ok(())
}

pub fn restart() -> anyhow::Result<()> {
    stop()?;
    start()
}

/// Exit status follows the LSB convention: 0 running, 3 not running.
pub fn status() -> anyhow::Result<()> {
    let Some(r) = running() else {
        println!("hyprhand is not running");
        std::process::exit(3);
    };
    let up = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64 - r.since)
        .unwrap_or(0)
        .max(0);
    let (d, h, m, s) = (up / 86400, up / 3600 % 24, up / 60 % 60, up % 60);
    let up = match (d, h, m) {
        (0, 0, 0) => format!("{s}s"),
        (0, 0, _) => format!("{m}m {s}s"),
        (0, _, _) => format!("{h}h {m}m"),
        _ => format!("{d}d {h}h"),
    };
    println!("hyprhand is running");
    println!("  pid      {}", r.pid);
    println!("  up       {up}");
    println!("  address  {}", address());
    if let Some(t) = crate::transfer::summary() {
        println!("  files    {t}");
    }
    if r.background {
        println!("  log      {}", log_path().display());
    } else {
        println!("  log      (started in the foreground: output goes to its terminal)");
    }
    Ok(())
}

pub fn log(lines: usize, follow: bool) -> anyhow::Result<()> {
    let log = log_path();
    if !log.exists() {
        bail!(
            "no log yet at {}. The server writes it when started with `hyprhand start`.",
            log.display()
        );
    }
    let mut cmd = Command::new("tail");
    cmd.arg("-n").arg(lines.to_string());
    if follow {
        cmd.arg("-F");
    }
    // Replace this process so Ctrl-C reaches tail directly.
    Err(cmd.arg(&log).exec()).context("cannot run tail")
}
