#!/usr/bin/env python3
"""진짜 Windows에서 앱을 켜 창 동작을 확인한다 (v0.7.1~, Windows CI용): 작은 창 · 맨 위 고정 · 끌기 · 단축키 · 트레이로 시작.

리눅스 시험(app_e2e.py)이 볼 수 없는 것만 본다. 배포할 실행 파일을 그대로 켜서 진짜 마우스와 키보드로 누르고, 창은 Win32로 읽는다.

    pip install pillow
    python tools/win_app.py target/release/P2PS.exe shots
"""

import ctypes
import json
import os
import subprocess
import sys
import tempfile
import time
from ctypes import wintypes as W
from pathlib import Path

from PIL import ImageGrab

sys.stdout.reconfigure(encoding="utf-8")
U = ctypes.WinDLL("user32", use_last_error=True)
for f, a, r in (("GetWindowRect", [W.HWND, ctypes.POINTER(W.RECT)], W.BOOL), ("GetClientRect", [W.HWND, ctypes.POINTER(W.RECT)], W.BOOL), ("GetWindowLongW", [W.HWND, ctypes.c_int], W.LONG),
                ("IsWindowVisible", [W.HWND], W.BOOL), ("GetForegroundWindow", [], W.HWND), ("WindowFromPoint", [W.POINT], W.HWND), ("GetAncestor", [W.HWND, W.UINT], W.HWND), ("GetDpiForWindow", [W.HWND], W.UINT), ("ClientToScreen", [W.HWND, ctypes.POINTER(W.POINT)], W.BOOL), ("SetForegroundWindow", [W.HWND], W.BOOL)):
    getattr(U, f).argtypes, getattr(U, f).restype = a, r
U.SetProcessDpiAwarenessContext(ctypes.c_void_p(-4))
# 버튼 가운데 (논리 픽셀). 큰 창은 오른쪽 끝에서부터, 작은 창은 왼쪽 위에서부터.
MINI_BTN, PIN, BIG, CLOSE = (-111, 26), (192, 20), (226, 20), (260, 20)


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
        t = time.monotonic()
        self.err = open(home / "stderr.txt", "ab")
        self.p = subprocess.Popen([exe, "--local-only", *args], env={**os.environ, "P2PS_HOME": str(home)}, stderr=self.err)
        self.h = wait_for("창", self.window, 60)
        made = time.monotonic() - t
        end = t + 120
        while "--tray" not in args and not self.visible() and time.monotonic() < end and self.p.poll() is None:
            time.sleep(0.1)
        print(f"  창 만듦 {made:.1f}초, 보임 {time.monotonic() - t:.1f}초 ({self.visible()}), 종료 코드 {self.p.poll()}", flush=True)
        if "--tray" not in args and not self.visible():
            self.why(home)
        time.sleep(5)  # WebView2가 화면을 그릴 때까지

    def why(self, home):
        """창이 안 보일 때 알 수 있는 것을 모두 적는다."""
        print((home / "stderr.txt").read_text(encoding="utf-8", errors="replace")[-3000:])
        print("파일:", [str(f.relative_to(home)) for f in home.rglob("*")][:40])
        q = lambda c: print(subprocess.run(["powershell", "-NoProfile", "-Command", c], capture_output=True, text=True, errors="replace").stdout[-3000:], flush=True)
        q("Get-CimInstance Win32_Process | ? { $_.Name -match 'P2PS|webview|edge' } | select ProcessId, ParentProcessId, Name, @{n='cmd';e={\"$($_.CommandLine)\".Substring(0,[Math]::Min(160,\"$($_.CommandLine)\".Length))}} | ft -Auto -Wrap | Out-String -Width 220")
        q("(Get-ItemProperty 'HKLM:\\SOFTWARE\\WOW6432Node\\Microsoft\\EdgeUpdate\\Clients\\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}').pv")
        q(f"(Get-Process -Id {self.p.pid}).Threads | select Id, ThreadState, WaitReason, TotalProcessorTime | ft | Out-String")
        q("Get-WinEvent -LogName Application -MaxEvents 15 | select TimeCreated, ProviderName, Message | fl | Out-String -Width 200")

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

    def click(self, at):
        """창 안의 한 점을 진짜 마우스로 누른다."""
        scale, o = U.GetDpiForWindow(self.h) / 96, W.POINT(0, 0)
        U.ClientToScreen(self.h, ctypes.byref(o))
        x = at[0] * scale + (self.rect()[4] if at[0] < 0 else 0)
        U.SetCursorPos(int(o.x + x), int(o.y + at[1] * scale))
        time.sleep(0.3)
        U.mouse_event(2, 0, 0, 0, 0)
        time.sleep(0.05)
        U.mouse_event(4, 0, 0, 0, 0)

    def size(self):
        scale, r = U.GetDpiForWindow(self.h) / 96, self.rect()
        return round(r[4] / scale), round(r[5] / scale)

    def small(self):
        w, h = self.size()
        return abs(w - 280) <= 2 and abs(h - 420) <= 2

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
        ImageGrab.grab().save(out / f"{name}.png")

    def stop(self):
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
    check("켜면 큰 창", a.visible() and not a.top() and a.size()[0] >= 760, f"{a.rect()} 배율 {scale}")
    first = a.rect()
    a.shot(out, "1-big")
    a.click((-500, 560))  # 빈 곳을 눌러 앞으로
    wait_for("앞으로", lambda: U.GetForegroundWindow() == a.h)
    hotkey()
    wait_for("단축키로 숨김", lambda: not a.visible())
    hotkey()
    wait_for("단축키로 다시 보임", a.visible)
    check("단축키 (큰 창): 앞에 있으면 숨고 다시 누르면 보임", True)
    time.sleep(1)
    a.click(MINI_BTN)
    wait_for("작은 창", a.small)
    time.sleep(1.5)
    r = a.rect()
    check("작은 창 크기", state()["mini"]["on"], r)
    check("맨 위에 고정", a.top())
    a.shot(out, "2-mini")
    note = subprocess.Popen(["notepad.exe"])
    time.sleep(2)
    x, y = r[0] + r[2] // 2, r[1] + r[3] * 3 // 4
    check("다른 창이 떠도 위에 보임", U.GetAncestor(U.WindowFromPoint(W.POINT(x, y)), 2) == a.h)
    a.click(PIN)
    wait_for("고정 풀림", lambda: not a.top())
    a.click(PIN)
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
    a.click(CLOSE)
    wait_for("닫기 = 트레이로", lambda: not a.visible())
    hotkey()
    wait_for("다시", a.visible)
    check("닫기 = 트레이로 숨김", a.p.poll() is None)
    a.click(BIG)
    wait_for("큰 창", lambda: a.size()[0] >= 760)
    time.sleep(1)
    check("큰 창으로 돌아옴", a.rect() == first and not a.top(), f"{first} → {a.rect()}")
    a.shot(out, "3-back")
    a.click(MINI_BTN)
    wait_for("작은 창", a.small)
    time.sleep(1.5)
    m = a.rect()
    a.stop()

    a = App(exe, home, "--tray")
    time.sleep(1.5)
    check("--tray: 창이 안 보임", not a.visible())
    hotkey()
    wait_for("단축키로 부름", a.visible)
    check("마지막에 쓰던 작은 창이 같은 자리에 뜸", a.small() and a.rect() == m and a.top(), f"{m} → {a.rect()}")
    a.click((82, 20))  # 받기 탭
    a.shot(out, "4-tray-recv")
    a.stop()
    note.kill()
    print("모두 통과")


if __name__ == "__main__":
    try:
        main()
    except SystemExit:
        ImageGrab.grab().save(Path(sys.argv[2]) / "failed.png")
        raise
