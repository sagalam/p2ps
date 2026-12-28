//! 상대 PC에 연결하지 못했을 때 화면에 보일 말 (v0.6.4). 보내기·신뢰 신청·속도 시험이 같이 쓴다.
//!
//! 전에는 상대가 켜져 있어도 주소를 모르면 "켜져 있는지 확인해 주세요 (No addressing information available)"라고 했다.
//! 영어 원문은 화면에 내지 않고 로그에만 남긴다.

use iroh::endpoint::{ConnectError, ConnectWithOptsError};
use p2ps_core::net::NetMode;

/// 왜 연결하지 못했는지.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fail {
    /// 상대 주소를 찾지 못함 (주변 기기 알림도, 주소 조회도 없음).
    NotFound,
    /// 주소는 아는데 25초 안에 답이 없음.
    Timeout,
    Other,
}

impl From<&ConnectError> for Fail {
    fn from(e: &ConnectError) -> Self {
        match e {
            ConnectError::Connect { source: ConnectWithOptsError::NoAddress { .. }, .. } => Fail::NotFound,
            _ => Fail::Other,
        }
    }
}

/// 화면에 보일 말. `ticket`: 티켓으로도 할 수 있는 일(파일 보내기)인지.
pub fn message(why: Fail, mode: NetMode, ticket: bool) -> String {
    let local = mode == NetMode::LocalOnly;
    match (why, local) {
        (Fail::NotFound, true) => format!(
            "상대 PC를 찾지 못했어요. 상대 PC에서 '주변에 이 PC 보이기'를 켜{}",
            if ticket { "거나 티켓으로 보내 주세요." } else { "고 다시 해 주세요." }
        ),
        (Fail::NotFound, false) => {
            format!("상대 PC를 찾지 못했어요. P2PS가 켜져 있는지 확인{}", if ticket { "하거나 티켓으로 보내 주세요." } else { "해 주세요." })
        }
        (Fail::Timeout, true) => "상대 PC가 응답하지 않아요. 상대 PC의 방화벽이 막고 있을 수 있어요.".into(),
        (Fail::Timeout, false) => "상대 PC가 응답하지 않아요. 상대 PC의 P2PS가 켜져 있는지 확인해 주세요.".into(),
        (Fail::Other, _) => "상대 PC에 연결하지 못했어요. 상대 PC의 P2PS가 켜져 있는지 확인해 주세요.".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn says_what_to_do_without_english() {
        let all = [Fail::NotFound, Fail::Timeout, Fail::Other];
        for why in all {
            for mode in [NetMode::Normal, NetMode::ForceRelay, NetMode::LocalOnly] {
                for ticket in [true, false] {
                    let m = message(why, mode, ticket);
                    assert!(m.ends_with("주세요.") || m.ends_with("막고 있을 수 있어요."), "{m}");
                    assert!(!m.contains("No address") && !m.contains("  "), "{m}");
                    assert_eq!(m.contains("티켓"), ticket && why == Fail::NotFound, "{m}");
                }
            }
        }
        assert_eq!(
            message(Fail::NotFound, NetMode::LocalOnly, true),
            "상대 PC를 찾지 못했어요. 상대 PC에서 '주변에 이 PC 보이기'를 켜거나 티켓으로 보내 주세요."
        );
        assert!(message(Fail::NotFound, NetMode::Normal, false).ends_with("켜져 있는지 확인해 주세요."));
    }

    /// 진짜 iroh 오류: 주소를 모르는 기기 ID로 연결하면 "못 찾음"으로 안다 (버전을 올려 오류 모양이 바뀌면 여기서 걸린다).
    #[tokio::test]
    async fn iroh_no_address_is_not_found() {
        let relays = p2ps_core::relays::RelayChoice::Builtin { why: "시험".into() };
        let ep = p2ps_core::net::bind_with_alpns(iroh::SecretKey::generate(), NetMode::LocalOnly, &relays, vec![b"t".to_vec()]).await.unwrap();
        let e = ep.connect(iroh::SecretKey::generate().public(), b"t").await.unwrap_err();
        assert_eq!(Fail::from(&e), Fail::NotFound, "{e:?}");
    }
}
