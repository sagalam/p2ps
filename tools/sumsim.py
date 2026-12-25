#!/usr/bin/env python3
"""relaysim.sh 출력(== 머리 줄 + e2e.py JSON 줄)을 한 줄씩 요약한다. 사용: python3 -I tools/sumsim.py 결과.txt"""
import json
import re
import sys

hdr = None
for line in open(sys.argv[1], encoding='utf-8'):
    if line.startswith('=='):
        hdr = line.strip()[3:]
        continue
    try:
        d = json.loads(line)
    except ValueError:
        continue
    c = d.get('compress') or ''
    ratio = re.search(r'([0-9.]+)배', c)
    chunks = re.search(r'체감 [0-9.]+ Mbps · (.*?) · 마지막', c)
    comp = re.search(r'압축 계산 (\d+(?:\(중계 판단 \d+\))?)', c)
    filt = re.search(r'x86 필터 (\d+)청크', c)
    print(
        f"{(hdr or '')[:80]:80s} ok={d['ok']} {d['secs']}s {ratio.group(1) if ratio else ''}x"
        f" | {chunks.group(1) if chunks else ''} | cmp {comp.group(1) if comp else ''}"
        f"{' | x86 ' + filt.group(1) if filt else ''}"
    )
