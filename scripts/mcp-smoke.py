import base64
import json
import os
import queue
import struct
import subprocess
import sys
import threading
import time

mode = sys.argv[1] if sys.argv[1] in ("--desktop", "--large") else ""
desktop = mode == "--desktop"
large = mode == "--large"
cli = sys.argv[2:] if mode else sys.argv[1:]
LIMIT = 3 << 20


def jpeg_size(data):
    at = 2
    while data[:2] == b"\xff\xd8" and at + 9 <= len(data):
        marker, length = data[at + 1], int.from_bytes(data[at + 2:at + 4], "big")
        if marker in (0xC0, 0xC1, 0xC2):
            height, width = struct.unpack(">HH", data[at + 5:at + 9])
            return width, height
        at += 2 + length
    return None


def picture_of(shot):
    picture = next((item for item in shot.get("content", []) if item["type"] == "image"), None)
    described = next((json.loads(item["text"]) for item in shot.get("content", []) if item["type"] == "text" and not shot.get("isError")), {})
    return picture, described
image = os.environ.get("KUMOBA_SMOKE_IMAGE", "test")
server = subprocess.Popen(
    [*cli, "mcp"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True, bufsize=1
)
lines = queue.Queue()
threading.Thread(target=lambda: [lines.put(line) for line in server.stdout], daemon=True).start()
meta = {
    "io.modelcontextprotocol/protocolVersion": "2026-07-28",
    "io.modelcontextprotocol/clientCapabilities": {},
}
created = []
seen = set()
counter = 0


def fail(name, detail):
    print(f"FAIL mcp {name}: {detail}", file=sys.stderr)
    for sandbox in created:
        send({"jsonrpc": "2.0", "id": "cleanup", "method": "tools/call",
              "params": {"name": "delete", "arguments": {"id": sandbox}}})
        read("cleanup", 60)
    server.kill()
    sys.exit(1)


def check(name, ok, detail=""):
    if not ok:
        fail(name, detail)
    print(f"ok   mcp {name}")


def send(message):
    line = json.dumps(message)
    if "\n" in line:
        fail("framing", line)
    server.stdin.write(line + "\n")
    server.stdin.flush()


def read(wanted, timeout):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        try:
            reply = json.loads(lines.get(timeout=max(0.0, deadline - time.monotonic())))
        except queue.Empty:
            break
        seen.add(json.dumps(reply.get("id")))
        if reply.get("id") == wanted:
            return reply
    return None


def rpc(method, params=None, modern=False, timeout=120):
    global counter
    counter += 1
    message = {"jsonrpc": "2.0", "id": counter, "method": method}
    if params is not None or modern:
        message["params"] = dict(params or {}, **({"_meta": meta} if modern else {}))
    send(message)
    reply = read(counter, timeout)
    if reply is None:
        fail(method, "no reply")
    return reply


def call(name, arguments, modern=False, timeout=120):
    reply = rpc("tools/call", {"name": name, "arguments": arguments}, modern, timeout)
    if "result" not in reply:
        fail(name, json.dumps(reply))
    return reply["result"]


def value(result):
    if result.get("isError"):
        fail("tool error", result["content"][0]["text"])
    return json.loads(result["content"][0]["text"])


init = rpc("initialize", {"protocolVersion": "2025-11-25", "capabilities": {},
                          "clientInfo": {"name": "mcp-smoke", "version": "1"}})["result"]
check("initialize", init["protocolVersion"] == "2025-11-25" and init["serverInfo"]["name"] == "kumoba", init)
send({"jsonrpc": "2.0", "method": "notifications/initialized"})
check("ping", rpc("ping")["result"] == {})
discover = rpc("server/discover", {}, modern=True)["result"]
check("discover", discover["supportedVersions"][0] == "2026-07-28" and discover["resultType"] == "complete", discover)
listed = rpc("tools/list")["result"]["tools"]
names = {tool["name"] for tool in listed}
check("tools-list", {"exec", "read-file", "write-file", "screenshot", "create", "delete"} <= names, sorted(names))
check("tools-left-out", not names & {"shell", "export", "import", "commands"}, sorted(names))
check("unknown-tool", rpc("tools/call", {"name": "nope", "arguments": {}})["error"]["code"] == -32602)

if large:
    sandbox = os.environ["KUMOBA_SANDBOX"]
    shot = call("screenshot", {"settle": True})
    picture, described = picture_of(shot)
    check("large-jpeg", picture is not None and picture["mimeType"] == "image/jpeg", str(shot)[:400])
    data = base64.b64decode(picture["data"])
    check("large-full-size", jpeg_size(data) == (2560, 1600), jpeg_size(data))
    check("large-under-limit", len(data) <= LIMIT, len(data))
    check("large-described", described.get("format") == "jpeg" and (described["width"], described["height"], described["bytes"]) == (2560, 1600, len(data)), described)
    check("large-note", "JPEG at quality" in described.get("note", ""), described)
    print(f"large screenshot: {described['note']}; the JPEG is {len(data)} bytes", flush=True)
    chosen = call("screenshot", {"format": "png"})
    check("large-png-chosen", chosen.get("isError") is True and "more than the 3 MiB" in chosen["content"][0]["text"], str(chosen)[:400])
    asked = call("screenshot", {"format": "jpeg", "quality": 40})
    picture, described = picture_of(asked)
    check("large-jpeg-asked", picture is not None and picture["mimeType"] == "image/jpeg" and "note" not in described, described)
elif desktop:
    sandbox = os.environ["KUMOBA_SANDBOX"]
    shot = call("screenshot", {"settle": True})
    picture = next((item for item in shot["content"] if item["type"] == "image"), None)
    check("screenshot-image", picture is not None and picture["mimeType"] == "image/png", shot)
    png = base64.b64decode(picture["data"])
    size = struct.unpack(">II", png[16:24]) if png[:8] == b"\x89PNG\r\n\x1a\n" else None
    check("screenshot-png", size == (1024, 768), size)
    described = json.loads(next(item for item in shot["content"] if item["type"] == "text")["text"])
    check("screenshot-size", (described["width"], described["height"], described["bytes"]) == (1024, 768, len(png)), described)
    tree = call("ui-tree", {"limit": 500})
    check("ui-tree", not tree.get("isError") and " at " in tree["content"][0]["text"], tree)
    check("hover", value(call("hover", {"x": 10, "y": 10}))["x"] == 10)
else:
    sandbox = value(call("create", {"image": image, "memoryMib": 512, "start": True}))["id"]
    created.append(sandbox)
    check("create", value(call("get", {"id": sandbox}))["state"] == "started")
    ran = value(call("exec", {"id": sandbox, "user": "kumoba",
                              "argv": ["sh", "-c", "echo out; echo err >&2; exit 7"]}))
    check("exec", ran == {"exitCode": 7, "stdout": "out\n", "stderr": "err\n"}, ran)
    check("write-file", not call("write-file", {"id": sandbox, "path": "/tmp/mcp.txt", "content": "payload\n"}).get("isError"))
    read_back = call("read-file", {"id": sandbox, "path": "/tmp/mcp.txt"})
    check("read-file", read_back["content"] == [{"type": "text", "text": "payload\n"}], read_back)
    missing = call("get", {"id": "no-such-sandbox"})
    text = missing["content"][0]["text"]
    check("tool-error", missing.get("isError") is True and text.startswith("kumoba: ") and "[not_found]" in text and "\nhint: " in text, text)
    modern = call("list-files", {"id": sandbox, "path": "/tmp"}, modern=True)
    check("modern-call", modern["resultType"] == "complete" and "mcp.txt" in modern["content"][0]["text"], modern)
    send({"jsonrpc": "2.0", "id": "slow", "method": "tools/call",
          "params": {"name": "exec", "arguments": {"id": sandbox, "argv": ["sleep", "30"]}}})
    time.sleep(1)
    send({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": "slow"}})
    check("ping-during-call", rpc("ping", timeout=10)["result"] == {})
    read("never", 3)
    check("cancelled-call-gets-no-reply", json.dumps("slow") not in seen, sorted(seen))
    check("delete", value(call("delete", {"id": sandbox})) == {"deleted": True})
    created.remove(sandbox)

server.stdin.close()
try:
    code = server.wait(timeout=20)
except subprocess.TimeoutExpired:
    fail("exit", "still running after stdin closed")
check("exit", code == 0, code)
print("MCP_SMOKE_PASS")
