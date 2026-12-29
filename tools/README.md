# tools — 개발용 시험 도구 (배포물에 들어가지 않음)

리눅스 샌드박스에서 앱·CLI끼리 주고받으며 동작과 압축·회선 흉내를 확인하는 도구예요. 앱·CLI 빌드와는 상관없어요.
개인정보(IP·기기 ID·티켓·사용자 이름)는 들어 있지 않고, 실행해도 결과에 남기지 않아요(티켓은 메모리에서만 씀).

| 파일 | 하는 일 |
|---|---|
| `e2e.py` | CLI ↔ CLI 왕복 한 번(같은 PC, `--local-only --temp-key`) → JSON 한 줄(해시 비교·시간·압축 줄) |
| `relaysim.sh` | `tc`로 루프백을 1 Mbit(중계 흉내)·93 Mbit(LAN 흉내) 등으로 묶고 세트를 보냄 (root 필요) |
| `nssim.sh` | (v0.6.3) 네트워크 공간 두 개로 양방향을 따로 묶는 느린 중계 흉내 (390 kbit, 진행 줄 표본 포함) |
| `mdns/run.sh` | (v0.6.4) 주변 기기 두 PC 흉내: 핫스팟 어댑터가 기본인 노트북, 켜고 끄기 (root 필요) |
| `app_e2e.py` | (v0.7.0) **진짜 앱 두 개**를 띄워 보내기·받기·확인 코드·거절·그만두기·신뢰·설정을 끝까지 눌러 봄. `--app-b`로 옛 버전과 호환도 봄 (root 필요) |
| `win_app.py` | (v0.7.1) 진짜 Windows에서 앱을 켜 작은 창 · 맨 위 고정 · 끌기 · 단축키 · 트레이로 시작을 확인한다 (`desktop-build`가 돌린다). |
| `sumsim.py` | `relaysim.sh` 출력 요약 한 줄씩 |
| `etacheck.py` | (v0.6.3) 남은 시간 표시 ÷ 실제, 0으로 보인 속도 줄 수 (흉내 결과·CLI 로그·앱 로그) |
| `probesim.py` | 코덱 재기 조각 세 군데의 zstd 19 · xz 6 압축률 (v0.6.2 xz 보정 값 포함) |
| `bcj.c` | x86 필터 C 참고 구현(LZMA SDK `Bra86.c` 방식, 퍼블릭 도메인). Rust `p2ps-core::bcj`와 같은 출력인지 비교용 |

## 준비
```bash
apt-get install -y iproute2          # tc
pip install --break-system-packages zstandard   # probesim.py
gcc -O2 -o tools/bcj tools/bcj.c
cargo build --release -p p2ps-cli
```
앱 자동 시험(`app_e2e.py`)은 따로 더 필요해요 (Python 3.12 이상):
```bash
apt-get install -y libwebkit2gtk-4.1-dev libayatana-appindicator3-dev librsvg2-dev libxdo-dev libssl-dev pkg-config \
  webkit2gtk-driver xvfb openbox dbus-x11 iproute2 xdotool x11-utils
cargo build -p p2ps-desktop && sudo -E python3 -I tools/app_e2e.py
```
시험 세트는 저장소에 없어요(용량). `testset/out/<세트 이름>/` 아래 파일을 두고 `ROOT=`로 가리켜요.

## 예
```bash
# 중계 흉내 1 Mbit, 세트 1·2
ROOT=/path/testset/out SETS="1_code_files 2_big_text" BINS="target/release/p2ps" sudo -E tools/relaysim.sh | tee r.txt
python3 -I tools/sumsim.py r.txt

# LAN 흉내 93 Mbit + 레벨 바로 바꾸기 끄기 비교
RATE=93mbit BURST=256kbit RELAY=0 EXTRA="--env P2PS_TEST_NO_FAST_SWITCH=1" ROOT=... sudo -E tools/relaysim.sh

# x86 필터가 C와 같은지
./tools/bcj enc 1048576 < some.exe > ref.bin
P2PS_BCJ_IN=some.exe P2PS_BCJ_REF=ref.bin P2PS_BCJ_CHUNK=1048576 cargo test -p p2ps-core --lib matches_c
```

## 시험용 환경 변수 (보내는 쪽, 릴리스 빌드에도 있음)
- `P2PS_TEST_PRETEND_RELAY=1` 경로를 중계로 보고 중계 대책을 켬
- `P2PS_TEST_CORRUPT_COMPRESSED=1` 압축 청크 하나를 일부러 깨뜨림(받는 쪽 실패 처리 확인)
- `P2PS_TEST_NO_FAST_SWITCH=1` (v0.6.2) 스트림 레벨 "바로 바꾸기" 끄기 — v0.6.0처럼 5%·두 번
- `P2PS_TEST_NO_BCJ=1` (v0.6.2) x86 필터 끄기
- `P2PS_TEST_LAN_XZ=1` (v0.6.3) 회선 30 Mbps 이상에서도 xz를 후보에 넣기 (중계는 원래 넣음)
