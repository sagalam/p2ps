#!/usr/bin/env python3
"""코덱 재기(compress::probe_spots) 조각 세 군데를 흉내 내 zstd 19 · xz 6 압축률을 보여 준다.

사용: python3 -I tools/probesim.py 세트폴더 [--bcj 필터실행파일]
  --bcj: tools/bcj (bcj.c를 gcc로 빌드한 것)를 주면 PE 파일 조각에 x86 필터를 씌운 뒤 잰다 (v0.6.2와 같게).
필요: pip install zstandard
"""
import argparse
import lzma
import os
import subprocess

import zstandard as z

P = 131072


def is_pe(head):
    if len(head) < 0x40 or head[:2] != b'MZ':
        return False
    lf = int.from_bytes(head[0x3C:0x40], 'little')
    if lf + 6 > len(head) or head[lf:lf + 4] != b'PE\0\0':
        return False
    return int.from_bytes(head[lf + 4:lf + 6], 'little') in (0x8664, 0x14C)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument('dir')
    ap.add_argument('--bcj')
    a = ap.parse_args()
    fs = sorted(f for f in os.listdir(a.dir) if os.path.isfile(os.path.join(a.dir, f)))
    sizes = [os.path.getsize(os.path.join(a.dir, f)) for f in fs]
    tot = sum(sizes)
    spots = []
    for k in range(3):
        at = tot * k // 3
        for i, s in enumerate(sizes):
            if at < s:
                st = min(at, max(0, s - P))
                if (i, st) not in [(x, y) for x, y, _ in spots]:
                    spots.append((i, st, min(P, s - st)))
                break
            at -= s
    data = []
    for i, st, n in spots:
        path = os.path.join(a.dir, fs[i])
        with open(path, 'rb') as f:
            head = f.read(4096)
            f.seek(st)
            x = f.read(n)
        if a.bcj and is_pe(head):
            # bcj는 입력 전체를 청크 하나로 보고 ip = 0에서 시작하므로, 조각 시작 위치는 반영하지 못함 (근사)
            x = subprocess.run([a.bcj, 'enc', str(len(x))], input=x, capture_output=True, check=True).stdout
        data.append(x)
    for (i, st, n), x in zip(spots, data):
        a19 = len(x) / len(z.ZstdCompressor(level=19).compress(x))
        b6 = len(x) / len(lzma.compress(x, preset=6, check=lzma.CHECK_NONE))
        print(fs[i], st, 'z19 %.3f xz6 %.3f' % (a19, b6))
    t = sum(len(x) for x in data)
    z19 = t / sum(len(z.ZstdCompressor(level=19).compress(x)) for x in data)
    first = data[0]
    r = (len(first) / len(lzma.compress(first, preset=6, check=lzma.CHECK_NONE))) / (len(first) / len(z.ZstdCompressor(level=19).compress(first)))
    print('z19 세 군데 %.3f · xz6 보정(v0.6.2) %.3f' % (z19, r * z19))


if __name__ == '__main__':
    main()
