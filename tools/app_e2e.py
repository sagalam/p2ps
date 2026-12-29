#!/usr/bin/env python3
"""진짜 데스크톱 앱 두 개를 띄워 끝까지 눌러 보는 자동 시험 (v0.7.0~, 리눅스 · root 필요).

두 앱은 네트워크 공간 두 개(가상 랜선으로 연결)에 나뉘어 있어 서로 다른 PC처럼 움직인다.
화면은 WebKitWebDriver로 읽고 누른다. 파일 고르기 창은 자동으로 누를 수 없어서, 앱이 받는 것과 똑같은
"끌어 놓기" 이벤트를 보내 대신한다.

    cargo build -p p2ps-desktop
    sudo -E python3 -I tools/app_e2e.py                       # 전부
    sudo -E python3 -I tools/app_e2e.py --only push,ticket    # 고른 것만
    sudo -E python3 -I tools/app_e2e.py --app-b ../wt-064/target/debug/p2ps-desktop --only push,ticket,cancel,trust
                                                              # 옛 버전과 호환 (A = 이번 버전, B = 옛 버전)

화면을 바꾸면 `Ui` 클래스만 고친다(`OldUi`는 옛 버전과 짝지을 때). 시험(`t_…`)은 Rust 명령 · 이벤트와 `Ui`만 쓴다.
한계: 리눅스 WebKit이라 WebView2의 모양, Windows 알림, 진짜 방화벽은 볼 수 없다(방화벽은 Windows CI가 시험한다).
"""

import argparse
import base64
import hashlib
import http.client
import json
import os
import shutil
import signal
import socket
import subprocess
import sys
import time
import traceback
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
IPS = {"a": "192.168.50.2", "b": "192.168.50.3"}
NET_DIR = "/var/run/netns"


class Fail(Exception):
    pass


def sh(*cmd, check=True):
    r = subprocess.run([str(c) for c in cmd], capture_output=True, text=True)
    if check and r.returncode:
        raise Fail(f"{' '.join(map(str, cmd))}: {r.stderr.strip()}")
    return r.stdout


def wait_for(what, fn, secs=20.0, every=0.1):
    """fn이 참인 값을 돌려줄 때까지 기다린다."""
    end = time.monotonic() + secs
    while True:
        v = fn()
        if v:
            return v
        if time.monotonic() > end:
            raise Fail(f"{secs:.0f}초 안에 안 됨: {what}")
        time.sleep(every)


def sha(p):
    with open(p, "rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()


# ───────────── 네트워크 공간 ─────────────

def net_up():
    net_down()
    for n in IPS:
        sh("ip", "netns", "add", f"e2e-{n}")
    sh("ip", "link", "add", "ea0", "netns", "e2e-a", "type", "veth", "peer", "name", "eb0", "netns", "e2e-b")
    for n, ip in IPS.items():
        ns = ("ip", "-n", f"e2e-{n}")
        sh(*ns, "addr", "add", f"{ip}/24", "dev", f"e{n}0")
        sh(*ns, "link", "set", f"e{n}0", "up")
        sh(*ns, "link", "set", "lo", "up")
        sh(*ns, "route", "add", "default", "dev", f"e{n}0")


def net_down():
    names = sh("ip", "netns", "list", check=False)
    for n in IPS:
        if f"e2e-{n}" in names:
            for pid in sh("ip", "netns", "pids", f"e2e-{n}", check=False).split():
                try:
                    os.kill(int(pid), signal.SIGKILL)
                except ProcessLookupError:
                    pass
            sh("ip", "netns", "del", f"e2e-{n}", check=False)


class NsHTTP(http.client.HTTPConnection):
    """다른 네트워크 공간의 127.0.0.1에 연결한다 (소켓은 만들어진 공간에 남는다)."""

    def __init__(self, ns, port, timeout=60):
        super().__init__("127.0.0.1", port, timeout=timeout)
        self.ns = ns

    def connect(self):
        here = os.open("/proc/self/ns/net", os.O_RDONLY)
        there = os.open(f"{NET_DIR}/{self.ns}", os.O_RDONLY)
        try:
            os.setns(there, os.CLONE_NEWNET)
            self.sock = socket.create_connection((self.host, self.port), self.timeout)
        finally:
            os.setns(here, os.CLONE_NEWNET)
            os.close(here)
            os.close(there)


# ───────────── 앱 하나 ─────────────

class App:
    def __init__(self, name, binary, work, display):
        self.name, self.binary, self.display = name, Path(binary).resolve(), display
        self.ns = f"e2e-{name}"
        self.home = work / name
        self.port = 4440 + display
        self.procs, self.sid = [], None
        self.shots = work / "shots"
        self.log = open(work / f"{name}.log", "ab")

    # 켜고 끄기
    def start(self, args=("--local-only",), state=None, fresh=True, env=None):
        if fresh:
            shutil.rmtree(self.home, ignore_errors=True)
            self.home.mkdir(parents=True)
            st = {"noticeAck": True, "tutorialSeen": True, "nickname": f"시험{self.name.upper()}", "outDir": str(self.home / "받은 파일")}
            st.update(state or {})
            (self.home / "ui-state.json").write_text(json.dumps(st, ensure_ascii=False))
            # 진짜 다운로드 폴더 대신 자료 폴더 안을 쓰게 한다.
            (self.home / "Downloads").mkdir()
            (self.home / ".config").mkdir()
            (self.home / ".config/user-dirs.dirs").write_text('XDG_DOWNLOAD_DIR="$HOME/Downloads"\n')
        env = {
            **os.environ, "HOME": str(self.home), "P2PS_HOME": str(self.home), "DISPLAY": f":{self.display}",
            "XDG_CONFIG_HOME": str(self.home / ".config"), "XDG_CACHE_HOME": str(self.home / ".cache"),
            "XDG_DATA_HOME": str(self.home / ".local"), "LIBGL_ALWAYS_SOFTWARE": "1",
            "WEBKIT_DISABLE_COMPOSITING_MODE": "1", "WEBKIT_DISABLE_SANDBOX_THIS_IS_DANGEROUS": "1",
            "TAURI_AUTOMATION": "true", "TAURI_WEBVIEW_AUTOMATION": "true", **(env or {}),
        }
        for k in ("http_proxy", "https_proxy", "HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "all_proxy"):
            env.pop(k, None)
        if not self.procs:
            self.spawn(["Xvfb", f":{self.display}", "-screen", "0", "1600x1000x24"], env)
            wait_for("Xvfb", lambda: Path(f"/tmp/.X11-unix/X{self.display}").exists())
            self.spawn(["openbox"], env)
        self.driver = self.spawn(["ip", "netns", "exec", self.ns, "dbus-run-session", "--", "WebKitWebDriver", f"--port={self.port}"], env)
        wait_for("WebKitWebDriver", self.ready)
        caps = {"webkitgtk:browserOptions": {"binary": str(self.binary), "args": list(args)}}
        r = self.wd("POST", "/session", {"capabilities": {"alwaysMatch": caps}})
        self.sid = r["sessionId"]
        self.wd("POST", self.p("/timeouts"), {"script": 60000})
        wait_for("앱 화면", lambda: self.js("return typeof S !== 'undefined' && !!S.info && !!S.screen"))
        return self

    def spawn(self, cmd, env):
        p = subprocess.Popen(cmd, env=env, stdout=self.log, stderr=self.log, cwd=self.home, start_new_session=True)
        self.procs.append(p)
        return p

    def close_app(self):
        """앱과 드라이버만 끈다 (자료 폴더와 가상 화면은 그대로)."""
        self.sid = None
        for pid in sh("ip", "netns", "pids", self.ns, check=False).split():
            try:
                os.kill(int(pid), signal.SIGKILL)
            except ProcessLookupError:
                pass
        time.sleep(0.3)

    def stop(self):
        self.close_app()
        for p in self.procs:
            try:
                os.killpg(p.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            p.wait()
        self.procs = []

    # WebDriver
    def p(self, path):
        return f"/session/{self.sid}{path}"

    def ready(self):
        try:
            return self.wd("GET", "/status") is not None
        except OSError:
            return False

    def wd(self, method, path, body=None):
        c = NsHTTP(self.ns, self.port)
        try:
            c.request(method, path, json.dumps(body) if body is not None else None, {"Content-Type": "application/json"})
            r = json.loads(c.getresponse().read())
        finally:
            c.close()
        v = r.get("value")
        if isinstance(v, dict) and v.get("error"):
            raise Fail(f"[{self.name}] {v['error']}: {v.get('message', '')[:300]}")
        return v

    def js(self, script, *args):
        return self.wd("POST", self.p("/execute/sync"), {"script": script, "args": list(args)})

    def invoke(self, cmd, **args):
        """Rust 명령을 부른다. 실패하면 Fail(앱이 보여 줄 문구)."""
        r = self.wd("POST", self.p("/execute/async"), {
            "script": "const done = arguments[arguments.length - 1];"
                      "window.__TAURI__.core.invoke(arguments[0], arguments[1])"
                      ".then((v) => done({ ok: v === undefined ? null : v }), (e) => done({ err: typeof e === 'string' ? e : String(e && e.message || e) }));",
            "args": [cmd, args]})
        if "err" in r:
            raise Fail(r["err"])
        return r["ok"]

    def refuses(self, cmd, **args):
        """실패해야 하는 명령. 문구를 돌려준다."""
        try:
            v = self.invoke(cmd, **args)
        except Fail as e:
            return str(e)
        raise Fail(f"[{self.name}] {cmd}가 실패해야 하는데 됐음: {v}")

    def watch(self, *events):
        """Rust 이벤트를 모으기 시작한다."""
        self.js("window.__ev = window.__ev || {}; for (const n of arguments[0]) if (!window.__ev[n]) {"
                " window.__ev[n] = []; window.__TAURI__.event.listen(n, (e) => window.__ev[n].push(e.payload)); }", list(events))
        time.sleep(0.2)

    def events(self, name):
        return self.js("return (window.__ev || {})[arguments[0]] || []", name)

    def event(self, name, secs=20, n=1):
        """n번째 이벤트가 올 때까지."""
        return wait_for(f"[{self.name}] 이벤트 {name}", lambda: (self.events(name)[n - 1:] or [None])[0], secs)

    def shot(self, label):
        self.shots.mkdir(exist_ok=True)
        f = self.shots / f"{label}-{self.name}.png"
        f.write_bytes(base64.b64decode(self.wd("GET", self.p("/screenshot"))))
        return f

    @property
    def out(self):
        return self.home / "받은 파일"

    def state(self):
        return json.loads((self.home / "ui-state.json").read_text())

    def logs(self, prefix):
        return "\n".join(f.read_text() for f in sorted((self.home / "logs").glob(f"{prefix}*.txt")))


# ───────────── 화면 ─────────────

class OldUi:
    """v0.6.4까지의 화면 (--app-b로 옛 버전을 띄울 때)."""

    def __init__(self, app):
        self.a = app

    def screen(self):
        return self.a.js("return S.screen")

    def wait_screen(self, name, secs=30):
        wait_for(f"[{self.a.name}] {name} 화면 (지금 {self.screen()})", lambda: self.screen() == name, secs)

    def click(self, sel):
        """보이고 켜져 있을 때 누른다."""
        ok = "const e = document.querySelector(arguments[0]); return !!e && !e.disabled && e.getClientRects().length > 0"
        wait_for(f"[{self.a.name}] 누를 수 있는 {sel}", lambda: self.a.js(ok, sel))
        self.a.js("document.querySelector(arguments[0]).click()", sel)

    def text(self, sel):
        return self.a.js("const e = document.querySelector(arguments[0]); return e ? e.textContent.trim() : ''", sel)

    def visible(self, sel):
        return self.a.js("const e = document.querySelector(arguments[0]); return !!e && e.getClientRects().length > 0", sel)

    def home(self):
        if self.screen() != "home":
            self.a.js("show('home')")
        self.wait_screen("home")

    def drop(self, *paths):
        """파일을 창에 끌어 놓은 것과 같은 이벤트."""
        self.a.js("window.__TAURI__.event.emit('drag', { kind: 'drop', paths: arguments[0] })", [str(p) for p in paths])
        self.wait_screen("send")

    def ticket(self):
        return wait_for("티켓", lambda: self.a.js("return S.ticket"))

    def nearby_ids(self):
        return self.a.js("return S.nearby.map((d) => d.id)")

    def push(self, peer_id):
        """받는 PC를 골라 바로 보낸다."""
        self.a.js("pushTo(arguments[0])", peer_id)

    def push_code(self):
        return self.text("#push-code")

    def approve_code(self):
        wait_for("연결 요청 창", lambda: self.visible("#modal-approve"))
        return self.text("#approve-code")

    def approve(self, yes):
        self.click("#approve-yes" if yes else "#approve-no")

    def paste_ticket(self, t):
        self.a.js("$('ticket-input').value = arguments[0]", t)
        self.click("#recv-go")

    def recv_code(self):
        return self.text("#recv-code")

    def wait_offer(self, secs=30):
        wait_for(f"[{self.a.name}] 받을지 묻기", lambda: self.visible("#offer-yes"), secs)

    def answer_offer(self, yes):
        self.click("#offer-yes" if yes else "#offer-no")

    def cancel(self):
        for s in ("#send-cancel", "#recv-cancel", "#xfer-cancel"):
            if self.visible(s):
                return self.click(s)
        raise Fail("[그만두기]가 안 보임")

    def done_title(self):
        return self.text("#done-title")

    def error(self):
        return self.text("#error-msg")

    def trust_in_code(self):
        wait_for("신뢰 신청 창", lambda: self.visible("#modal-trust-in"))
        return self.text("#ti-code")

    def trust_answer(self, yes):
        self.click("#ti-yes" if yes else "#ti-no")


class Ui(OldUi):
    """v0.7.0 화면 — 화면을 바꾸면 여기만 고친다. 화면 이름은 옛 이름으로 바꿔 돌려준다."""

    NAMES = {"recv": "home", "send": "home", "pick": "send", "code": "send", "ask": "send", "moving": "transfer", "rmoving": "transfer", "rdone": "done", "rpart": "done", "declined": "done",
             "fail": "error", "rfail": "error", "denied": "error"}

    def view(self):
        return self.a.js("return S.screen")

    def screen(self):
        v = self.view()
        return self.NAMES.get(v, v)

    def home(self):
        if self.view() == "firstrun":
            self.click("#first-go")
            wait_for("첫 화면", lambda: self.view() != "firstrun")
            wait_for("사용법", lambda: self.dialog() == "tour1" or self.a.js("return S.tourSeen"), 5)
        if self.dialog().startswith("tour"):
            self.click("#tour-skip")
            self.wait_dialog("")
        if self.screen() != "home":
            self.a.js("Stage.shut(); leave(Stage.recvSide() ? 'recv' : 'send')")
        self.wait_screen("home")

    def push_code(self):
        """신뢰하는 기기로 보낼 때는 확인 코드가 없다 (None)."""
        return None if self.view() == "moving" else self.wait_code("#send-code")

    def wait_code(self, sel):
        return wait_for(f"[{self.a.name}] 확인 코드 {sel}", lambda: (lambda t: t if t and "·" not in t else "")(self.text(sel)))

    def approve_code(self):
        wait_for("연결 요청", lambda: self.view() == "ask")
        return self.wait_code("#send-code")

    def approve(self, yes):
        self.click("#ask-yes" if yes else "#ask-no")

    def open_ticket(self):
        """받기 탭 → 다운로드 아이콘 → 티켓 칸."""
        self.home()
        if self.view() != "recv":
            self.click("#tab-recv")
        self.click("#recv-orb")
        wait_for("티켓 칸", lambda: self.visible("#ticket-input"))

    def paste_ticket(self, t):
        self.open_ticket()
        self.a.js("const i = document.querySelector('#ticket-input'); i.value = arguments[0]; i.dispatchEvent(new Event('input'))", t)
        self.click("#recv-go")

    def recv_code(self):
        return self.wait_code("#recv-code")

    def wait_offer(self, secs=30):
        wait_for(f"[{self.a.name}] 받을지 묻기", lambda: self.view() == "offer" and self.visible("#offer-yes"), secs)

    def answer_offer(self, yes):
        self.click("#offer-yes" if yes else "#offer-no")

    def cancel(self):
        self.click(wait_for("[그만두기]", lambda: next((s for s in ("#send-end", "#recv-end", "#push-stop", "#await-stop") if self.visible(s)), None), 5))

    def done_title(self):
        return self.text("#bad-title") or self.text("#send-big") or self.text("#recv-big")

    def error(self):
        return f"{self.text('#bad-title')} / {self.text('#bad-why')}"

    def dialog(self):
        """열려 있는 창의 종류 (없으면 '')."""
        return self.a.js("return Dialog.now && !Dialog.closing ? Dialog.now.kind : ''")

    def wait_dialog(self, kind):
        wait_for(f"[{self.a.name}] 창 {kind or '닫힘'} (지금 {self.dialog()!r})", lambda: self.dialog() == kind and (not kind or self.visible("#dialog")))

    def trust_in_code(self):
        self.wait_dialog("asked")
        return self.wait_code("#dlg-code")

    def settings(self, page):
        """설정의 세부 탭을 연다."""
        if not self.a.js("return Stage.panel && Stage.sheet === 'set'"):
            self.click("#settings-btn")
        g = self.a.js("return GROUPS.findIndex((g) => g[1].includes(arguments[0]))", page)
        self.click(f".subbar button:nth-child({g + 1})")
        self.click(f".side [data-page={page}]")
        wait_for(f"설정 {page}", lambda: self.a.js("return document.querySelector('.pane h1').textContent === PAGES[arguments[0]][0]", page))

    def choose(self, menu, label):
        """고르기 메뉴에서 하나를 누른다."""
        self.click(f"[data-menu='{menu}'] > button")
        wait_for("메뉴", lambda: self.a.js("const b = [...document.querySelectorAll(`[data-menu='${arguments[0]}'] .menu-list button`)].find((x) => x.textContent === arguments[1]); if (b) b.click(); return !!b", menu, label))

    def switch(self, row):
        self.click(f"[data-row='{row}'] .sw")

    def type(self, sel, text):
        self.a.js("const i = document.querySelector(arguments[0]); i.value = arguments[1]; i.dispatchEvent(new Event('input')); i.dispatchEvent(new Event('change'))", sel, text)

    def confirm(self):
        """창의 맨 오른쪽 버튼."""
        self.click(".dlg-end button:last-child")

    def cancel_dialog(self):
        self.click(".dlg-end [data-first]")


def ui_for(app):
    return Ui(app) if app.js("return typeof Stage !== 'undefined'") else OldUi(app)


# ───────────── 시험 ─────────────

class Env:
    def __init__(self, a, b, files, old_b):
        self.a, self.b, self.files, self.old_b = a, b, files, old_b
        self.ua, self.ub = ui_for(a), ui_for(b)
        self.refresh()

    def refresh(self):
        """앱을 다시 켠 뒤: 기기 ID가 바뀌었을 수 있다."""
        self.ida = self.a.js("return S.deviceFull")
        self.idb = self.b.js("return S.deviceFull")

    def see_each_other(self):
        for x, u, other in ((self.a, self.ua, self.idb), (self.b, self.ub, self.ida)):
            x.invoke("set_discover", mode="while-open")
        wait_for("A가 B를 발견", lambda: self.idb in self.ua.nearby_ids(), 30)
        wait_for("B가 A를 발견", lambda: self.ida in self.ub.nearby_ids(), 30)

    def check_received(self, app, files):
        for f in files:
            got = app.out / f.name
            if not got.is_file():
                raise Fail(f"{f.name}: 받은 파일이 없음 (있는 것: {[p.name for p in app.out.glob('*')]}, 저장 위치 {app.js('return S.outDir')}, 폴더 {app.js('return S.folder')})")
            if sha(got) != sha(f):
                raise Fail(f"{f.name}: 받은 파일이 원본과 다름 ({got.stat().st_size} / {f.stat().st_size} 바이트)")
        self.no_parts(app)

    def no_parts(self, app):
        left = [p.name for p in app.out.rglob("*.p2ps-part")] if app.out.exists() else []
        if left:
            raise Fail(f"임시 파일이 남음: {left}")

    def clean(self):
        """다음 시험을 위해 두 앱을 처음 화면으로."""
        for x, u in ((self.a, self.ua), (self.b, self.ub)):
            if x.js("return S.sid !== null"):
                x.invoke("cancel", id=x.js("return S.sid"))
                wait_for("세션 끝", lambda: x.js("return S.sid === null"))
            x.js("if (typeof Dialog !== 'undefined') { Dialog.under = []; Dialog.close(); Stage.shut(); } else for (const m of document.querySelectorAll('.modal-back')) m.hidden = true")
            u.home()
            shutil.rmtree(x.out, ignore_errors=True)

    def same_code(self, one, two):
        if one != two or len(one.replace(" ", "")) != 6 or not one.replace(" ", "").isdigit():
            raise Fail(f"확인 코드가 다름: {one!r} / {two!r}")


def push_one(e, src, usrc, dst, udst, dst_id, files):
    usrc.drop(*files)
    usrc.push(dst_id)
    udst.wait_offer()
    code = usrc.push_code()
    if code:
        e.same_code(code, udst.recv_code())
    udst.answer_offer(True)
    usrc.wait_screen("done")
    udst.wait_screen("done")
    if usrc.done_title() != "다 보냈어요" or udst.done_title() != "다 받았어요":
        raise Fail(f"완료 문구: {usrc.done_title()} / {udst.done_title()}")
    e.check_received(dst, files)


def t_push(e):
    """주변 기기로 바로 보내기: 코드가 같고, 받은 파일이 원본과 같음 (양방향)"""
    e.see_each_other()
    push_one(e, e.a, e.ua, e.b, e.ub, e.idb, e.files[:3])
    e.clean()
    push_one(e, e.b, e.ub, e.a, e.ua, e.ida, e.files[:3])


def t_decline(e):
    """[안 받기]: 보낸 쪽에 "받지 않음", 파일 없음"""
    e.see_each_other()
    e.ua.drop(e.files[0])
    e.ua.push(e.idb)
    e.ub.wait_offer()
    e.ub.answer_offer(False)
    e.ua.wait_screen("done")
    if "받지 않" not in e.ua.done_title():
        raise Fail(e.ua.done_title())
    e.ub.wait_screen("home")
    if e.b.out.exists() and any(e.b.out.iterdir()):
        raise Fail("받지 않았는데 파일이 있음")


def t_ticket(e):
    """티켓: 거절 → 다시 연결 → 허용 → 받기"""
    e.ua.drop(*e.files[:2])
    t = e.ua.ticket()
    e.ub.paste_ticket(t)
    code = e.ua.approve_code()
    wait_for("받는 쪽 코드", lambda: "·" not in (e.ub.recv_code() or "·"))
    e.same_code(code, e.ub.recv_code())
    e.ua.approve(False)
    e.ub.wait_screen("error")
    if "거절" not in e.ub.error():
        raise Fail(e.ub.error())
    e.ub.home()
    e.ub.paste_ticket(t)
    e.ua.approve_code()
    e.ua.approve(True)
    e.ub.wait_offer()
    e.ub.answer_offer(True)
    e.ua.wait_screen("done")
    e.ub.wait_screen("done")
    e.check_received(e.b, e.files[:2])


def t_again(e):
    """[다시 보내기]와 확인 코드에서 [그만두기]: 같은 파일을 같은 PC로, 코드도 다시"""
    if e.old_b:
        return "이번 버전만"
    e.see_each_other()
    e.ua.drop(*e.files[:2])
    e.ua.push(e.idb)
    e.ub.wait_offer()
    e.ua.cancel()
    e.ub.wait_screen("error")
    wait_for("PC 고르기로 돌아감", lambda: e.ua.view() == "pick" and e.a.js("return S.sid !== null && !!Stage.sel"))
    e.ub.home()
    e.ua.click("#send-go")
    e.ub.wait_offer()
    e.ub.answer_offer(False)
    e.ua.wait_screen("done")
    e.ub.wait_screen("home")
    e.ua.click("#bad-again")
    e.ub.wait_offer()
    e.same_code(e.ua.push_code(), e.ub.recv_code())
    e.ub.answer_offer(True)
    e.ua.wait_screen("done")
    e.ub.wait_screen("done")
    e.check_received(e.b, e.files[:2])


def t_move_place(e):
    """[저장 위치 바꾸기]: 받을지 묻는 동안 바꾼 폴더에 저장되고, 설정에도 남고, 앱 폴더는 거절"""
    if e.old_b:
        return "이번 버전만"
    e.see_each_other()
    new, old = e.b.home / "새 위치", e.b.out
    new.mkdir()
    (new / e.files[0].name).write_text("이미 있던 파일")
    e.ua.drop(*e.files[:2])
    e.ua.push(e.idb)
    e.ub.wait_offer()
    sid = e.b.js("return S.sid")
    expect("앱이 있는 폴더" in e.b.refuses("offer_move", id=sid, dir=str(e.b.binary.parent)), "앱 폴더로 옮길 수 있음")
    expect("저장할 수 없어요" in e.b.refuses("offer_move", id=sid, dir="/proc/없는 곳"), "못 쓰는 폴더")
    # 폴더 고르기 창 대신, 고른 다음에 하는 일을 그대로 부른다.
    e.b.invoke("set_out_dir", dir=str(new))
    e.b.js("return moveOffer(arguments[0])", str(new))
    wait_for("바꾼 위치가 보임", lambda: "이름을 바꿔" in e.ub.text("#offer-line") or "저장해요" in e.ub.text("#offer-line"))
    e.ub.answer_offer(True)
    e.ua.wait_screen("done")
    e.ub.wait_screen("done")
    first = e.files[0]
    names = sorted(p.name for p in new.iterdir())
    expect(len(names) == 3 and (new / first.name).read_text() == "이미 있던 파일", f"새 위치: {names}")
    copy = next(p for p in new.iterdir() if p.name not in (first.name, e.files[1].name))
    expect(sha(copy) == sha(first) and sha(new / e.files[1].name) == sha(e.files[1]), "내용이 다름")
    expect(not old.exists() or not any(old.iterdir()), "예전 위치에 파일이 생김")
    st = e.b.state()
    expect(st["outDir"] == str(new) and st["recordsOk"][0]["folder"] == str(new), "설정이나 기록에 안 남음")
    e.b.invoke("set_out_dir", dir=str(old))
    e.b.js("S.outDir = arguments[0]", str(old))


def t_clipboard(e):
    """받기 아이콘을 누르면 복사해 둔 티켓만 들어감 (다른 글, 내 티켓은 안 들어감)"""
    if e.old_b:
        return "이번 버전만"
    clip = e.b.home.parent / "clip.txt"
    clip.write_text("아무 글")
    restart(e, e.b, env={"P2PS_TEST_CLIP_FILE": str(clip)})
    e.refresh()
    e.ua.drop(e.files[0])
    t = e.ua.ticket()
    e.ub.drop(e.files[0])
    mine = e.ub.ticket()
    value = lambda: e.b.js("return Stage.ticket")
    for text in ("아무 글", mine, "endpoint" + "a" * 50):
        clip.write_text(text)
        e.ub.open_ticket()
        time.sleep(1.2)
        expect(value() == "", f"들어가면 안 되는 글이 들어감: {text[:12]}")
    clip.write_text(f" .\\p2ps.exe receive {t}\r\n")
    e.ub.open_ticket()
    wait_for("티켓이 들어감", lambda: value() == t, 5)
    e.ub.click("#recv-go")
    e.ua.approve_code()
    e.ua.approve(True)
    e.ub.wait_offer()
    e.ub.answer_offer(True)
    e.ub.wait_screen("done")
    e.ua.wait_screen("done")
    expect(t not in e.b.logs("p2ps-") and "아무 글" not in e.b.logs("p2ps-"), "클립보드 내용이 로그에 남음")
    restart(e, e.b)
    e.refresh()


def t_cancel(e):
    """전송 중 그만두기 (보내는 쪽 · 받는 쪽): 상대에게 알리고 임시 파일을 지움"""
    e.see_each_other()
    big = e.files[3]
    p = e.a.invoke("app_info")["prefs"]
    slow = {**p, "xfer": {**p["xfer"], "limitMbps": 20}}
    e.a.invoke("set_prefs", prefs=slow)
    try:
        for who, me, other in (("보내는 쪽", e.ua, e.ub), ("받는 쪽", e.ub, e.ua)):
            e.ua.drop(big)
            e.ua.push(e.idb)
            e.ub.wait_offer()
            e.ub.answer_offer(True)
            me.wait_screen("transfer")
            time.sleep(1.0)
            me.cancel()
            me.wait_screen("home")
            other.wait_screen("error")
            if "그만" not in other.error():
                raise Fail(f"{who}: {other.error()}")
            time.sleep(0.5)
            e.no_parts(e.b)
            e.clean()
    finally:
        e.a.invoke("set_prefs", prefs=p)


def t_show_again(e):
    """안 보이는 기기로 보내기에 실패한 직후 상대가 보이기를 켜면 목록에 뜸 (v0.6.4까지는 끝내 안 떴음)"""
    if e.old_b:
        return "이번 버전만"
    for x in (e.a, e.b):
        x.invoke("set_discover", mode="off")
    wait_for("B가 목록에서 사라짐", lambda: e.idb not in e.ua.nearby_ids(), 15)
    e.ua.drop(e.files[0])
    e.ua.push(e.idb)
    time.sleep(1)  # 주소를 묻는 중
    e.b.invoke("set_discover", mode="while-open")
    wait_for("B가 다시 보임", lambda: e.idb in e.ua.nearby_ids(), 8)


def forget(e):
    for x, other in ((e.a, e.idb), (e.b, e.ida)):
        x.invoke("trust_remove", peer=other)
    time.sleep(0.5)


def start_js(app, cmd, args):
    """답을 기다리지 않고 부른다. 결과는 window.__r."""
    app.js("window.__r = null; window.__TAURI__.core.invoke(arguments[0], arguments[1])"
           ".then((v) => { window.__r = { ok: v }; }, (x) => { window.__r = { err: String(x) }; })", cmd, args)


def js_result(app, secs=20):
    return wait_for("명령 결과", lambda: app.js("return window.__r"), secs)


def t_trust(e):
    """신뢰 신청 → 수락 → 묻지 않고 바로 받기 → 해제"""
    e.see_each_other()
    forget(e)
    e.a.watch("trust:pending")
    start_js(e.a, "trust_request", {"peer": e.idb, "name": None})
    code = e.ub.trust_in_code()
    e.same_code(e.a.event("trust:pending")["code"], code)
    e.ub.trust_answer(True)
    r = js_result(e.a)
    if not r.get("ok", {}).get("accepted"):
        raise Fail(str(r))
    for x, other in ((e.a, e.idb), (e.b, e.ida)):
        wait_for("양쪽 신뢰 목록", lambda: any(t["id"] == other for t in x.invoke("get_trusted")))
    e.b.invoke("set_discover", mode="off")
    e.b.invoke("trust_set_auto", peer=e.ida, auto=True)
    e.ua.drop(e.files[0])
    e.ua.push(e.idb)
    e.ua.wait_screen("done")
    e.ub.wait_screen("done")
    e.check_received(e.b, e.files[:1])
    e.clean()
    e.a.invoke("trust_remove", peer=e.idb)
    wait_for("상대 목록에서도 빠짐", lambda: e.ida not in [t["id"] for t in e.b.invoke("get_trusted")])


# ── v0.7.0 1단계: 화면은 2단계에서 바뀌므로 Rust 명령으로 확인한다. 옛 버전(--app-b)에는 없는 기능이라 그때는 건너뛴다.

def expect(ok, why):
    if not ok:
        raise Fail(why)


def restart(e, app, **kw):
    """앱을 껐다가 다시 켠다."""
    app.close_app()
    app.start(**kw)


def t_folder(e):
    """앱이 있는 폴더에는 저장하지 않음: 고르기, 옛 설정, 밀어 받기, 티켓으로 받기"""
    if e.old_b:
        return "이번 버전만"
    app_dir, safe = e.b.binary.parent, e.b.home / "Downloads/P2PS"
    names = set(os.listdir(app_dir))
    expect("앱이 있는 폴더" in e.b.refuses("set_out_dir", dir=str(app_dir)), "앱 폴더를 고를 수 있음")
    expect("앱이 있는 폴더" in e.b.refuses("set_out_dir", dir=f"{app_dir}/deps/.."), "돌려 쓴 앱 폴더를 고를 수 있음")
    expect(e.b.state()["outDir"] == str(e.b.out), "거절했는데 설정이 바뀜")
    # 옛 버전이 앱 폴더를 저장해 둔 채로 켜짐 → 기본 폴더로 바꾸고 한 번 알림
    st = {**e.b.state(), "outDir": str(app_dir)}
    restart(e, e.b, state=st)
    expect(e.b.js("return S.outDir") == str(safe) == e.b.state()["outDir"], f"기본 폴더로 안 바뀜: {e.b.state()['outDir']}")
    expect("저장 위치를 바꿨어요" in e.ub.text("#toast"), "알림이 없음")
    expect(e.b.invoke("app_info")["outDirMoved"] is False, "두 번 알림")
    # 켜진 뒤에 앱 폴더가 된 경우까지: 화면이 앱 폴더로 받으라고 해도 안전한 곳에
    e.ua.drop(e.files[0])
    t = e.ua.ticket()
    e.b.js("S.outDir = arguments[0]", str(app_dir))
    e.b.watch("out-dir:moved")
    e.ub.paste_ticket(t)
    e.ua.approve_code()
    e.ua.approve(True)
    e.ub.wait_offer()
    e.ub.answer_offer(True)
    e.ub.wait_screen("done")
    e.ua.wait_screen("done")
    expect(e.b.event("out-dir:moved")["to"] == str(safe), "바꿨다는 이벤트")
    expect(sha(safe / e.files[0].name) == sha(e.files[0]), "안전한 폴더에 없음")
    expect(set(os.listdir(app_dir)) == names, "앱 폴더에 파일이 생김")
    restart(e, e.b)
    e.refresh()


def ask_with_ticket(e, ticket):
    e.b.js("window.__ev = {}")
    e.a.watch("trust:incoming", "trust:ticket")
    e.b.watch("trust:pending")
    start_js(e.b, "trust_request", {"ticket": ticket})


def t_trust_ticket(e):
    """신뢰 티켓: 처음 보는 PC가 신청 → 표시 → 수락, 한 번만, 만료, 새 티켓, 칸을 바꿔 넣었을 때"""
    if e.old_b:
        return "이번 버전만 (옛 버전과는 trust_old)"
    forget(e)
    for x in (e.a, e.b):
        x.invoke("set_discover", mode="off")
    first = e.a.invoke("trust_ticket_new")
    expect(first["ticket"].startswith("p2pstrust") and 590 <= first["remaining"] <= 600, str(first["remaining"]))
    expect(e.a.invoke("trust_ticket_mine")["ticket"] == first["ticket"], "창을 다시 열면 같은 티켓")
    mine = e.a.invoke("trust_ticket_new")
    peer = e.b.invoke("trust_ticket_read", text=f"  붙여 넣어 줘: {mine['ticket']}\n")
    expect(peer["id"] == e.ida and peer["name"] == "시험A" and not peer["expired"], str(peer))
    expect("이 PC에서 만든" in e.a.refuses("trust_ticket_read", text=mine["ticket"]), "내 티켓")
    # 앞 티켓은 무효
    ask_with_ticket(e, first["ticket"])
    r = js_result(e.b)["ok"]
    expect(not r["accepted"] and "지난 신뢰 티켓" in r["message"], str(r))
    # 새 티켓: 표시가 붙고 코드가 같음 → 수락
    ask_with_ticket(e, mine["ticket"])
    e.same_code(e.ua.trust_in_code(), e.b.event("trust:pending")["code"])
    expect(e.a.event("trust:incoming")["viaTicket"] is True, "티켓 표시")
    e.ua.trust_answer(True)
    expect(js_result(e.b)["ok"]["accepted"], "수락")
    for x, other in ((e.a, e.idb), (e.b, e.ida)):
        wait_for("양쪽 신뢰 목록", lambda: any(t["id"] == other for t in x.invoke("get_trusted")))
    expect(e.a.invoke("trust_ticket_mine") is None, "쓴 티켓이 남아 있음")
    # 쓴 티켓 다시 쓰기
    ask_with_ticket(e, mine["ticket"])
    expect("지난 신뢰 티켓" in js_result(e.b)["ok"]["message"], "쓴 티켓이 또 됨")
    # 거절해도 그 티켓은 끝. 새 티켓이면 거절 뒤 30초를 기다리지 않음
    forget(e)
    t = e.a.invoke("trust_ticket_new")["ticket"]
    ask_with_ticket(e, t)
    e.ua.trust_in_code()
    e.ua.trust_answer(False)
    expect("거절" in js_result(e.b)["ok"]["message"], "거절")
    expect(e.a.invoke("trust_ticket_mine") is None, "거절한 티켓이 남아 있음")
    ask_with_ticket(e, e.a.invoke("trust_ticket_new")["ticket"])
    e.ua.trust_in_code()
    e.ua.trust_answer(True)
    expect(js_result(e.b)["ok"]["accepted"], "새 티켓으로 다시")
    # 티켓 없는 신청에는 표시가 없음
    forget(e)
    e.see_each_other()
    e.a.js("window.__ev = {}")
    e.a.watch("trust:incoming")
    start_js(e.b, "trust_request", {"peer": e.ida, "name": None})
    e.ua.trust_in_code()
    expect(e.a.event("trust:incoming")["viaTicket"] is False, "티켓 없는 신청에 표시가 붙음")
    e.ua.trust_answer(True)
    js_result(e.b)
    # 칸을 바꿔 넣음
    trust = e.a.invoke("trust_ticket_new")["ticket"]
    expect("신뢰 티켓이에요" in e.b.refuses("receive_start", ticket=trust, outDir=str(e.b.out)), "받기 칸에 신뢰 티켓")
    e.ua.drop(e.files[0])
    expect("파일 티켓이에요" in e.b.refuses("trust_ticket_read", text=e.ua.ticket()), "기기 추가 칸에 파일 티켓")
    e.clean()
    # 만료
    restart(e, e.a, fresh=False, env={"P2PS_TEST_TRUST_SECS": "1"})
    e.refresh()
    t = e.a.invoke("trust_ticket_new")["ticket"]
    time.sleep(2.1)
    expect(e.b.invoke("trust_ticket_read", text=t)["expired"], "시간이 지났다는 표시")
    ask_with_ticket(e, t)
    expect("지난 신뢰 티켓" in js_result(e.b)["ok"]["message"], "만료된 티켓이 됨")
    restart(e, e.a)
    e.refresh()


def t_trust_old(e):
    """옛 버전과 신뢰 신청 양방향 + 티켓 칸이 든 신청도 옛 앱이 보통 신청으로 받음"""
    if not e.old_b:
        return "--app-b가 있을 때만"
    e.see_each_other()
    forget(e)
    for src, dst, udst, dst_id in ((e.a, e.b, e.ub, e.idb), (e.b, e.a, e.ua, e.ida)):
        start_js(src, "trust_request", {"peer": dst_id, "name": None})
        udst.trust_in_code()
        udst.trust_answer(True)
        expect(js_result(src)["ok"]["accepted"], "수락")
        forget(e)
    if tuple(int(x) for x in e.b.js("return S.info.version").split(".")[:2]) >= (0, 7):
        return  # v0.7.0부터는 신뢰 티켓을 알아서, 아래처럼 지어낸 티켓은 거절하는 게 맞다
    # 옛 버전은 신뢰 티켓을 못 만든다. 이번 버전이 만든 티켓의 기기 ID만 옛 앱의 것으로 바꿔, 티켓 칸이 든 신청을 보낸다.
    raw = e.a.invoke("trust_ticket_new")["ticket"].removeprefix("p2pstrust").upper()
    raw = base64.b32decode(raw + "=" * (-len(raw) % 8))
    cbor = lambda h: b"".join(bytes([x]) if x < 24 else bytes([0x18, x]) for x in bytes.fromhex(h))
    for enc in (bytes.fromhex, cbor):
        if enc(e.ida) in raw:
            raw = raw.replace(enc(e.ida), enc(e.idb))
            break
    else:
        raise Fail("티켓에서 기기 ID를 못 찾음")
    start_js(e.a, "trust_request", {"ticket": "p2pstrust" + base64.b32encode(raw).decode().rstrip("=").lower()})
    e.ub.trust_in_code()
    e.ub.trust_answer(True)
    expect(js_result(e.a)["ok"]["accepted"], "옛 앱이 티켓 칸이 든 신청을 못 받음")
    forget(e)


def t_prefs(e):
    """설정 값: 테마가 화면에 바로 적용, 기본 받는 방식, 껐다 켜도 남음"""
    if e.old_b:
        return "이번 버전만"
    p = e.a.invoke("app_info")["prefs"]
    dark = "return matchMedia('(prefers-color-scheme: dark)').matches"
    for theme in ("dark", "light"):
        e.a.invoke("set_prefs", prefs={**p, "theme": theme})
        wait_for(f"테마 {theme}", lambda: e.a.js(dark) == (theme == "dark"), 5)
    got = e.a.invoke("set_prefs", prefs={**p, "theme": "dark", "trustAuto": True, "look": {**p["look"], "colors": "device"}, "me": {"icon": "server", "color": "빨강"}})
    expect((got["look"]["colors"], got["me"]) == ("device", {"icon": "server", "color": ""}), str(got))
    restart(e, e.a, fresh=False)
    e.refresh()
    wait_for("다시 켜도 어두운 테마", lambda: e.a.js(dark), 5)
    e.a.invoke("trust_remove", peer=e.idb)
    e.see_each_other()
    start_js(e.a, "trust_request", {"peer": e.idb, "name": None})
    e.ub.trust_in_code()
    e.ub.trust_answer(True)
    expect(js_result(e.a)["ok"]["accepted"], "수락")
    a, b = (next(t for t in x.invoke("get_trusted")) for x in (e.a, e.b))
    expect(a["autoAccept"] is True and b["autoAccept"] is False, "기본 받는 방식이 새 기기에 안 쓰임")
    forget(e)
    e.a.invoke("set_prefs", prefs=p)


def t_profile(e):
    """기기 프로필: 화면에서 고른 그림·색이 상대 목록과 티켓 연결에 보이고, 껐다 켜도 남음. v0.7.0의 "직접 고르기"는 기기 색으로"""
    if e.old_b:
        return "이번 버전만"
    ua, a, b = e.ua, e.a, e.b
    ua.settings("nearby")
    ua.click("#prof-icons [data-k=tower]")
    ua.click("#prof-colors [data-c='#cf6f78']")
    wait_for("저장", lambda: a.state()["prefs"]["me"] == {"icon": "tower", "color": "#cf6f78"})
    expect(a.js("return Stage.look.colors") == "device" == a.state()["prefs"]["look"]["colors"], "색을 고르면 화면도 기기 색")
    # 티켓으로만 만나도(주변에 안 보임) 보내는 PC의 모습을 안다
    ua.drop(e.files[0])
    e.ub.paste_ticket(ua.ticket())
    ua.approve_code()
    ua.approve(True)
    e.ub.wait_offer()
    seen = "return [S.looks[arguments[0]], Stage.peerColor, Stage.peerIcon === ICONS.tower]"
    wait_for("B가 본 A", lambda: b.js(seen, e.ida) == [{"icon": "tower", "color": "#cf6f78"}, "#cf6f78", True], 5)
    e.ub.answer_offer(True)
    ua.wait_screen("done")
    e.ub.wait_screen("done")
    e.clean()
    # 주변 기기: 바꾸면 켜 둔 채로 바로 바뀐다
    e.see_each_other()
    a.js("return Settings.face({ icon: 'tablet', color: '#58ada5' })")
    wait_for("목록에 바로 반영", lambda: b.js("return S.looks[arguments[0]]", e.ida) == {"icon": "tablet", "color": "#58ada5"}, 15)
    restart(e, b, fresh=False)
    e.refresh()
    expect(b.js("return faceOf(arguments[0])", e.ida) == {"kind": "tablet", "color": "#58ada5"}, "껐다 켜면 잊음")
    # 설정 초기화는 이 PC의 모습을 남긴다
    expect(a.invoke("reset_settings")["prefs"]["me"] == {"icon": "tablet", "color": "#58ada5"}, "초기화가 모습을 지움")
    st = a.state()
    st["prefs"] = {"look": {"colors": "custom", "send": "#7F9CD0", "recv": "#58ada5"}}
    restart(e, a, state=st)
    got = a.invoke("app_info")["prefs"]
    expect((got["look"]["colors"], got["me"]["color"]) == ("device", "#7f9cd0"), str(got["look"]))
    restart(e, a)
    restart(e, b)
    e.refresh()


def t_swipe(e):
    """끌어서 탭 바꾸기, 최근 전송 옆 패널, 모두 지우기"""
    if e.old_b:
        return "이번 버전만"
    a, ua = e.a, e.ua
    ua.click("#tab-send")
    wait_for("보내기 첫 화면", lambda: ua.view() == "send" and a.js("return !Object.keys(Stage.jobs).length"))
    drag = """const [x0, y, x1] = arguments, el = document.elementFromPoint(x0, y), ev = (t, x) => el.dispatchEvent(new PointerEvent(t, { bubbles: true, cancelable: true, clientX: x, clientY: y, button: 0, pointerId: 1 }));
      ev('pointerdown', x0); for (let i = 1; i <= 5; i++) ev('pointermove', x0 + (x1 - x0) * i / 5); ev('pointerup', x1); el.dispatchEvent(new MouseEvent('click', { bubbles: true, cancelable: true, detail: 1 }));"""
    for x0, y, x1, want, what in ((300, 300, 400, "recv", "빈 곳"), (500, 312, 420, "send", "동그라미(눌리면 안 됨)"), (460, 26, 560, "recv", "탭"), (300, 300, 315, "recv", "조금만"), (600, 300, 500, "send", "돌아오기")):
        a.js(drag, x0, y, x1)
        time.sleep(0.7)
        expect(ua.view() == want, f"{what}: {ua.view()}")
    e.see_each_other()
    push_one(e, a, ua, e.b, e.ub, e.idb, e.files[:1])
    ua.click("#open-rec")
    wait_for("패널", lambda: ua.visible("#rec .rec-row"))
    q = a.js("const q = document.querySelector('#rec').getBoundingClientRect(); return [q.left, q.width, innerWidth]")
    expect(q[0] > 400 and q[1] <= 380.5, f"옆 패널이 아님: {q}")
    n = len(a.state()["recordsOk"]) + len(a.state()["recordsFail"])
    expect(n and a.js("return document.querySelectorAll('.rec-row').length") == n, "목록")
    ua.click("#rec-clear")
    ua.wait_dialog("clearAll")
    ua.cancel_dialog()
    ua.wait_dialog("")
    expect(a.state()["recordsOk"], "취소했는데 지움")
    ua.click("#rec-clear")
    ua.confirm()
    wait_for("모두 지움", lambda: not a.state()["recordsOk"] and not a.state()["recordsFail"])
    expect((e.b.out / e.files[0].name).is_file() and a.logs("p2ps-app-"), "받은 파일이나 로그까지 지움")
    ua.click(".rec-scrim")
    wait_for("바깥을 눌러 닫기", lambda: a.js("return !Stage.panel && Stage.k.st === 0"))


def t_startup(e):
    """단축키(바꾸기, 겹침, 끄기)와 시작할 때 트레이로"""
    if e.old_b:
        return "이번 버전만"
    a, ua = e.a, e.ua
    restart(e, a, env={"P2PS_TEST_HOTKEY_BUSY": "Ctrl+Shift+P"})
    e.refresh()
    ua.settings("general")
    row = "[data-row='단축키로 창 열기']"
    expect("다른 프로그램이 쓰고 있어요" in ua.text(row), ua.text(row))
    press = "document.dispatchEvent(new KeyboardEvent('keydown', { ctrlKey: true, altKey: true, code: arguments[0], key: arguments[1], bubbles: true, cancelable: true }))"
    ua.click("#hotkey")
    a.js(press, "KeyK", "ㅏ")
    wait_for("바꿈", lambda: a.state()["prefs"]["hotkey"] == {"on": True, "keys": "Ctrl+Alt+K"})
    wait_for("바뀐 줄", lambda: "다시 누르면 숨겨요" in ua.text(row) and "Ctrl + Alt + K" in ua.text(row), 5)
    expect("Ctrl이나 Alt" in a.refuses("set_hotkey", on=True, keys="Ctrl+C"), "흔한 단축키를 받음")
    expect("다른 프로그램" in a.refuses("set_hotkey", on=True, keys="Ctrl+Shift+P"), "겹치는 키를 받음")
    expect(a.state()["prefs"]["hotkey"]["keys"] == "Ctrl+Alt+K" and a.invoke("app_info")["hotkeyOk"], "실패한 뒤 전 단축키가 풀림")
    ua.click("#hotkey")
    a.js(press, "Escape", "Escape")
    wait_for("그만두기", lambda: a.js("return !Settings.keying && S.hotkeyOk"))
    ua.switch("단축키로 창 열기")
    wait_for("끔", lambda: a.state()["prefs"]["hotkey"]["on"] is False and not a.invoke("app_info")["hotkeyOk"])
    ua.settings("notify")
    ua.switch("Windows를 시작할 때 트레이로 켜기")
    wait_for("켬", lambda: (a.state()["prefs"]["startup"], a.state()["prefs"]["tray"]) == (True, True))
    # 화면이 보내는 설정으로는 바뀌지 않고, 트레이를 끄면 같이 꺼진다
    p = a.invoke("app_info")["prefs"]
    a.invoke("set_prefs", prefs={**p, "startup": False, "hotkey": {"on": True, "keys": "Ctrl+Alt+Q"}})
    expect((a.state()["prefs"]["startup"], a.state()["prefs"]["hotkey"]["on"]) == (True, False), "set_prefs로 바뀜")
    ids = lambda: sh("xdotool", "search", "--onlyvisible", "--name", "P2PS", check=False).split()
    os.environ["DISPLAY"] = f":{a.display}"
    expect(ids(), "창이 안 보임")
    restart(e, a, fresh=False, args=("--local-only", "--tray"))
    time.sleep(1)
    expect(not ids() and a.js("return document.hidden"), "트레이로 시작했는데 창이 보임")
    wait_for("숨은 채로 연결", lambda: a.js("return S.net.state") in ("ready", "local"), 15)
    e.refresh()
    e.see_each_other()
    a.invoke("set_prefs", prefs={**p, "tray": False})
    expect(a.state()["prefs"]["startup"] is False, "트레이를 껐는데 시작할 때 켜기가 남음")
    restart(e, a)
    e.refresh()


def window(app):
    """창의 크기와 자리, 맨 위에 고정, 제목 표시줄."""
    os.environ["DISPLAY"] = f":{app.display}"
    # 리눅스의 isAlwaysOnTop()은 늘 false라 창 관리자에게 직접 묻는다
    ids = sh("xdotool", "search", "--onlyvisible", "--name", "P2PS", check=False).split()
    top = any("STATE_ABOVE" in sh("xprop", "-id", i, "_NET_WM_STATE", check=False) for i in ids)
    r = app.wd("POST", app.p("/execute/async"), {"script": """const done = arguments[0], w = window.__TAURI__.window.getCurrentWindow();
      Promise.all([w.outerPosition(), w.isDecorated()]).then(([p, bar]) => done({ w: innerWidth, h: innerHeight, x: p.x, y: p.y, bar }), (x) => done({ err: String(x) }));""", "args": []})
    return {**r, "top": top}


def t_mini(e):
    """작은 창: 크기 · 고정 · 끌기 · 기억, 보내고 받기, 전송 중에 바꾸기"""
    if e.old_b:
        return "이번 버전만"
    a, b, ua, ub = e.a, e.b, e.ua, e.ub
    small = lambda x: (lambda w: w if (w["w"], w["h"]) == (280, 420) else None)(window(x))
    big = lambda x: (lambda w: w if w["w"] >= 760 and w["bar"] else None)(window(x))
    was = window(a)
    e.see_each_other()
    for x, u in ((a, ua), (b, ub)):
        u.click("#mini-btn")
        w = wait_for("작아짐", lambda: small(x))
        expect(w["top"] and not w["bar"], f"고정 · 제목 표시줄: {w}")
        wait_for("작은 화면", lambda: u.visible("#mini") and not u.visible("main") and not x.js("return document.documentElement.hasAttribute('data-swap')"))
    # 둘 다 작은 창으로: 바로 보내기, 티켓(거절 → 허용)
    push_one(e, a, ua, b, ub, e.idb, e.files[:2])
    e.clean()
    t_ticket(e)
    e.clean()
    # 눌러서 고르기
    ua.drop(e.files[0])
    ua.click(f".mpick[data-id='{e.idb}']")
    ua.click("#send-go")
    ub.wait_offer()
    ub.answer_offer(True)
    ua.wait_screen("done")
    ub.wait_screen("done")
    e.clean()
    # 전송하는 중에 A는 크게, B도 크게 했다가 다시 작게
    p = a.invoke("app_info")["prefs"]
    a.invoke("set_prefs", prefs={**p, "xfer": {**p["xfer"], "limitMbps": 60}})
    try:
        ua.drop(e.files[3])
        ua.push(e.idb)
        ub.wait_offer()
        ub.answer_offer(True)
        ua.wait_screen("transfer")
        ub.wait_screen("transfer")
        ua.click("#mini-big")
        ub.click("#mini-big")
        w = wait_for("커짐", lambda: big(a))
        expect((w["w"], w["h"], w["top"]) == (was["w"], was["h"], False), f"큰 창: {was} → {w}")
        wait_for("B도 커짐", lambda: big(b))
        ub.click("#mini-btn")
        wait_for("다시 작아짐", lambda: small(b))
        expect(ua.screen() == "transfer" and ub.screen() == "transfer", "바꾸는 사이 전송이 끝나 버림 (시험이 너무 빠름)")
        ua.wait_screen("done")
        ub.wait_screen("done")
        e.check_received(b, e.files[3:4])
    finally:
        a.invoke("set_prefs", prefs=p)
    # 압정과 끌기. 진짜 마우스로 빈 곳을 잡아 옮긴다
    ub.home()
    ub.click("#mini-pin")
    wait_for("고정 풀림", lambda: not window(b)["top"] and b.state()["mini"]["pin"] is False)
    ub.click("#mini-pin")
    wait_for("다시 고정", lambda: window(b)["top"])
    w = window(b)
    os.environ["DISPLAY"] = f":{b.display}"
    x, y = w["x"] + 140, w["y"] + 320
    sh("xdotool", "mousemove", x, y, "mousedown", 1, "sleep", 0.2, "mousemove", x - 20, y - 20, "sleep", 0.3, "mousemove", x - 120, y - 90, "sleep", 0.2, "mousemove", x - 200, y - 150, "sleep", 0.3, "mouseup", 1)
    m = wait_for("끌어서 옮김", lambda: (lambda n: n if n["x"] < w["x"] - 50 and n["y"] < w["y"] - 50 else None)(window(b)), 5)
    wait_for("자리 기억", lambda: b.state()["mini"]["at"] == [m["x"], m["y"]], 5)
    expect(ub.view() in ("send", "recv"), "끌었는데 눌림")
    # 다시 켜도 작은 창, 같은 자리. 크게 하면 처음 크기
    restart(e, b, fresh=False)
    w = wait_for("다시 켜도 작은 창", lambda: small(b))
    expect((w["x"], w["y"], w["top"]) == (m["x"], m["y"], True), f"자리: {m} → {w}")
    ub.click("#mini-big")
    wait_for("큰 창", lambda: big(b))
    expect(b.state()["mini"]["on"] is False, "기억")
    e.refresh()


def t_look(e):
    """색 통일, PC가 적을 때 퍼짐, 티켓을 기다리는 표시, 선 위의 속도 그래프 (v0.7.2)"""
    if e.old_b:
        return "이번 버전만"
    a, ua, b, ub = e.a, e.ua, e.b, e.ub
    base = a.invoke("app_info")["prefs"]
    a.js("return Settings.face({ color: '#cf6f78' })")
    wait_for("기기 색", lambda: a.state()["prefs"]["look"]["colors"] == "device" and a.state()["prefs"]["me"]["color"] == "#cf6f78")
    try:
        # 탭을 바꾸는 동안에도 밑줄은 내 색 하나뿐. 설정의 색은 어느 탭에서 열어도 같다
        a.js("window.__c = []; const f = () => { const q = document.querySelector('.tabline'); if (q) { const c = getComputedStyle(q).backgroundColor; if (!__c.includes(c)) __c.push(c); } if (!window.__stop) requestAnimationFrame(f); }; f()")
        seen = []
        for tab in ("recv", "send", "recv"):
            ua.click(f"#tab-{tab}")
            wait_for(tab, lambda: ua.view() == tab and a.js("return !Stage.jobs.sw"))
            ua.settings("look")
            seen.append(a.js("const c = (s) => getComputedStyle(document.querySelector(s)).backgroundColor; return [c('.subbar nav > span'), c('.side button[aria-pressed=true] > span'), c('#settings .sw[aria-checked=true]')]"))
            a.js("Stage.shut()")
        line = a.js("window.__stop = true; return __c")
        expect(len(line) == 1, f"밑줄 색이 바뀜: {line}")
        expect(seen[0] == seen[1] == seen[2] and seen[0][0] == seen[0][1] == line[0], f"설정의 색이 다름: {seen} / {line}")
    finally:
        a.invoke("set_prefs", prefs=base)
        a.js("S.prefs = arguments[0]; Stage.look = { ...S.prefs.look }; meChanged()", base)
    # 보이는 PC가 하나면 목록 자리의 가운데
    e.see_each_other()
    ua.drop(e.files[3])
    wait_for("한 대", lambda: a.js("return Stage.shown().length") == 1)
    wait_for("가운데", lambda: abs(a.js("return Stage.devs[0].y - (TOP + Stage.L.vis * ROW / 2)")) < 1, 5)
    # 티켓을 복사하면 점선이 차고, PC를 고르면 꺼지고, 내리면 다시 켜진다
    ua.ticket()
    # 스크립트로 누르면 WebKit이 클립보드를 막는다 → 복사는 된 것으로
    a.js("navigator.clipboard.writeText = async (x) => { window.__clip = x; }")
    ua.click("#ticket-copy")
    wait_for("점선이 참", lambda: a.js("return Stage.k.tw") == 1 and ua.visible("#ticket-wait") and "기다리는 중" in ua.text(".tk-text"), 5)
    dev = f".dev[data-id='{e.idb}']"
    ua.click(dev)
    wait_for("고르면 꺼짐", lambda: a.js("return Stage.k.tw") == 0 and not ua.visible("#ticket-wait") and "기다리는 중" not in ua.text(".tk-text") and not ua.visible(".live"), 5)
    ua.click(dev)
    wait_for("내리면 다시", lambda: a.js("return Stage.k.tw") == 1 and "기다리는 중" in ua.text(".tk-text"), 5)
    # 전송 중 그래프: 마우스를 올리면 열리고, 떠나면 닫히고, 누르면 남는다. 양쪽 다
    p = a.invoke("app_info")["prefs"]
    a.invoke("set_prefs", prefs={**p, "xfer": {**p["xfer"], "limitMbps": 50}})
    point = "const w = document.querySelector('#wire'), r = w.getBoundingClientRect(); w.dispatchEvent(new PointerEvent(arguments[0], { bubbles: true, clientX: r.left + r.width * arguments[1], clientY: r.top + r.height - 10, pointerType: 'mouse' }))"
    try:
        ua.push(e.idb)
        ub.wait_offer()
        ub.answer_offer(True)
        for x, u in ((a, ua), (b, ub)):
            wait_for("그래프를 열 수 있음", lambda: u.visible("#wire") and x.js("return Stage.speeds.length > 2 && Stage.pct > 15"))
            flat = u.text("#graph-max")
            x.js(point, "pointermove", 0.08)
            wait_for("그래프", lambda: x.js("return Stage.k.gv") == 1 and "최고" in u.text("#graph-max") and "MB/s" in u.text("#graph-tip"), 5)
            # (v0.7.3) 기기에서 떨어진 자리에서, 0이 아닌 속도로 시작한다. 아래에 속도 · 회선 · 시간 · 양
            x0, y0 = x.js("const m = /^M([\\d.]+) ([\\d.]+)/.exec(Stage.graph().d); return [m[1] - (Stage.L.a + 44), Stage.L.mid - m[2]]")
            expect(x0 > 20 and y0 > 5, f"그래프 시작 자리: 기기에서 {x0}px, 높이 {y0}px")
            t = u.text("#graph-stats")
            expect(all(w in t for w in ("MB/s", "Mbps", "회선", "압축", "지남", "중")), f"자세한 정보: {t!r}")
            x.js(point, "pointerleave", 0.08)
            wait_for("닫힘", lambda: x.js("return Stage.k.gv") == 0 and not u.visible("#graph-max"), 5)
            expect(not flat, "올리기 전부터 그래프")
        ua.click("#wire")
        ua.wait_screen("done")
        ub.wait_screen("done")
        expect(a.js("return Stage.k.gv") == 1 and ua.visible("#graph-max"), "눌러 둔 그래프가 완료 화면에서 사라짐")
        a.shot("look-graph")
        t = ua.text("#graph-stats")
        expect("평균" in t and "확인까지" in t and "지남" not in t and a.js("return document.querySelectorAll('#graph-stats > div').length") == 4, f"완료 화면의 숫자: {t!r}")
        e.check_received(b, e.files[3:4])
        expect(a.invoke("get_records")["recordsOk"][0]["cc"] == "cubic", "자동은 CUBIC으로 시작")
        ua.click("#send-end")
        wait_for("첫 화면", lambda: ua.view() == "send" and a.js("return !Stage.wire.pin && Stage.k.gv === 0"))
    finally:
        a.invoke("set_prefs", prefs=base)


def t_auto_cc(e):
    """혼잡 제어 자동 (v0.7.3): 옛 기본값이 자동으로 옮겨지고, 회선이 빈 채로 패킷을 잃은 PC로는 BBR3를 써 본다"""
    if e.old_b:
        return "이번 버전만"
    e.see_each_other()
    push_one(e, e.a, e.ua, e.b, e.ub, e.idb, e.files[:1])
    st = e.a.state()
    r = st["recordsOk"][0]
    expect(r["cc"] == "cubic", f"처음에는 CUBIC: {r.get('cc')}")
    # 지난 전송이 10초짜리였고 줄이 안 섰는데 0.3%를 잃은 것으로. v0.7.2 기록처럼 cc 칸은 빼고 글자만
    r.pop("cc")
    r.update(secs=10.0, method="CUBIC · 창 기본 · 상한 없음 · 압축 자동",
             quic={"rttMs": 16.0, "rttMinMs": 14.0, "rttMaxMs": 20.0, "cwndMax": 1, "sentPackets": 100000, "lostPackets": 300, "lossPct": 0.3, "samples": 5})
    st["prefs"]["xfer"].pop("ccMoved")
    st["prefs"]["xfer"]["cc"] = "cubic"
    e.a.close_app()
    (e.a.home / "ui-state.json").write_text(json.dumps(st, ensure_ascii=False))
    e.a.start(fresh=False)
    expect(e.a.invoke("app_info")["prefs"]["xfer"]["cc"] == "auto", "옛 기본값이 안 옮겨짐")
    e.see_each_other()
    push_one(e, e.a, e.ua, e.b, e.ub, e.idb, e.files[:1])
    expect(e.a.state()["recordsOk"][0]["cc"] == "bbr3", "BBR3로 안 바꿈")
    expect("혼잡 제어 자동 → BBR3" in e.a.logs("p2ps-app-"), "까닭이 로그에 없음")


def t_notify(e):
    """알림: 종류별 시험, 2초에 한 번, 언제 넘겼는지 로그에"""
    if e.old_b:
        return "이번 버전만"
    e.a.watch("notify")
    time.sleep(2.1)
    n = len(e.a.events("notify"))
    expect(e.a.invoke("notify_test", kind="request") is True, "시험 알림")
    expect(e.a.invoke("notify_test", kind="done") is False, "2초 안에 또 뜸")
    ev = e.a.event("notify", n=n + 1)
    expect((ev["kind"], ev["title"]) == ("request", "연결 요청"), str(ev))
    log = e.a.logs("p2ps-nearby-")
    expect("알림 [연결 요청] Windows에 넘김" in log, "로그에 없음")
    # 진짜 알림도 이유와 함께 남고, 이름은 안 남음
    p = e.a.invoke("app_info")["prefs"]
    e.a.invoke("set_prefs", prefs={**p, "notify": {**p["notify"], "done": False}})
    e.see_each_other()
    push_one(e, e.a, e.ua, e.b, e.ub, e.idb, e.files[:1])
    e.a.invoke("set_prefs", prefs=p)
    log = e.a.logs("p2ps-nearby-")
    expect("알림 [전송이 끝났을 때] 안 띄움: 이 종류가 꺼져 있음" in log, "안 띄운 이유가 없음")
    expect(not [x for x in log.splitlines() if "알림 [" in x and "시험B" in x], "알림 줄에 이름이 남음")


def t_relay_only(e):
    """'중계 서버만'이어도 LAN 어댑터를 알고 주변 기기를 찾음"""
    if e.old_b:
        return "이번 버전만"
    st = {**e.a.state(), "prefs": {"xfer": {"net": "relay-only"}}}
    restart(e, e.a, args=(), state=st)
    e.refresh()
    e.b.invoke("set_discover", mode="while-open")
    wait_for("B 발견", lambda: e.idb in e.ua.nearby_ids(), 30)
    log = e.a.logs("p2ps-nearby-")
    expect(f"LAN 어댑터 1개 [{IPS['a']}]" in log, log.splitlines()[1])
    restart(e, e.a)
    e.refresh()


def t_settings(e):
    """설정 화면을 눌러서: 테마, 이름, 화면 움직임, 바로 받기 경고, 설정 초기화"""
    if e.old_b:
        return "이번 버전만"
    ua, a = e.ua, e.a
    ua.settings("look")
    a.js("[...document.querySelectorAll('.chip-btn')].find((b) => b.textContent === '어둡게').click()")
    wait_for("어두운 테마", lambda: a.js("return Stage.dark"), 5)
    ua.switch("화면 움직임")
    wait_for("움직임 끔", lambda: a.state()["prefs"]["look"]["animate"] is False)
    ua.click("[data-page=about]") if ua.visible("[data-page=about]") else ua.settings("about")
    a.js("for (let i = 0; i < 5; i++) document.querySelector('#egg').click()")
    wait_for("발사", lambda: a.state()["prefs"]["look"]["motion"] == "shot")
    ua.settings("nearby")
    ua.type("#set-name", " 새  이름@ ")
    wait_for("이름 저장", lambda: a.state()["nickname"] == "새 이름")
    ua.choose("vis", "앱을 켜 둔 동안")
    wait_for("보이기", lambda: a.js("return S.discover.mode") == "while-open")
    ua.settings("trusted")
    ua.choose("mode", "바로 받기")
    ua.wait_dialog("auto")
    expect(a.js("return document.activeElement.textContent") == "취소", "처음 초점이 [취소]가 아님")
    ua.cancel_dialog()
    ua.wait_dialog("")
    expect(a.state()["prefs"]["trustAuto"] is False, "취소했는데 바뀜")
    ua.choose("mode", "바로 받기")
    ua.confirm()
    wait_for("바로 받기", lambda: a.state()["prefs"]["trustAuto"] is True)
    ua.choose("days", "무제한")
    ua.wait_dialog("both")
    ua.confirm()
    wait_for("무제한", lambda: a.state()["prefs"]["trustDays"] == 0)
    # 움직임을 끈 채로 보내기까지 (발사 켜짐)
    e.see_each_other()
    e.clean()
    push_one(e, e.a, e.ua, e.b, e.ub, e.idb, e.files[:2])
    e.clean()
    ua.settings("general")
    ua.click("#reset-settings")
    ua.confirm()
    wait_for("설정 초기화", lambda: a.state()["prefs"]["trustDays"] == 7)
    look = a.state()["prefs"]["look"]
    expect((look["motion"], look["animate"], a.state()["prefs"]["trustAuto"], a.state()["nickname"]) == ("line", True, False, "새 이름"), str(look))
    wait_for("화면도 처음으로", lambda: a.js("return Stage.look.animate && Stage.look.motion === 'line'"))
    a.invoke("set_nickname", name="시험A")
    a.js("S.nickname = '시험A'; meChanged()")


def t_trust_ui(e):
    """신뢰 티켓을 화면으로: 만들기 → 붙여 넣기 → 신청 → 수락 → 목록, 사용법 다시 보기"""
    if e.old_b:
        return "이번 버전만"
    forget(e)
    for x in (e.a, e.b):
        x.invoke("set_discover", mode="off")
    e.ua.settings("trusted")
    e.ua.click("#trust-make")
    e.ua.wait_dialog("mk")
    t = e.a.js("return Dialog.now.ticket")
    e.ub.settings("trusted")
    e.ub.click("#trust-add")
    e.ub.wait_dialog("add")
    e.ub.type("#ta-input", "없는 이름")
    wait_for("못 찾음", lambda: "찾는 기기가 없어요" in e.ub.text("#ta-note"))
    e.ub.type("#ta-input", t)
    wait_for("티켓의 기기", lambda: "시험A" in e.ub.text(".cand"))
    e.ub.click("#ta-send")
    e.ub.wait_dialog("sent")
    e.same_code(e.ub.wait_code("#dlg-code"), e.ua.trust_in_code())
    expect("내가 만든 신뢰 티켓" in e.ua.text(".dlg-badge"), "티켓 표시")
    e.ua.trust_answer(True)
    for u, name in ((e.ua, "시험B"), (e.ub, "시험A")):
        u.wait_dialog("")
        wait_for("목록에 생김", lambda: name in u.text(".pane"))
    e.ua.choose(f"m{e.idb}", "바로 받기")
    e.ua.wait_dialog("auto")
    e.ua.confirm()
    wait_for("이 기기만 바로 받기", lambda: e.a.invoke("get_trusted")[0]["autoAccept"])
    e.ua.settings("about")
    e.ua.click("#tour-again")
    for n in (1, 2, 3):
        e.ua.wait_dialog(f"tour{n}")
        time.sleep(0.1)  # 버튼이 새 장의 것으로 바뀔 때까지 (한 프레임)
        e.ua.click("#tour-next")
    e.ua.wait_dialog("tour4")
    e.ua.click("#tour-end")
    e.ua.wait_dialog("")
    forget(e)


def t_reset_settings(e):
    """설정 초기화: 설정만 처음으로, 이름 · 신뢰 · 기록은 그대로"""
    if e.old_b:
        return "이번 버전만"
    p = e.a.invoke("app_info")["prefs"]
    e.a.invoke("set_prefs", prefs={**p, "trustDays": 30, "theme": "dark", "look": {**p["look"], "check": False}, "xfer": {**p["xfer"], "limitMbps": 50}})
    e.a.invoke("set_discover", mode="while-open")
    before = e.a.state()
    r = e.a.invoke("reset_settings")
    expect((r["prefs"]["trustDays"], r["prefs"]["theme"], r["prefs"]["look"]["check"], r["prefs"]["xfer"]["limitMbps"]) == (7, "system", True, 0), str(r))
    expect(r["outDir"] == str(e.a.home / "Downloads/P2PS") and r["restartNeeded"] is False, str(r))
    after = e.a.state()
    for k in ("nickname", "recordsOk", "recordsFail", "trusted", "noticeAck"):
        expect(before[k] == after[k], f"{k}가 바뀜")
    expect(e.a.invoke("app_info")["discover"]["mode"] == "off", "주변에 보이기가 켜져 있음")
    # 보내는 중에는 안 됨
    e.ua.drop(e.files[0])
    expect("전송이 끝난 뒤" in e.a.refuses("reset_settings"), "보내는 중에 초기화됨")
    expect("전송이 끝난 뒤" in e.a.refuses("reset_all", newKey=False), "보내는 중에 완전 초기화됨")
    e.clean()
    e.a.invoke("set_out_dir", dir=str(e.a.out))


def t_reset_all(e):
    """완전 초기화: 모두 지우고 상대 목록에서도 빠짐, 받은 파일은 그대로, 기기 키는 고른 때만 새로"""
    if e.old_b:
        return "이번 버전만"
    for new_key in (False, True):
        e.see_each_other()
        start_js(e.a, "trust_request", {"peer": e.idb, "name": None})
        e.ub.trust_in_code()
        e.ub.trust_answer(True)
        expect(js_result(e.a)["ok"]["accepted"], "수락")
        push_one(e, e.b, e.ub, e.a, e.ua, e.ida, e.files[:1])
        key, old_id = (e.a.home / "desktop.key").read_bytes(), e.ida
        expect(e.a.state()["recordsOk"] and e.a.logs("p2ps-app-"), "준비: 기록과 로그")
        start_js(e.a, "reset_all", {"newKey": new_key})
        try:
            wait_for("상대 목록에서도 빠짐", lambda: old_id not in [t["id"] for t in e.b.invoke("get_trusted")], 10)
        except Fail as x:
            raise Fail(f"{x} · 명령 결과 {e.a.js('return window.__r')}")
        wait_for("상태 파일이 비워짐", lambda: not e.a.state()["noticeAck"], 10)
        time.sleep(2)  # 앱이 스스로 다시 켜질 시간
        st = e.a.state()
        expect((st["nickname"], st["recordsOk"], st["trusted"], st["outDir"]) == ("", [], [], None), str(st)[:300])
        expect(not e.a.logs("p2ps-app-"), "전송 로그가 남음")
        expect((e.a.out / e.files[0].name).is_file(), "받은 파일이 지워짐")
        # 다시 켜진 앱은 드라이버와 끊기므로 같은 자료로 직접 켜서 본다.
        restart(e, e.a, fresh=False)
        expect(e.a.js("return S.tourSeen") is False, "사용법을 다시 봐야 함")
        expect(e.ua.screen() == "firstrun", f"첫 실행 안내부터 시작해야 함: {e.ua.screen()}")
        same = (e.a.home / "desktop.key").read_bytes() == key
        expect(same != new_key and (e.a.js("return S.deviceFull") == old_id) != new_key, "기기 키")
        e.clean()
        restart(e, e.a)
        e.refresh()


TESTS = {n[2:]: f for n, f in list(globals().items()) if n.startswith("t_")}


def make_files(d):
    d.mkdir(parents=True, exist_ok=True)
    text = ("P2PS 자동 시험 줄 0123456789 abcdefghij\n" * 40_000).encode()
    items = {"메모 (한글).txt": text, "random.bin": os.urandom(3_000_000), "빈 파일.dat": b"", "big.bin": os.urandom(40_000_000)}
    out = []
    for n, b in items.items():
        (d / n).write_bytes(b)
        out.append(d / n)
    return out


def main():
    ap = argparse.ArgumentParser(description="P2PS 앱 두 개 자동 시험")
    ap.add_argument("--app", default=ROOT / "target/debug/p2ps-desktop", help="A에 띄울 앱")
    ap.add_argument("--app-b", help="B에 띄울 앱 (기본: A와 같음). 옛 버전 호환 시험용")
    ap.add_argument("--only", help="쉼표로 고른 시험만")
    ap.add_argument("--work", default="/tmp/p2ps-e2e")
    ap.add_argument("--list", action="store_true")
    o = ap.parse_args()
    if o.list:
        for n, f in TESTS.items():
            print(f"{n:10} {f.__doc__}")
        return 0
    if os.geteuid():
        sys.exit("네트워크 공간을 만들려면 root로 실행해야 해요.")
    names = o.only.split(",") if o.only else list(TESTS)
    unknown = [n for n in names if n not in TESTS]
    if unknown:
        sys.exit(f"없는 시험: {unknown}. --list로 볼 수 있어요.")
    work = Path(o.work)
    shutil.rmtree(work, ignore_errors=True)
    work.mkdir(parents=True)
    files = make_files(work / "보낼 파일")
    net_up()
    a = App("a", o.app, work, 71)
    b = App("b", o.app_b or o.app, work, 72)
    bad = 0
    try:
        a.start()
        b.start()
        e = Env(a, b, files, bool(o.app_b))
        print(f"A = {a.js('return S.info.version')} · B = {b.js('return S.info.version')}", flush=True)
        for n in names:
            t = time.monotonic()
            try:
                e.clean()
                why = TESTS[n](e)
                mark = f"건너뜀 ({why})" if why else "통과"
            except Exception as x:  # 하나가 실패해도 나머지는 계속
                bad += 1
                mark = f"실패: {x}"
                if not isinstance(x, Fail):
                    traceback.print_exc()
                for app in (a, b):
                    try:
                        print(f"  화면: {app.shot(n)}")
                    except Exception:
                        pass
            print(f"{'✗' if mark.startswith('실패') else '✓'} {n:10} {time.monotonic() - t:5.1f}초  {mark}", flush=True)
    finally:
        a.stop()
        b.stop()
        net_down()
    print(f"{len(names) - bad}/{len(names)} 통과")
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
