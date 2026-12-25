//! Sub-account management: dedicated Linux user accounts nested and protected by the parent.
//!
//! Sub-accounts run under their own persistent UID/GID and home directory (/home/<name>).
//! By default, they have ZERO access to the parent's home directory (/home/raymondj), no
//! sudo privileges, and locked passwords (no direct login).
//!
//! The parent grants access only to specific project folders via POSIX ACLs (`setfacl`) and
//! symlinks, and can terminate or inspect sub-account processes at any time.
//!
//! Only accounts that input-director itself created (recorded in the registry) are
//! sub-accounts. Pre-existing human accounts on the machine are never adopted, listed,
//! shared with, or used to run programs.

use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubAccountInfo {
    pub username: String,
    pub uid: u32,
    pub gid: u32,
    pub home: PathBuf,
    pub shared_paths: Vec<PathBuf>,
    pub created_at_unix: u64,
    /// True when an existing account was registered rather than created.
    #[serde(default)]
    pub adopted: bool,
}

fn parent_home() -> Result<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from).ok_or_else(|| anyhow!("HOME is not set"))
}

pub fn subaccount_registry_dir() -> Result<PathBuf> {
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .map_or_else(|| parent_home().map(|h| h.join(".config")), Ok)?;
    let dir = config.join("input-director").join("subaccounts");
    if !dir.exists() {
        fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir)?;
    }
    Ok(dir)
}

fn account_file(username: &str) -> Result<PathBuf> {
    Ok(subaccount_registry_dir()?.join(format!("{username}.json")))
}

pub fn get_user_id(username: &str) -> Option<(u32, u32, PathBuf)> {
    let passwd = fs::read_to_string("/etc/passwd").ok()?;
    for line in passwd.lines() {
        let parts: Vec<&str> = line.split(':').collect();
        if parts.len() >= 6 && parts[0] == username {
            let uid: u32 = parts[2].parse().ok()?;
            let gid: u32 = parts[3].parse().ok()?;
            let home = PathBuf::from(parts[5]);
            return Some((uid, gid, home));
        }
    }
    None
}

/// List all registered subaccounts.
pub fn list() -> Result<Vec<SubAccountInfo>> {
    let dir = subaccount_registry_dir()?;
    let mut out = Vec::new();
    let Ok(rd) = fs::read_dir(&dir) else {
        return Ok(out);
    };
    for entry in rd.flatten() {
        let path = entry.path();
        if path.extension().map_or(false, |ext| ext == "json") {
            if let Ok(data) = fs::read(&path) {
                if let Ok(info) = serde_json::from_slice::<SubAccountInfo>(&data) {
                    out.push(info);
                }
            }
        }
    }
    out.sort_by(|a, b| a.username.cmp(&b.username));
    Ok(out)
}

/// Create a new dedicated Linux sub-account, or (with `adopt_existing`) register an
/// existing account that the human has confirmed is an AI account (e.g. `genysis`).
/// Adoption never changes the account's password, shell or home permissions; it only
/// records it and installs the sudo rule the parent needs to launch programs as it.
/// Requires pkexec elevation for useradd and the sudoers rule.
pub fn create(username: &str, shared_dirs: &[PathBuf], adopt_existing: bool) -> Result<SubAccountInfo> {
    crate::session::validate_name(username)?;

    let exists = get_user_id(username).is_some();
    let registered = load(username).is_ok();
    if exists && !registered && !adopt_existing {
        bail!("'{username}' is an existing account that input-director did not create; \
               refusing to adopt it. Only if the human confirms it is an AI account, rerun \
               with --adopt-existing");
    }
    if !exists {
        let status = Command::new("pkexec")
            .args(["useradd", "-m", "-s", "/bin/bash", username])
            .status()
            .context("failed to execute pkexec useradd")?;
        if !status.success() {
            bail!("pkexec useradd failed with exit code {:?}", status.code());
        }
        // New accounts: locked password, home 0750.
        let _ = Command::new("pkexec").args(["passwd", "-l", username]).status();
        let _ = Command::new("pkexec")
            .args(["chmod", "750", &format!("/home/{username}")])
            .status();
    }
    install_sudo_rule(username)?;

    let (uid, gid, home) = get_user_id(username)
        .ok_or_else(|| anyhow!("user '{username}' does not exist after creation"))?;

    let mut info = SubAccountInfo {
        username: username.to_string(),
        uid,
        gid,
        home,
        shared_paths: Vec::new(),
        adopted: exists && !registered,
        created_at_unix: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
    };

    for dir in shared_dirs {
        if let Ok(()) = grant_folder(username, dir, false) {
            info.shared_paths.push(dir.clone());
        }
    }

    save(&info)?;
    Ok(info)
}

/// Let the parent run programs as `username` without a password prompt. Skipped when it
/// already works. The rule file is validated with `visudo -cf` and removed if invalid, so a
/// bad write can never break sudo.
fn install_sudo_rule(username: &str) -> Result<()> {
    let works = Command::new("sudo")
        .args(["-n", "-u", username, "true"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if works {
        return Ok(());
    }
    let parent = std::env::var("USER").context("USER is not set")?;
    crate::session::validate_name(&parent)?;
    let file = format!("/etc/sudoers.d/99-input-director-{username}");
    let entry = format!("{parent} ALL=({username}) NOPASSWD: ALL");
    // Names are validated to [A-Za-z0-9_-]; values reach sh as positional arguments.
    let script = "printf '%s\\n' \"$1\" > \"$2\" && chmod 440 \"$2\" && visudo -cf \"$2\" >/dev/null || { rm -f \"$2\"; exit 1; }";
    let status = Command::new("pkexec")
        .args(["sh", "-c", script, "sh", &entry, &file])
        .status()
        .context("failed to execute pkexec for the sudo rule")?;
    if !status.success() {
        bail!("installing the sudo rule for '{username}' failed or was cancelled");
    }
    Ok(())
}

fn save(info: &SubAccountInfo) -> Result<()> {
    let path = account_file(&info.username)?;
    fs::write(path, serde_json::to_vec_pretty(info)?)?;
    Ok(())
}

/// Grant a subaccount read/write access to a specific folder in the parent's directory.
pub fn grant_folder(username: &str, folder: &Path, readonly: bool) -> Result<()> {
    require_registered(username)?;
    if !folder.exists() {
        bail!("path '{}' does not exist", folder.display());
    }
    let folder = folder.canonicalize()?;
    let folder = folder.as_path();

    // 1. Execute-only traversal on each directory from the parent's home down to the
    //    shared folder: the sub-account can pass through but cannot list anything, so it
    //    never sees the parent's other files (previously `rx` on $HOME exposed every
    //    world-readable file under it).
    let home = parent_home()?.canonicalize()?;
    if folder.starts_with(&home) {
        let mut dir = folder.parent();
        while let Some(d) = dir {
            if !d.starts_with(&home) {
                break;
            }
            let status = Command::new("setfacl")
                .args(["-m", &format!("u:{username}:x")])
                .arg(d)
                .status()?;
            if !status.success() {
                bail!("failed to grant traversal on {}", d.display());
            }
            dir = d.parent();
        }
    }

    // 2. Grant permissions on target directory (capital X: execute only on directories)
    let perms = if readonly { "rX" } else { "rwX" };
    let status = Command::new("setfacl")
        .args(["-R", "-m", &format!("u:{username}:{perms}")])
        .arg(folder)
        .status()?;
    if !status.success() {
        bail!("failed to set ACL on folder");
    }

    // Also set default ACL so new files inherit access
    let _ = Command::new("setfacl")
        .args(["-d", "-R", "-m", &format!("u:{username}:{perms}")])
        .arg(folder)
        .status();

    // 3. Create symlink in subaccount's home directory if possible
    if let Some((_, _, home)) = get_user_id(username) {
        if let Some(name) = folder.file_name() {
            let link = home.join(name);
            // No shell: paths are passed as separate argv entries.
            let _ = Command::new("sudo")
                .args(["-n", "-u", username, "ln", "-sfn"])
                .arg(folder)
                .arg(&link)
                .status();
        }
    }

    // Update recorded paths
    if let Ok(mut info) = load(username) {
        if !info.shared_paths.iter().any(|p| p == folder) {
            info.shared_paths.push(folder.to_path_buf());
            let _ = save(&info);
        }
    }

    Ok(())
}

/// Revoke a subaccount's access to a shared folder.
pub fn revoke_folder(username: &str, folder: &Path) -> Result<()> {
    require_registered(username)?;
    let _ = Command::new("setfacl")
        .args(["-R", "-x", &format!("u:{username}"), &folder.display().to_string()])
        .status();
    let _ = Command::new("setfacl")
        .args(["-d", "-R", "-x", &format!("u:{username}"), &folder.display().to_string()])
        .status();

    if let Some((_, _, home)) = get_user_id(username) {
        if let Some(name) = folder.file_name() {
            let link = home.join(name);
            let _ = Command::new("sudo")
                .args(["-n", "-u", username, "rm", "-f"])
                .arg(&link)
                .status();
        }
    }

    if let Ok(mut info) = load(username) {
        info.shared_paths.retain(|p| p != folder);
        let _ = save(&info);
    }

    Ok(())
}

pub fn load(username: &str) -> Result<SubAccountInfo> {
    let path = account_file(username)?;
    if path.exists() {
        let data = fs::read(&path)?;
        return Ok(serde_json::from_slice(&data)?);
    }
    bail!("no such sub-account '{username}' (only accounts created by input-director qualify)")
}

/// The account must be one input-director created; human accounts are refused.
pub fn require_registered(username: &str) -> Result<SubAccountInfo> {
    crate::session::validate_name(username)?;
    load(username)
}

/// Grant access to the Wayland seat socket so the subaccount can display onto the seat.
pub fn grant_seat_access(username: &str, socket_path: &Path) -> Result<()> {
    let runtime = crate::session::runtime_dir()?;
    // Traversal on XDG_RUNTIME_DIR
    let _ = Command::new("setfacl")
        .args(["-m", &format!("u:{username}:rx"), &runtime.display().to_string()])
        .status();

    // Read/write on the socket file
    let _ = Command::new("setfacl")
        .args(["-m", &format!("u:{username}:rw"), &socket_path.display().to_string()])
        .status();

    Ok(())
}
