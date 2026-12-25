# Shared desktop wallet, separate AI Desktops

Requested 2026-11-01: separate session logs, shared YubiKey-authenticated wallet service.

Each same-user seat keeps its private compositor and D-Bus names. Before KWin
starts, a tracked Rust bridge acquires only KWallet and Secret Service names on
the private bus. Calls go to the desktop bus at $XDG_RUNTIME_DIR/bus, where the
existing YubiKey unlock service owns ksecretd. No password or derived key is
copied, stored, or recalculated. Shared wallet operations, including locking and
deleting entries, operate on the user's real wallet.

Every private caller gets a separate upstream D-Bus connection. This preserves
Secret Service session/prompt ownership and releases it on disconnect. Calls
run on workers, up to 64 in flight and 64 clients per seat; forwarding has a
30-second deadline. Payloads, signatures, endianness and Unix file descriptors
are preserved. Signals return to their corresponding private clients.
Wallet service failures do not route input to the desktop.

The bridge refuses an existing private wallet owner and never replaces a live
daemon. Subaccounts retain their own bus and credentials; they do not gain
access to the owner's vault. Existing sessions are not migrated or restarted.
New sessions fail to start if the required bridge is unavailable.

## Analysis surface

The existing per-seat session.json records wallet_bridge PID and process start
time. Runtime diagnostics are wallet-bridge.log, wallet-bridge.err.log and
wallet-bridge.status.json alongside app-N.log in the existing seat directory.
Status exposes ready, call, ok, failed, rejected, timeout, upstream_error,
reply_error, signal_ok, signal_error, client_open, client_closed and dropped
counters as applicable. No request or reply bodies are logged. Persistent
per-seat events survive teardown in
$XDG_STATE_HOME/input-director/seats/NAME/wallet-bridge.jsonl
(default ~/.local/state/input-director/seats/NAME/). Logs are owner-only.

## Validation and installation

Build the workspace and install input-director, input-director-tray and
input-director-wallet-bridge together in ~/.local/bin. Lifecycle tests also
require that the ordinary wallet bridge binary has been built.
Run scripts/verify-shared-wallet.py with the desired CLI binary. It checks
concurrent real credential reads, caller-bound session rejection, signal
forwarding, private compositor owners, and deletion of the temporary fixture
and seats. It requires an already unlocked desktop wallet.
For host integration tests, run the devbox-built integration test executable
on the real host; the build container has no desktop/runtime bus.

MCP specification versioning and backward compatibility were consulted on
2026-11-01: current revision 2026-07-28.
This is a D-Bus/session-runtime change; no MCP protocol handlers, handshake,
discovery or wire schemas are changed or upgraded. Existing MCP compatibility
is not qualified by the wallet tests. References:
https://modelcontextprotocol.io/specification/versioning
https://modelcontextprotocol.io/specification/2026-07-28/basic/versioning

## Acceptance recorded 2026-11-01 (America/Los_Angeles)

- Devbox unit checks: 4 bridge tests, 2 seat-core tests, 4 tray tests passed.
- Bridge clippy passed with warnings denied.
- Real-host lifecycle test passed; bridge PID is tracked and terminated.
- Release and installed-binary live checks passed: two simultaneous seats read
  both native KWallet and Secret Service temporary credentials, receive wallet
  signals, reject another caller's session, and retain distinct KWin owners.
- Temporary native folder and Secret Service item deleted; test seats removed.
- Missing-helper check refused startup and removed its private bus directory.
- Desktop wallet remained unlocked. No PAM, password, YubiKey provisioning or
  running application settings were changed. Existing orphan wallet processes
  from older unmanaged sessions were not terminated or migrated.
- Installed CLI, tray and bridge hashes match the release artifacts. Rollback
  binaries and prior matching skill copies are stored at
  ~/.local/state/input-director/updates/20261102T044242Z/.
