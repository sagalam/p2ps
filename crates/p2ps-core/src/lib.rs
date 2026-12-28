//! P2PS 핵심 라이브러리.
//!
//! - [`net`]: iroh 엔드포인트 만들기, 티켓, 현재 연결 경로(LAN 직통 / 기기 간 직통 / 중계) 판별
//! - [`proto`]: 프레이밍(`u32 길이 | u8 종류 | 페이로드`)과 CBOR 메시지 (D3, D50)
//! - [`chunk`]: 청크 크기 공식(D14)과 루트 해시 방식 A(D50)
//! - [`compress`]: 청크 압축(v0.5.0, lz4·zstd, 계산형 자동 선택, 원본 길이까지만 풀기)
//! - [`bcj`]: 실행 파일(PE)용 x86 필터 (v0.6.2, CHUNK `filter` = 1)
//! - [`confirm`]: PC↔PC 확인 코드 6자리(D20, D50)
//! - [`transfer`]: 보내기·받기 흐름
//! - [`progress`]: 진행률·단계, 이동 평균 속도, 남은 시간 (CLI·UI 공용)
//! - [`sanitize`]: 받은 파일 안전 규칙(D17)
//! - [`device_key`]: 기기 키 저장(D45)
//! - [`trust_ticket`]: 신뢰하는 기기 등록용 티켓 (v0.7.0)
//! - [`relays`]: TS 원격 설정 파일(D47)
//!
//! UI(CLI, 나중에 Tauri)와 무관하게 동작하도록 만든다.

pub mod bcj;
pub mod chunk;
pub mod compress;
pub mod confirm;
pub mod device_key;
pub mod net;
pub mod progress;
pub mod proto;
pub mod relays;
pub mod sanitize;
pub mod testsw;
pub mod transfer;
pub mod trust_ticket;

/// 전송 프로토콜의 ALPN. major 버전이 들어간다. (§9.3)
///
/// 부스·베타 빌드는 이후 빌드와의 호환을 보장하지 않는다 (D48).
pub const ALPN: &[u8] = b"p2ps/xfer/0";

/// 밀어 보내기 (v0.3.0~, 데스크톱 앱): 보내는 쪽이 받는 기기에 바로 연결한다. 연결 뒤 흐름은 `ALPN`과 같다.
pub const ALPN_PUSH: &[u8] = b"p2ps/push/0";

/// 신뢰하는 기기 신청·수락·해제 (v0.3.0~, 데스크톱 앱).
pub const ALPN_TRUST: &[u8] = b"p2ps/trust/0";

/// 속도 시험 (v0.4.0~, 데스크톱 앱): 파일 없이 메모리의 무작위 데이터를 보내고, 받는 쪽은 버린다.
/// 디스크를 빼고 네트워크·QUIC 설정만 재기 위한 것.
pub const ALPN_BENCH: &[u8] = b"p2ps/bench/0";

/// HELLO에 넣는 minor 버전. 1 = 청크 압축(v0.5.0~), 2 = 스트림 문맥·받는 쪽 진행 알림(v0.6.0~). 실제로 쓸지는 caps로 정한다.
pub const PROTOCOL_MINOR: u32 = 2;

/// 이 빌드의 버전 (Cargo.toml).
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
