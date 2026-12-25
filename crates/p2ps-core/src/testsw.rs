//! 시험 스위치(`P2PS_TEST_*` 환경 변수) 목록 (v0.6.3, ⑤).
//!
//! 스위치를 켠 전송인지 로그에 남겨야 나중에 결과를 믿을 수 있다 — 12/25 Windows 비교에서는 로그에 안 남아
//! "안내한 순서대로 했다"고 보고 판단해야 했다.

/// 켤 수 있는 시험 스위치 (앞의 `P2PS_TEST_`를 뺀 이름). 새로 만들면 여기에도 넣는다.
pub const NAMES: [&str; 5] = ["NO_FAST_SWITCH", "NO_BCJ", "LAN_XZ", "PRETEND_RELAY", "CORRUPT_COMPRESSED"];

/// `P2PS_TEST_<name>=1`인지.
pub fn on(name: &str) -> bool {
    std::env::var(format!("P2PS_TEST_{name}")).is_ok_and(|v| v == "1")
}

/// 로그 한 줄: `시험 스위치: NO_FAST_SWITCH, NO_BCJ`. 하나도 안 켰으면 `None` (줄을 쓰지 않는다).
pub fn describe() -> Option<String> {
    text(NAMES.into_iter().filter(|n| on(n)))
}

fn text<'a>(active: impl Iterator<Item = &'a str>) -> Option<String> {
    let v: Vec<&str> = active.collect();
    (!v.is_empty()).then(|| format!("시험 스위치: {}", v.join(", ")))
}

#[cfg(test)]
mod tests {
    #[test]
    fn one_line_or_nothing() {
        assert_eq!(super::text([].into_iter()), None);
        assert_eq!(super::text(["NO_BCJ", "PRETEND_RELAY"].into_iter()).unwrap(), "시험 스위치: NO_BCJ, PRETEND_RELAY");
    }
}
