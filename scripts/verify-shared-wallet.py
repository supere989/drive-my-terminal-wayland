#!/usr/bin/env python3
"""Live same-user acceptance: two private seats, one desktop vault, no secret output.
Requires the desktop wallet already unlocked; creates and deletes one temporary item.
"""
import concurrent.futures
import json
import os
from pathlib import Path
import secrets
import subprocess
import sys
import uuid

import dbus
from dbus.mainloop.glib import DBusGMainLoop
from gi.repository import GLib

DBusGMainLoop(set_as_default=True)
CLI = sys.argv[1] if len(sys.argv) > 1 else "input-director"
BASE = "/org/freedesktop/secrets"
RUNTIME = Path(os.environ["XDG_RUNTIME_DIR"])
host = dbus.bus.BusConnection("unix:path=" + str(RUNTIME / "bus"))


def iface(bus, path, name):
    return dbus.Interface(bus.get_object("org.freedesktop.secrets", path), name)


def session(bus):
    return iface(bus, BASE, "org.freedesktop.Secret.Service").OpenSession(
        "plain", dbus.String("", variant_level=1))[1]


def command(*args):
    return subprocess.run([CLI, *args], check=True, capture_output=True, text=True)


assert not bool(iface(host, BASE + "/collection/kdewallet",
    "org.freedesktop.DBus.Properties").Get("org.freedesktop.Secret.Collection", "Locked")), "Unlock desktop vault first"
names = ["wallet-test-" + uuid.uuid4().hex[:10] for _ in range(2)]
started, buses, signals, item, host_session = [], [], [], None, None
native_api, native_handle, native_folder = None, None, None
native_value = secrets.token_hex(32)
native_app = "kwallet-query"  # existing same-user wallet client permission
try:
    parent_pid = int(dbus.Interface(host.get_object("org.freedesktop.DBus",
        "/org/freedesktop/DBus"), "org.freedesktop.DBus").GetConnectionUnixProcessID("org.kde.KWin"))
    for name in names:
        command("session", "start", name, "--size", "800x600")
        started.append(name)
        bus = dbus.bus.BusConnection("unix:path=" + str(RUNTIME / "input-director" / name / "bus"))
        buses.append(bus)
        iface(bus, BASE + "/collection/kdewallet", "org.freedesktop.DBus.Properties").Get(
            "org.freedesktop.Secret.Collection", "Locked")
        bus.add_signal_receiver(lambda path, seat=name: signals.append(seat),
            signal_name="ItemCreated", dbus_interface="org.freedesktop.Secret.Collection",
            path=BASE + "/collection/kdewallet")
        manager = dbus.Interface(bus.get_object("org.freedesktop.DBus",
            "/org/freedesktop/DBus"), "org.freedesktop.DBus")
        private_pid = int(manager.GetConnectionUnixProcessID("org.kde.KWin"))
        state = json.loads((RUNTIME / "input-director" / name / "session.json").read_text())
        assert private_pid == state["kwin"]["pid"] and private_pid != parent_pid
        assert int(manager.GetConnectionUnixProcessID("org.freedesktop.secrets")) == state["wallet_bridge"]["pid"]
    native_api = dbus.Interface(host.get_object("org.kde.kwalletd6",
        "/modules/kwalletd6"), "org.kde.KWallet")
    native_handle = native_api.open("kdewallet", dbus.Int64(0), native_app, timeout=5)
    assert native_handle >= 0
    native_folder = "input-director-bridge-test-" + uuid.uuid4().hex
    assert native_api.createFolder(native_handle, native_folder, native_app)
    assert native_api.writePassword(native_handle, native_folder, "fixture",
        native_value, native_app) == 0
    host_session = session(host)
    value = secrets.token_bytes(32)
    properties = dbus.Dictionary({
        "org.freedesktop.Secret.Item.Label": dbus.String("input-director temporary bridge test"),
        "org.freedesktop.Secret.Item.Attributes": dbus.Dictionary(
            {"input-director-test": str(uuid.uuid4())}, signature="ss")}, signature="sv")
    secret = dbus.Struct((host_session, dbus.ByteArray(b""), dbus.ByteArray(value),
        "application/octet-stream"), signature="oayays")
    item, prompt = iface(host, BASE + "/collection/kdewallet",
        "org.freedesktop.Secret.Collection").CreateItem(properties, secret, False)
    assert str(prompt) == "/", "Unexpected credential creation prompt"

    def verify(bus):
        native = dbus.Interface(bus.get_object("org.kde.kwalletd6",
            "/modules/kwalletd6"), "org.kde.KWallet")
        handle = native.open("kdewallet", dbus.Int64(0), native_app, timeout=5)
        assert handle >= 0
        assert str(native.readPassword(handle, native_folder, "fixture", native_app,
            timeout=5)) == native_value, "Native KWallet credential mismatch"
        own = session(bus)
        try:
            result = iface(bus, item, "org.freedesktop.Secret.Item").GetSecret(own)
            assert bytes(result[2]) == value, "Credential mismatch"
            try:
                iface(bus, item, "org.freedesktop.Secret.Item").GetSecret(host_session)
            except dbus.DBusException:
                pass
            else:
                raise AssertionError("Cross-caller session incorrectly accepted")
        finally:
            iface(bus, own, "org.freedesktop.Secret.Session").Close()

    with concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
        list(pool.map(verify, buses))
    loop = GLib.MainLoop()
    GLib.timeout_add(1000, lambda: (loop.quit(), False)[1])
    loop.run()
    assert all(name in signals for name in names), "Wallet signals did not reach both seats"
    print("PASS: two seats read native KWallet and Secret Service credentials concurrently without a password")
    print("PASS: caller session ownership enforced; wallet signals reached both seats")
    print("PASS: private compositors remain distinct from the desktop")
finally:
    if native_folder is not None:
        assert native_api.removeFolder(native_handle, native_folder, native_app)
    if item is not None:
        deletion_prompt = iface(host, item, "org.freedesktop.Secret.Item").Delete()
        assert str(deletion_prompt) == "/"
        remaining = iface(host, BASE + "/collection/kdewallet",
            "org.freedesktop.DBus.Properties").Get("org.freedesktop.Secret.Collection", "Items")
        assert item not in remaining, "Temporary item still present"
    if host_session is not None:
        iface(host, host_session, "org.freedesktop.Secret.Session").Close()
    for bus in buses:
        bus.close()
    for name in reversed(started):
        command("session", "stop", name)
        assert not (RUNTIME / "input-director" / name).exists()
    print("Temporary credential and test seats removed")
