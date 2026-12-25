---
name: input-director
description: Use whenever you need to operate a GUI program on Raymond's KDE Plasma (Wayland) desktop — click, type, press keys, scroll, or look at a window — or when asked to "use your own seat/cursor", "drive a desktop app", or watch an agent work. Gives you your OWN isolated seat (private headless KWin with its own cursor, keyboard and focus) via the `input-director` CLI or its MCP server. Never use ydotool, wtype, xdotool, dotool or portal input injection on the human's session.
---

# input-director: your own seat on the Wayland desktop

Built from `~/projects/drive-my-terminal-wayland` (Rust; binary `~/.local/bin/input-director`).
Each **seat** is a private headless `kwin_wayland --virtual` on its own D-Bus bus with its
own Wayland socket (`idir-<name>`), cursor, keyboard and focus. Input you send lands only in
that seat. The human's mouse, focus and windows are never touched.
Same-user seats share the desktop's YubiKey-unlocked KWallet through the installed
input-director-wallet-bridge helper; they do not open a second wallet daemon.
Install the CLI, tray and wallet bridge together.

## Hard rules

1. **Never** inject input into the human's session: no `ydotool`, `wtype`, `xdotool`,
   `dotool`, virtual-keyboard/pointer protocols or portal `RemoteDesktop`. They move the
   human's cursor and steal focus. Use a seat instead.
2. **Never** `pkill`/`killall` `kwin_wayland` (that kills the human's compositor) or kill
   seat processes by name. Tear down only with `input-director session stop <name>`.
3. **Stop every seat you start** before you finish. Seats are detached and outlive you.
4. **Leave other seats alone.** `session list` may show seats you did not start (e.g.
   `ai-left`); do not stop, launch into, or type into them unless told to.
   **`rustdesk` is a permanent service seat** (`rustdesk-seat.service`): stopping it drops every
   remote desktop session. Use it only as the `rustdesk-remote` skill describes.
5. **Sub-accounts change Linux users and file ACLs.** Do not run `subaccount create`,
   `subaccount share`, `subaccount revoke` (or the matching MCP tools) unless the human
   explicitly asks in this conversation. `create` raises a pkexec password prompt.
   **`genysis` is the AI's sub-account** (registered 2026-10-10). Never run anything as
   `james` or any other account: those belong to people. Never use
   `subaccount create --adopt-existing`; only the human registers existing accounts.
6. Do not use `--display` (it opens a window on the human's screen) unless asked.

## Choose CLI or MCP

Both interfaces use the same Input Director and the same isolated seats. Pick the interface
for the work you are doing:

- **CLI for scripted and repeatable work.** Use it for seat startup, app launch, cleanup,
  and saved screenshot evidence. A shell command or script gives you an exact sequence you
  can rerun. Use the CLI when the MCP server is not registered in the current harness.
- **MCP for interactive GUI work.** When registered, use the structured screenshot, click,
  and key tools for the observe → act → verify loop. `seat_screenshot` returns the image
  directly to the agent, so there is no screenshot file to manage between steps.
- **Mix them when useful.** For example, launch a Valheim test seat with the CLI, use MCP
  to inspect and navigate its menus if needed, then stop the same seat with the CLI.

## CLI workflow

```bash
input-director session start work1 --size 1280x800      # headless seat; add --xwayland for X11 apps
input-director launch work1 konsole                     # argv after the name; runs as Raymond
input-director launch work1 --user genysis konsole --nofork  # runs as the AI sub-account
input-director screenshot work1 --output /tmp/work1.png # then LOOK at the PNG
input-director click work1 640 400                      # focus a window by clicking it
input-director type work1 "echo hello"                  # types into the seat's focused window
input-director key work1 Return                         # chords: ctrl+shift+t, alt+F4, ctrl+l
input-director scroll work1 640 400 --dy 3              # positive dy = down
input-director move work1 100 100
input-director click work1 640 400 --button right --count 2
input-director session list                             # --json for machine-readable
input-director session stop work1                       # ALWAYS, when done
```

- Loop: **screenshot → read the image → act at coordinates from that image → screenshot
  again to confirm.** Coordinates are the seat's logical pixels (screenshot pixels map 1:1
  at the default scale 1.0). Click a window before typing so it has the seat's focus.
- Seat names: 1-32 chars of `[A-Za-z0-9_-]`. State: `$XDG_RUNTIME_DIR/input-director/<name>/`
  (`session.json`, `kwin.err.log`, `app-N.log` for each launched program's output).
- Every call is stateless and connects fresh, so commands can be issued from any shell.
- Prefer non-forking modes (`konsole --nofork`) so the seat tracks the real process;
  stopping the seat ends its compositor either way, which closes its windows.

## MCP server

`input-director mcp` is a stdio MCP server with the same core seat operations: `seat_start`,
`seat_stop`, `seat_list`, `seat_launch` (argv array), `seat_screenshot` (returns the PNG
as an image), `seat_move`, `seat_click`, `seat_scroll`, `seat_key`, `seat_type`, plus
`subaccount_list`/`subaccount_share`/`subaccount_revoke` (rule 5 applies). It is only
available to you if it has been registered in your agent's MCP config. See **Choose CLI or MCP**
above for when to use it.

## What a seat does and does not isolate

- Isolated: input, focus, cursor, the compositor, KDE config (`XDG_CONFIG_HOME` etc. are
  private to the seat), the D-Bus session except the shared wallet services.
- Same-user KWallet/Secret Service requests use the desktop vault through a relay.
  Credential operations affect that shared vault. Distinct Linux subaccounts do
  not receive this access. Never bypass a failed bridge by starting a private
  wallet daemon or replacing a live owner.
- Wallet relay counters live in the seat's wallet-bridge.status.json. Persistent
  per-seat event logs live in ~/.local/state/input-director/seats/NAME/
  wallet-bridge.jsonl (or XDG_STATE_HOME); no secret bodies are logged.
- **Not** isolated: the filesystem. A program launched normally runs as Raymond with full
  access to his files. **Prefer `launch --user genysis`**: it runs as the AI's own Linux
  account, which cannot read Raymond's home (verified) and sees only folders shared
  with it. It gets the seat by socket path and its own runtime dir and config, not the
  seat's private D-Bus bus.
- You can only drive programs **launched into the seat**; windows already open on the
  human's desktop are out of reach by design.
- X11-only programs need the seat started with `--xwayland`. GPU-heavy programs may need a
  render node.
- `--display DP-2` currently runs the seat as a window on the human's desktop (default size
  2560x1440) so the human can watch it; the monitor name is recorded but the window is not
  yet placed on that monitor automatically. When Raymond asks to see a
  seat, place it with `~/scripts/seat-monitor.sh pin SEAT [leftmost|rightmost|MONITOR]` and put
  it away with `unpin SEAT`; the AI Desktops tray has the same two items. This needs a seat
  started with `--display`; a headless one must be restarted. Pinning changes the seat's size,
  so take a new screenshot before clicking. Raymond's own mouse and keyboard act on a pinned seat.
- With `--xwayland`, a launched app may still get no `DISPLAY`, because Xwayland starts on first
  use. `~/scripts/rustdesk-seat.sh` shows how to find the seat's display number.

## KWallet credentials and browser sign-ins

**The wallet is shared in a same-user seat; the browser profile is separate.** Chrome may use
KWallet to protect profile data, but the wallet relay does not transfer saved logins, cookies,
or signed-in website sessions from the desktop profile. A signed-out site by itself does not
mean the wallet bridge failed. A `--user genysis` launch does not have access to Raymond's
wallet; use that account's own authorized sign-in or credential store.

- **For a tool that takes an environment variable:** use the `kwallet-secrets` skill. Check the
  named entry with `kwsecret verify FOLDER "ENTRY"`, then give it directly to the program via
  `kwsecret exec -e API_TOKEN=FOLDER/ENTRY -- your-command`. To launch that program inside a
  same-user seat, prefix the command with `input-director launch SEAT`. Do not print the value,
  pass it as a command-line argument, paste it into a browser, or write it to a plaintext file.
- **For a website:** launch a separate browser profile in the seat. Use the site's normal
  sign-in, SSO, or password manager. If a password is available only in the desktop browser,
  ask Raymond to use the browser's supported password-manager sync or complete the sign-in
  in the seat. Let Raymond handle any required MFA or security-key touch. Do not copy browser
  cookies, token databases, or the desktop profile into the seat.
- **To reuse an authorized seat browser sign-in:** use a dedicated persistent browser data
  directory outside the disposable seat runtime. For example, launch Chrome with
  `input-director launch SEAT google-chrome-stable --user-data-dir="$HOME/.local/share/input-director/browser/task-profile"`.
  Use one browser instance at a time per profile, and expect sites to require sign-in again
  when their sessions expire.
- **If vault access fails:** check `wallet-bridge.status.json` and `wallet-bridge.err.log` in
  the seat runtime directory. Check the counters and error category without logging credential
  values. If the desktop wallet is locked, ask Raymond to unlock it through the normal path.

## Troubleshooting

- `session start` times out: read `$XDG_RUNTIME_DIR/input-director/<name>/kwin.err.log`.
- A wallet relay startup failure: inspect wallet-bridge.err.log; preserve other
  sessions and the desktop wallet. Install input-director-wallet-bridge beside
  input-director and input-director-tray.
- A launched app shows nothing: read its `app-N.log` in the same directory; Qt/GTK apps
  are already forced to Wayland, Electron apps get the Ozone Wayland hint.
- Typing goes nowhere: take a screenshot, click the target window, then type.
- Stale seat after a crash: `session start` with the same name cleans it up, or run
  `session stop <name>`.

## Human tray manager

`~/.local/bin/input-director-tray` runs on the human Plasma session as **AI
Desktops**. It exposes per-seat screenshot/log/confirmed-stop actions and a
confirmed Stop all operation (nested seats first). It stays outside managed
seats and has a single-instance lock. Closing the tray does not stop seats.
Do not automate its stop actions against other tasks without user authority;
continue using the normal seat CLI for your own task fixtures.
