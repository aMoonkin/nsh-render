"""Screenshots the web demo through Chrome DevTools and checks it rendered.

Connects to a Chrome started with `--remote-debugging-port`, waits for the
frame counter in the demo's status panel to move past zero, then saves a
screenshot. Exits non-zero when no page, no frames or no status text show
up, so a smoke run cannot pass on a blank page.
"""

import base64
import json
import os
import socket
import struct
import sys
import time
import urllib.request

PORT = int(sys.argv[1])
OUT = sys.argv[2]
WAIT_SECONDS = float(sys.argv[3]) if len(sys.argv) > 3 else 20.0

def page_target():
    deadline = time.time() + 60
    while time.time() < deadline:
        try:
            data = json.load(urllib.request.urlopen(f"http://127.0.0.1:{PORT}/json", timeout=1))
        except Exception:
            time.sleep(0.5)
            continue
        pages = [t for t in data if t.get("type") == "page" and t.get("webSocketDebuggerUrl")]
        if pages:
            return pages[0]["webSocketDebuggerUrl"]
        time.sleep(0.5)
    raise SystemExit("no page target")

class Session:
    def __init__(self, url):
        host_port, path = url.split("//", 1)[1].split("/", 1)
        host, port = host_port.split(":")
        self.sock = socket.create_connection((host, int(port)), timeout=30)
        self.events = []
        key = base64.b64encode(os.urandom(16)).decode()
        self.sock.sendall(
            (
                f"GET /{path} HTTP/1.1\r\nHost: {host_port}\r\nUpgrade: websocket\r\n"
                f"Connection: Upgrade\r\nSec-WebSocket-Key: {key}\r\n"
                "Sec-WebSocket-Version: 13\r\n\r\n"
            ).encode()
        )
        head = b""
        while b"\r\n\r\n" not in head:
            head += self.sock.recv(4096)
        if b"101" not in head.split(b"\r\n")[0]:
            raise SystemExit("websocket handshake failed")

    def send(self, obj):
        payload = json.dumps(obj).encode()
        header = bytearray([0x81])
        if len(payload) < 126:
            header.append(0x80 | len(payload))
        elif len(payload) < 65536:
            header.append(0x80 | 126)
            header += struct.pack(">H", len(payload))
        else:
            header.append(0x80 | 127)
            header += struct.pack(">Q", len(payload))
        mask = os.urandom(4)
        header += mask
        self.sock.sendall(bytes(header) + bytes(b ^ mask[i % 4] for i, b in enumerate(payload)))

    def recv_exact(self, n):
        buf = b""
        while len(buf) < n:
            chunk = self.sock.recv(n - len(buf))
            if not chunk:
                raise EOFError
            buf += chunk
        return buf

    def recv(self):
        first = self.recv_exact(2)
        opcode = first[0] & 0x0F
        length = first[1] & 0x7F
        if length == 126:
            length = struct.unpack(">H", self.recv_exact(2))[0]
        elif length == 127:
            length = struct.unpack(">Q", self.recv_exact(8))[0]
        data = self.recv_exact(length)
        if opcode == 0x8:
            raise EOFError
        return data

    def call(self, ident, method, params=None):
        self.send({"id": ident, "method": method, "params": params or {}})
        while True:
            msg = json.loads(self.recv())
            if msg.get("id") == ident:
                return msg.get("result", {})
            if msg.get("method"):
                self.events.append(msg)

session = Session(page_target())
session.call(1, "Page.enable")
session.call(2, "Runtime.enable")
session.call(3, "Log.enable")

PROBE = """(() => {
  const canvases = [...document.querySelectorAll("canvas")];
  return {
    text: document.body.innerText,
    canvases: canvases.map((c) => {
      let pixels = 0;
      try {
        pixels = c.toDataURL("image/png").length;
      } catch (error) {
        pixels = 0;
      }
      return { width: c.width, height: c.height, id: c.id, pixels };
    }),
  };
})()"""

deadline = time.time() + WAIT_SECONDS
status = ""
while time.time() < deadline:
    time.sleep(1.0)
    result = session.call(4, "Runtime.evaluate", {
        "expression": "document.body.innerText",
        "returnByValue": True,
    })
    status = result.get("result", {}).get("value") or ""
    if "presented /" in status and "WebGPU canvas" in status:
        break

probe = session.call(5, "Runtime.evaluate", {
    "expression": PROBE,
    "returnByValue": True,
}).get("result", {}).get("value") or {}
text = probe.get("text") or status
canvases = probe.get("canvases") or []

shot = session.call(6, "Page.captureScreenshot", {"format": "png"})
open(OUT, "wb").write(base64.b64decode(shot["data"]))


def console_error(event):
    method = event.get("method")
    params = event.get("params", {})
    if method == "Runtime.exceptionThrown":
        return params.get("exceptionDetails", {}).get("text") or "uncaught exception"
    if method == "Log.entryAdded":
        entry = params.get("entry", {})
        if entry.get("level") != "error":
            return None
        # The dev server serves no favicon; a browser's automatic request for
        # one is not an application error.
        if "favicon" in (entry.get("url") or "") or "favicon" in (entry.get("text") or ""):
            return None
        return entry.get("text")
    if method == "Runtime.consoleAPICalled" and params.get("type") == "error":
        args = params.get("args", [])
        return " ".join(
            str(arg.get("value", arg.get("description", ""))) for arg in args
        )
    return None


errors = [error for error in (console_error(e) for e in session.events) if error]
if errors:
    print(f"smoke-web: {len(errors)} console error(s)", file=sys.stderr)
    for error in errors[:10]:
        print(f"smoke-web:   {error}", file=sys.stderr)

lines = [line.strip() for line in text.splitlines()]
flat = " ".join(text.split())
frames_line = next((line for line in lines if "presented /" in line), "")
present = next((line for line in lines if line.startswith("Present ·")), "")
mode = frames_line or status[:80]
frame_count = 0
for token in frames_line.split():
    if token.isdigit():
        frame_count = int(token)
        break
print(f"smoke-web: {mode}")
print(f"smoke-web: {present}")
print(
    "smoke-web: canvases "
    f"{[(c['width'], c['height'], c['pixels']) for c in canvases]}"
)

failed = []
if not frames_line:
    failed.append("no frame counter in the status panel")
elif frame_count <= 0:
    failed.append("the frame counter never moved")
if "WebGPU canvas" not in present:
    failed.append("the presenter did not report a WebGPU canvas")
if "readback 0 B" not in flat:
    failed.append("the statistics did not report zero presentation readback")
if "MSAA 4×" not in text:
    failed.append("the granted target did not report 4× MSAA")
if len(canvases) < 2:
    failed.append(f"expected two viewport canvases, found {len(canvases)}")
if any(c["width"] == 0 or c["height"] == 0 for c in canvases):
    failed.append("a viewport canvas has a zero physical dimension")
if any(c["pixels"] < 1000 for c in canvases):
    failed.append("a viewport canvas holds no rendered pixels")
if errors:
    failed.append(f"{len(errors)} console error(s)")
if failed:
    for why in failed:
        print(f"smoke-web: FAIL: {why}", file=sys.stderr)
    raise SystemExit(1)
print(f"smoke-web: saved {OUT}")
