#!/usr/bin/env bash
# 회선 흉내: 루프백(lo)을 tc로 묶고 세트를 보낸다 (root 필요, 리눅스).
#   중계 흉내(기본): RATE=1mbit, 보내는 쪽 P2PS_TEST_PRETEND_RELAY=1
#   LAN 흉내:        RATE=93mbit BURST=256kbit RELAY=0
# 사용 예:
#   BURST=32kbit SETS="1_code_files" BINS="/path/p2ps-old /path/p2ps-new" tools/relaysim.sh
#   EXTRA="--env P2PS_TEST_NO_FAST_SWITCH=1" RATE=93mbit RELAY=0 tools/relaysim.sh
# 흉내 중에는 빌드를 같이 돌리지 말 것 (CPU가 적으면 시간이 흔들림).
set -u
HERE=$(cd "$(dirname "$0")" && pwd)
BURST=${BURST:-32kbit}
RATE=${RATE:-1mbit}
RELAY=${RELAY:-1}
SETS=${SETS:-"1_code_files 2_big_text"}
BINS=${BINS:-target/release/p2ps}
ROOT=${ROOT:-testset/out}
EXTRA=${EXTRA:-}
tc qdisc del dev lo root 2>/dev/null
tc qdisc add dev lo root tbf rate "$RATE" burst "$BURST" limit 3600000 || exit 1
trap 'tc qdisc del dev lo root 2>/dev/null' EXIT
for s in $SETS; do
  for b in $BINS; do
    echo "== $s · $b · rate $RATE burst $BURST relay $RELAY $EXTRA"
    R=""
    [ "$RELAY" = 1 ] && R="--env P2PS_TEST_PRETEND_RELAY=1"
    # shellcheck disable=SC2086
    python3 -I "$HERE/e2e.py" --send "$b" --recv "$b" --set "$ROOT/$s" $R $EXTRA --timeout 900 ${KEEP:+--keep-logs} ${PROG:+--progress-samples}
  done
done
