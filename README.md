# P2PS

PC끼리 파일을 **서버에 맡기지 않고 바로** 주고받는 도구예요. 고등학교 동아리 프로젝트예요.

- 가까우면 최고속(같은 네트워크 직통), 멀어도 연결(홀 펀칭, 안 되면 중계 서버).
- 모든 경로가 종단 간 암호화돼요. 중계 서버도 내용을 볼 수 없어요.
- 연결 엔진은 [iroh](https://github.com/n0-computer/iroh)(QUIC)를 써요.

> ⚠️ **지금은 부스 시연용 테스트 빌드예요.** 코드 서명이 없고, 이후 버전과 호환되지 않아요.

## 데스크톱 앱 (Windows, v0.2.0~, 지금 v0.5.2)

GitHub Actions의 `desktop-build` 실행 결과(Artifacts)에서 받을 수 있어요(7일 보관).

- `P2PS_<버전>_x64-setup.exe` — 설치 파일. 관리자 권한 없이 내 계정에만 설치돼요.
- `P2PS_<버전>_x64_ko-KR.msi` — 학교·회사 PC용. 관리자가 설치해요(모든 계정).
- `P2PS-portable.exe` — 설치 없이 바로 실행 (Windows 10/11에 기본으로 있는 WebView2를 써요).

보내는 PC에서 파일을 고르거나 끌어다 놓은 뒤 받는 PC를 골라요.

- **주변 기기** (v0.3.0~): 같은 네트워크에서 "주변 기기로 탐색"(꺼짐·10분 동안·앱을 켜 둔 동안)을 켠 P2PS에 티켓 없이 바로 보내요.
- **신뢰하는 기기** (v0.3.0~): 서로 수락한 기기끼리는 탐색을 꺼 둬도 바로 보내요. 7일 유지, 주고받을 때마다 다시 7일. 기기마다 "바로 받기"·"수락 후 받기".
- **티켓**: 티켓을 받는 PC의 "파일 받기" 칸에 붙여 넣고, 양쪽 확인 코드가 같으면 보내는 PC에서 허용해요. 앱과 CLI(v0.1.2~)끼리도 이 방법으로 주고받아요.

v0.4.0에서 더한 것:
- 신뢰 기간을 기기마다 1일·7일·30일·무제한으로, 새로 신뢰할 때 기본 기간도 설정에서.
- 창을 닫으면 트레이로(선택), Windows 알림(파일이 왔을 때·연결 요청·신뢰 신청·완료·멈춤, 종류마다 끄기).
- 메인 화면 꾸미기: 프리셋 5개 + 칸마다 켜기·순서·너비. 주변 기기·신뢰하는 기기·이 PC 칸.
- 설정 화면을 왼쪽 세로 메뉴로.
- 전송 방식(실험): 혼잡 제어 CUBIC/BBR3/NewReno, QUIC 창 크기, 보내는 속도 상한, QUIC 통계 기록, 속도 시험(`p2ps/bench/0`, 디스크 없이 네트워크만)과 결과 비교 표.

v0.5.0에서 더한 것:
- **청크 압축 (lz4·zstd, 기본 켜짐).** 파일을 고르는 동안 이 PC에서 코덱 속도를 재 두고, 보내면서 회선 속도를 재서
  가장 빨리 끝나는 코덱을 8청크마다 다시 골라요(계산형 자동 선택). 안 줄어드는 청크는 원본으로 보내요.
- HELLO `caps`로 협상해서 v0.4.0 이하와도 그대로 주고받아요(원본으로). 압축을 끄면 보내지도 받지도 않아요.
- 받는 쪽은 청크 헤더의 원본 길이까지만 풀어요(압축 폭탄 방지). 해시·루트 해시는 원본 기준 그대로.
- 전송 화면·완료 화면·기록에 **체감 속도(원본 기준)와 회선 속도**를 같이 보여요.
- 설계·실측 근거는 프로젝트 문서 `claude/P2PS-compression-v1.md`(저장소 밖).

v0.5.1에서 고친 것 (12/12 실측 반영):
- 안 줄어드는 데이터(사진·ZIP)에서 점수가 같으면 zstd 19를 고르던 문제 → 가벼운 쪽(lz4)을 고르고,
  원본만 나가는 중에는 로그·화면에 `원본(안 줄어듦)`으로 보여요.
- 병목 판단: QUIC 상태(RTT·혼잡 창·손실, BBR3면 대역폭 추정)를 같이 봐서, 손실 없이 받는 쪽만 느린 경우는
  회선이 느리다고 착각하지 않아요. 로그에 `병목 판단 회선 N · 받는 쪽 N · 압축 계산 N`이 남아요.
- 받는 쪽: 임시 파일을 청크마다 다시 열지 않고 한 번만 열어 두고, 다 받은 파일은 받는 중에 미리 저장 확정(fsync),
  마무리(이름 바꾸기 등)는 동시에 8개씩. 로그에 `마무리(저장 확정·이름 바꾸기): 파일 N개 · X초`가 남아요.

v0.5.2에서 고친 것 (12/12 실측 분석 반영, 프로토콜 그대로):
- 받는 쪽: 파일 하나를 다 받으면 **받는 중에** 저장 확정·출처 표시(MOTW)·닫기까지 해 둬요. Windows 백신 검사가
  파일을 닫을 때 몰리는데(파일당 약 5 ms), 그걸 데이터 받기와 겹치게 해서 끝의 마무리에는 이름 바꾸기만 남아요.
- 받는 쪽: 임시 파일 준비를 ACCEPT 뒤 백그라운드로 옮겨서, 파일이 많아도 보내는 쪽이 기다리지 않아요.
- 로그에 `단계별 시간: 임시 파일 준비 … · 받는 중 미리 마무리 …: 저장 확정 · 출처 표시 · 닫기 … · 끝에서 기다림 … · 이름 바꾸기 …`.
- 보내는 쪽: 잘 줄어드는 8 MiB 이상 파일은 청크를 1 MiB로 키워 압축률을 올려요(받는 쪽은 옛 버전도 그대로 받아요).
- 보내는 쪽: 같은 기기에 30분 안에 다시 보내면 지난번에 잰 회선 속도로 시작해요(앱이 켜져 있는 동안만).

자세한 내용은 [`dist-assets/APP-USAGE-ko.txt`](dist-assets/APP-USAGE-ko.txt).

## CLI 사용법 (Windows)

GitHub Actions의 `windows-build` 실행 결과(Artifacts)에서 `p2ps.exe`를 받을 수 있어요(7일 보관).

```powershell
# 보내는 PC
.\p2ps.exe send 보낼파일.zip
# → 화면에 나온 ".\p2ps.exe receive <티켓>" 한 줄을 통째로 받는 PC로 전달

# 받는 PC (그 한 줄을 그대로 붙여 넣기)
.\p2ps.exe receive <티켓>
```

1. 받는 PC가 연결하면 양쪽 화면에 **확인 코드 6자리**가 떠요. 같을 때만 보내는 PC에서 `y`를 눌러 허용해요.
2. 전송 중에 현재 경로(**LAN 직통 연결 / 기기 간 직통 / 중계 서버 경유**)와 속도(최근 3초 평균), 남은 시간이 표시돼요.
   Ctrl+C로 그만두면 상대에게도 바로 알리고, 받다 만 임시 파일은 지워요.
3. 청크마다 BLAKE3 해시를 확인하고, 끝나면 파일 전체(루트 해시)를 비교해요.
4. 압축(v0.5.0~): 기본 `--compress auto`. `off` · `lz4` · `zstd:N`(시험용)도 있어요.

자세한 내용은 [`dist-assets/USAGE-ko.txt`](dist-assets/USAGE-ko.txt).

## 구성

| 경로 | 내용 |
|---|---|
| `crates/p2ps-core` | iroh 연결, 전송 프로토콜(`p2ps/xfer/0`, CBOR), 청크·BLAKE3, 청크 압축(lz4·zstd, 계산형 자동 선택), 확인 코드, 파일명 안전 규칙, 기기 키, 진행률·속도 계산(CLI·UI 공용) |
| `crates/p2ps-cli` | 터미널 도구 `p2ps.exe` |
| `apps/p2ps-desktop` | 데스크톱 앱 (Tauri 2). `src-tauri/`는 Rust, `ui/`는 화면(HTML·CSS·JS, 빌드 도구 없음) |
| `docs/` | GitHub Pages (`sagalam.github.io/p2ps`). 앱이 읽는 `relays.json` |

## 보안 메모

- 첫 연결 승인 + 확인 코드로 티켓이 엉뚱한 사람에게 가도 막아요.
- 티켓 없이 받는 건 "주변 기기로 탐색"을 켰거나 서로 신뢰하는 기기일 때만이고, 그 밖의 연결은 받는 PC가 문 앞에서 거절해요.
  주변 기기 알림(mDNS)에는 별명·기기 ID·같은 네트워크 주소만 들어가고, 별명은 n0 DNS 같은 인터넷 서버에 올리지 않아요.
- 받은 파일 이름은 정리해요(경로 탈출 차단, 제어 문자·방향 제어 문자 제거, Windows 예약 이름 처리). Windows에서는 받은 파일에 Mark-of-the-Web을 붙여요.
- 기기 키는 `%LOCALAPPDATA%\P2PS\device.key`(CLI)·`desktop.key`(앱)에 Windows DPAPI로 암호화해 저장해요.
  앱과 CLI는 키가 달라서 한 PC에서 같이 켜도 기기 ID가 겹치지 않아요.
- 받는 PC·보내는 PC가 이미 감염된 경우, 일부러 악성 파일을 보내는 경우는 막지 못해요.

## 라이선스

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE) or <http://www.apache.org/licenses/LICENSE-2.0>)
- MIT license ([LICENSE-MIT](LICENSE-MIT) or <http://opensource.org/licenses/MIT>)

at your option.

### Contribution

Unless you explicitly state otherwise, any contribution intentionally submitted
for inclusion in the work by you, as defined in the Apache-2.0 license, shall be
dual licensed as above, without any additional terms or conditions.
