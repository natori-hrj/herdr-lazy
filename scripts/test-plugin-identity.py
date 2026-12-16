#!/usr/bin/env python3
"""Exercise Manage through a Unix PTY with a replaceable Herdr inventory."""

from contextlib import contextmanager
import json
import os
from pathlib import Path
import pty
import select
import subprocess
import sys
import tempfile
import termios
import time


@contextmanager
def manage(binary, root, discovery=False, list_override=None):
    inventory = root / "inventory"
    calls = root / "calls"
    config = root / "config.toml"
    config.write_text("# initial\n")
    legacy = root / ".config/herdr-lazy/plugins.list"
    if not discovery:
        legacy.parent.mkdir(parents=True, exist_ok=True)
        legacy.write_text("example/legacy\n")
    herdr = root / "herdr"
    herdr.write_text("""#!/bin/sh
case "$*" in
    --version) echo 'herdr 0.9.5' ;;
    'plugin config-dir herdr-lazy') /bin/cat location ;;
    'plugin list --json') /bin/cat inventory ;;
    *) printf '%s\\n' "$*" >> calls
       if [ -f next-inventory ]; then /bin/mv next-inventory inventory; fi
       echo "response $(/usr/bin/wc -l < calls)" ;;
esac
""")
    herdr.chmod(0o700)
    calls.touch()

    def replace(*records):
        inventory.write_text(json.dumps({"result": {"plugins": records}}))

    env = dict(HOME=str(root), PATH=str(root), HERDR_BIN_PATH=str(herdr),
               HERDR_LAZY_CONFIG_PATH=str(config), TERM="xterm-256color")
    if not discovery:
        env["HERDR_PLUGIN_CONFIG_DIR"] = str(root)
    if list_override:
        env["HERDR_LAZY_LIST"] = str(list_override)
    master, slave = pty.openpty()
    termios.tcsetwinsize(slave, (32, 100))
    proc = subprocess.Popen(
        [binary, "manage"], stdin=slave, stdout=slave, stderr=slave, cwd=root,
        env=env,
    )
    os.close(slave)

    def expect(keys, marker):
        os.write(master, keys)
        deadline = time.monotonic() + 5
        output = b""
        while marker not in output:
            remaining = deadline - time.monotonic()
            if remaining <= 0 or not select.select([master], [], [], remaining)[0]:
                raise AssertionError((keys, marker, calls.read_text(), output[-500:]))
            output += os.read(master, 65536)
        return output

    def check(*expected):
        assert calls.read_text().splitlines() == list(expected), calls.read_text()

    try:
        yield expect, check, replace, master
        os.write(master, b"\x03")
        assert proc.wait(timeout=5) == 0
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait()
        os.close(master)


def exercise(binary, root):
    config = root / "config.toml"
    legacy = root / ".config/herdr-lazy/plugins.list"
    inventory = root / "inventory"
    original = dict(plugin_id="demo", name="Demo", source={"kind": "local"},
                    plugin_root="/fixture/first", enabled=True,
                    actions=[dict(id="run", title="Run job", command=["demo"])],
                    panes=[dict(id="panel", title="Open panel")])

    inventory.write_text(json.dumps({"result": {"plugins": [original]}}))
    action = "plugin action invoke run --plugin demo"
    pane = "plugin pane open --plugin demo --entrypoint panel"
    log = "plugin log list --plugin demo --limit 100"
    other = dict(original, plugin_root="/fixture/second")
    with manage(binary, root) as (expect, check, replace, master):
        expect(b"", b"demo")
        expect(b"Gl", b"Run job")
        replace(other)
        expect(b"\r", b"not confirmed")
        expect(b"L", b"not confirmed")
        check()
        replace(original, other)
        expect(b"\r", b"not confirmed")
        inventory.write_text("unreadable inventory")
        expect(b"\r", b"not confirmed")
        replace(dict(original, actions=[dict(id="run", title="Run job", command=["other"])]))
        expect(b"\r", b"not confirmed")
        check()
        replace(original)
        expect(b"bk", b"write it")
        replace(other)
        expect(b"y", b"not confirmed")
        assert config.read_text() == "# initial\n"
        assert not (root / "config.toml.herdr-lazy-backup").exists()
        check()
        replace(original)
        expect(b"p", b"Plugin provenance")
        expect(b"\rLbkp", b"Run job")
        check()
        expect(b"\r", b"ran demo.run")
        expect(b"j", b"> Pane")
        replace(other)
        expect(b"\r", b"not confirmed")
        check(action)
        replace(original)
        expect(b"\r", b"opened panel")
        expect(b"L", b"response 3")
        expect(b"r", b"response 4")
        replace(other)
        expect(b"r", b"not confirmed")
        check(action, pane, log, log)
        replace(original)
        expect(b"bz", b"write it")
        expect(b"y", b"bound prefix+shift+z")
        check(action, pane, log, log, "server reload-config")
        assert 'command = "herdr plugin pane open --plugin demo --entrypoint panel"' in config.read_text()
        assert not (root / "plugins.list").exists()
        assert legacy.read_text() == "example/legacy\n"
        # The listed GitHub path must preserve the same dispatch after pagination
        # and a resize, regardless of the number of wrapped lock facts (#150).
        sha = "0123456789abcdef0123456789abcdef01234567"
        source = dict(kind="github", owner="example", repo="demo",
                      installed_unix_ms=123, resolved_commit=sha)
        managed = dict(original, source=source, panes=[])
        replace(managed)
        bundle = root / "plugins.list"
        bundle.write_text("example/demo@stable\n")
        for matching in (False, True):
            if matching:
                (root / "plugins.lock").write_text(f"example/demo@{sha}\n")
            termios.tcsetwinsize(master, (12, 50))
            expect(b"\x12", b"example/demo@stable")
            expect(b"l", b"Run job")
            for _ in range(3):
                expect(b"\x1b[6~", b"Esc Back")
            termios.tcsetwinsize(master, (32, 50))
            expect(b"", b"> Action")
            expect(b"\r", b"ran demo.run")
        check(action, pane, log, log, "server reload-config", action, action)
        termios.tcsetwinsize(master, (32, 100))
        expect(b"p", b"Registry revision matches lock")
        expect(b"p", b"Run job")
        replace(dict(managed, source=dict(source, installed_unix_ms=124)))
        expect(b"\r", b"not confirmed")
        replace(managed)
        bundle.write_bytes(b"\xff")
        expect(b"\r", b"not confirmed")
        check(action, pane, log, log, "server reload-config", action, action)


def exercise_lists(binary, root, scenario):
    current = root / "current"
    current.mkdir()
    location = root / "location"
    location.write_text(str(current) + "\n")
    legacy = root / ".config/herdr-lazy/plugins.list"
    legacy.parent.mkdir(parents=True, exist_ok=True)
    bundle = current / "plugins.list"

    def installed(name):
        return dict(plugin_id=name, name=name, enabled=True,
                    source=dict(kind="github", owner="org", repo=name,
                                installed_unix_ms=123, resolved_commit="a" * 40))

    plugins = [installed("alpha"), installed("beta")]
    if scenario == "legacy":
        plugins = [installed("beta")]
        legacy.write_text("org/beta@v1\n")
    elif scenario == "incomplete":
        plugins = [dict(plugin_id="demo", name="Demo", source={"kind": "local"},
                        actions=[dict(id="run", title="Run job")])]
        bundle.touch()
    else:
        bundle.write_text("org/alpha\n")
        legacy.write_text("org/beta\n")
    (root / "inventory").write_text(json.dumps({"result": {"plugins": plugins}}))
    if scenario == "extras":
        bundle.write_text("RMARGANTI/herdr-pluck@v1\nDEVASHISH2203/herdr-worktrunk@v1\n")
    override = bundle if scenario == "settings-override" else None
    with manage(binary, root, discovery=True, list_override=override) as (expect, check, replace, _):
        if scenario in ("settings", "settings-override"):
            expect(b"", b"org/alpha")
            marker = current / "auto-sync"
            old_marker = legacy.parent / "auto-sync"
            marker.touch()
            old_marker.touch()
            location.unlink()
            expect(b"\x12", b"re-read your list" if override else b"Cannot read plugin list")
            expect(b"A", b"could not change auto-sync")
            location.write_text(str(current) + "\n")
            expect(b"Tj\r", b"Could not save theme")
            expect(b"\x1b", b"org/alpha")
            assert marker.exists() and old_marker.exists()
            assert not (legacy.parent / "theme").exists()
            assert not (current / "theme").exists()
            expect(b"\x12", b"re-read your list")
            location.write_text(str(legacy.parent) + "\n")
            expect(b"A", b"could not change auto-sync")
            location.write_text(str(current) + "\n")
            expect(b"A", b"auto-sync off")
            expect(b"Tj\r", b"Theme saved")
            assert not marker.exists() and old_marker.exists()
            assert (current / "theme").is_file() and not (legacy.parent / "theme").exists()
            check()
        elif scenario == "adopt":
            expect(b"", b"org/alpha")
            expect(b"f", b"read it")
            bundle.write_text("org/beta\n")
            expect(b"\r", b"Esc then Ctrl+R")
            expect(b"\x1b", b"org/alpha")
            expect(b"\x12", b"org/beta")
            check()
        elif scenario == "extras":
            original = bundle.read_text()
            expect(b"", b"RMARGANTI")
            expect(b"e", b"opt-in picks")
            expect(b"\r", b"already in your list")
            assert bundle.read_text() == original
            expect(b"U", b"press any key")
            check()
            expect(b" ", b"RMARGANTI")
        elif scenario == "mid-batch":
            expect(b"", b"org/alpha")
            changed = dict(installed("other"), plugin_id="beta")
            (root / "next-inventory").write_text(json.dumps({"result": {"plugins": [changed]}}))
            expect(b" j x", b"uninstalled 1")
            check("plugin uninstall alpha")
        elif scenario == "lifecycle":
            expect(b"", b"org/alpha")
            alpha, beta = plugins
            other = dict(installed("other"), plugin_id="alpha")
            replace(other, beta)
            for key in (b"x", b"D"):
                expect(key, b"not confirmed")
            replace(alpha, alpha)
            expect(b"x", b"not confirmed")
            (root / "inventory").write_text("unreadable")
            expect(b"D", b"not confirmed")
            # Even the first, unchanged row must be left alone on a stale batch.
            replace(alpha, dict(beta, source=dict(beta["source"], installed_unix_ms=124)))
            expect(b" j x", b"not confirmed")
            expect(b"D", b"not confirmed")
            check()
            replace(alpha, beta)
            expect(b"D", b"disabled 2")
            expected = ["plugin disable alpha", "plugin disable beta"]
            check(*expected)
            disabled = dict(alpha, enabled=False)
            replace(disabled, beta)
            expect(b"\x12g", b"re-read your list")
            replace(dict(other, enabled=False), beta)
            expect(b"E", b"not confirmed")
            check(*expected)
            replace(disabled, beta)
            expect(b"E", b"enabled 1")
            expect(b"x", b"uninstalled 1")
            check(*expected, "plugin enable alpha", "plugin uninstall alpha")
        elif scenario == "legacy":
            expect(b"", b"org/beta")
            assert not bundle.exists()
            frame = expect(b"a", b"org/beta")
            assert not bundle.exists(), bundle.read_text()
            assert b"org/beta@v1" in frame
            expect(b"U", b"press any key")
            check()
            assert bundle.read_text() == legacy.read_text() == "org/beta@v1\n"
            expect(b" ", b"org/beta@v1")
        elif scenario == "incomplete":
            expect(b"", b"demo")
            details = expect(b"l", b"p Provenance")
            for hint in [b"Enter Run", b"b Bind", b"L Logs", b"Binding preview"]:
                assert hint not in details, hint
            assert b"Run job" in details
            for key in (b"\r", b"b", b"L"):
                expect(key, b"installation identity")
            expect(b"p", b"Plugin provenance")
            check()
        else:
            expect(b"", b"org/alpha")
            if scenario == "failure":
                location.unlink()
            else:
                location.write_text(str(legacy.parent) + "\n")
            expect(b"L", b"not confirmed")
            expect(b"X", b"Cannot read plugin list" if scenario == "failure" else b"Plugin list changed")
            check()
            location.write_text(str(current) + "\n")
            expect(b"X", b"press any key")
            check("plugin uninstall beta")
            assert not legacy.with_name("plugins.lock").exists()
            expect(b" ", b"org/alpha")


if __name__ == "__main__":
    binary = Path(sys.argv[1]).resolve()
    with tempfile.TemporaryDirectory() as temp:
        exercise(binary, Path(temp))
    for case in ("failure", "switch", "legacy", "incomplete",
                 "settings", "settings-override", "adopt", "extras", "lifecycle", "mid-batch"):
        with tempfile.TemporaryDirectory() as temp:
            exercise_lists(binary, Path(temp), case)
    print("Manage identity checks passed")
