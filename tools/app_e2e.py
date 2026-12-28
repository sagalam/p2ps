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

화면을 바꾸면 `Ui` 클래스만 고친다. 시험(`t_…`)은 Rust 명령 · 이벤트와 `Ui`만 쓴다.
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
    def start(self, args=("--local-only",), state=None, fresh=True):
        if fresh:
            shutil.rmtree(self.home, ignore_errors=True)
            self.home.mkdir(parents=True)
            st = {"noticeAck": True, "nickname": f"시험{self.name.upper()}", "outDir": str(self.home / "받은 파일")}
            st.update(state or {})
            (self.home / "ui-state.json").write_text(json.dumps(st, ensure_ascii=False))
        env = {
            **os.environ, "HOME": str(self.home), "P2PS_HOME": str(self.home), "DISPLAY": f":{self.display}",
            "XDG_CONFIG_HOME": str(self.home / ".config"), "XDG_CACHE_HOME": str(self.home / ".cache"),
            "XDG_DATA_HOME": str(self.home / ".local"), "LIBGL_ALWAYS_SOFTWARE": "1",
            "WEBKIT_DISABLE_COMPOSITING_MODE": "1", "WEBKIT_DISABLE_SANDBOX_THIS_IS_DANGEROUS": "1",
            "TAURI_AUTOMATION": "true", "TAURI_WEBVIEW_AUTOMATION": "true",
        }
        for k in ("http_proxy", "https_proxy", "HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "all_proxy"):
            env.pop(k, None)
        if not self.procs:
            self.spawn(["Xvfb", f":{self.display}", "-screen", "0", "1000x700x24"], env)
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


# ───────────── 화면 (v0.6.4 모양) — 화면을 바꾸면 여기만 고친다 ─────────────

class Ui:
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


# ───────────── 시험 ─────────────

class Env:
    def __init__(self, a, b, files, old_b):
        self.a, self.b, self.files, self.old_b = a, b, files, old_b
        self.ua, self.ub = Ui(a), Ui(b)
        self.ida = a.js("return S.deviceFull")
        self.idb = b.js("return S.deviceFull")

    def see_each_other(self):
        for x, u, other in ((self.a, self.ua, self.idb), (self.b, self.ub, self.ida)):
            x.invoke("set_discover", mode="while-open")
        wait_for("A가 B를 발견", lambda: self.idb in self.ua.nearby_ids(), 30)
        wait_for("B가 A를 발견", lambda: self.ida in self.ub.nearby_ids(), 30)

    def check_received(self, app, files):
        for f in files:
            got = app.out / f.name
            if not got.is_file() or sha(got) != sha(f):
                raise Fail(f"{f.name}: 받은 파일이 원본과 다름")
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
            x.js("for (const m of document.querySelectorAll('.modal-back')) m.hidden = true")
            u.home()
            shutil.rmtree(x.out, ignore_errors=True)

    def same_code(self, one, two):
        if one != two or len(one.replace(" ", "")) != 6 or not one.replace(" ", "").isdigit():
            raise Fail(f"확인 코드가 다름: {one!r} / {two!r}")


def push_one(e, src, usrc, dst, udst, dst_id, files):
    usrc.drop(*files)
    usrc.push(dst_id)
    udst.wait_offer()
    e.same_code(usrc.push_code(), udst.recv_code())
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
    wait_for("받는 쪽 코드", lambda: "·" not in e.ub.recv_code())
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
    wait_for("상대 목록에서도 빠짐", lambda: not e.b.invoke("get_trusted"))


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
