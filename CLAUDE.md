# CLAUDE.md

Guidance for AI agents (Claude Code, Codex, Gemini/Antigravity, Grok, Kimi, OpenCode,
Hermes) working **on** this repository. `AGENTS.md` is a symlink to this file.

To **use** the tool rather than develop it, read
[`agent-skill/input-director/SKILL.md`](agent-skill/input-director/SKILL.md) — the same
skill is installed in every agent's global skills folder.

## What this is

`input-director` gives an AI agent its own isolated seat on the human's KDE Plasma
(KWin, Wayland) desktop: its own cursor, keyboard stream and focus, with zero effect on
the human's pointer, focus or windows. Status as of 2026-10-10: **Phase 0 and Phase 1 are
implemented and working** (verified end to end: start seat, launch Konsole, click, type,
screenshot, stop).

- [`SPEC.md`](SPEC.md) (revision 2) is the current specification and **supersedes the
  original direction notes** where they conflict (the original notes are in git history).
- [`docs/research/phase0-kwin-seat-study.md`](docs/research/phase0-kwin-seat-study.md)
  holds the Phase 0 evidence from KWin 6.7.5's source.

## Phase 0 outcome (the decision gate, recorded)

The original plan was to fork KWin and add a second, synthetic-only `wl_seat`. Reading
KWin 6.7.5 showed the Wayland protocol layer is multi-seat but the compositor core is not
(one `SeatInterface`, single `InputRedirection`, single `Workspace::m_activeWindow`,
singleton cursors; ~2,000-2,500 LOC of invasive C++ and no XWayland coverage). Per the
gate ("revisit on evidence"), the user's KWin is **not** forked. Backend A ships instead:
one headless `kwin_wayland --virtual` per agent seat, isolated by construction. The fork
remains an optional, gated Backend C (SPEC §3); a Rust/Smithay compositor is Backend B
(long term).

## Layout

| Path | Role |
|---|---|
| `crates/seat-core/src/session.rs` | Spawn/track/teardown private `dbus-daemon` + `kwin_wayland`; `launch_as`; PIDs recorded with `/proc` start times. |
| `crates/seat-core/src/eis.rs` | EIS/libei input driver via `reis` (`org.kde.KWin.EIS.RemoteDesktop.connectToEIS`). |
| `crates/seat-core/src/keys.rs` | Unicode text and chord → evdev keycodes with `xkbcommon`. |
| `crates/seat-core/src/shot.rs` | `org.kde.KWin.ScreenShot2.CaptureWorkspace` → PNG. |
| `crates/seat-core/src/ops.rs` | move/click/scroll/key/type/screenshot operations. |
| `crates/seat-core/src/subaccount.rs` | AI sub-accounts: dedicated Linux users created by this tool only (registry in `~/.config/input-director/subaccounts`), POSIX ACL folder sharing, sudoers rule. Pre-existing accounts such as `james`/`genysis` belong to people and are refused. |
| `crates/input-director/src/main.rs` | CLI (`session`, `subaccount`, `launch`, `screenshot`, `move`, `click`, `scroll`, `key`, `type`, `mcp`). |
| `crates/input-director/src/mcp.rs` | Stdio MCP server exposing the same operations. |
| `crates/seat-tray/src/main.rs` | AI Desktops tray (`input-director-tray`): seat status, pin/unpin, screenshot, stop. |
| `crates/wallet-bridge/src/main.rs` | Per-seat relay to the desktop's KWallet/Secret Service. See [`docs/shared-wallet.md`](docs/shared-wallet.md). |
| `scripts/seat-monitor.sh` | Pin a seat's window full screen on a monitor, or minimize it. The tray runs the copy in `~/scripts/`. |
| `scripts/verify-shared-wallet.py` | Live wallet check against the real desktop wallet; needs it unlocked. |
| `agent-skill/input-director/SKILL.md` | Canonical agent usage skill. Edit here, then re-copy (see below). |
| `scripts/spike-nested-kwin.sh` | Phase 0 spike. |
| `.ref-kwin/` | Read-only KWin source checkout used for Phase 0 (untracked reference). |

Build and install the CLI, tray and wallet bridge together, as shown in
[`README.md`](README.md#building-and-testing) (the installed files are copies). Test:
`cargo build --workspace && cargo test --workspace` (the lifecycle test runs the built bridge).

The skill is copied (not linked) into: `~/.claude/skills`, `~/.agents/skills`,
`~/.codex/skills`, `~/.config/opencode/skills`, `~/.grok/skills`,
`~/.gemini/antigravity/skills`, `~/.hermes/skills/software-development`. If you change
the CLI or MCP surface, update the skill and re-copy it to all of them.

## Rules for working on this code

- Production code is Rust (SPEC R5). Only an optional KWin fork may be C++.
- Track and terminate child processes **by recorded PID** (with start time). Never
  `pkill`/`killall`; `pkill kwin_wayland` kills the human's compositor.
- Nothing may modify the human's `~/.config` (SPEC R7); seats get private XDG dirs.
- Do not propose `ydotool`/`wtype`/`xdotool`/virtual-keyboard protocols for agent input;
  they act on the human's seat and are ruled out by R1.
- Stop any seat you start while testing. Do not touch seats you did not start (the user
  runs long-lived ones such as `ai-left`).

## Known issues (2026-10-10 review)

1. Fixed 2026-10-10: `grant_folder` used to set `u:<user>:rx` on `$HOME`, exposing every
   world-readable file there. It now grants execute-only traversal on each parent
   directory, `rX`/`rwX` on the shared folder, and passes paths without a shell.
   ACLs granted by the old code are not removed automatically.
2. Fixed 2026-10-10: only registry accounts are sub-accounts; `create` refuses existing
   accounts unless `--adopt-existing` is given (human-only), and `launch --user` refuses
   unregistered users. `genysis` (the Hermes agent account) is registered as adopted;
   `james` belongs to a person and must never be used.
2b. Fixed 2026-10-10: `launch --user` lost its environment through `sudo`; it now
   passes the seat socket by absolute path, a per-user runtime dir and toolkit vars via
   `sudo -n -u <user> env ...`, and teardown signals sub-account processes via sudo.
3. Still open: the sudoers rule in `create` is written through `pkexec sh -c printf`
   (names are validated to `[A-Za-z0-9_-]`, so not injectable today).
4. `--display <monitor>` only makes the seat a nested window on the human's desktop; the
   monitor name is recorded but not used for placement. Place it with `scripts/seat-monitor.sh`
   or the tray. Pinning is not remembered across seat restarts.
5. Fixed 2026-10-10: `$HOME`/`$XDG_CONFIG_HOME`/`$USER` replace hardcoded paths and names.
6. The MCP server exposes `subaccount_share`/`subaccount_revoke`, which let any connected
   agent change ACLs on the human's files. Gate or remove them before registering the MCP
   server broadly.
7. `session::launch_as` finds the seat's Xwayland `DISPLAY` only once Xwayland is running, and
   KWin starts it on first use, so the first X11 app in a seat may get no `DISPLAY`.
