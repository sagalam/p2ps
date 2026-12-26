#!/usr/bin/env bash
# 주변 기기 두 PC 흉내 (v0.6.4, root 필요, 리눅스): 네트워크 공간 desk(어댑터 하나)와 lap(Wi-Fi + 핫스팟).
# 12/26 실측 상황 = 노트북에서 운영체제가 멀티캐스트에 핫스팟 어댑터(192.168.137.1)를 고른다.
#   사용: tools/mdns/run.sh      (ONE = v0.6.3처럼 어댑터 하나만)
set -u
HERE=$(cd "$(dirname "$0")" && pwd)
[ -f "$HERE/Cargo.lock" ] || cp "$HERE/../../Cargo.lock" "$HERE/Cargo.lock"
cargo build --manifest-path "$HERE/Cargo.toml" --target-dir "$HERE/../../target/mdns" 2>&1 | tail -1
B="$HERE/../../target/mdns/debug/p2ps-mdns-sim"
D="ip netns exec p2desk"; L="ip netns exec p2lap"; ID=$(mktemp)
clean() { for n in p2desk p2lap; do ip netns pids $n 2>/dev/null | xargs -r kill 2>/dev/null; done; wait 2>/dev/null; ip netns del p2desk 2>/dev/null; ip netns del p2lap 2>/dev/null; }
trap 'clean; rm -f "$ID"' EXIT
hot_on() { $L ip link add ts0 type veth peer name ts1; $L ip link set ts1 up; $L ip addr add 192.168.137.1/24 dev ts0; $L ip link set ts0 up; $L ip route add 224.0.0.0/4 dev ts0; }
hot_off() { $L ip link del ts0; }
setup() {
  clean; : > "$ID"; ip netns add p2desk; ip netns add p2lap; ip link add d0 netns p2desk type veth peer name l0 netns p2lap
  $D ip addr add 192.168.50.2/24 dev d0; $D ip link set d0 up; $D ip link set lo up; $D ip route add default dev d0
  $L ip addr add 192.168.50.3/24 dev l0; $L ip link set l0 up; $L ip link set lo up; $L ip route add default dev l0
}
pair() { # 이름, 받는 쪽, 보내는 쪽
  $2 "$B" recv "$ID" & sleep 3; printf '%s: ' "$1"; $3 "$B" send "$ID"
}
for one in 1 ""; do
  if [ -n "$one" ]; then export ONE=1; echo "== 어댑터 하나만 (v0.6.3)"; else unset ONE; echo "== LAN 어댑터 모두 (v0.6.4)"; fi
  setup; pair "핫스팟 없음, 데스크톱 → 노트북" "$L" "$D"
  setup; hot_on; pair "핫스팟이 기본, 데스크톱 → 노트북" "$L" "$D"
  setup; hot_on; pair "핫스팟이 기본, 노트북 → 데스크톱" "$D" "$L"
done
echo "== 켜져 있는 동안 핫스팟을 10초에 켜고 22초에 끔, 34초에 노트북 탐색 끔 (데스크톱에서 본 노트북)"
setup; $L "$B" recv "$ID" & R=$!; sleep 3
$D "$B" watch "$ID" 48 & W=$!
sleep 10; hot_on; sleep 12; hot_off; sleep 12
$L ip addr show dev l0 | grep -q 192.168.50.3 && kill $R 2>/dev/null; ip netns pids p2lap | xargs -r kill 2>/dev/null
wait $W
echo "== 노트북이 데스크톱을 보는 동안 핫스팟을 10초에 켜고 22초에 끔 (노트북의 찾기가 살아 있는지)"
setup; $D "$B" recv "$ID" & sleep 3
$L "$B" watch "$ID" 40 & W=$!
sleep 10; hot_on; sleep 12; hot_off; sleep 5; ip netns pids p2desk | xargs -r kill 2>/dev/null; sleep 1
$D "$B" recv "$ID.2" & wait $W; rm -f "$ID.2"
