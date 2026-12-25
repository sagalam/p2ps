#!/usr/bin/env bash
# 느린 중계 흉내 (v0.6.3): 네트워크 공간 두 개를 veth로 잇고 **양방향을 따로** 묶는다 (root 필요, 리눅스).
# relaysim.sh는 루프백 하나를 양방향이 같이 써서, 1 Mbit보다 느리면 받는 쪽 확인(PROGRESS)이 데이터 뒤에 줄을 선다.
#   사용: ROOT=세트폴더 RATE=390kbit SETS="7_userexe" BINS="target/release/p2ps" tools/nssim.sh > r.txt
#   LIMIT = 대기열 깊이(바이트). 390 kbit에서 3600000이면 74초치라 실제 중계(12/25 로그)보다 훨씬 깊다 → 기본 256 KiB.
set -u
HERE=$(cd "$(dirname "$0")" && pwd)
RATE=${RATE:-390kbit}
BURST=${BURST:-32kbit}
LIMIT=${LIMIT:-262144}
SETS=${SETS:-"7_userexe 2_big_text"}
BINS=${BINS:-target/release/p2ps}
ROOT=${ROOT:-testset/out}
EXTRA=${EXTRA:-}
WRAP=$(mktemp)
cleanup() { ip netns del p2psrx 2>/dev/null; ip link del p2pstx0 2>/dev/null; rm -f "$WRAP"; }
trap cleanup EXIT
ip netns del p2psrx 2>/dev/null
ip netns add p2psrx && ip link add p2pstx0 type veth peer name p2psrx0 && ip link set p2psrx0 netns p2psrx || exit 1
ip addr add 10.77.0.1/24 dev p2pstx0 && ip link set p2pstx0 up
ip netns exec p2psrx sh -c 'ip addr add 10.77.0.2/24 dev p2psrx0; ip link set p2psrx0 up; ip link set lo up'
tc qdisc add dev p2pstx0 root tbf rate "$RATE" burst "$BURST" limit "$LIMIT" || exit 1
ip netns exec p2psrx tc qdisc add dev p2psrx0 root tbf rate "$RATE" burst "$BURST" limit "$LIMIT" || exit 1
for s in $SETS; do
  for b in $BINS; do
    printf '#!/bin/sh\nexec ip netns exec p2psrx "%s" "$@"\n' "$(realpath "$b")" > "$WRAP"
    chmod +x "$WRAP"
    echo "== $s · $b · rate $RATE burst $BURST limit $LIMIT 양방향 따로 $EXTRA"
    # shellcheck disable=SC2086
    python3 -I "$HERE/e2e.py" --send "$b" --recv "$WRAP" --set "$ROOT/$s" --env P2PS_TEST_PRETEND_RELAY=1 $EXTRA --timeout 900 --progress-samples
  done
done
