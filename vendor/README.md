# vendor — 고친 크레이트 사본

주변 기기(mDNS)에 쓰는 크레이트 두 개를 고쳐서 넣은 것이다 (v0.6.4). 워크스페이스 `Cargo.toml`의 `[patch.crates-io]`가 이 사본을 쓰게 한다.
고친 곳에는 `(P2PS)` 주석이 있다.

| 폴더 | 원본 | 라이선스 | 저작자 |
|---|---|---|---|
| `iroh-mdns-address-lookup` | [0.6.1](https://crates.io/crates/iroh-mdns-address-lookup/0.6.1) | MIT OR Apache-2.0 | n0 team |
| `swarm-discovery` | [0.6.6](https://crates.io/crates/swarm-discovery/0.6.6) | Apache-2.0 | Roland Kuhn |

## 왜
- 원본은 운영체제가 고른 **어댑터 하나로만** 알리고 듣는다. Windows에서 모바일 핫스팟·Hyper-V·VPN 어댑터가 그 자리를 차지하면 같은 공유기의 PC끼리 서로 안 보인다 (12/26 실측).
- 원본은 받는 소켓 **하나만** 오류로 끝나도 찾기와 알리기가 모두 멈춘다. Windows에서는 버퍼(1,472바이트)보다 큰 패킷 하나도 오류다.

## 고친 것
- `iroh-mdns-address-lookup`: `multicast_interfaces_v4`(시작할 때), `set_multicast_interfaces_v4`(켜져 있는 동안), `interface_status`. 15초마다 어댑터를 다시 확인한다.
  - (v0.7.0) 주소를 묻는 중(약 10초)에 그 기기가 나타나면 원본은 물어본 쪽에만 답하고 구독자에게는 알리지 않는데, 캐시에는 넣어서 그 기기가 켜져 있는 동안 끝내 알리지 않았다.
    그래서 안 보이는 기기로 보내기에 실패한 직후 상대가 보이기를 켜면 목록에 안 떴다. 이제 늘 알린다. `tools/app_e2e.py`의 `show_again`이 확인한다.
- `swarm-discovery`
  - 받기 오류가 나도 계속 받는다. 버퍼는 9,000바이트(RFC 6762 §17의 상한).
  - 어댑터를 빼면 그 어댑터의 소켓만 닫는다(원본은 닫지 않았다). 이미 있는 어댑터를 다시 넣으면 멀티캐스트 가입만 새로 한다.
  - 같은 답을 여러 어댑터로 들어도 한 기기로 센다.
  - `InterfaceStatus`: 열린 어댑터, 안 되는 어댑터와 이유, 들은 알림 수.
- 둘 다 예제·시험·dev-dependencies는 뺐다.

## 버전을 올릴 때
원본에 같은 기능이 들어갔는지 먼저 보고, 들어갔으면 이 폴더와 `[patch.crates-io]`를 지운다. 아니면 새 원본에 `(P2PS)` 부분을 옮긴다.
