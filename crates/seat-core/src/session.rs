//! Nested KWin session manager (backend A).
//!
//! Each session is a private `dbus-daemon` plus a headless `kwin_wayland --virtual` with its
//! own Wayland socket and its own `XDG_CONFIG_HOME` / `XDG_STATE_HOME` / `XDG_CACHE_HOME`,
//! so nothing it does touches the human's compositor or configuration.
//!
//! Every child PID (with its `/proc` start time, to defend against PID reuse) is recorded in
//! `session.json`; teardown terminates by PID and never uses `pkill`.

use std::fs::{self, File};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Proc {
    pub pid: u32,
    /// Field 22 of `/proc/<pid>/stat` (clock ticks since boot); `0` if unknown.
    pub start_time: u64,
    pub cmd: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionInfo {
    pub name: String,
    /// Wayland socket name inside `$XDG_RUNTIME_DIR`.
    pub socket: String,
    pub bus_address: String,
    pub width: u32,
    pub height: u32,
    pub scale: f64,
    pub xwayland: bool,
    pub display: Option<String>,
    pub started_at_unix: u64,
    pub dbus: Proc,
    pub kwin: Proc,
    /// Same-user wallet relay; absent in sessions created by older versions.
    #[serde(default)]
    pub wallet_bridge: Option<Proc>,
    pub apps: Vec<Proc>,
    pub dir: PathBuf,
}

#[derive(Debug, Clone)]
pub struct SessionSpec {
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub scale: f64,
    pub xwayland: bool,
    pub display: Option<String>,
}

impl SessionSpec {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            width: 1280,
            height: 800,
            scale: 1.0,
            xwayland: false,
            display: None,
        }
    }
}

pub fn runtime_dir() -> Result<PathBuf> {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .ok_or_else(|| anyhow!("XDG_RUNTIME_DIR is not set"))
}

pub fn state_root() -> Result<PathBuf> {
    Ok(runtime_dir()?.join("input-director"))
}

fn session_dir(name: &str) -> Result<PathBuf> {
    validate_name(name)?;
    Ok(state_root()?.join(name))
}

pub fn validate_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name.len() > 32
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        bail!("session name must be 1-32 chars of [A-Za-z0-9_-]");
    }
    Ok(())
}

fn proc_start_time(pid: u32) -> u64 {
    let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return 0;
    };
    // The comm field may contain spaces/parens; fields after the last ')' are stable.
    let Some(rest) = stat.rsplit_once(')').map(|x| x.1) else {
        return 0;
    };
    rest.split_whitespace()
        .nth(19) // field 22 overall: state is field 3 -> index 0, so starttime is index 19
        .and_then(|v| v.parse().ok())
        .unwrap_or(0)
}

impl Proc {
    fn new(pid: u32, cmd: impl Into<String>) -> Self {
        Self {
            pid,
            start_time: proc_start_time(pid),
            cmd: cmd.into(),
        }
    }

    /// True only if the same process (pid *and* start time) is still running.
    pub fn alive(&self) -> bool {
        if !Path::new(&format!("/proc/{}", self.pid)).exists() {
            return false;
        }
        let now = proc_start_time(self.pid);
        if self.start_time != 0 && now != 0 && now != self.start_time {
            return false;
        }
        // A zombie counts as dead.
        if let Ok(stat) = fs::read_to_string(format!("/proc/{}/stat", self.pid)) {
            if let Some(rest) = stat.rsplit_once(')').map(|x| x.1) {
                if rest.trim_start().starts_with('Z') {
                    return false;
                }
            }
        }
        true
    }

    fn signal(&self, sig: i32) {
        if self.alive() {
            // SAFETY: plain kill(2) on a PID we verified is the process we spawned.
            let rc = unsafe { libc::kill(self.pid as i32, sig) };
            // A process running as a sub-account cannot be signalled by the parent
            // directly; signal it as that user (cmd is recorded as "[user] ...").
            if rc != 0 {
                if let Some(user) = self.cmd.strip_prefix('[').and_then(|r| r.split_once(']')).map(|x| x.0) {
                    let _ = Command::new("sudo")
                        .args(["-n", "-u", user, "kill", &format!("-{sig}"), &self.pid.to_string()])
                        .stdout(Stdio::null()).stderr(Stdio::null()).status();
                }
            }
        }
    }
}

/// The Xwayland display (e.g. `:1`) started by this seat's kwin, if any.
fn xwayland_display(kwin_pid: u32) -> Option<String> {
    let children = fs::read_to_string(format!("/proc/{kwin_pid}/task/{kwin_pid}/children")).ok()?;
    for pid in children.split_whitespace() {
        let cmdline = fs::read_to_string(format!("/proc/{pid}/cmdline")).ok()?;
        if cmdline.contains("Xwayland") {
            return cmdline.split('\0').find(|a| a.starts_with(':')).map(String::from);
        }
    }
    None
}

fn env_for(info_dir: &Path, bus: &str) -> Vec<(String, String)> {
    vec![
        ("DBUS_SESSION_BUS_ADDRESS".into(), bus.into()),
        ("XDG_CONFIG_HOME".into(), info_dir.join("config").display().to_string()),
        ("XDG_STATE_HOME".into(), info_dir.join("state").display().to_string()),
        ("XDG_CACHE_HOME".into(), info_dir.join("cache").display().to_string()),
        ("XDG_SESSION_TYPE".into(), "wayland".into()),
    ]
}

/// Detach the child into its own session so it outlives the CLI process.
fn detach(cmd: &mut Command) {
    // SAFETY: setsid() is async-signal-safe and allowed between fork and exec.
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
}

fn wait_for<F: FnMut() -> bool>(what: &str, timeout: Duration, mut f: F) -> Result<()> {
    let end = Instant::now() + timeout;
    while Instant::now() < end {
        if f() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    bail!("timed out waiting for {what}")
}

fn kwin_on_bus(bus: &str) -> bool {
    let Ok(builder) = zbus::blocking::connection::Builder::address(bus) else {
        return false;
    };
    let Ok(conn) = builder.build() else {
        return false;
    };
    let Ok(dbus) = zbus::blocking::fdo::DBusProxy::new(&conn) else {
        return false;
    };
    let Ok(name) = zbus::names::BusName::try_from("org.kde.KWin") else {
        return false;
    };
    dbus.name_has_owner(name).unwrap_or(false)
}

pub fn start(spec: &SessionSpec) -> Result<SessionInfo> {
    let dir = session_dir(&spec.name)?;
    if dir.join("session.json").exists() {
        let existing = load(&spec.name)?;
        if existing.kwin.alive() {
            bail!("session '{}' is already running", spec.name);
        }
        // Stale state from a crashed session: clean it up first.
        stop(&spec.name)?;
    }
    let root = state_root()?;
    fs::DirBuilder::new().recursive(true).mode(0o700).create(&root)?;
    fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir)?;
    for sub in ["config", "state", "cache"] {
        fs::DirBuilder::new().recursive(true).mode(0o700).create(dir.join(sub))?;
    }

    let socket = format!("idir-{}", spec.name);
    let bus_path = dir.join("bus");
    let bus_address = format!("unix:path={}", bus_path.display());

    // 1. private session bus
    let mut dbus_cmd = Command::new("dbus-daemon");
    dbus_cmd
        .args(["--session", "--nofork", "--nopidfile"])
        .arg(format!("--address={bus_address}"))
        .stdin(Stdio::null())
        .stdout(Stdio::from(File::create(dir.join("dbus.log"))?))
        .stderr(Stdio::from(File::create(dir.join("dbus.err.log"))?));
    detach(&mut dbus_cmd);
    let dbus_child = dbus_cmd.spawn().context("spawning dbus-daemon")?;
    let dbus = Proc::new(dbus_child.id(), "dbus-daemon");
    std::mem::forget(dbus_child);
    if let Err(e) = wait_for("private bus socket", Duration::from_secs(5), || bus_path.exists()) {
        dbus.signal(libc::SIGKILL);
        let _ = fs::remove_dir_all(&dir);
        return Err(e);
    }
    let _ = fs::set_permissions(&bus_path, fs::Permissions::from_mode(0o600));

    // Wallet authentication is shared with the user's desktop; compositor and
    // application D-Bus names remain private to this seat. The relay owns only
    // wallet names and gives every caller a distinct upstream connection.
    let executable = std::env::current_exe()?;
    let mut bridge_exe = executable.with_file_name("input-director-wallet-bridge");
    // Cargo puts test executables some levels below ordinary binaries (how many depends on
    // the Cargo version). Installed release builds only ever use the bridge beside them.
    if cfg!(debug_assertions) && !bridge_exe.exists() {
        if let Some(found) = executable.ancestors().skip(2)
            .map(|dir| dir.join("input-director-wallet-bridge")).find(|p| p.is_file())
        {
            bridge_exe = found;
        }
    }
    let desktop_bus = format!("unix:path={}", runtime_dir()?.join("bus").display());
    let state_home = std::env::var_os("XDG_STATE_HOME").map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".local/state"));
    let bridge_logs = state_home.join("input-director/seats").join(&spec.name);
    let bridge_result = (|| -> Result<Proc> {
        let _ = fs::remove_file(dir.join("wallet-bridge.ready"));
        let mut command = Command::new(&bridge_exe);
        command.args([&bus_address, &desktop_bus])
            .arg(&dir).arg(&bridge_logs)
            .stdin(Stdio::null())
            .stdout(Stdio::from(File::create(dir.join("wallet-bridge.log"))?))
            .stderr(Stdio::from(File::create(dir.join("wallet-bridge.err.log"))?));
        detach(&mut command);
        let child = command.spawn().context("spawning shared wallet bridge")?;
        let process = Proc::new(child.id(), "input-director-wallet-bridge");
        std::mem::forget(child);
        if let Err(error) = wait_for("shared wallet bridge", Duration::from_secs(8), || {
            dir.join("wallet-bridge.ready").exists() || !process.alive()
        }) {
            process.signal(libc::SIGKILL);
            return Err(error);
        }
        if !process.alive() || !dir.join("wallet-bridge.ready").exists() {
            let detail = fs::read_to_string(dir.join("wallet-bridge.err.log")).unwrap_or_default();
            process.signal(libc::SIGKILL);
            bail!("shared wallet bridge failed: {detail}");
        }
        Ok(process)
    })();
    let wallet_bridge = match bridge_result {
        Ok(process) => process,
        Err(error) => {
            dbus.signal(libc::SIGKILL);
            let _ = fs::remove_dir_all(&dir);
            return Err(error);
        }
    };

    // 2. nested compositor
    let mut kwin_cmd = Command::new("kwin_wayland");
    if let Some(ref _disp) = spec.display {
        let host_wayland = std::env::var("WAYLAND_DISPLAY").unwrap_or_else(|_| "wayland-0".into());
        kwin_cmd
            .args(["--wayland-display", &host_wayland, "--socket", &socket])
            .args(["--width", &spec.width.to_string()])
            .args(["--height", &spec.height.to_string()])
            .args(["--scale", &spec.scale.to_string()])
            .args(["--no-lockscreen", "--no-global-shortcuts"]);
        if spec.xwayland {
            kwin_cmd.arg("--xwayland");
        }
        kwin_cmd
            .env("WAYLAND_DISPLAY", host_wayland)
            .env("DISPLAY", std::env::var("DISPLAY").unwrap_or_else(|_| ":0".into()))
            .env("KWIN_SCREENSHOT_NO_PERMISSION_CHECKS", "1");
    } else {
        kwin_cmd
            .args(["--virtual", "--socket", &socket])
            .args(["--width", &spec.width.to_string()])
            .args(["--height", &spec.height.to_string()])
            .args(["--scale", &spec.scale.to_string()])
            .args(["--no-lockscreen", "--no-global-shortcuts"]);
        if spec.xwayland {
            kwin_cmd.arg("--xwayland");
        }
        kwin_cmd
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("DISPLAY")
            .env("KWIN_SCREENSHOT_NO_PERMISSION_CHECKS", "1");
    }
    kwin_cmd
        .stdin(Stdio::null())
        .stdout(Stdio::from(File::create(dir.join("kwin.log"))?))
        .stderr(Stdio::from(File::create(dir.join("kwin.err.log"))?));
    for (k, v) in env_for(&dir, &bus_address) {
        kwin_cmd.env(k, v);
    }
    detach(&mut kwin_cmd);
    let kwin_child = match kwin_cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            wallet_bridge.signal(libc::SIGKILL);
            dbus.signal(libc::SIGKILL);
            let _ = fs::remove_dir_all(&dir);
            return Err(anyhow!(e).context("spawning kwin_wayland"));
        }
    };
    let kwin = Proc::new(
        kwin_child.id(),
        if let Some(ref d) = spec.display {
            format!("kwin_wayland --wayland-display ({d})")
        } else {
            "kwin_wayland --virtual".into()
        },
    );
    std::mem::forget(kwin_child);

    let socket_path = runtime_dir()?.join(&socket);
    let ready = wait_for("kwin_wayland to become ready", Duration::from_secs(20), || {
        kwin.alive() && socket_path.exists() && kwin_on_bus(&bus_address)
    });
    if let Err(e) = ready {
        kwin.signal(libc::SIGKILL);
        wallet_bridge.signal(libc::SIGKILL);
        dbus.signal(libc::SIGKILL);
        let tail = fs::read_to_string(dir.join("kwin.err.log")).unwrap_or_default();
        let _ = fs::remove_dir_all(&dir);
        return Err(e.context(format!("kwin stderr tail: {}", tail.lines().rev().take(5).collect::<Vec<_>>().join(" | "))));
    }

    let info = SessionInfo {
        name: spec.name.clone(),
        socket,
        bus_address,
        width: spec.width,
        height: spec.height,
        scale: spec.scale,
        xwayland: spec.xwayland,
        display: spec.display.clone(),
        started_at_unix: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
        dbus,
        kwin,
        wallet_bridge: Some(wallet_bridge),
        apps: vec![],
        dir: dir.clone(),
    };
    save(&info)?;
    Ok(info)
}

fn save(info: &SessionInfo) -> Result<()> {
    let tmp = info.dir.join("session.json.tmp");
    fs::write(&tmp, serde_json::to_vec_pretty(info)?)?;
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
    fs::rename(tmp, info.dir.join("session.json"))?;
    Ok(())
}

pub fn load(name: &str) -> Result<SessionInfo> {
    let path = session_dir(name)?.join("session.json");
    let data = fs::read(&path).with_context(|| format!("no such session '{name}'"))?;
    Ok(serde_json::from_slice(&data)?)
}

pub fn list() -> Result<Vec<SessionInfo>> {
    let root = state_root()?;
    let mut out = Vec::new();
    let Ok(rd) = fs::read_dir(&root) else {
        return Ok(out);
    };
    for entry in rd.flatten() {
        if let Some(name) = entry.file_name().to_str() {
            if let Ok(info) = load(name) {
                out.push(info);
            }
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

/// Launch a program inside the session, optionally as a specific subaccount.
pub fn launch_as(name: &str, user: Option<&str>, argv: &[String], extra_env: &[(String, String)]) -> Result<Proc> {
    let mut info = load(name)?;
    if !info.kwin.alive() {
        bail!("session '{name}' is not running");
    }
    let socket_path = runtime_dir()?.join(&info.socket);
    if let Some(username) = user {
        // Only input-director's own sub-accounts may run programs in a seat.
        crate::subaccount::require_registered(username)?;
        // Ensure subaccount has ACL access to the wayland socket
        crate::subaccount::grant_seat_access(username, &socket_path)?;
    }
    let (prog, args) = argv.split_first().ok_or_else(|| anyhow!("empty command"))?;
    let log = info.dir.join(format!("app-{}.log", info.apps.len()));

    // Environment the program needs to reach the seat. Built as a list because `sudo`
    // resets the environment: for a sub-account it is passed explicitly through `env`.
    let mut env: Vec<(String, String)> = vec![
        ("QT_QPA_PLATFORM".into(), "wayland".into()),
        ("GDK_BACKEND".into(), "wayland".into()),
        ("MOZ_ENABLE_WAYLAND".into(), "1".into()),
        ("ELECTRON_OZONE_PLATFORM_HINT".into(), "wayland".into()),
        ("SDL_VIDEODRIVER".into(), "wayland".into()),
        ("XDG_SESSION_TYPE".into(), "wayland".into()),
    ];
    if info.xwayland {
        if let Some(display) = xwayland_display(info.kwin.pid) {
            env.push(("DISPLAY".into(), display));
        }
    }
    if let Some(username) = user {
        // A sub-account cannot use the parent's runtime dir, private bus or seat config
        // dirs (all 0700 to the parent). It gets the seat socket by absolute path, its own
        // runtime dir, and its own home's config.
        env.push(("WAYLAND_DISPLAY".into(), socket_path.display().to_string()));
        let rt = format!("/tmp/idir-rt-{username}");
        let made = Command::new("sudo")
            .args(["-n", "-u", username, "mkdir", "-p", "-m", "700", &rt])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !made {
            bail!("cannot prepare a runtime dir as '{username}' (is the sudo rule installed?)");
        }
        env.push(("XDG_RUNTIME_DIR".into(), rt));
    } else {
        env.push(("WAYLAND_DISPLAY".into(), info.socket.clone()));
        env.extend(env_for(&info.dir, &info.bus_address));
    }
    env.extend(extra_env.iter().cloned());

    let mut cmd = if let Some(username) = user {
        let mut c = Command::new("sudo");
        c.args(["-n", "-u", username, "env"]);
        for (k, v) in &env {
            c.arg(format!("{k}={v}"));
        }
        c.arg(prog).args(args);
        c
    } else {
        let mut c = Command::new(prog);
        c.args(args).env_remove("DISPLAY");
        for (k, v) in &env {
            c.env(k, v);
        }
        c
    };
    cmd.stdin(Stdio::null())
        .stdout(Stdio::from(File::create(&log)?))
        .stderr(Stdio::from(File::options().append(true).create(true).open(&log)?));
    detach(&mut cmd);
    let child = cmd.spawn().with_context(|| format!("launching {prog}"))?;
    let proc = Proc::new(
        child.id(),
        format!("{}{}", user.map_or("".into(), |u| format!("[{u}] ")), argv.join(" ")),
    );
    std::mem::forget(child);
    info.apps.push(proc.clone());
    save(&info)?;
    Ok(proc)
}

/// Launch a program inside the session. Returns the recorded process.
pub fn launch(name: &str, argv: &[String], extra_env: &[(String, String)]) -> Result<Proc> {
    launch_as(name, None, argv, extra_env)
}

fn terminate(procs: &[&Proc]) {
    for p in procs {
        p.signal(libc::SIGTERM);
    }
    let end = Instant::now() + Duration::from_secs(3);
    while Instant::now() < end && procs.iter().any(|p| p.alive()) {
        std::thread::sleep(Duration::from_millis(50));
    }
    for p in procs {
        p.signal(libc::SIGKILL);
    }
}

/// Stop a session: apps, then kwin, then the bus. Removes the state directory.
pub fn stop(name: &str) -> Result<()> {
    let dir = session_dir(name)?;
    if let Ok(info) = load(name) {
        let apps: Vec<&Proc> = info.apps.iter().collect();
        terminate(&apps);
        terminate(&[&info.kwin]);
        if let Some(bridge) = &info.wallet_bridge { terminate(&[bridge]); }
        terminate(&[&info.dbus]);
        let _ = fs::remove_file(runtime_dir()?.join(&info.socket));
        let _ = fs::remove_file(runtime_dir()?.join(format!("{}.lock", info.socket)));
    }
    if dir.exists() {
        fs::remove_dir_all(&dir)?;
    }
    Ok(())
}

/// Count recorded processes of a session that are still alive (for tests / status).
pub fn live_processes(info: &SessionInfo) -> usize {
    info.apps
        .iter()
        .chain([&info.kwin, &info.dbus])
        .chain(info.wallet_bridge.iter())
        .filter(|p| p.alive())
        .count()
}
