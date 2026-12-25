#!/usr/bin/env python3
"""남은 시간 표시가 실제와 얼마나 맞았는지 (표시 ÷ 실제), 0으로 보인 속도 줄이 몇 개인지 센다.

사용: python3 -I tools/etacheck.py 파일...
- relaysim.sh 결과(PROG=1) → 보내는 쪽·받는 쪽 표본
- CLI 로그(p2ps-log-*.txt), 앱 로그(p2ps-app-*.txt, v0.6.3부터 진행 줄이 있음)

"계산 중"이 끝난 뒤 ~ 끝 10초 전만 본다. 통과 기준(v0.6.3): 오차 가운데값 20% 이하, 2배 넘게 틀린 줄 5% 이하.
"""
import json
import re
import statistics
import sys

LEFT = re.compile(r'남은 약 (?:(\d+)시간 )?(?:(\d+)분 ?)?(?:(\d+)초)?')
ZERO = re.compile(r'(?<![\d.])0(?:\.0+)? (?:MB/s|Mbps)')


def report(name, rows, end):
    """rows = [(초, 줄)], end = 데이터가 끝난 때(초)."""
    v, zero, calc = [], 0, 0
    first = None
    for t, line in rows:
        zero += bool(ZERO.search(line))
        calc += '계산 중' in line
        m = LEFT.search(line)
        if not m or end - t <= 10:
            continue
        shown = int(m[1] or 0) * 3600 + int(m[2] or 0) * 60 + int(m[3] or 0)
        first = first or (t, shown, end - t)
        v.append(shown / (end - t))
    if not v:
        print(f'{name}: 남은 시간 줄 없음 (10초보다 짧은 전송) · 0으로 보인 줄 {zero}/{len(rows)}')
        return
    med = statistics.median(abs(x - 1) for x in v)
    bad = sum(x > 2 or x < 0.5 for x in v)
    ok = med <= 0.2 and bad <= 0.05 * len(v)
    print(
        f"{name}: {'통과' if ok else '불합격'} · 오차 가운데값 {med * 100:.0f}% · 2배 넘게 틀림 {bad}/{len(v)}"
        f" · 표시÷실제 {min(v):.2f}~{max(v):.2f} · 첫 표시 {first[0]:.0f}초에 {first[1]}초(실제 {first[2]:.0f})"
        f" · 0으로 보인 줄 {zero}/{len(rows)}"
    )


def last_moving(rows):
    """진행률이 100%가 된 때(없으면 마지막 줄)."""
    for t, line in rows:
        if line.startswith('100.0%'):
            return t
    return rows[-1][0]


for path in sys.argv[1:]:
    text = open(path, encoding='utf-8', errors='replace').read()
    if text.lstrip().startswith('=='):
        head = ''
        for line in text.splitlines():
            if line.startswith('=='):
                head = line[3:]
            elif line.startswith('{'):
                d = json.loads(line)
                for key, who in (('progress', '보냄'), ('rprogress', '받음')):
                    rows = d.get(key) or []
                    if rows:
                        report(f'{head} [{who}]', rows, last_moving(rows))
        continue
    rows = []
    for line in text.splitlines():
        m = re.match(r'\[\s*(?:(\d+):(\d+):)?([\d.]+)\]\s+([\d.]+%  .*)', line)
        if m:
            rows.append((int(m[1] or 0) * 3600 + int(m[2] or 0) * 60 + float(m[3]), m[4]))
    if rows:
        report(path.rsplit('/', 1)[-1], rows, last_moving(rows))
    else:
        print(f"{path.rsplit('/', 1)[-1]}: 진행 줄 없음")
