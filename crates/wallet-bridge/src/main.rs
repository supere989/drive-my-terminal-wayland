//! Same-user wallet relay. Each private-bus caller gets its own upstream
//! connection so Secret Service sessions, prompts and disconnects retain ownership.
//! Payloads (including secrets) are forwarded unchanged and NEVER logged.
use anyhow::{anyhow, bail, Context, Result};
use futures_lite::{future, StreamExt};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::{
    collections::HashMap,
    fs,
    io::Write,
    path::PathBuf,
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc, Arc, Mutex,
    },
    time::Duration,
};
use zbus::{
    blocking,
    message::{Message, Type},
    MessageStream,
};

const NAMES: &[&str] = &[
    "org.freedesktop.secrets",
    "org.kde.ksecretd",
    "org.kde.secretservicecompat",
    "org.kde.kwalletd",
    "org.kde.kwalletd5",
    "org.kde.kwalletd6",
];
const MAX_CALLS: usize = 64;
const MAX_CLIENTS: usize = 64;

#[derive(Clone)]
struct Audit {
    tx: mpsc::Sender<(&'static str, String)>,
}
impl Audit {
    fn event(&self, kind: &'static str, detail: impl Into<String>) {
        let _ = self.tx.send((kind, detail.into()));
    }
    fn start(dir: PathBuf, persistent: PathBuf) -> Result<Self> {
        fs::create_dir_all(&persistent)?;
        fs::set_permissions(&persistent, fs::Permissions::from_mode(0o700))?;
        let path = persistent.join("wallet-bridge.jsonl");
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(path)?;
        let (tx, rx) = mpsc::channel::<(&'static str, String)>();
        std::thread::spawn(move || {
            let mut counts = HashMap::<String, u64>::new();
            for (kind, detail) in rx {
                *counts.entry(kind.into()).or_default() += 1;
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs();
                let line = serde_json::json!({"unix":now,"event":kind,"detail":detail});
                if writeln!(file, "{line}").is_err() {
                    eprintln!("wallet audit write failed");
                }
                let status = serde_json::json!({"unix":now,"counters":counts,"last":line});
                let tmp = dir.join("wallet-bridge.status.tmp");
                if fs::write(&tmp, status.to_string())
                    .and_then(|_| fs::rename(&tmp, dir.join("wallet-bridge.status.json")))
                    .is_err()
                {
                    eprintln!("wallet status write failed");
                }
            }
        });
        Ok(Self { tx })
    }
}

fn connect(address: &str) -> Result<blocking::Connection> {
    Ok(blocking::connection::Builder::address(address)?
        .method_timeout(Duration::from_secs(30))
        .build()?)
}

/// Copy an already validated body, preserving endian, signature and FD indices.
fn copy_body(builder: zbus::message::Builder<'_>, source: &Message) -> Result<Message> {
    let body = source.body();
    let fds = body
        .data()
        .fds()
        .iter()
        .map(|fd| fd.try_clone().map(Into::into))
        .collect::<zbus::zvariant::Result<Vec<_>>>()?;
    // SAFETY: these bytes, signature, endian and duplicated FDs came together
    // from the same validated Message. D-Bus bodies always start at 8-byte alignment.
    Ok(unsafe {
        builder
            .endian(source.primary_header().endian_sig().into())
            .build_raw_body(body.data().bytes(), body.signature().clone(), fds)?
    })
}

struct Peer {
    upstream: blocking::Connection,
    stop: async_channel::Sender<()>,
}
impl Drop for Peer {
    fn drop(&mut self) {
        self.stop.close();
    }
}

fn peer(host: &str, local: blocking::Connection, caller: String, audit: Audit) -> Result<Peer> {
    let upstream = connect(host)?;
    let proxy = blocking::fdo::DBusProxy::new(&upstream)?;
    // Subscribe only to signals emitted by the two desktop wallet daemons.
    for name in ["org.freedesktop.secrets", "org.kde.kwalletd6"] {
        let rule = zbus::MatchRule::builder()
            .msg_type(Type::Signal)
            .sender(name)?
            .build();
        proxy.add_match_rule(rule)?;
    }
    let (stop, rx) = async_channel::bounded::<()>(1);
    let conn = upstream.inner().clone();
    let signals = MessageStream::from(&conn);
    std::thread::spawn(move || {
        future::block_on(async move {
            let mut signals = signals;
            loop {
                let next = future::or(async { signals.next().await }, async {
                    let _ = rx.recv().await;
                    None
                })
                .await;
                let Some(result) = next else { break };
                let Ok(msg) = result else {
                    audit.event("signal_error", caller.clone());
                    break;
                };
                let h = msg.header();
                if h.message_type() != Type::Signal {
                    continue;
                }
                // D-Bus control signals are never relayed as wallet signals.
                if h.interface().map(|v| v.as_str()) == Some("org.freedesktop.DBus") {
                    continue;
                }
                let built = (|| -> Result<Message> {
                    let builder = Message::signal(
                        h.path().ok_or_else(|| anyhow!("signal path"))?,
                        h.interface().ok_or_else(|| anyhow!("signal interface"))?,
                        h.member().ok_or_else(|| anyhow!("signal member"))?,
                    )?
                    .destination(caller.as_str())?;
                    copy_body(builder, &msg)
                })();
                match built.and_then(|m| local.send(&m).map_err(Into::into)) {
                    Ok(_) => audit.event("signal_ok", caller.clone()),
                    Err(_) => audit.event("signal_error", caller.clone()),
                }
            }
        });
    });
    Ok(Peer { upstream, stop })
}

fn target(message: &Message) -> Result<String> {
    let h = message.header();
    if let Some(name) = h.destination() {
        if NAMES.contains(&name.as_str()) {
            return Ok(name.to_string());
        }
    }
    // Clients may call a resolved unique owner, shared by the bridge's names.
    let path = h.path().map(|v| v.as_str()).unwrap_or("");
    if path.starts_with("/modules/kwallet") {
        return Ok("org.kde.kwalletd6".into());
    }
    if path.starts_with("/org/freedesktop/secrets") {
        return Ok("org.freedesktop.secrets".into());
    }
    if path == "/ksecretd" {
        return Ok("org.kde.ksecretd".into());
    }
    bail!("unmapped wallet object")
}

fn forward(upstream: &blocking::Connection, message: &Message) -> Result<Message> {
    let h = message.header();
    let destination = target(message)?;
    let mut builder = Message::method_call(
        h.path().ok_or_else(|| anyhow!("missing path"))?,
        h.member().ok_or_else(|| anyhow!("missing member"))?,
    )?
    .destination(destination.as_str())?;
    if let Some(iface) = h.interface() {
        builder = builder.interface(iface)?;
    }
    if h.primary()
        .flags()
        .contains(zbus::message::Flags::NoReplyExpected)
    {
        builder = builder.with_flags(zbus::message::Flags::NoReplyExpected)?;
    }
    let outgoing = copy_body(builder, message)?;
    let serial = outgoing.primary_header().serial_num();
    let conn = upstream.inner().clone();
    future::block_on(async {
        let mut replies = MessageStream::from(&conn);
        conn.send(&outgoing).await?;
        if h.primary()
            .flags()
            .contains(zbus::message::Flags::NoReplyExpected)
        {
            return Ok(Message::method_return(&h)?.build(&())?);
        }
        future::or(
            async {
                while let Some(result) = replies.next().await {
                    let reply = result?;
                    if reply.header().reply_serial() == Some(serial) {
                        return Ok(reply);
                    }
                }
                Err(anyhow!("desktop wallet disconnected"))
            },
            async {
                async_io::Timer::after(Duration::from_secs(30)).await;
                Err(anyhow!("desktop wallet timeout"))
            },
        )
        .await
    })
}

fn respond(local: &blocking::Connection, call: &Message, result: Result<Message>) -> Result<bool> {
    let h = call.header();
    if h.primary()
        .flags()
        .contains(zbus::message::Flags::NoReplyExpected)
    {
        return Ok(true);
    }
    let (reply, ok) = match result {
        Ok(reply) => {
            let rh = reply.header();
            let ok = rh.message_type() == Type::MethodReturn;
            let builder = if ok {
                Message::method_return(&h)?
            } else {
                Message::error(
                    &h,
                    rh.error_name()
                        .ok_or_else(|| anyhow!("missing error name"))?,
                )?
            };
            (copy_body(builder, &reply)?, ok)
        }
        // Do not put provider errors or secret-bearing bodies into logs.
        Err(_) => (
            Message::error(&h, "org.freedesktop.DBus.Error.Failed")?
                .build(&"Desktop wallet relay unavailable")?,
            false,
        ),
    };
    local.send(&reply)?;
    Ok(ok)
}

fn run() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    if args.len() != 5 {
        bail!("usage: wallet-bridge PRIVATE_BUS DESKTOP_BUS SEAT_DIR LOG_DIR")
    }
    let private = &args[1];
    let host = &args[2];
    let dir = PathBuf::from(&args[3]);
    let audit = Audit::start(dir.clone(), PathBuf::from(&args[4]))?;
    if private == host {
        bail!("refusing to relay a bus to itself")
    }
    let local = connect(private)?;
    let desktop = connect(host)?;
    let lp = blocking::fdo::DBusProxy::new(&local)?;
    let hp = blocking::fdo::DBusProxy::new(&desktop)?;
    if lp.get_id()? == hp.get_id()? {
        bail!("private and desktop buses are identical")
    }
    // Fail closed if an independent wallet already owns any name; no live takeover.
    for name in NAMES {
        if lp.name_has_owner((*name).try_into()?)? {
            bail!("wallet name already owned: {name}")
        }
    }
    let mut incoming = blocking::MessageIterator::from(&local);
    lp.add_match_rule(
        zbus::MatchRule::builder()
            .msg_type(Type::Signal)
            .sender("org.freedesktop.DBus")?
            .interface("org.freedesktop.DBus")?
            .member("NameOwnerChanged")?
            .build(),
    )?;
    for name in NAMES {
        let reply =
            local.request_name_with_flags(*name, zbus::fdo::RequestNameFlags::DoNotQueue.into())?;
        if reply != zbus::fdo::RequestNameReply::PrimaryOwner {
            bail!("wallet name acquisition failed: {name}");
        }
    }
    audit.event("ready", "desktop_wallet_shared");
    fs::write(dir.join("wallet-bridge.ready"), b"ready\n")?;
    let mut peers = HashMap::<String, Arc<Mutex<Option<Peer>>>>::new();
    let active = Arc::new(AtomicUsize::new(0));
    for received in &mut incoming {
        let call = received.context("private bus receive")?;
        let h = call.header();
        if h.message_type() == Type::Signal {
            if h.member().map(|v| v.as_str()) == Some("NameOwnerChanged") {
                if let Ok((name, _, new_owner)) =
                    call.body().deserialize::<(String, String, String)>()
                {
                    if name.starts_with(':')
                        && new_owner.is_empty()
                        && peers.remove(&name).is_some()
                    {
                        audit.event("client_closed", name);
                    }
                }
            }
            continue;
        }
        if h.message_type() != Type::MethodCall {
            continue;
        }
        let Some(sender) = h.sender() else {
            audit.event("dropped", "missing_sender");
            continue;
        };
        let caller = sender.to_string();
        audit.event("call", caller.clone());
        if target(&call).is_err() || active.load(Ordering::SeqCst) >= MAX_CALLS {
            audit.event("rejected", caller);
            respond(&local, &call, Err(anyhow!("unmapped or busy")))?;
            continue;
        }
        if !peers.contains_key(&caller) {
            if peers.len() >= MAX_CLIENTS {
                audit.event("rejected", caller);
                respond(&local, &call, Err(anyhow!("too many clients")))?;
                continue;
            }
            peers.insert(caller.clone(), Arc::new(Mutex::new(None)));
        }
        let peer_state = peers[&caller].clone();
        let host = host.clone();
        let local = local.clone();
        let audit = audit.clone();
        let active = active.clone();
        active.fetch_add(1, Ordering::SeqCst);
        std::thread::spawn(move || {
            let result = (|| -> Result<Message> {
                // Connection setup is worker work too: a failing desktop bus
                // must not stop unrelated clients or the private-bus receiver.
                let upstream = {
                    let mut state = peer_state
                        .lock()
                        .map_err(|_| anyhow!("peer state poisoned"))?;
                    if state.is_none() {
                        *state = Some(peer(&host, local.clone(), caller.clone(), audit.clone())?);
                        audit.event("client_open", caller.clone());
                    }
                    state.as_ref().unwrap().upstream.clone()
                };
                forward(&upstream, &call)
            })();
            if let Err(error) = &result {
                let event = if error.to_string() == "desktop wallet timeout" {
                    "timeout"
                } else {
                    "upstream_error"
                };
                audit.event(event, caller.clone());
            }
            let event = match respond(&local, &call, result) {
                Ok(true) => "ok",
                Ok(false) => "failed",
                Err(_) => "reply_error",
            };
            audit.event(event, caller);
            active.fetch_sub(1, Ordering::SeqCst);
        });
    }
    audit.event("stopped", "private_bus_closed");
    Ok(())
}
fn main() {
    if let Err(error) = run() {
        eprintln!("wallet-bridge: {error:#}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn body_copy_preserves_binary_nested_values() {
        let bytes = vec![0u8, 255, 0, 128, 42];
        let original = Message::method_call("/org/freedesktop/secrets", "Example")
            .unwrap()
            .destination("org.freedesktop.secrets")
            .unwrap()
            .build(&(vec![bytes.clone()], ("session", 7u32)))
            .unwrap();
        let copy = copy_body(
            Message::method_call("/org/freedesktop/secrets", "Example").unwrap(),
            &original,
        )
        .unwrap();
        let (nested, session): (Vec<Vec<u8>>, (String, u32)) = copy.body().deserialize().unwrap();
        assert_eq!(nested, vec![bytes]);
        assert_eq!(session, ("session".into(), 7));
    }

    #[test]
    fn unique_owner_routes_by_wallet_object_only() {
        let wallet = Message::method_call("/modules/kwalletd6", "isOpen")
            .unwrap()
            .destination(":1.8")
            .unwrap()
            .build(&"kdewallet")
            .unwrap();
        assert_eq!(target(&wallet).unwrap(), "org.kde.kwalletd6");
        let unrelated = Message::method_call("/org/kde/KWin", "something")
            .unwrap()
            .destination(":1.8")
            .unwrap()
            .build(&())
            .unwrap();
        assert!(target(&unrelated).is_err());
    }

    #[test]
    fn body_copy_keeps_fd_indices_alive() {
        use std::io::{Read, Write};
        use std::os::fd::AsFd;
        use std::os::unix::net::UnixStream;
        let (left, mut right) = UnixStream::pair().unwrap();
        let original = Message::method_call("/org/freedesktop/secrets", "Example")
            .unwrap()
            .build(&zbus::zvariant::Fd::from(left.as_fd()))
            .unwrap();
        let copy = copy_body(
            Message::method_return(&original.header()).unwrap(),
            &original,
        )
        .unwrap();
        let copied: zbus::zvariant::OwnedFd = copy.body().deserialize().unwrap();
        drop(original);
        drop(left);
        let mut reader = UnixStream::from(std::os::fd::OwnedFd::from(copied));
        right.write_all(b"ok").unwrap();
        let mut bytes = [0u8; 2];
        reader.read_exact(&mut bytes).unwrap();
        assert_eq!(&bytes, b"ok");
    }

    #[test]
    fn empty_body_copy_remains_empty() {
        let call = Message::method_call("/org/freedesktop/secrets", "Example")
            .unwrap()
            .build(&())
            .unwrap();
        let copy = copy_body(Message::method_return(&call.header()).unwrap(), &call).unwrap();
        assert_eq!(copy.body().deserialize::<()>().unwrap(), ());
    }
}
