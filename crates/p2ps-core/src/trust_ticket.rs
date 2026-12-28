//! 신뢰 티켓 (v0.7.0): 처음 보는 기기를 신뢰하는 기기로 등록할 때 쓰는 글자.
//!
//! 등록받을 PC(A)가 만들어 메신저로 보내고, 상대(B)가 "기기 추가"에 붙여 넣으면 A로 연결해 신청한다.
//! 티켓에는 A의 기기 ID·주소와 무작위 값이 들어 있고, B가 그 값을 신청에 실어 보내면 A가 "내가 만든 티켓으로 온 신청"인 것을 안다.
//! 티켓만으로 등록되지는 않는다 — 확인 코드를 보고 [수락]하는 단계는 그대로다 (12/20 사용자 결정 U62).
//!
//! 파일 티켓(`endpoint…`)과 머리말이 달라서 서로 바꿔 넣으면 바로 알아본다.

use anyhow::{Context, Result, bail};
use iroh::EndpointAddr;
use iroh_tickets::{ParseError, Ticket};
use serde::{Deserialize, Serialize};

/// 티켓 하나가 살아 있는 시간.
pub const LIFE_SECS: i64 = 600;
const KIND: &str = "p2pstrust";
const VERSION: u32 = 1;
/// 무작위 값의 길이.
pub const NONCE_LEN: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrustTicket {
    /// 형식 버전.
    v: u32,
    pub addr: EndpointAddr,
    /// 이 티켓으로 온 신청인지 알아보는 무작위 값.
    pub n: [u8; NONCE_LEN],
    /// 끝나는 때 (유닉스 초). 두 PC의 시계가 다를 수 있어 **안내용**이고, 진짜 판단은 만든 PC가 자기 시계로 한다.
    pub exp: i64,
    /// 만든 PC의 별명.
    #[serde(default)]
    pub name: String,
}

impl Ticket for TrustTicket {
    const KIND: &'static str = KIND;

    fn encode_bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        ciborium::into_writer(self, &mut out).expect("메모리에 쓰기");
        out
    }

    fn decode_bytes(bytes: &[u8]) -> Result<Self, ParseError> {
        ciborium::from_reader(bytes).map_err(|_| ParseError::verification_failed("trust ticket"))
    }
}

impl TrustTicket {
    pub fn new(addr: EndpointAddr, n: [u8; NONCE_LEN], exp: i64, name: String) -> Self {
        Self { v: VERSION, addr, n, exp, name }
    }

    pub fn text(&self) -> String {
        self.encode_string()
    }
}

/// 붙여 넣은 글에서 신뢰 티켓처럼 보이는 낱말을 찾는다 (해석까지는 안 한다).
pub fn find(text: &str) -> Option<&str> {
    text.split_whitespace()
        .map(|t| t.trim_matches(|c| c == '"' || c == '\'' || c == '`'))
        .find(|t| t.len() >= 60 && t.starts_with(KIND) && t.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()))
}

/// 신뢰 티켓을 해석한다. 별명은 정리해서 돌려준다.
pub fn parse(text: &str) -> Result<TrustTicket> {
    let word = find(text).context("신뢰 티켓 모양이 아니에요")?;
    let mut t = TrustTicket::decode_string(word).context("신뢰 티켓이 잘렸거나 잘못됐어요")?;
    if t.v != VERSION {
        bail!("더 새로운 P2PS에서 만든 신뢰 티켓이에요. 이 PC의 P2PS를 업데이트해 주세요");
    }
    t.name = crate::sanitize::sanitize_display_name(&t.name);
    Ok(t)
}

#[cfg(test)]
mod tests {
    use super::*;
    use iroh::{SecretKey, TransportAddr};

    fn sample() -> TrustTicket {
        let addr = EndpointAddr::new(SecretKey::generate().public()).with_addrs([
            TransportAddr::Ip("192.168.0.7:51234".parse().unwrap()),
            TransportAddr::Relay("https://aps1-1.relay.n0.iroh.iroh.link./".parse().unwrap()),
        ]);
        TrustTicket::new(addr, [7; NONCE_LEN], 1_800_000_000, "거실 데스크톱".into())
    }

    #[test]
    fn roundtrip_from_messy_text() {
        let t = sample();
        let s = t.text();
        assert!(s.starts_with("p2pstrust"));
        println!("신뢰 티켓 길이 {}자", s.len());
        assert_eq!(parse(&s).unwrap(), t);
        assert_eq!(parse(&format!("이거 붙여 넣어 줘\n \"{s}\" \r\n")).unwrap(), t);
    }

    #[test]
    fn is_not_mixed_up_with_a_file_ticket() {
        let s = sample().text();
        assert!(!crate::net::looks_like_ticket(&s));
        let file = iroh_tickets::endpoint::EndpointTicket::new(sample().addr).encode_string();
        assert!(crate::net::looks_like_ticket(&file));
        assert!(find(&file).is_none());
    }

    #[test]
    fn cut_or_newer_tickets_say_so() {
        let s = sample().text();
        for cut in [1, 2, 5, s.len() / 2] {
            if let Some(w) = find(&s[..s.len() - cut]) {
                assert!(parse(w).is_err(), "{cut}자 잘림");
            }
        }
        let mut t = sample();
        t.v = 2;
        assert!(format!("{:#}", parse(&t.text()).unwrap_err()).contains("업데이트"));
        assert!(parse("").is_err());
        t.v = 1;
        t.name = "a@b\u{202e}c".into();
        assert_eq!(parse(&t.text()).unwrap().name, "abc", "이상한 별명은 정리");
    }
}
