#!/usr/bin/env python3
"""freefall_hub.py —— 真人对话 App ⇄ Windows 上 freefall 的直达网关（v2：常驻会话）。

链路（Windows 电脑上跑本脚本；brain 常驻，客户端也常驻）：

    真人对话 App（直达模式）
        │  POST /v1/direct/submit  {"text": "打开记事本", "spoken": true}
        │  GET  /v1/direct/events?since=N&wait=15   （长轮询拿事件）
        │  GET  /v1/direct/screen.jpg               （电脑当前画面，来自 brain 控制口 observe）
        ▼
    freefall_hub.py  ← 本文件，只用标准库
        │  stdin  /spoken <原话> · /stop
        │  stdout 每行一个 JSON 事件（say / say.partial / task.updated / commands / label / error）
        ▼
    freefall-windows.exe --listen（常驻一条 WS 会话，见 freefall 仓库 clients/ 的 --listen 补丁）
        │  截图 / UIA / SendInput ──WebSocket──▶ freefall serve（brain，常驻）
        ▼
    freefall brain（127.0.0.1:8765，会话内 TASK_HISTORY / queue_next / 停词）

为什么不再是「一请求起一个进程」：
  · 常驻会话让多轮上下文/指代（「把它最大化」）生效（freefall 的会话内历史 / 排队）；
  · 用户后面补话（又说了一句）**不再丢弃重发**：上一句已提交，可能已执行；
    新的一句照常 `/spoken` 发出，brain 忙时自动排队（queue_next），前一个做完接着跑；
    要「改口」用 {"interrupt": true}：先 /stop 再提交；
  · 事件以 JSON 行流出 → App 能逐句播报 + 上屏 + 显示操作/画面。

用法（Windows）：
    python freefall_hub.py --client "C:\\Program Files\\Freefall\\bin\\freefall-windows.exe" \\
        --mode background --token 你的口令

默认行为（v3）：`--mode background` 且不传 `--private` 时，客户端以 `--allow-any`
启动——连接后**不会自动打开任何程序**，可以操作屏幕上的任何程序，但内置的
Windows 系统应用禁止列表（设置/控制面板/任务管理器/注册表/终端/管理控制台/
Windows 安全中心/凭据，以及默认含资源管理器/开始菜单/任务栏这类桌面外壳）
既不会被截图看到，也不会被操作。用 `--block-app NAME` 追加禁止项，
`--allow-app NAME` 移除默认项，`--allow-shell` 放开桌面外壳一组。
该模式下脑发来的 `open "程序名"` 会按名字解析并启动已安装的程序（内置常用应用
别名、App Paths、System32/Windows、WindowsApps 执行别名、PATH、开始菜单快捷方式），
命中禁止列表的名字（含中文别名，如「任务管理器」）一律拒绝（blocked_app），
找不到返回 open_not_found；启动的程序同样不受禁止列表通过快捷方式绕过。
旧用法 `--private notepad` 仍兼容（固定只操作该应用；该应用没开时客户端会把它打开）。

App 设置：直达后端 = http://<Windows-IP>:8000，口令 = --token。
（还需在 App 设置里开「只响应主人」与声纹：直达模式沿用同一套主人判定。）

兼容旧接口：POST /v1/chat/completions 仍可用（OpenAI 兼容，SSE）——
把一句话交给电脑，并把 say/notes 事件当 delta 流回去；断开连接不会掐掉电脑上的任务。
"""

from __future__ import annotations

import argparse
import hmac
import json
import os
import queue
import re
import select
import socket
import subprocess
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

# ---------------------------------------------------------------- 配置（main 里覆盖）

HUB_TOKEN = os.environ.get("FREEFALL_HUB_TOKEN", "")
HUB_MODEL = "freefall"
CLIENT_EXE = os.environ.get("FREEFALL_CLIENT_EXE", "freefall-windows.exe")
BRAIN_URL = os.environ.get("FREEFALL_BRAIN_URL", "ws://127.0.0.1:8765/v1/session")
BRAIN_PORT = 8765
CLIENT_MODE = "background"      # dry-run | guide | background（drive 客户端直接拒绝）
PRIVATE_APP = ""                # 空串 = --allow-any：可操作任何程序（除禁止列表）
SECONDS = 150.0                 # 单任务的 --seconds 预算
STRIP_SPEAKER = False
CLIENT_EXTRA: list[str] = []    # 额外传给客户端的参数（本地联调用 --client-extra "--fake"）
AUTO_CONFIRM = False            # True: 客户端 --approve-confirmations，确认请求自动答 yes

# 禁止列表：这些程序（.exe 名，忽略大小写）不会被截图看到、不会被操作，
# 也不会被自动启动。默认包含 Windows 系统应用；--allow-shell 放开外壳一组，
# --allow-app 移除某一项，--block-app 追加。
DEFAULT_BLOCK_APPS = (
    # 系统设置 / 管理控制台
    "SystemSettings",          # 设置
    "control",                 # 控制面板
    "taskmgr",                 # 任务管理器
    "regedit",                 # 注册表编辑器
    "mmc",                     # 管理控制台（services.msc / diskmgmt.msc / eventvwr.msc 等）
    "eventvwr", "diskmgmt", "gpedit", "secpol", "lusrmgr", "perfmon", "resmon", "msinfo32", "services",
    # 安全 / 凭据
    "credentialuibroker",      # Windows 凭据提示
    "securityhealthhost", "securityhealthsystray", "smartscreen",  # Windows 安全中心
    # 终端与脚本宿主
    "cmd", "powershell", "pwsh", "windowsterminal", "conhost",
    "wscript", "cscript", "mshta", "rundll32", "regsvr32",
)
# 桌面外壳（资源管理器/任务栏/桌面、开始菜单、搜索、通知中心、锁屏）：默认也禁；
# 需要点任务栏/开始菜单打开新程序时用 --allow-shell 放开这一组。
SHELL_APPS = (
    "explorer", "StartMenuExperienceHost", "SearchHost", "SearchApp",
    "ShellExperienceHost", "LockApp",
)
BLOCK_APPS: list[str] = []      # main 里按默认 + 参数覆盖后填入


def _norm_app(name: str) -> str:
    """exe 名归一化：去路径、去 .exe、小写。"""
    base = str(name).strip().replace("\\", "/").rsplit("/", 1)[-1].lower()
    return base[:-4] if base.endswith(".exe") else base


def compose_block_apps(extra=(), allow=(), allow_shell: bool = False) -> list[str]:
    """默认系统应用禁止列表（含桌面外壳，除非 allow_shell）− allow + extra，去重保序。"""
    allowed = {_norm_app(x) for x in allow}
    if allow_shell:
        allowed |= {_norm_app(x) for x in SHELL_APPS}
    base = list(DEFAULT_BLOCK_APPS) + ([] if allow_shell else list(SHELL_APPS))
    out, seen = [], set()
    for name in base + list(extra):
        key = _norm_app(name)
        if key and key not in seen and key not in allowed:
            seen.add(key)
            out.append(key)
    return out

_SPEAKER = re.compile(r"^\s*[^：:]{1,16}[：:]\s*")
_KEEP_EVENTS = 500              # 事件环缓存：太多时截断（长轮询只关心增量）
MAX_RESTARTS = 5                # 连续启动失败上限：到顶就熔断，防止无限拉起客户端/目标应用
RESPAWN_BASE = 1.0              # 退避起点（秒）
RESPAWN_CAP = 30.0              # 退避上限（秒）
READY_WAIT = 25.0               # 客户端找/开目标应用最多等 OPEN_WAIT=20s，留余量


def log(msg: str) -> None:
    sys.stderr.write(f"[hub] {msg}\n")
    sys.stderr.flush()


# ---------------------------------------------------------------- 常驻客户端（freefall-windows --listen）

class Bridge:
    """freefall-windows --listen：一条常驻会话；stdin 给指令，stdout 收事件。"""

    def __init__(self):
        self.lock = threading.Lock()
        self.cond = threading.Condition(self.lock)
        self.proc: subprocess.Popen | None = None
        self.ready = False
        self.session = None
        self.events: list[dict] = []
        self.seq = 0
        self.label = ""
        self.tasks: dict[str, dict] = {}
        self._partial = ""          # say.partial 累计文本（brain 给的是"目前全文"）
        self._restarts = 0
        self._fail = 0              # 连续未就绪次数（看门狗退避 + state 里可见）
        self._stopping = False
        self._watcher: threading.Thread | None = None
        self.stdout_tail: list[str] = []

    # ---- 生命周期
    def command(self) -> list[str]:
        cmd = [CLIENT_EXE, "--brain", BRAIN_URL, "--listen",
               "--mode", CLIENT_MODE, "--yes", "--seconds", str(int(SECONDS))]
        if CLIENT_MODE == "background":
            if PRIVATE_APP:
                # 兼容旧用法：固定只操作一个应用（不传 --allow-any）。
                cmd += ["--private", PRIVATE_APP]
            else:
                # 默认：可操作任何程序，但禁止列表里的应用既不看也不碰。
                cmd.append("--allow-any")
                for name in BLOCK_APPS:
                    cmd += ["--block-app", name]
        elif PRIVATE_APP:
            cmd += ["--private", PRIVATE_APP]
        if AUTO_CONFIRM:
            # 无头运行没有 UI 应答确认：brain 的 confirm.request 会被默认拒绝
            # （坐标点击等"必须确认"的动作全部停摆）。打开后自动答 yes。
            cmd.append("--approve-confirmations")
        cmd += CLIENT_EXTRA
        return cmd

    def start(self) -> None:
        """拉起客户端 + （只起一个）看门狗线程；看门狗是唯一的重拉者。

        早先的写法是"每次客户端退出就新起一个重启线程"：客户端启动即退出时线程会雪崩
        （实测 restarts 冲到 3550，网关被拖垮、/health 都超时）。现在只有一个看门狗，
        退避 1→10s，失败次数和客户端最后几行输出都打出来、也放进 /v1/direct/state。
        """
        self._stopping = False
        self._spawn_client()
        if self._watcher is None or not self._watcher.is_alive():
            self._watcher = threading.Thread(target=self._watch, daemon=True)
            self._watcher.start()

    def _spawn_client(self) -> None:
        with self.lock:
            self.ready = False
            self.session = None
            self._partial = ""
        self.stdout_tail = []
        try:
            self.proc = subprocess.Popen(
                self.command(),
                stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                text=True, encoding="utf-8", errors="replace", bufsize=1,
            )
        except OSError as exc:
            log(f"启动客户端失败: {exc}")
            self.proc = None
            return
        log(f"客户端已拉起 pid={self.proc.pid}: {' '.join(self.command())}")
        threading.Thread(target=self._read_loop, args=(self.proc,), daemon=True).start()

    def _read_loop(self, proc: subprocess.Popen) -> None:
        try:
            for line in proc.stdout:
                line = line.rstrip("\r\n")
                if not line:
                    continue
                if line.startswith("{"):
                    try:
                        ev = json.loads(line)
                    except json.JSONDecodeError:
                        self._raw_line(line)
                        continue
                    self._on_event(ev)
                else:
                    self._raw_line(line)
        finally:
            code = proc.poll()
            log(f"客户端退出 code={code}；最后输出: "
                + " | ".join(self.stdout_tail[-4:])[:400])
            with self.lock:
                if proc is self.proc:
                    self.ready = False
                    self._notify_ev_locked({"ev": "bridge.exited", "code": code})

    def _raw_line(self, line: str) -> None:
        self.stdout_tail.append(line)
        del self.stdout_tail[:-40]
        if line.startswith("session ") and self.session is None:
            self.session = line.split()[1] if len(line.split()) > 1 else None

    def _watch(self) -> None:
        """唯一的重拉者：客户端不在（退出 / 起不来）才重拉，退避 1→10s。"""
        while not self._stopping:
            time.sleep(0.5)
            p = self.proc
            if p is not None and p.poll() is None:
                if self.ready:
                    self._fail = 0
                continue
            if self._stopping:
                break
            self._fail += 1
            self._restarts += 1
            delay = min(10.0, 1.0 + self._fail)
            log(f"客户端不在（连续第 {self._fail} 次），{delay:.0f}s 后重拉；"
                "最后输出: " + " | ".join(self.stdout_tail[-3:])[:300])
            left = delay
            while left > 0 and not self._stopping:
                time.sleep(min(0.5, left))
                left -= 0.5
            if self._stopping:
                break
            self._spawn_client()
            # 给新客户端最多 20s 变 ready（brain 冷启动可能要几秒）
            t0 = time.monotonic()
            while not self._stopping and time.monotonic() - t0 < 20 and not self.ready:
                if self.proc is not None and self.proc.poll() is not None:
                    break
                time.sleep(0.25)

    def stop_client(self) -> None:
        self._stopping = True
        with self.lock:
            self.ready = False
            self.cond.notify_all()

    # ---- 事件
    def _on_event(self, ev: dict) -> None:
        kind = ev.get("ev")
        with self.lock:
            if kind == "listen.ready":
                self.ready = True
                self.session = ev.get("session") or self.session
                self._notify_ev_locked({"ev": "bridge.ready", "session": self.session})
                return
            if kind == "say.partial":
                text = str(ev.get("text") or "")
                withdrawn = bool(ev.get("withdrawn"))
                if withdrawn:
                    self._partial = ""
                    self._notify_ev_locked({"ev": "say.partial", "delta": "", "withdrawn": True})
                else:
                    prev = self._partial
                    delta = text[len(prev):] if text.startswith(prev) else text
                    self._partial = text
                    self._notify_ev_locked({"ev": "say.partial", "delta": delta, "text": text})
                return
            if kind == "say":
                self._partial = ""
                self._notify_ev_locked({"ev": "say", "text": str(ev.get("text") or "")})
                return
            if kind == "task.updated":
                tid = str(ev.get("task_id"))
                state = str(ev.get("state") or "")
                notes = ev.get("notes") or []
                if isinstance(notes, str):
                    notes = [notes]
                self.tasks[tid] = {"task_id": tid, "state": state,
                                   "title": ev.get("title"), "notes": notes}
                if state == "active":
                    self._partial = ""
                self._notify_ev_locked({"ev": "task.updated", "task_id": tid, "state": state,
                                        "title": ev.get("title"), "notes": notes})
                return
            if kind == "label":
                self.label = str(ev.get("label") or "")
                self._notify_ev_locked({"ev": "label", "label": self.label})
                return
            if kind == "commands":
                self._notify_ev_locked({"ev": "commands",
                                        "lines": [str(x) for x in (ev.get("lines") or [])]})
                return
            if kind == "error":
                self._notify_ev_locked({"ev": "error", "code": ev.get("code"),
                                        "message": ev.get("message")})
                return
            if kind == "confirm.request":
                self._notify_ev_locked({"ev": "confirm.request", "summary": ev.get("summary"),
                                        "approved": ev.get("approved")})
                return
            # 其余事件原样转发
            self._notify_ev_locked(dict(ev))

    def _notify_ev_locked(self, ev: dict) -> None:
        """调用方已持锁：编号、入环、唤醒长轮询。"""
        self.seq += 1
        ev = dict(ev)
        ev["seq"] = self.seq
        ev["t"] = round(time.time(), 3)
        self.events.append(ev)
        if len(self.events) > _KEEP_EVENTS:
            del self.events[: len(self.events) - _KEEP_EVENTS]
        self.cond.notify_all()

    def events_since(self, since: int, wait: float) -> tuple[list[dict], int]:
        deadline = time.monotonic() + max(0.0, wait)
        with self.cond:
            if since > self.seq:
                since = self.seq      # 网关重启过：把 App 的水位拉回当前尾，避免长轮询卡死
            while True:
                todo = [e for e in self.events if e["seq"] > since]
                if todo or time.monotonic() >= deadline:
                    nxt = max(since, todo[-1]["seq"] if todo else self.seq)
                    return todo, nxt
                self.cond.wait(timeout=min(1.0, max(0.05, deadline - time.monotonic())))

    # ---- 指令
    def write_line(self, line: str) -> bool:
        line = " ".join(str(line).splitlines()).strip()
        if not line:
            return False
        with self.lock:
            proc = self.proc
            ready = self.ready
        if proc is None or proc.poll() is not None or not ready:
            log("客户端不在线，指令没发出去")
            return False
        try:
            proc.stdin.write(line + "\n")
            proc.stdin.flush()
            return True
        except (BrokenPipeError, OSError) as exc:
            log(f"写 stdin 失败: {exc}")
            return False

    def submit(self, text: str, spoken: bool = True) -> bool:
        text = " ".join(str(text).splitlines()).strip()
        if STRIP_SPEAKER:
            text = _SPEAKER.sub("", text, count=1).strip()
        if not text:
            return False
        if text.startswith("/"):
            # 不让用户原话被当成控制行
            return self.write_line("/text " + text)
        if spoken:
            return self.write_line("/spoken " + text)
        return self.write_line("/text " + text)

    def stop(self) -> bool:
        return self.write_line("/stop")

    def state(self) -> dict:
        with self.lock:
            return {
                "ready": self.ready,
                "session": self.session,
                "label": self.label,
                "tasks": list(self.tasks.values())[-8:],
                "pid": self.proc.pid if self.proc else None,
                "restarts": self._restarts,
                "consecutive_fail": self._fail,
                "last_output": self.stdout_tail[-4:],
                "seq": self.seq,
                "scope": f"private:{PRIVATE_APP}" if PRIVATE_APP else "any",
                "blocked": list(BLOCK_APPS),
            }


BRIDGE = Bridge()


# ---------------------------------------------------------------- brain 控制端口（拿画面 observe）

class Control:
    """freefall brain 的本机控制口：observe（当前画面 JPEG + 状态）。"""

    @staticmethod
    def _endpoint() -> tuple[str, str | int]:
        path = Path.home() / ".freefall" / f"control-{BRAIN_PORT}.json"
        sock = Path.home() / ".freefall" / f"control-{BRAIN_PORT}.sock"
        if sock.exists():
            return ("unix", str(sock))
        if path.exists():
            try:
                ep = json.loads(path.read_text(encoding="utf-8"))
                return ("tcp", (int(ep["port"]), str(ep.get("token", ""))))
            except (ValueError, KeyError, OSError):
                pass
        return ("none", "")

    @classmethod
    def call(cls, op: str, timeout: float = 12.0, **args) -> dict:
        kind, ep = cls._endpoint()
        if kind == "none":
            raise RuntimeError("找不到 brain 控制端口（freefall serve 没在跑？）")
        req = dict(op=op, **args)
        if kind == "unix":
            s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            s.settimeout(timeout)
            s.connect(ep)
        else:
            port, token = ep  # type: ignore[misc]
            s = socket.create_connection(("127.0.0.1", port), timeout=timeout)
            s.settimeout(timeout)
            req["token"] = token
        try:
            s.sendall(json.dumps(req).encode("utf-8") + b"\n")
            buf = b""
            while not buf.endswith(b"\n"):
                chunk = s.recv(65536)
                if not chunk:
                    break
                buf += chunk
        finally:
            s.close()
        resp = json.loads(buf.decode("utf-8", "replace") or "{}")
        if resp.get("offline"):
            raise RuntimeError("brain 上没有连接的会话（客户端没起来？）")
        if "error" in resp:
            raise RuntimeError(str(resp["error"]))
        return resp.get("value") or {}


# ---------------------------------------------------------------- HTTP

def last_user_text(messages) -> str:
    for m in reversed(messages or []):
        if isinstance(m, dict) and m.get("role") == "user":
            content = m.get("content")
            if isinstance(content, list):
                content = "".join(p.get("text", "") for p in content if isinstance(p, dict))
            text = str(content or "").strip()
            if STRIP_SPEAKER:
                text = _SPEAKER.sub("", text, count=1)
            return text
    return ""


def is_asr_polish(messages, body) -> bool:
    if body.get("stream"):
        return False
    msgs = messages or []
    if len(msgs) == 2 and isinstance(msgs[0], dict) and msgs[0].get("role") == "system":
        content = msgs[0].get("content")
        text = content if isinstance(content, str) else ""
        if "语音识别的后处理器" in text:
            return True
    return False


def usage_of(prompt_text: str, reply: str) -> dict:
    p = max(1, len(prompt_text) // 2)
    c = max(1, len(reply) // 2)
    return {"prompt_tokens": p, "completion_tokens": c, "total_tokens": p + c}


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.0"
    server_version = "freefall-hub/2.0"

    def log_message(self, fmt, *args):
        sys.stderr.write("[hub] " + (fmt % args) + "\n")

    # ---- 小工具
    def _auth_ok(self) -> bool:
        if not HUB_TOKEN:
            return True
        got = self.headers.get("Authorization", "")
        if hmac.compare_digest(got.encode(), ("Bearer " + HUB_TOKEN).encode()):
            return True
        self._json(401, {"error": {"message": "unauthorized"}})
        return False

    def _json(self, code: int, obj: dict):
        body = json.dumps(obj, ensure_ascii=False).encode("utf-8")
        self.send_response(code)
        self.send_header("Content-Type", "application/json; charset=utf-8")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def _bytes(self, code: int, ctype: str, data: bytes):
        self.send_response(code)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def _query(self) -> tuple[str, dict]:
        path, _, qs = self.path.partition("?")
        q = {}
        for part in qs.split("&"):
            if not part:
                continue
            k, _, v = part.partition("=")
            q[k] = v
        return path.rstrip("/"), q

    def _peer_gone(self) -> bool:
        try:
            readable, _, _ = select.select([self.connection], [], [], 0)
            if not readable:
                return False
            return self.connection.recv(1, socket.MSG_PEEK) == b""
        except OSError:
            return True

    # ---- GET
    def do_GET(self):
        path, q = self._query()
        if not self._auth_ok():
            return
        if path == "/v1/models":
            self._json(200, {"object": "list", "data": [
                {"id": HUB_MODEL, "object": "model", "owned_by": "freefall"}]})
        elif path in ("", "/health"):
            st = BRIDGE.state()
            self._json(200 if st["ready"] else 503, {"ok": st["ready"], **st})
        elif path == "/v1/direct/state":
            self._json(200, BRIDGE.state())
        elif path == "/v1/direct/events":
            try:
                since = int(q.get("since", "0"))
            except ValueError:
                since = 0
            try:
                wait = float(q.get("wait", "15"))
            except ValueError:
                wait = 15.0
            events, nxt = BRIDGE.events_since(since, min(max(wait, 0.0), 30.0))
            self._json(200, {"events": events, "next": nxt})
        elif path == "/v1/direct/screen.jpg":
            try:
                data = Control.call("observe")
                jpeg = data.get("jpeg") or ""
                import base64
                raw = base64.b64decode(jpeg) if isinstance(jpeg, str) else jpeg
                if not raw:
                    raise RuntimeError("observe 没给画面")
                self._bytes(200, "image/jpeg", raw)
            except Exception as exc:  # noqa: BLE001
                self._json(503, {"error": {"message": f"no screen: {exc}"}})
        else:
            self._json(404, {"error": {"message": "not found"}})

    # ---- POST
    def do_POST(self):
        path, _ = self._query()
        if path not in ("/v1/direct/submit", "/v1/direct/stop",
                        "/v1/chat/completions", "/chat/completions"):
            self._json(404, {"error": {"message": "not found"}})
            return
        if not self._auth_ok():
            return
        try:
            n = int(self.headers.get("Content-Length") or 0)
            body = json.loads(self.rfile.read(n).decode("utf-8")) if n else {}
        except Exception as exc:  # noqa: BLE001
            self._json(400, {"error": {"message": f"bad json: {exc}"}})
            return

        if path == "/v1/direct/submit":
            text = str(body.get("text") or "").strip()
            if not text:
                self._json(400, {"error": {"message": "empty text"}})
                return
            spoken = body.get("spoken", True) is not False
            if body.get("interrupt") is True:
                BRIDGE.stop()
                time.sleep(0.15)
            ok = BRIDGE.submit(text, spoken=spoken)
            self._json(200 if ok else 503, {"ok": ok, "text": text})
            return

        if path == "/v1/direct/stop":
            ok = BRIDGE.stop()
            self._json(200 if ok else 503, {"ok": ok})
            return

        # ---- OpenAI 兼容层（旧 App / 普通对话模式也能用）
        messages = body.get("messages") or []
        text = last_user_text(messages)
        if not text:
            self._json(400, {"error": {"message": "empty instruction"}})
            return
        if is_asr_polish(messages, body):
            reply = str(messages[-1].get("content") or "")
            self._json(200, {
                "id": "chatcmpl-freefall-polish", "object": "chat.completion",
                "created": int(time.time()), "model": HUB_MODEL,
                "choices": [{"index": 0, "message": {"role": "assistant", "content": reply},
                             "finish_reason": "stop"}],
                "usage": usage_of(text, reply),
            })
            return
        if not body.get("stream"):
            reply = self._run_one(text)
            self._json(200, {
                "id": "chatcmpl-freefall", "object": "chat.completion",
                "created": int(time.time()), "model": HUB_MODEL,
                "choices": [{"index": 0, "message": {"role": "assistant", "content": reply},
                             "finish_reason": "stop"}],
                "usage": usage_of(text, reply),
            })
            return
        self._stream_one(text, bool((body.get("stream_options") or {}).get("include_usage")))

    # ---- chat/completions 兼容实现：把 say/notes 当 delta 流回去
    def _wait_done(self, since: int, text: str, timeout: float, tick=None) -> tuple[str, bool]:
        """等这句指令对应的任务到终态；返回 (拼好的回复, 是否超时)。"""
        parts: list[str] = []
        end = time.monotonic() + timeout
        last = time.monotonic()
        while time.monotonic() < end:
            events, since = BRIDGE.events_since(since, 0.5)
            for e in events:
                if e.get("ev") == "say.partial":
                    d = e.get("delta") or ""
                    if d:
                        parts.append(d)
                elif e.get("ev") == "say":
                    # say 是整句（可能前面 partial 已发过一半）：以 say 为准替换尾部
                    parts = [e.get("text") or ""]
                elif e.get("ev") == "task.updated" and e.get("state") == "done":
                    notes = e.get("notes") or []
                    if notes:
                        parts = [str(notes[-1])]
                    return "".join(parts).strip() or "已完成", False
                elif e.get("ev") == "task.updated" and e.get("state") == "stopped":
                    return "".join(parts).strip() or "被停掉了", False
                elif e.get("ev") == "error":
                    parts.append("出错：" + str(e.get("message") or ""))
            if tick is not None:
                try:
                    tick()
                except Exception:  # noqa: BLE001
                    break
            if time.monotonic() - last > 2.0:
                last = time.monotonic()
                if tick is not None:
                    try:
                        tick(keepalive=True)
                    except Exception:  # noqa: BLE001
                        break
        return "".join(parts).strip() or "已提交（任务仍在跑）", True

    def _run_one(self, text: str) -> str:
        with BRIDGE.lock:
            since = BRIDGE.seq
        if not BRIDGE.submit(text, spoken=True):
            return "电脑上的 freefall 客户端不在线"
        reply, _ = self._wait_done(since, text, min(SECONDS, 120.0) + 5)
        return reply

    def _stream_one(self, text: str, include_usage: bool):
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream; charset=utf-8")
        self.send_header("Cache-Control", "no-cache")
        self.end_headers()

        def sse(piece: str, done: bool = False, *, finish_reason=None, usage=None):
            if done:
                self.wfile.write(b"data: [DONE]\n\n")
            else:
                chunk = {
                    "id": "chatcmpl-freefall", "object": "chat.completion.chunk", "model": HUB_MODEL,
                    "created": int(time.time()),
                    "choices": [{"index": 0, "delta": {"content": piece} if piece else {},
                                 "finish_reason": finish_reason}],
                }
                if usage is not None:
                    chunk["usage"] = usage
                self.wfile.write(("data: " + json.dumps(chunk, ensure_ascii=False) + "\n\n").encode("utf-8"))
            self.wfile.flush()

        def tick(keepalive: bool = False):
            if self._peer_gone():
                raise ConnectionAbortedError("客户端已断开")
            if keepalive:
                self.wfile.write(b": keepalive\n\n")
                self.wfile.flush()

        with BRIDGE.lock:
            since = BRIDGE.seq
        if not BRIDGE.submit(text, spoken=True):
            try:
                sse("电脑上的 freefall 客户端不在线")
                sse("", finish_reason="stop")
                sse("", done=True)
            except Exception:  # noqa: BLE001
                pass
            return
        try:
            reply, _ = self._wait_done(since, text, min(SECONDS, 120.0) + 5, tick=tick)
        except ConnectionAbortedError:
            return      # 断开不掐任务：电脑上的事照常跑完（补话也不会丢）
        except Exception as exc:  # noqa: BLE001
            reply = f"设备端执行失败：{exc}"
        try:
            sse(reply)
            sse("", finish_reason="stop")
            if include_usage:
                sse("", usage=usage_of(text, reply))
            sse("", done=True)
        except Exception:  # noqa: BLE001
            pass


def main(argv=None) -> int:
    global HUB_TOKEN, CLIENT_EXE, BRAIN_URL, BRAIN_PORT
    global CLIENT_MODE, PRIVATE_APP, SECONDS, STRIP_SPEAKER, CLIENT_EXTRA, BLOCK_APPS, AUTO_CONFIRM
    ap = argparse.ArgumentParser(description="freefall → 直达网关（常驻 --listen 会话）")
    ap.add_argument("--host", default="0.0.0.0")
    ap.add_argument("--port", type=int, default=8000)
    ap.add_argument("--token", default=HUB_TOKEN, help="App 的访问口令；留空表示不鉴权")
    ap.add_argument("--client", default=CLIENT_EXE, help="freefall-windows.exe 的路径")
    ap.add_argument("--brain-url", default=BRAIN_URL)
    ap.add_argument("--brain-port", type=int, default=BRAIN_PORT, help="控制端口（observe 取画面）用的端口")
    ap.add_argument("--mode", default=CLIENT_MODE, choices=["dry-run", "guide", "background"])
    ap.add_argument("--private", default=PRIVATE_APP,
                    help="固定只操作这一个应用（旧用法）；留空=可操作任何程序（除禁止列表）")
    ap.add_argument("--block-app", action="append", default=[], metavar="NAME",
                    help="追加到禁止列表的 exe 名（可重复）")
    ap.add_argument("--allow-app", action="append", default=[], metavar="NAME",
                    help="从默认禁止列表里移除某个应用（可重复）")
    ap.add_argument("--allow-shell", action="store_true",
                    help="不禁止桌面外壳（explorer/任务栏/开始菜单/搜索），"
                         "需要点头脑打开新程序时用；默认禁止")
    ap.add_argument("--seconds", type=float, default=SECONDS)
    ap.add_argument("--strip-speaker", action="store_true", help="去掉 App 加的「说话人：」前缀")
    ap.add_argument("--auto-confirm", action="store_true",
                    help="无头客户端自动答应 brain 的确认请求（坐标点击等不再因无人应答而停）")
    ap.add_argument("--client-extra", default="",
                    help="额外传给客户端的参数（本地联调：--client-extra \"--fake\"）")
    a = ap.parse_args(argv)
    HUB_TOKEN, CLIENT_EXE, BRAIN_URL, BRAIN_PORT = a.token, a.client, a.brain_url, a.brain_port
    CLIENT_MODE, PRIVATE_APP, SECONDS, STRIP_SPEAKER = a.mode, a.private, a.seconds, a.strip_speaker
    CLIENT_EXTRA = a.client_extra.split() if a.client_extra else []
    AUTO_CONFIRM = a.auto_confirm

    BLOCK_APPS = compose_block_apps(a.block_app, a.allow_app, a.allow_shell)
    seen = set(BLOCK_APPS)
    priv = _norm_app(PRIVATE_APP)
    if priv and priv in seen:
        print(f"[hub] 警告：--private {PRIVATE_APP} 在禁止列表里，客户端会拒绝启动；请用 --allow-app 移除或换应用",
              file=sys.stderr, flush=True)

    BRIDGE.start()
    srv = ThreadingHTTPServer((a.host, a.port), Handler)
    srv.daemon_threads = True
    scope = f"private={PRIVATE_APP}" if PRIVATE_APP else f"allow-any blocked={len(BLOCK_APPS)}"
    print(f"[hub] http://{a.host}:{a.port}  client={CLIENT_EXE} mode={CLIENT_MODE} "
          f"{scope} brain_control_port={BRAIN_PORT}", flush=True)
    try:
        srv.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        BRIDGE.stop_client()
        try:
            if BRIDGE.proc and BRIDGE.proc.poll() is None:
                BRIDGE.proc.stdin.write("/quit\n")
                BRIDGE.proc.stdin.flush()
        except Exception:  # noqa: BLE001
            pass
        srv.server_close()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
