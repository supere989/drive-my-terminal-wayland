use anyhow::{bail, Context, Result};
use ksni::blocking::TrayMethods;
use ksni::menu::{StandardItem, SubMenu};
use seat_core::session::{self, SessionInfo};
use std::{
    fs,
    path::PathBuf,
    process::Command,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread,
    time::Duration,
};

#[derive(Clone)]
struct Entry {
    info: SessionInfo,
    running: bool,
    apps: usize,
}

fn inventory() -> Result<Vec<Entry>> {
    let mut entries: Vec<_> = session::list()?
        .into_iter()
        .map(|info| {
            let running = info.kwin.alive();
            let apps = info.apps.iter().filter(|p| p.alive()).count();
            Entry {
                info,
                running,
                apps,
            }
        })
        .collect();
    entries.sort_by(|a, b| a.info.name.cmp(&b.info.name));
    Ok(entries)
}

fn same_generation(a: &SessionInfo, b: &SessionInfo) -> bool {
    a.name == b.name
        && a.started_at_unix == b.started_at_unix
        && a.kwin.pid == b.kwin.pid
        && a.kwin.start_time != 0
        && a.kwin.start_time == b.kwin.start_time
        && a.dbus.pid == b.dbus.pid
        && a.dbus.start_time != 0
        && a.dbus.start_time == b.dbus.start_time
}

fn stop_order(entries: &[Entry]) -> Result<Vec<SessionInfo>> {
    let mut remaining: Vec<_> = entries.iter().map(|e| e.info.clone()).collect();
    let mut ordered = Vec::new();
    while !remaining.is_empty() {
        let Some(i) = remaining.iter().position(|s| {
            !remaining
                .iter()
                .any(|child| child.display.as_deref() == Some(&s.name))
        }) else {
            bail!("Cyclic parent desktop metadata; stop individual desktops instead");
        };
        ordered.push(remaining.remove(i));
    }
    Ok(ordered)
}

fn stop_checked(expected: &SessionInfo) -> Result<()> {
    let current = session::load(&expected.name).context("Desktop disappeared; refresh the menu")?;
    if !same_generation(expected, &current) {
        bail!("Desktop was replaced while confirmation was open; refresh and try again");
    }
    if current.socket != format!("idir-{}", current.name) {
        bail!("Unexpected seat socket; refusing teardown");
    }
    // Refuse a live compositor unless it is explicitly the private named seat.
    if current.kwin.alive() {
        let cmd = fs::read(format!("/proc/{}/cmdline", current.kwin.pid))?;
        let args: Vec<_> = cmd.split(|b| *b == 0).collect();
        if !args
            .windows(2)
            .any(|w| w[0] == b"--socket" && w[1] == current.socket.as_bytes())
        {
            bail!("Process does not identify itself as this private seat; refusing teardown");
        }
    }
    // Teardown is the existing PID/start-time checked input-director API.
    session::stop(&current.name)?;
    for _ in 0..100 {
        if session::live_processes(&current) == 0 {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    let survivors = session::live_processes(&current);
    if survivors != 0 {
        bail!("{} recorded processes remain; check permissions", survivors);
    }
    Ok(())
}

fn dialog(text: &str, confirm: bool) -> Result<bool> {
    let status = Command::new("kdialog")
        .args([
            "--title",
            "AI Desktops",
            if confirm { "--warningyesno" } else { "--error" },
            text,
        ])
        .status()
        .context("Could not open KDE dialog")?;
    Ok(status.success())
}

/// Only a seat started with `--display` has a window that can be put on a monitor.
fn has_window(seat: &SessionInfo) -> bool {
    seat.kwin.cmd.contains("--wayland-display")
}

struct Tray {
    entries: Vec<Entry>,
    error: String,
    busy: Arc<AtomicBool>,
    result: Arc<Mutex<String>>,
}

impl Tray {
    fn stop(&mut self, targets: Vec<SessionInfo>) {
        if self.busy.swap(true, Ordering::SeqCst) {
            return;
        }
        let busy = self.busy.clone();
        let result = self.result.clone();
        thread::spawn(move || {
            let names = targets
                .iter()
                .map(|s| s.name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            let message = format!("Stop these AI desktops?\n\n{names}\n\nApplications will close and unsaved work may be lost. Stuck recorded processes are force-terminated after a short wait. Stopping a parent desktop also disconnects nested desktops.\n\nYour normal Plasma desktop and this tray stay running.");
            let outcome: Result<String> = (|| {
                if !dialog(&message, true)? {
                    return Ok("Stop cancelled".into());
                }
                for seat in &targets {
                    stop_checked(seat)?;
                }
                Ok(format!("Stopped: {names}"))
            })();
            let text = match outcome {
                Ok(s) => s,
                Err(e) => {
                    let text = format!("Stop failed: {e:#}");
                    let _ = dialog(&text, false);
                    text
                }
            };
            *result.lock().unwrap() = text;
            busy.store(false, Ordering::SeqCst);
        });
    }

    /// Runs `~/scripts/seat-monitor.sh pin|unpin SEAT` and shows its answer in the menu.
    fn monitor(&self, action: &'static str, name: String) {
        let result = self.result.clone();
        thread::spawn(move || {
            let outcome: Result<String> = (|| {
                let script = PathBuf::from(std::env::var_os("HOME").context("HOME is missing")?)
                    .join("scripts/seat-monitor.sh");
                let out = Command::new(&script)
                    .args([action, &name])
                    .output()
                    .with_context(|| format!("Could not run {}", script.display()))?;
                if !out.status.success() {
                    bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
                }
                Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
            })();
            *result.lock().unwrap() = match outcome {
                Ok(s) => s,
                Err(e) => {
                    let text = format!("Monitor: {e:#}");
                    let _ = dialog(&text, false);
                    text
                }
            };
        });
    }

    fn preview(&self, name: String) {
        let result = self.result.clone();
        thread::spawn(move || {
            let outcome: Result<()> = (|| {
                let file = session::runtime_dir()?.join(format!("ai-desktop-preview-{name}.png"));
                let cli = PathBuf::from(std::env::var_os("HOME").context("HOME is missing")?)
                    .join(".local/bin/input-director");
                let mut child = Command::new(cli)
                    .args(["screenshot", &name, "--output"])
                    .arg(&file)
                    .spawn()?;
                for _ in 0..100 {
                    if let Some(status) = child.try_wait()? {
                        if !status.success() {
                            bail!("Screenshot failed for {name}");
                        }
                        Command::new("xdg-open").arg(file).spawn()?;
                        return Ok(());
                    }
                    thread::sleep(Duration::from_millis(100));
                }
                child.kill()?;
                let _ = child.wait();
                bail!("Screenshot timed out; stop controls remain available");
            })();
            if let Err(e) = outcome {
                *result.lock().unwrap() = format!("Preview: {e:#}");
            }
        });
    }
}

impl ksni::Tray for Tray {
    const MENU_ON_ACTIVATE: bool = true;
    fn id(&self) -> String {
        "input-director-tray".into()
    }
    fn title(&self) -> String {
        "AI Desktops".into()
    }
    fn icon_name(&self) -> String {
        "preferences-desktop-virtual".into()
    }
    fn tool_tip(&self) -> ksni::ToolTip {
        ksni::ToolTip {
            title: "AI Desktops".into(),
            description: format!(
                "{} running · right-click to manage",
                self.entries.iter().filter(|e| e.running).count()
            ),
            ..Default::default()
        }
    }
    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        let busy = self.busy.load(Ordering::SeqCst);
        let mut menu = vec![StandardItem {
            label: if busy {
                "AI Desktops — stopping / awaiting confirmation…".into()
            } else {
                "AI Desktops".into()
            },
            enabled: false,
            ..Default::default()
        }
        .into()];
        if !self.error.is_empty() {
            menu.push(
                StandardItem {
                    label: self.error.clone(),
                    enabled: false,
                    ..Default::default()
                }
                .into(),
            );
        }
        for entry in &self.entries {
            let seat = entry.info.clone();
            let name = seat.name.clone();
            let (pin_name, unpin_name) = (seat.name.clone(), seat.name.clone());
            let windowed = has_window(&seat);
            let folder = seat.dir.clone();
            let parent = seat
                .display
                .as_ref()
                .filter(|d| self.entries.iter().any(|e| &e.info.name == *d));
            let children: Vec<_> = self
                .entries
                .iter()
                .filter(|e| e.info.display.as_deref() == Some(&seat.name))
                .map(|e| e.info.name.clone())
                .collect();
            let dependent_label = if children.is_empty() {
                parent
                    .map(|p| format!("Nested inside: {p}"))
                    .unwrap_or_else(|| "Independent desktop".into())
            } else {
                format!("Contains: {}", children.join(", "))
            };
            menu.push(
                SubMenu {
                    label: format!(
                        "{} — {} · {} apps{}",
                        seat.name,
                        if entry.running {
                            "Running"
                        } else {
                            "Stopped / stale"
                        },
                        entry.apps,
                        parent.map(|p| format!(" · inside {p}")).unwrap_or_default()
                    ),
                    submenu: vec![
                        StandardItem {
                            label: format!(
                                "{} × {} · PID {}",
                                seat.width, seat.height, seat.kwin.pid
                            ),
                            enabled: false,
                            ..Default::default()
                        }
                        .into(),
                        StandardItem {
                            label: dependent_label,
                            enabled: false,
                            ..Default::default()
                        }
                        .into(),
                        StandardItem {
                            label: if windowed {
                                "Pin to left monitor".into()
                            } else {
                                "Pin to left monitor (started without a window)".into()
                            },
                            enabled: windowed && entry.running && !busy,
                            icon_name: "window-pin".into(),
                            activate: Box::new(move |tray: &mut Self| {
                                tray.monitor("pin", pin_name.clone())
                            }),
                            ..Default::default()
                        }
                        .into(),
                        StandardItem {
                            label: "Unpin — keep running in background".into(),
                            enabled: windowed && entry.running && !busy,
                            icon_name: "window-unpin".into(),
                            activate: Box::new(move |tray: &mut Self| {
                                tray.monitor("unpin", unpin_name.clone())
                            }),
                            ..Default::default()
                        }
                        .into(),
                        StandardItem {
                            label: "Open screenshot…".into(),
                            enabled: entry.running && !busy,
                            icon_name: "camera-photo".into(),
                            activate: Box::new(move |tray: &mut Self| tray.preview(name.clone())),
                            ..Default::default()
                        }
                        .into(),
                        StandardItem {
                            label: "Open diagnostic folder".into(),
                            icon_name: "folder-open".into(),
                            activate: Box::new(move |_| {
                                let _ = Command::new("xdg-open").arg(&folder).spawn();
                            }),
                            ..Default::default()
                        }
                        .into(),
                        StandardItem {
                            label: "Stop desktop (force if stuck)…".into(),
                            enabled: !busy,
                            icon_name: "process-stop".into(),
                            activate: Box::new(move |tray: &mut Self| {
                                tray.stop(vec![seat.clone()])
                            }),
                            ..Default::default()
                        }
                        .into(),
                    ],
                    ..Default::default()
                }
                .into(),
            );
        }
        if self.entries.is_empty() {
            menu.push(
                StandardItem {
                    label: "No AI desktops".into(),
                    enabled: false,
                    ..Default::default()
                }
                .into(),
            );
        }
        menu.push(ksni::MenuItem::Separator);
        menu.push(
            StandardItem {
                label: "Stop all AI desktops…".into(),
                enabled: !busy && !self.entries.is_empty(),
                icon_name: "process-stop".into(),
                activate: Box::new(|tray: &mut Self| match stop_order(&tray.entries) {
                    Ok(targets) => tray.stop(targets),
                    Err(e) => *tray.result.lock().unwrap() = e.to_string(),
                }),
                ..Default::default()
            }
            .into(),
        );
        let status = self.result.lock().unwrap().clone();
        if !status.is_empty() {
            menu.push(
                StandardItem {
                    label: status,
                    enabled: false,
                    ..Default::default()
                }
                .into(),
            );
        }
        menu.push(
            StandardItem {
                label: "Quit tray — keep desktops running".into(),
                enabled: !busy,
                activate: Box::new(|_| std::process::exit(0)),
                ..Default::default()
            }
            .into(),
        );
        menu
    }
}

fn main() -> Result<()> {
    // Single instance, independent of every managed seat's private session bus.
    let runtime = session::runtime_dir()?;
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(runtime.join("input-director-tray.lock"))?;
    use std::os::fd::AsRawFd;
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        bail!("AI Desktops tray is already running");
    }
    let entries = inventory()?;
    let tray = Tray {
        entries,
        error: String::new(),
        busy: Arc::new(AtomicBool::new(false)),
        result: Arc::new(Mutex::new(String::new())),
    };
    let handle = tray.spawn()?;
    loop {
        thread::sleep(Duration::from_secs(2));
        let update = inventory();
        handle.update(move |tray| match update {
            Ok(entries) => {
                tray.entries = entries;
                tray.error.clear();
            }
            Err(e) => tray.error = format!("Cannot read seat registry: {e}"),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};
    fn seat(name: &str, parent: Option<&str>) -> SessionInfo {
        serde_json::from_value(serde_json::json!({"name":name,"socket":format!("idir-{name}"),"bus_address":"unused","width":1,"height":1,"scale":1.0,"xwayland":false,"display":parent,"started_at_unix":1,"kwin":{"pid":10,"start_time":20,"cmd":"kwin_wayland"},"dbus":{"pid":11,"start_time":21,"cmd":"dbus-daemon"},"apps":[],"dir":"/tmp/unused"})).unwrap()
    }
    #[test]
    fn replacement_and_unknown_identity_are_refused() {
        let a = seat("one", None);
        let mut b = a.clone();
        assert!(same_generation(&a, &b));
        b.kwin.start_time += 1;
        assert!(!same_generation(&a, &b));
        b = a.clone();
        b.started_at_unix += 1;
        assert!(!same_generation(&a, &b));
        b = a.clone();
        b.dbus.start_time = 0;
        assert!(!same_generation(&a, &b));
    }
    #[test]
    fn only_windowed_seats_can_be_pinned() {
        let mut s = seat("one", None);
        s.kwin.cmd = "kwin_wayland --virtual --socket idir-one".into();
        assert!(!has_window(&s));
        s.kwin.cmd = "kwin_wayland --wayland-display wayland-1 --socket idir-one".into();
        assert!(has_window(&s));
    }
    #[test]
    fn nested_desktops_stop_before_parent() {
        let entries = vec![
            seat("parent", None),
            seat("child", Some("parent")),
            seat("grandchild", Some("child")),
        ]
        .into_iter()
        .map(|info| Entry {
            info,
            running: true,
            apps: 0,
        })
        .collect::<Vec<_>>();
        let names = stop_order(&entries)
            .unwrap()
            .into_iter()
            .map(|s| s.name)
            .collect::<Vec<_>>();
        assert_eq!(names, vec!["grandchild", "child", "parent"]);
    }
    #[test]
    fn dependency_cycle_is_refused() {
        let entries = vec![seat("a", Some("b")), seat("b", Some("a"))]
            .into_iter()
            .map(|info| Entry {
                info,
                running: true,
                apps: 0,
            })
            .collect::<Vec<_>>();
        assert!(stop_order(&entries).is_err());
    }
    #[test]
    fn stop_terminates_only_disposable_fixture() {
        // Use the same API as the menu, but only a fresh named test seat registry.
        let runtime = std::env::temp_dir().join(format!(
            "tray-check-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&runtime).unwrap();
        std::env::set_var("XDG_RUNTIME_DIR", &runtime);
        let mut target = Command::new("sh")
            .args(["-c", "trap '' TERM; echo ready; exec sleep 120"])
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        use std::io::BufRead;
        let mut ready = String::new();
        std::io::BufReader::new(target.stdout.take().unwrap())
            .read_line(&mut ready)
            .unwrap();
        assert_eq!(ready.trim(), "ready");
        let mut control = Command::new("sleep").arg("120").spawn().unwrap();
        let mut info = seat("tray-test", None);
        // Dead compositor; test a separately recorded application and ensure control survives.
        info.kwin.pid = 99999999;
        info.dbus.pid = 99999998;
        let stat = fs::read_to_string(format!("/proc/{}/stat", target.id())).unwrap();
        let start = stat
            .rsplit_once(')')
            .unwrap()
            .1
            .split_whitespace()
            .nth(19)
            .unwrap()
            .parse()
            .unwrap();
        info.apps.push(session::Proc {
            pid: target.id(),
            start_time: start,
            cmd: "sleep 120".into(),
        });
        info.dir = runtime.join("input-director/tray-test");
        fs::create_dir_all(&info.dir).unwrap();
        fs::write(
            info.dir.join("session.json"),
            serde_json::to_vec(&info).unwrap(),
        )
        .unwrap();
        let stopped = stop_checked(&info);
        let target_dead = target.try_wait().unwrap().is_some();
        let control_alive = control.try_wait().unwrap().is_none();
        let _ = target.kill();
        let _ = target.wait();
        let _ = control.kill();
        let _ = control.wait();
        fs::remove_dir_all(runtime).unwrap();
        assert!(stopped.is_ok(), "{stopped:?}");
        assert!(target_dead);
        assert!(control_alive);
    }
}
