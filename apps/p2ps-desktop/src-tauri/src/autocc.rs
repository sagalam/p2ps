//! 혼잡 제어 "자동" (v0.7.3): 같은 PC로 보낸 지난 전송을 보고, 이번 연결에 CUBIC과 BBR3 가운데 무엇을 쓸지 고른다.
//!
//! CUBIC은 패킷을 잃으면 회선이 꽉 찬 것으로 보고 속도를 줄인다. Wi-Fi처럼 회선이 비어 있어도 패킷을 잃는 길에서는 그래서 크게
//! 느려진다(72 Mbps · 손실 0.1% 흉내: CUBIC 26, BBR3 56 Mbps). 깨끗한 길에서는 거꾸로 BBR3가 8%쯤 느리다. 그래서
//! 1. 처음에는 CUBIC.
//! 2. 지난 CUBIC 전송이 **줄은 안 섰는데 패킷을 잃었으면** BBR3를 한 번 써 본다.
//! 3. 둘 다 써 봤으면 실제로 빨랐던 쪽. 기록이 [`KEEP_DAYS`]일 지나면 다시 1부터(네트워크가 바뀌었을 수 있다).
//!
//! 혼잡 제어는 연결을 만들 때 정해지고 도중에 못 바꾼다. 티켓으로 상대가 연결해 오면 누구인지 알기 전에 정해지므로 CUBIC.

use chrono::{Duration, NaiveDateTime};

use crate::prefs::Cc;
use crate::records::Record;
use crate::state::Role;

const KEEP_DAYS: i64 = 3;
/// 이보다 짧은 전송은 회선 속도를 말해 주지 않는다 (초).
const MIN_SECS: f64 = 3.0;
/// 잃은 패킷이 이 비율(%) 이상이면 의심한다.
const LOSS_PCT: f64 = 0.05;
/// 평균 RTT가 최소보다 이만큼(ms) 넘게 길면 줄이 섰던 것 = 회선이 꽉 차서 잃은 것 → 정상.
const QUEUE_MS: f64 = 30.0;
/// BBR3가 이만큼은 빨라야 계속 쓴다.
const GAIN: f64 = 1.1;

/// 이 전송의 회선 속도 (Mbps, 실제로 오간 데이터). 비교할 수 없는 전송이면 `None`.
fn wire_mbps(r: &Record) -> Option<f64> {
    let secs = r.secs.filter(|s| *s >= MIN_SECS)?;
    let wire = r.compress.as_ref().filter(|c| c.wire_bytes > 0).map_or(r.done_bytes, |c| c.wire_bytes);
    Some(wire as f64 * 8.0 / 1e6 / secs)
}

/// 고른 것과 까닭 한 줄(로그용). `records`는 새것부터.
pub fn choose(records: &[Record], peer: &str, now: NaiveDateTime) -> (Cc, String) {
    let fresh = |r: &&Record| {
        r.ok && r.role == Role::Send
            && r.path.as_deref() != Some("relay")
            && r.peer.as_ref().is_some_and(|p| p.id == peer)
            && NaiveDateTime::parse_from_str(&r.finished, "%Y-%m-%d %H:%M:%S").is_ok_and(|t| now - t < Duration::days(KEEP_DAYS))
    };
    let last = |cc: Cc| records.iter().filter(fresh).filter(|r| r.used_cc() == Some(cc)).find_map(|r| wire_mbps(r).map(|v| (v, r)));
    let Some((cubic, r)) = last(Cc::Cubic) else { return (Cc::Cubic, "이 PC로 보낸 최근 기록이 없음".into()) };
    if let Some((bbr, _)) = last(Cc::Bbr3) {
        let cc = if bbr > cubic * GAIN { Cc::Bbr3 } else { Cc::Cubic };
        return (cc, format!("지난 전송 회선 속도 CUBIC {cubic:.0} · BBR3 {bbr:.0} Mbps"));
    }
    match &r.quic {
        Some(q) if q.loss_pct >= LOSS_PCT && q.rtt_ms - q.rtt_min_ms < QUEUE_MS => {
            (Cc::Bbr3, format!("지난 전송에서 줄이 안 섰는데 패킷을 {:.2}% 잃음(CUBIC {cubic:.0} Mbps) → 견줘 봄", q.loss_pct))
        }
        _ => (Cc::Cubic, "지난 전송에 이상 없음".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::records::{LegacyItem, Peer, QuicSummary};

    fn rec(cc: Cc, mbps: f64, loss: f64, queue: f64, day: u32) -> Record {
        let mut r = LegacyItem { id: 0, role: Role::Send, title: "x".into(), bytes: 0, path: Some("direct".into()), mbps: None, at: String::new(), ok: true }.into_record(1);
        r.peer = Some(Peer { id: "a".into(), name: String::new(), app: String::new() });
        r.finished = format!("2026-12-{day:02} 10:00:00");
        r.secs = Some(10.0);
        r.done_bytes = (mbps * 1e6 / 8.0 * 10.0) as u64;
        r.cc = Some(cc);
        r.quic = Some(QuicSummary { rtt_ms: 15.0 + queue, rtt_min_ms: 15.0, loss_pct: loss, ..Default::default() });
        r
    }

    #[test]
    fn picks_the_one_that_was_faster() {
        let now = NaiveDateTime::parse_from_str("2026-12-29 20:00:00", "%Y-%m-%d %H:%M:%S").unwrap();
        let pick = |v: &[Record], peer: &str| choose(v, peer, now).0;
        assert_eq!(pick(&[], "a"), Cc::Cubic);
        let lossy = rec(Cc::Cubic, 26.0, 0.1, 3.0, 29);
        assert_eq!(pick(std::slice::from_ref(&lossy), "a"), Cc::Bbr3, "빈 회선에서 잃음");
        assert_eq!(pick(std::slice::from_ref(&lossy), "b"), Cc::Cubic, "다른 PC");
        assert_eq!(pick(&[rec(Cc::Cubic, 91.0, 0.18, 150.0, 29)], "a"), Cc::Cubic, "12/13 친구 집: 줄이 서서 잃은 것은 정상");
        assert_eq!(pick(&[rec(Cc::Cubic, 90.0, 0.0, 3.0, 29)], "a"), Cc::Cubic);
        assert_eq!(pick(&[rec(Cc::Bbr3, 56.0, 0.1, 1.0, 29), lossy.clone()], "a"), Cc::Bbr3, "써 보니 빨랐음");
        assert_eq!(pick(&[rec(Cc::Bbr3, 27.0, 0.1, 1.0, 29), lossy.clone()], "a"), Cc::Cubic, "써 봤지만 그대로");
        assert_eq!(pick(&[rec(Cc::Cubic, 26.0, 0.1, 3.0, 25)], "a"), Cc::Cubic, "오래된 기록은 안 봄");
        let mut short = lossy.clone();
        short.secs = Some(1.0);
        assert_eq!(pick(&[short], "a"), Cc::Cubic, "짧은 전송");
        let mut relay = lossy.clone();
        relay.path = Some("relay".into());
        assert_eq!(pick(&[relay], "a"), Cc::Cubic, "중계");
        // v0.7.2까지의 기록에는 칸이 없고 전송 방식 글자에만 있다
        let mut old = lossy;
        old.cc = None;
        old.method = Some("CUBIC · 창 기본 · 상한 없음 · 압축 자동".into());
        assert_eq!(pick(&[old], "a"), Cc::Bbr3);
    }
}
