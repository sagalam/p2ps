#!/usr/bin/env python3
"""진짜 Windows에서 앱을 켜 창 동작을 확인한다 (v0.7.1~, Windows CI용): 작은 창 · 맨 위 고정 · 끌기 · 단축키 · 트레이로 시작.

리눅스 시험(app_e2e.py)이 볼 수 없는 것만 본다. 화면은 WebView2의 개발자 도구 포트로 누르고, 창은 Win32로 읽는다.

    pip install pillow websocket-client
    python tools/win_app.py target/release/P2PS.exe shots
"""

import base64
import ctypes
import json
import os
import subprocess
import sys
import tempfile
import time
import urllib.request
from ctypes import wintypes as W
from pathlib import Path

import websocket
from PIL import ImageGrab

sys.stdout.reconfigure(encoding="utf-8")
U = ctypes.WinDLL("user32", use_last_error=True)
for f, a, r in (("GetWindowRect", [W.HWND, ctypes.POINTER(W.RECT)], W.BOOL), ("GetClientRect", [W.HWND, ctypes.POINTER(W.RECT)], W.BOOL), ("GetWindowLongW", [W.HWND, ctypes.c_int], W.LONG),
                ("IsWindowVisible", [W.HWND], W.BOOL), ("GetForegroundWindow", [], W.HWND), ("WindowFromPoint", [W.POINT], W.HWND), ("GetAncestor", [W.HWND, W.UINT], W.HWND), ("GetDpiForWindow", [W.HWND], W.UINT)):
    getattr(U, f).argtypes, getattr(U, f).restype = a, r
U.SetProcessDpiAwarenessContext(ctypes.c_void_p(-4))
PORT = 9333


def wait_for(what, fn, secs=15):
    end = time.monotonic() + secs
    while True:
        try:
            v = fn()
        except OSError:
            v = None
        if v:
            return v
        if time.monotonic() > end:
            raise SystemExit(f"✗ {secs}초 안에 안 됨: {what}")
        time.sleep(0.1)


def check(what, ok, more=""):
    print(f"{'✓' if ok else '✗'} {what} {more}", flush=True)
    if not ok:
        raise SystemExit(1)


class App:
    def __init__(self, exe, home, *args):
        env = {**os.environ, "P2PS_HOME": str(home), "WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS": f"--remote-debugging-port={PORT} --remote-allow-origins=*"}
        self.p = subprocess.Popen([exe, "--local-only", *args], env=env)
        page = wait_for("개발자 도구 포트", lambda: next((t for t in json.load(urllib.request.urlopen(f"http://127.0.0.1:{PORT}/json", timeout=2)) if t["type"] == "page"), None), 60)
        self.ws, self.n = websocket.create_connection(page["webSocketDebuggerUrl"], timeout=20), 0
        wait_for("화면", lambda: self.js("typeof S !== 'undefined' && !!S.info"), 30)
        self.h = wait_for("창", self.window)

    def window(self):
        found = []

        @ctypes.WINFUNCTYPE(W.BOOL, W.HWND, W.LPARAM)
        def each(h, _):
            pid, title = W.DWORD(), ctypes.create_unicode_buffer(80)
            U.GetWindowThreadProcessId(W.HWND(h), ctypes.byref(pid))
            U.GetWindowTextW(W.HWND(h), title, 80)
            if pid.value == self.p.pid and title.value.startswith("P2PS"):
                found.append(h)
            return True

        U.EnumWindows(each, 0)
        return found[0] if found else None

    def call(self, method, **params):
        self.n += 1
        self.ws.send(json.dumps({"id": self.n, "method": method, "params": params}))
        while True:
            r = json.loads(self.ws.recv())
            if r.get("id") == self.n:
                return r.get("result", {})

    def js(self, code):
        return self.call("Runtime.evaluate", expression=code, awaitPromise=True, returnByValue=True).get("result", {}).get("value")

    def click(self, sel):
        self.js(f"document.querySelector({sel!r}).click()")

    def rect(self):
        r, c = W.RECT(), W.RECT()
        U.GetWindowRect(self.h, ctypes.byref(r))
        U.GetClientRect(self.h, ctypes.byref(c))
        return r.left, r.top, r.right - r.left, r.bottom - r.top, c.right, c.bottom

    def visible(self):
        return bool(U.IsWindowVisible(self.h))

    def top(self):
        return bool(U.GetWindowLongW(self.h, -20) & 0x8)  # WS_EX_TOPMOST

    def shot(self, out, name):
        time.sleep(0.6)
        (out / f"{name}-web.png").write_bytes(base64.b64decode(self.call("Page.captureScreenshot")["data"]))
        ImageGrab.grab().save(out / f"{name}.png")

    def stop(self):
        self.ws.close()
        subprocess.run(["taskkill", "/F", "/T", "/PID", str(self.p.pid)], capture_output=True)
        self.p.wait()
        time.sleep(1.5)


def hotkey():
    for k in (0x11, 0x10, 0x50):
        U.keybd_event(k, 0, 0, 0)
    for k in (0x50, 0x10, 0x11):
        U.keybd_event(k, 0, 2, 0)


def main():
    exe, out = Path(sys.argv[1]).resolve(), Path(sys.argv[2])
    out.mkdir(parents=True, exist_ok=True)
    home = Path(tempfile.mkdtemp(prefix="p2ps-win-"))
    (home / "ui-state.json").write_text(json.dumps({"noticeAck": True, "tutorialSeen": True, "nickname": "시험 PC", "prefs": {"tray": True}}), encoding="utf-8")
    state = lambda: json.loads((home / "ui-state.json").read_text(encoding="utf-8"))
    a = App(exe, home)
    scale = U.GetDpiForWindow(a.h) / 96
    size = lambda: (round(a.js("innerWidth")), round(a.js("innerHeight")))
    check("켜면 큰 창", a.visible() and not a.top(), f"{a.rect()} 배율 {scale}")
    first = a.rect()
    a.shot(out, "1-big")
    if a.js("S.hotkeyOk"):
        U.SetForegroundWindow(a.h)
        was = U.GetForegroundWindow() == a.h
        hotkey()
        wait_for("단축키로 숨김", lambda: a.visible() != was if was else True)
        if was:
            hotkey()
            wait_for("단축키로 다시 보임", a.visible)
        check("단축키 (큰 창)", True, "앞에 있을 때 숨김 → 다시 보임" if was else "(창을 앞으로 못 불러 건너뜀)")
    else:
        check("단축키 등록", False)

    a.click("#mini-btn")
    wait_for("작은 창", lambda: size() == (280, 420) and a.js("!!document.querySelector('#mini')"))
    r = a.rect()
    check("작은 창 크기", abs(r[4] - 280 * scale) <= 2 and abs(r[5] - 420 * scale) <= 2, r)
    check("맨 위에 고정", a.top())
    a.shot(out, "2-mini")
    note = subprocess.Popen(["notepad.exe"])
    time.sleep(2)
    x, y = r[0] + r[2] // 2, r[1] + r[3] * 3 // 4
    check("다른 창이 떠도 위에 보임", U.GetAncestor(U.WindowFromPoint(W.POINT(x, y)), 2) == a.h)
    a.click("#mini-pin")
    wait_for("고정 풀림", lambda: not a.top())
    a.click("#mini-pin")
    wait_for("다시 고정", a.top)
    check("압정", True)

    # 진짜 마우스로 빈 곳을 잡아 끈다
    U.SetCursorPos(x, y)
    time.sleep(0.2)
    U.mouse_event(2, 0, 0, 0, 0)
    for i in range(1, 13):
        U.SetCursorPos(x - 12 * i, y - 8 * i)
        time.sleep(0.05)
    U.mouse_event(4, 0, 0, 0, 0)
    time.sleep(1.2)
    m = a.rect()
    check("끌어서 옮김", r[0] - m[0] > 60 and r[1] - m[1] > 40 and m[2:] == r[2:], f"{r[:2]} → {m[:2]}")
    check("자리 기억", abs(state()["mini"]["at"][0] - m[0]) <= 12 and abs(state()["mini"]["at"][1] - m[1]) <= 12, state()["mini"])

    hotkey()
    wait_for("단축키로 숨김", lambda: not a.visible())
    hotkey()
    wait_for("단축키로 보임", a.visible)
    check("단축키 (고정한 작은 창은 한 번에 숨김)", True)
    a.click("#mini-close")
    wait_for("닫기 = 트레이로", lambda: not a.visible())
    hotkey()
    wait_for("다시", a.visible)
    check("닫기 = 트레이로 숨김", a.p.poll() is None)
    a.click("#mini-big")
    wait_for("큰 창", lambda: a.js("!document.querySelector('#mini')") and size()[0] >= 760)
    check("큰 창으로 돌아옴", a.rect() == first and not a.top(), f"{first} → {a.rect()}")
    a.shot(out, "3-back")
    a.click("#mini-btn")
    wait_for("작은 창", lambda: size() == (280, 420))
    time.sleep(1)
    m = a.rect()
    a.stop()

    a = App(exe, home, "--tray")
    time.sleep(1.5)
    check("--tray: 창이 안 보임", not a.visible())
    hotkey()
    wait_for("단축키로 부름", a.visible)
    check("마지막에 쓰던 작은 창이 같은 자리에 뜸", size() == (280, 420) and a.rect() == m and a.top(), f"{m} → {a.rect()}")
    a.js("Stage.toPick({ name: '여행 사진.zip', sub: '318 MB' })")
    time.sleep(1.5)
    a.shot(out, "4-tray-pick")
    a.stop()
    note.kill()
    print("모두 통과")


if __name__ == "__main__":
    main()
