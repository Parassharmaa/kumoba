"""Exercise two independent KVM hosts, the fleet API and the move command."""

import base64
import http.client
import json
import os
import secrets
import socket
import subprocess
import tempfile
import time
from contextlib import ExitStack
from pathlib import Path


class Api(http.client.HTTPConnection):
    def __init__(self, path, token):
        super().__init__("localhost", timeout=180)
        self.path = path
        self.token = token

    def connect(self):
        self.sock = socket.socket(socket.AF_UNIX)
        self.sock.settimeout(self.timeout)
        self.sock.connect(str(self.path))

    def call(self, method, path, data=None, status=200):
        headers = {"authorization": "Bearer " + self.token.read_text().strip()}
        self.request(
            method, path, json.dumps(data) if data is not None else None, headers
        )
        response = self.getresponse()
        raw = response.read()
        body = (
            [json.loads(line) for line in raw.splitlines()]
            if path.endswith("/exec")
            else json.loads(raw)
        )
        self.close()
        assert response.status == status, (method, path, response.status, body)
        return body

    def guest(self, sandbox, command):
        result = self.call(
            "POST",
            f"/v1/sandboxes/{sandbox}/exec",
            {"argv": ["/bin/sh", "-ec", command], "timeoutMs": 10000},
        )
        assert result[-1].get("exitCode") == 0, result
        return (
            b"".join(
                base64.b64decode(e["data"]) for e in result if e["type"] == "stdout"
            )
            .decode()
            .strip()
        )


def launch(stack, path, env, *args):
    process = subprocess.Popen([".local/bin/kumobad", *args], env=env)

    def stop():
        process.terminate()
        process.wait(timeout=60)

    stack.callback(stop)
    for _ in range(200):
        assert process.poll() is None, args
        if path.is_socket():
            return
        time.sleep(0.05)
    raise TimeoutError(path)


def test(stack, root):
    keys = root / "keys"
    keys.mkdir()
    sock = root / "fleet.sock"
    token = root / "fleet/token"
    env = dict(
        os.environ,
        KUMOBA_HOME=str(root),
        KUMOBA_FLEET_SOCKET=str(sock),
        KUMOBA_FLEET_TRANSFER_DIR=str(keys),
        KUMOBA_FLEET_POLL_MS="100",
    )

    def fleet(*args):
        return json.loads(
            subprocess.check_output([".local/bin/kumobad", "fleet", *args], env=env)
        )

    for name in ("alpha", "beta"):
        state = root / name
        state.mkdir(mode=0o700)
        (state / "host-id").write_text(name)
        key = keys / name
        key.write_text(secrets.token_hex(32))
        key.chmod(0o600)
        api = Api(root / (name + ".sock"), root / (name + ".token"))
        api.token.write_text(secrets.token_hex(32))
        api.token.chmod(0o600)
        launch(
            stack,
            api.path,
            dict(
                env,
                KUMOBAD_STATE_DIR=str(state),
                KUMOBAD_SOCKET=str(api.path),
                KUMOBAD_TOKEN_FILE=str(api.token),
                KUMOBAD_TRANSFER_TOKEN_FILE=str(key),
                KUMOBAD_WORKER=str(Path(".local/bin/kumoba-worker").resolve()),
                KUMOBAD_IMAGES=f"test={Path('.local/test-x86_64.raw').resolve()}",
                KUMOBAD_HOST_LABELS="zone=" + name,
                KUMOBAD_MAX_RUNNING="1",
            ),
        )
        # These probes are rejected from headers alone. A separate body write
        # could race with the server closing the connection after its reply.
        api.call("POST", "/internal/memory/receive", status=403)
        assert (
            fleet("add", "--url", f"unix://{api.path}", "--token-file", str(api.token))[
                "added"
            ]
            == name
        )
    launch(stack, sock, env, "fleet")
    api = Api(sock, token)
    api.call("POST", "/internal/memory/receive", status=404)
    parent = api.call(
        "POST",
        "/v1/sandboxes",
        {
            "image": "test",
            "cpu": 1,
            "memoryMib": 512,
            "autoHibernateMinutes": 30,
            "start": True,
            "labels": {"team": "a"},
            "network": {"mode": "blocked"},
            "placement": {"zone": "alpha"},
        },
    )["id"]
    assert parent.startswith("alpha.")
    base = "/v1/sandboxes/" + parent
    pid = api.guest(
        parent,
        """
        mkdir /mnt/ram
        mount -t tmpfs ram /mnt/ram
        echo parent > /mnt/ram/marker
        echo disk > /root/check
        echo 0123456789abcdef0123456789abcdef > /etc/machine-id
        setsid sh -c 'echo $$ > /mnt/ram/pid; i=0; while :; do i=$((i+1)); echo $i > /mnt/ram/next; mv /mnt/ram/next /mnt/ram/i; sleep 0.1; done' </dev/null >/dev/null 2>&1 &
        sleep 1
        cat /mnt/ram/pid
    """,
    )
    assert pid.isdigit()
    alive = f"kill -0 {pid}; cat /mnt/ram/i"
    before = int(api.guest(parent, alive))
    api.call("POST", base + "/fork", {"host": "beta", "count": 2}, 429)
    child = api.call(
        "POST", base + "/fork", {"host": "beta", "labels": {"child": "yes"}}
    )["sandboxes"][0]
    assert child["id"].startswith("beta.") and child["forkedFrom"] == parent
    assert child["autoHibernateMinutes"] == 30
    assert child["labels"] == {"team": "a", "child": "yes"}
    assert child["network"]["mode"] == "blocked"
    assert api.guest(child["id"], "cat /mnt/ram/marker /root/check") == "parent\ndisk"
    assert (
        api.guest(child["id"], "cat /etc/machine-id")
        != "0123456789abcdef0123456789abcdef"
    )
    assert int(api.guest(child["id"], "sleep 1; " + alive)) > before
    api.guest(child["id"], "echo changed > /mnt/ram/marker; echo child > /root/check")
    assert api.guest(parent, "cat /mnt/ram/marker /root/check") == "parent\ndisk"
    api.call("DELETE", "/v1/sandboxes/" + child["id"])
    before = int(api.guest(parent, alive))
    assert api.call("POST", base + "/hibernate")["hibernated"]
    api.call("GET", base + "/export", status=400)
    # A damaged checkpoint must neither create a cold copy nor delete the source.
    manifest = (
        root / "alpha/runtime/sandboxes" / parent.split(".")[1] / "memory/manifest.json"
    )
    saved = manifest.read_bytes()
    manifest.write_bytes(b"{}")
    assert subprocess.run(
        [".local/bin/kumobad", "fleet", "move", parent, "beta"], env=env, check=False
    ).returncode
    assert api.call("GET", base)["hibernated"]
    manifest.write_bytes(saved)
    moved = fleet("move", parent)["to"]
    assert moved.startswith("beta.")
    api.call("GET", base, status=404)
    dest = "/v1/sandboxes/" + moved
    assert api.call("GET", dest)["autoHibernateMinutes"] == 30
    assert api.call("GET", dest)["hibernated"]
    # The first resume must fail closed, even when the fallback disk is bootable.
    memory = root / "beta/runtime/sandboxes" / moved.split(".")[1] / "memory/memory.img"
    backup = memory.with_suffix(".saved")
    memory.rename(backup)
    memory.write_bytes(b"short")
    api.call("POST", dest + "/resume", status=400)
    assert api.call("GET", dest)["hibernated"]
    backup.replace(memory)
    api.call("POST", dest + "/resume")
    assert int(api.guest(moved, "sleep 1; " + alive)) > before
    assert api.guest(moved, "cat /mnt/ram/marker /root/check /etc/machine-id") == (
        "parent\ndisk\n0123456789abcdef0123456789abcdef"
    )
    api.call("DELETE", dest)
    print("ok   fleet fork and hibernated move preserve running processes")


with tempfile.TemporaryDirectory() as directory, ExitStack() as processes:
    test(processes, Path(directory))
