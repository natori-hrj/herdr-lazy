#!/usr/bin/env python3
"""Exercise Manage through a Unix PTY with a replaceable Herdr inventory."""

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


def exercise(binary, root):
    inventory = root / "inventory"
    calls = root / "calls"
    config = root / "config.toml"
    config.write_text("# initial\n")
    legacy = root / ".config/herdr-lazy/plugins.list"
    legacy.parent.mkdir(parents=True)
    legacy.write_text("example/legacy\n")
    herdr = root / "herdr"
    herdr.write_text("""#!/bin/sh
case "$*" in
    --version) echo 'herdr 0.9.5' ;;
    'plugin list --json') /bin/cat inventory ;;
    *) printf '%s\\n' "$*" >> calls; echo "response $(/usr/bin/wc -l < calls)" ;;
esac
""")
    herdr.chmod(0o700)
    calls.touch()
    original = dict(plugin_id="demo", name="Demo", source={"kind": "local"},
                    plugin_root="/fixture/first", enabled=True,
                    actions=[dict(id="run", title="Run job", command=["demo"])],
                    panes=[dict(id="panel", title="Open panel")])

    def replace(*records):
        inventory.write_text(json.dumps({"result": {"plugins": records}}))

    replace(original)
    master, slave = pty.openpty()
    termios.tcsetwinsize(slave, (32, 100))
    proc = subprocess.Popen(
        [binary, "manage"], stdin=slave, stdout=slave, stderr=slave, cwd=root,
        env=dict(HOME=str(root), PATH=str(root), HERDR_BIN_PATH=str(herdr),
                 HERDR_PLUGIN_CONFIG_DIR=str(root), HERDR_LAZY_CONFIG_PATH=str(config),
                 TERM="xterm-256color"),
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

    def check(*expected):
        assert calls.read_text().splitlines() == list(expected), calls.read_text()

    action = "plugin action invoke run --plugin demo"
    pane = "plugin pane open --plugin demo --entrypoint panel"
    log = "plugin log list --plugin demo --limit 100"
    other = dict(original, plugin_root="/fixture/second")
    try:
        expect(b"", b"demo")
        expect(b"l", b"Run job")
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
        os.write(master, b"\x03")
        assert proc.wait(timeout=5) == 0
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait()
        os.close(master)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as temp:
        exercise(Path(sys.argv[1]).resolve(), Path(temp))
    print("Manage identity checks passed")
