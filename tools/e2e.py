#!/usr/bin/env python3
"""CLI <-> CLI 왕복 1번 (같은 PC, --local-only --temp-key). 결과는 JSON 한 줄.

사용:
  python3 -I tools/e2e.py --send BIN --recv BIN --set 폴더 [--compress X] [--rcompress X|none]
                          [--env K=V ...] [--renv K=V ...] [--keep-logs] [--expect-fail] [--timeout 초]

- 보내는 쪽 출력은 줄바꿈 없는 승인 질문("허용할까요? [y/N]: ") 때문에 os.read로 조각째 읽는다.
- 받는 쪽 출력은 스레드로 읽는다(파일이 많으면 파이프가 차서 받는 쪽이 멈추던 문제).
- 결과: 파일 수 · SHA-256 비교 · .p2ps-part 수 · 보내는 쪽 시간 · 압축 줄 · 2초 "압축: 지금" 줄 ·
  (v0.6.2) 진행 줄 표본(--progress-samples, v0.6.3부터 받는 쪽도 `rprogress`).
"""
import argparse
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import threading
import time


def sha(p):
    h = hashlib.sha256()
    with open(p, 'rb') as f:
        for b in iter(lambda: f.read(1 << 20), b''):
            h.update(b)
    return h.hexdigest()


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument('--send', required=True)
    ap.add_argument('--recv', required=True)
    ap.add_argument('--set', required=True)
    ap.add_argument('--compress')
    ap.add_argument('--rcompress')
    ap.add_argument('--env', action='append', default=[])
    ap.add_argument('--renv', action='append', default=[])
    ap.add_argument('--keep-logs', action='store_true')
    ap.add_argument('--expect-fail', action='store_true')
    ap.add_argument('--timeout', type=float, default=900)
    ap.add_argument('--progress-samples', action='store_true', help='양쪽 화면 진행 줄을 (초, 줄)로 모아 둔다')
    ap.add_argument('--reverse', action='store_true', help='파일을 이름 거꾸로 보낸다 (v0.6.4: 안 줄어드는 setup을 portable보다 먼저)')
    ap.add_argument('--think', type=float, default=0, help='티켓이 나온 뒤 받기 시작까지 기다리는 초 (사람이 받는 기기를 고르는 시간)')
    a = ap.parse_args()

    files = sorted((os.path.join(a.set, f) for f in os.listdir(a.set) if os.path.isfile(os.path.join(a.set, f))), reverse=a.reverse)
    work = tempfile.mkdtemp(prefix='e2e-')
    out, slog, rlog = (os.path.join(work, x) for x in ('out', 'slog', 'rlog'))
    for d in (out, slog, rlog):
        os.makedirs(d)
    env = dict(os.environ)
    for kv in a.env:
        k, v = kv.split('=', 1)
        env[k] = v
    renv = dict(os.environ)
    for kv in a.renv:
        k, v = kv.split('=', 1)
        renv[k] = v

    scmd = [a.send, 'send', *files, '--local-only', '--temp-key', '--log-dir', slog]
    if a.compress:
        scmd += ['--compress', a.compress]
    sp = subprocess.Popen(scmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, env=env, text=True, bufsize=1)
    sout = []
    samples = []
    ticket = None
    asked = threading.Event()
    got_ticket = threading.Event()
    t_start = [None]

    def reader():
        nonlocal ticket
        buf = ''
        fd = sp.stdout.fileno()
        while True:
            b = os.read(fd, 4096)
            if not b:
                break
            s = b.decode('utf-8', 'replace')
            buf += s
            sout.append(s)
            if a.progress_samples and t_start[0] is not None:
                for part in re.split(r'[\r\n]', s):
                    if '%' in part and '/' in part:
                        samples.append((round(time.time() - t_start[0], 2), part.strip()))
            m = re.search(r'receive (endpoint[a-z0-9]+)', buf)
            if m and not ticket:
                ticket = m.group(1)
                got_ticket.set()
            if '허용할까요' in buf and not asked.is_set():
                asked.set()
                time.sleep(0.2)
                try:
                    sp.stdin.write('y\n')
                    sp.stdin.flush()
                except Exception:
                    pass
            buf = buf[-4000:]

    threading.Thread(target=reader, daemon=True).start()
    if not got_ticket.wait(60):
        sp.kill()
        print(json.dumps({'ok': False, 'err': 'no ticket', 'out': ''.join(sout)[-2000:]}))
        return 1
    time.sleep(a.think)
    rcmd = [a.recv, 'receive', ticket, '-o', out, '-y', '--local-only', '--temp-key', '--log-dir', rlog]
    if a.rcompress and a.rcompress != 'none':
        rcmd += ['--compress', a.rcompress]
    t0 = time.time()
    t_start[0] = t0
    rp = subprocess.Popen(rcmd, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, env=renv)
    rsamples = []

    def rreader():
        while True:
            b = os.read(rp.stdout.fileno(), 65536)
            if not b:
                break
            if a.progress_samples:
                for part in re.split(r'[\r\n]', b.decode('utf-8', 'replace')):
                    if '%' in part and '/' in part:
                        rsamples.append((round(time.time() - t0, 2), part.strip()))

    threading.Thread(target=rreader, daemon=True).start()
    deadline = t0 + a.timeout
    first_done = None
    while time.time() < deadline:
        sd, rd = sp.poll() is not None, rp.poll() is not None
        if sd and rd:
            break
        if (sd or rd) and first_done is None:
            first_done = time.time()
        if first_done and time.time() - first_done > 10:
            break
        time.sleep(0.1)
    for p in (sp, rp):
        if p.poll() is None:
            p.kill()
    time.sleep(0.3)

    got = sorted(os.listdir(out))
    parts = [f for f in got if f.endswith('.p2ps-part')]
    same = 0
    for f in files:
        q = os.path.join(out, os.path.basename(f))
        if os.path.exists(q) and sha(q) == sha(f):
            same += 1
    slogtxt = ''
    for f in os.listdir(slog):
        slogtxt += open(os.path.join(slog, f), encoding='utf-8', errors='replace').read()
    rlogtxt = ''
    for f in os.listdir(rlog):
        rlogtxt += open(os.path.join(rlog, f), encoding='utf-8', errors='replace').read()
    m = re.search(r'전송량 [^·]+· ([0-9.]+)초', slogtxt)
    comp = [l for l in slogtxt.splitlines() if '] 압축: 자동' in l or '] 압축: 압축' in l or ('] 압축: ' in l and '배 (원본' in l)]
    rcomp = [l for l in rlogtxt.splitlines() if '] 압축: ' in l and '배 (원본' in l]
    live = [l.split('] ', 1)[1] for l in slogtxt.splitlines() if '] 압축: 지금' in l]
    res = {
        'ok': same == len(files) and not parts and sp.returncode == 0 and rp.returncode == 0,
        'files': len(files), 'same': same, 'parts': len(parts),
        'send_rc': sp.returncode, 'recv_rc': rp.returncode,
        'secs': float(m.group(1)) if m else None,
        'compress': comp[-1].split('] ', 1)[1] if comp else None,
        'rcompress': rcomp[-1].split('] ', 1)[1] if rcomp else None,
        'live': live,
        'work': work,
    }
    if a.progress_samples:
        res['progress'] = samples
        res['rprogress'] = rsamples
    if a.expect_fail:
        res['ok'] = not res['ok'] and not parts
    print(json.dumps(res, ensure_ascii=False))
    if not a.keep_logs:
        shutil.rmtree(work, ignore_errors=True)
    return 0 if res['ok'] else 1


if __name__ == '__main__':
    sys.exit(main())
