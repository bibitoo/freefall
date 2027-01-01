"""OpenAI-compatible bridge to WorkBuddy's hy4.1-flash model endpoint.

Reads the session credentials from the environment (never writes them to disk)
and exposes POST /v1/chat/completions for Freefall's openai-compatible provider.
Binds to all interfaces by default so LAN clients can reach it; set
WORKBUDDY_HY_BRIDGE_HOST=127.0.0.1 to restrict to localhost, and set
WORKBUDDY_HY_BRIDGE_TOKEN to require a Bearer token from callers.
"""

from __future__ import annotations

import json
import os
import sys
import urllib.error
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

HOST = os.environ.get("WORKBUDDY_HY_BRIDGE_HOST", "0.0.0.0")
PORT = int(os.environ.get("WORKBUDDY_HY_BRIDGE_PORT", "8766"))
CLIENT_TOKEN = os.environ.get("WORKBUDDY_HY_BRIDGE_TOKEN", "")
UPSTREAM = os.environ.get("WORKBUDDY_VLM_CHAT_URL", "")
TOKEN = os.environ.get("WORKBUDDY_VLM_AUTH_TOKEN", "")
CONTEXT = os.environ.get("WORKBUDDY_VLM_CONTEXT", "")
MODEL = "hy4.1-flash"


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, fmt, *args):
        sys.stderr.write("[bridge] " + (fmt % args) + "\n")

    def _json(self, status: int, obj: dict) -> None:
        body = json.dumps(obj).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def _authorized(self) -> bool:
        if not CLIENT_TOKEN:
            return True
        return self.headers.get("Authorization") == f"Bearer {CLIENT_TOKEN}"

    def do_GET(self) -> None:
        if not self._authorized():
            self._json(401, {"error": {"message": "unauthorized"}})
            return
        if self.path in ("/health", "/v1/health"):
            self._json(200, {"ok": bool(UPSTREAM and TOKEN and CONTEXT), "model": MODEL})
        elif self.path in ("/v1/models", "/models"):
            self._json(200, {"object": "list", "data": [{"id": MODEL, "object": "model"}]})
        else:
            self._json(404, {"error": {"message": "not_found"}})

    def do_POST(self) -> None:
        if not self._authorized():
            self._json(401, {"error": {"message": "unauthorized"}})
            return
        if self.path not in ("/v1/chat/completions", "/chat/completions"):
            self._json(404, {"error": {"message": "not_found"}})
            return
        if not (UPSTREAM and TOKEN and CONTEXT):
            self._json(503, {"error": {"message": "WorkBuddy VLM session env is missing"}})
            return
        try:
            length = int(self.headers.get("Content-Length", "0"))
            payload = json.loads(self.rfile.read(length)) if length else {}
        except (ValueError, json.JSONDecodeError):
            self._json(400, {"error": {"message": "invalid JSON body"}})
            return

        payload["stream"] = True
        payload.setdefault("model", MODEL)
        # hy4.1-flash spends its whole token budget on reasoning_content unless
        # thinking is disabled; Freefall reads only delta.content.
        payload["reasoning_effort"] = "none"

        req = urllib.request.Request(
            UPSTREAM,
            data=json.dumps(payload).encode("utf-8"),
            headers={
                "Content-Type": "application/json",
                "Authorization": f"Bearer {TOKEN}",
                "x-workbuddy-mcp-context": CONTEXT,
            },
            method="POST",
        )
        try:
            upstream = urllib.request.urlopen(req, timeout=180)
        except urllib.error.HTTPError as exc:
            self._json(exc.code, {"error": {"message": exc.read(1000).decode("utf-8", "replace")}})
            return
        except Exception as exc:
            self._json(502, {"error": {"message": f"upstream unreachable: {type(exc).__name__}"}})
            return

        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Cache-Control", "no-cache")
        self.send_header("Connection", "close")
        self.end_headers()
        saw_done = False
        try:
            with upstream:
                for raw in upstream:
                    line = raw.decode("utf-8", "replace")
                    if line.startswith("data:") and line[5:].strip() == "[DONE]":
                        saw_done = True
                    self.wfile.write(line.encode("utf-8"))
                    self.wfile.flush()
            if not saw_done:
                self.wfile.write(b"data: [DONE]\n\n")
                self.wfile.flush()
        except (BrokenPipeError, ConnectionResetError):
            pass


if __name__ == "__main__":
    if not (UPSTREAM and TOKEN and CONTEXT):
        sys.exit("missing WORKBUDDY_VLM_CHAT_URL / WORKBUDDY_VLM_AUTH_TOKEN / WORKBUDDY_VLM_CONTEXT")
    server = ThreadingHTTPServer((HOST, PORT), Handler)
    print(f"workbuddy-hy bridge listening on {HOST}:{PORT} (model={MODEL}, auth={'on' if CLIENT_TOKEN else 'off'})", flush=True)
    server.serve_forever()
