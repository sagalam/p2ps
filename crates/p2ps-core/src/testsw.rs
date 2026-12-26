//! 시험 스위치 목록 (v0.6.3, ⑤): `P2PS_TEST_*` 환경 변수, 그리고 앱의 설정 → 개발자 옵션 (v0.6.3-1).
//!
//! 스위치를 켠 전송인지 로그에 남겨야 나중에 결과를 믿을 수 있다 — 12/25 Windows 비교에서는 로그에 안 남아
//! "안내한 순서대로 했다"고 보고 판단해야 했다.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, Ordering};

/// 켤 수 있는 시험 스위치 (앞의 `P2PS_TEST_`를 뺀 이름). 새로 만들면 여기에도 넣는다.
pub const NAMES: [&str; 5] = ["NO_FAST_SWITCH", "NO_BCJ", "LAN_XZ", "PRETEND_RELAY", "CORRUPT_COMPRESSED"];

/// 앱 설정(개발자 옵션)에서 켤 수 있는 것. 나머지 둘은 전송을 일부러 망가뜨리거나 샌드박스 전용이라 환경 변수로만 켠다.
pub const APP_NAMES: [&str; 3] = ["LAN_XZ", "NO_BCJ", "NO_FAST_SWITCH"];

/// 앱 설정에서 켠 스위치 ([`NAMES`] 순서의 비트).
static FROM_APP: AtomicU32 = AtomicU32::new(0);

/// 환경 변수로 켠 스위치. 실행 중에는 안 바뀌므로 한 번만 읽는다.
fn from_env() -> u32 {
    static ENV: OnceLock<u32> = OnceLock::new();
    *ENV.get_or_init(|| mask(NAMES.into_iter().filter(|n| std::env::var(format!("P2PS_TEST_{n}")).is_ok_and(|v| v == "1"))))
}

fn mask<'a>(names: impl Iterator<Item = &'a str>) -> u32 {
    names.filter_map(|n| NAMES.iter().position(|x| *x == n)).fold(0, |m, i| m | 1 << i)
}

/// (v0.6.3-1) 앱 설정에서 켠 스위치를 통째로 바꾼다. [`APP_NAMES`]에 없는 이름은 무시한다. 다음 전송부터 쓰인다.
pub fn set_from_app<'a>(names: impl IntoIterator<Item = &'a str>) {
    FROM_APP.store(app_mask(names), Ordering::Relaxed);
}

fn app_mask<'a>(names: impl IntoIterator<Item = &'a str>) -> u32 {
    mask(names.into_iter().filter(|n| APP_NAMES.contains(n)))
}

/// 켜져 있는지: 환경 변수 `P2PS_TEST_<name>=1` 또는 앱 설정.
pub fn on(name: &str) -> bool {
    (from_env() | FROM_APP.load(Ordering::Relaxed)) & mask([name].into_iter()) != 0
}

/// 보낼 파일을 연다. 시험용 `P2PS_TEST_SLOW_OPEN_MS=7`이면 파일마다 **처음 열 때만** 그만큼 늦춘다 (v0.6.4) —
/// Windows에서 처음 여는 파일은 백신 검사 때문에 몇 ms씩 걸리는 것을 리눅스에서 흉내 낸다.
pub(crate) fn open_source(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    static DELAY: OnceLock<u64> = OnceLock::new();
    static SEEN: std::sync::Mutex<std::collections::BTreeSet<std::path::PathBuf>> = std::sync::Mutex::new(std::collections::BTreeSet::new());
    let ms = *DELAY.get_or_init(|| std::env::var("P2PS_TEST_SLOW_OPEN_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(0));
    if ms > 0 && SEEN.lock().expect("seen").insert(path.to_path_buf()) {
        std::thread::sleep(std::time::Duration::from_millis(ms));
    }
    std::fs::File::open(path)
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

    /// (v0.6.3-1) 전송을 망가뜨리는 스위치는 앱에서 못 켠다. 전역 값은 바꾸지 않는다(다른 시험이 같이 돈다).
    #[test]
    fn app_switches() {
        assert_eq!(super::app_mask(["LAN_XZ", "CORRUPT_COMPRESSED", "없는 이름"]), super::mask(["LAN_XZ"].into_iter()));
        assert_eq!(super::app_mask([]), 0);
        assert_ne!(super::mask(["LAN_XZ"].into_iter()), super::mask(["NO_BCJ"].into_iter()));
        assert_eq!(super::mask(["없는 이름"].into_iter()), 0);
        assert!(super::APP_NAMES.iter().all(|n| super::NAMES.contains(n)));
    }
}
