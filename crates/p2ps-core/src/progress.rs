//! 진행률·속도·남은 시간 계산. CLI와 나중의 UI(Tauri)가 같이 쓴다.
//!
//! - [`Progress`]: 전송 코드가 쓰고 UI가 0.5초마다 읽는 공유 카운터 + 단계([`Phase`])
//! - [`SpeedMeter`]: 최근 몇 초의 **이동 평균** 속도. 청크(최대 16 MiB) 단위로 늘어나는 카운터를
//!   0.5초 간격으로 그대로 나누면 4.2 / 8.4 / 12.6 MB/s처럼 계단으로 출렁여서(실측 L8), 창을 넓혀 고르게 만든다.
//! - [`eta`], [`human_duration`], [`human_bytes`]: 화면 표시용

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// 전송 단계.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// 연결·승인·"받을까요?" 답을 기다리는 중.
    Waiting = 0,
    /// 데이터를 주고받는 중.
    Transferring = 1,
    /// SP: 데이터를 다 내보냈고 받는 쪽 확인(VERIFIED)을 기다리는 중.
    /// RP: 데이터를 다 받았고 루트 해시 확인·저장 중.
    Finishing = 2,
    /// 끝 (성공·실패 무관).
    Done = 3,
}

impl Phase {
    fn from_u8(v: u8) -> Self {
        match v {
            1 => Phase::Transferring,
            2 => Phase::Finishing,
            3 => Phase::Done,
            _ => Phase::Waiting,
        }
    }
}

/// 진행률 (전송 코드가 쓰고, UI가 주기적으로 읽는다).
///
/// `done`은 SP에서는 "QUIC 스트림에 넘긴 바이트"라서 느린 경로(중계)에서는 실제 도착보다 앞선다.
/// 그래서 SP는 다 넘긴 뒤 [`Phase::Finishing`]으로 "받는 쪽 확인 기다리는 중"을 보여 준다.
///
/// (v0.6.0, C30) 받는 쪽이 PROGRESS로 "여기까지 받아 썼어요"를 알려 주면(`confirming`), [`Progress::snapshot`]과
/// [`Progress::wire`]는 **받는 쪽이 확인한 양**을 돌려준다. 그래서 중계에서 "100%인데 30초 넘게 기다림"이 없어진다.
#[derive(Debug, Default)]
pub struct Progress {
    pub done: AtomicU64,
    pub total: AtomicU64,
    /// 실제로 보낸·받은 데이터 바이트 (v0.5.0~). 압축하면 `done`(원본 기준)보다 작다.
    /// 화면은 이 값으로 "회선 속도", `done`으로 "체감 속도"를 보여 준다.
    pub wire: AtomicU64,
    /// 압축 실시간 상태 (보내는 쪽: 지금 고른 코덱·회선 추정).
    pub live: std::sync::Mutex<crate::compress::Live>,
    phase: AtomicU8,
    /// (v0.6.0) SP: 받는 쪽 PROGRESS를 받는 중 → 화면은 `confirmed`·`confirmed_wire` 기준.
    pub confirming: AtomicBool,
    pub confirmed: AtomicU64,
    pub confirmed_wire: AtomicU64,
}

impl Progress {
    pub fn phase(&self) -> Phase {
        Phase::from_u8(self.phase.load(Ordering::Relaxed))
    }

    pub fn set_phase(&self, p: Phase) {
        self.phase.store(p as u8, Ordering::Relaxed);
    }

    /// (보낸·받은 바이트, 전체 바이트, 단계)
    ///
    /// SP가 받는 쪽 확인을 받는 중이면 바이트는 **확인된 양**이고, 다 넘겼어도 확인이 덜 됐으면 단계는 아직
    /// [`Phase::Transferring`]이다 (v0.6.0, C30).
    pub fn snapshot(&self) -> (u64, u64, Phase) {
        let total = self.total.load(Ordering::Relaxed);
        let phase = self.phase();
        if self.confirming.load(Ordering::Relaxed) {
            let c = self.confirmed.load(Ordering::Relaxed).min(total);
            let phase = if phase == Phase::Finishing && c < total { Phase::Transferring } else { phase };
            return (c, total, phase);
        }
        (self.done.load(Ordering::Relaxed), total, phase)
    }

    /// 회선 바이트 (압축 후). 압축하지 않으면 `done`과 같다. SP가 받는 쪽 확인을 받는 중이면 받는 쪽이 받은 양.
    pub fn wire(&self) -> u64 {
        if self.confirming.load(Ordering::Relaxed) {
            return self.confirmed_wire.load(Ordering::Relaxed);
        }
        self.wire.load(Ordering::Relaxed)
    }

    /// (v0.6.0) SP: (QUIC에 넘긴 원본 바이트, 받는 쪽이 확인한 원본 바이트). 확인을 안 받으면 `None`.
    /// 화면 보조 줄 "보냄 X · 받는 쪽 확인 Y"용.
    pub fn sent_and_confirmed(&self) -> Option<(u64, u64)> {
        self.confirming
            .load(Ordering::Relaxed)
            .then(|| (self.done.load(Ordering::Relaxed), self.confirmed.load(Ordering::Relaxed)))
    }

    pub fn live(&self) -> crate::compress::Live {
        self.live.lock().map(|l| l.clone()).unwrap_or_default()
    }
}

/// 이동 평균 속도계. 일정한 간격(예: 0.5초)으로 [`SpeedMeter::sample`]을 부른다.
#[derive(Debug, Clone)]
pub struct SpeedMeter {
    window: Duration,
    samples: VecDeque<(Instant, u64)>,
}

/// 속도를 보여 주기 시작하는 최소 관측 시간.
const MIN_SPAN: Duration = Duration::from_secs(1);

impl SpeedMeter {
    /// `window`: 평균을 낼 시간 폭 (CLI는 3초).
    pub fn new(window: Duration) -> Self {
        Self { window, samples: VecDeque::new() }
    }

    /// 지금 바이트 수를 넣고, 최근 `window` 동안의 속도(바이트/초)를 돌려준다.
    /// 관측이 1초 미만이면 `None` (처음 몇 번은 숫자를 보여 주지 않는다).
    pub fn sample(&mut self, now: Instant, done: u64) -> Option<f64> {
        if let Some(&(_, last)) = self.samples.back()
            && done < last
        {
            // 카운터가 줄었다 = 새 전송. 처음부터 다시 잰다.
            self.samples.clear();
        }
        self.samples.push_back((now, done));
        // 창 밖 표본은 버리되, 창 경계 바로 바깥 하나는 남긴다(창 전체 폭을 쓰려고).
        while self.samples.len() >= 2 && now.saturating_duration_since(self.samples[1].0) >= self.window {
            self.samples.pop_front();
        }
        let &(t0, b0) = self.samples.front()?;
        let span = now.saturating_duration_since(t0);
        if span < MIN_SPAN {
            return None;
        }
        Some(done.saturating_sub(b0) as f64 / span.as_secs_f64())
    }

    pub fn reset(&mut self) {
        self.samples.clear();
    }
}

/// 남은 시간. 속도를 모르거나 너무 느리면(초당 1바이트 미만) `None`.
pub fn eta(remaining: u64, bytes_per_sec: f64) -> Option<Duration> {
    // NaN도 걸러야 해서 `is_nan`을 따로 본다.
    if bytes_per_sec.is_nan() || bytes_per_sec < 1.0 {
        return None;
    }
    let secs = remaining as f64 / bytes_per_sec;
    if secs > 100.0 * 3600.0 { None } else { Some(Duration::from_secs_f64(secs.ceil())) }
}

/// `Duration` → `"35초"`, `"4분 50초"`, `"1시간 2분"`.
pub fn human_duration(d: Duration) -> String {
    let s = d.as_secs();
    if s < 60 {
        format!("{s}초")
    } else if s < 3600 {
        format!("{}분 {}초", s / 60, s % 60)
    } else {
        format!("{}시간 {}분", s / 3600, (s % 3600) / 60)
    }
}

/// `1234567` → `"1.23 MB"` (10^3 단위, MB/s와 맞춘다).
pub fn human_bytes(n: u64) -> String {
    const U: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1000.0 && i < U.len() - 1 {
        v /= 1000.0;
        i += 1;
    }
    if i == 0 { format!("{n} B") } else { format!("{v:.2} {}", U[i]) }
}

/// 속도 숫자를 보여 줄 만큼 큰 전송인지. 2 KB 같은 작은 파일은 시간 측정 오차가 커서 숫자가 의미 없다(실측 L8).
pub fn speed_is_meaningful(bytes: u64, elapsed: Duration) -> bool {
    bytes >= 1_000_000 && elapsed >= Duration::from_millis(200)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1024 * 1024;

    #[test]
    fn confirmed_progress_replaces_sent() {
        let p = Progress::default();
        p.total.store(100, Ordering::Relaxed);
        p.done.store(100, Ordering::Relaxed);
        p.wire.store(20, Ordering::Relaxed);
        p.set_phase(Phase::Finishing);
        assert_eq!(p.snapshot(), (100, 100, Phase::Finishing), "확인을 안 받으면 v0.5와 같음");
        p.confirming.store(true, Ordering::Relaxed);
        p.confirmed.store(40, Ordering::Relaxed);
        p.confirmed_wire.store(8, Ordering::Relaxed);
        assert_eq!(p.snapshot(), (40, 100, Phase::Transferring), "다 넘겼어도 확인이 덜 되면 아직 보내는 중");
        assert_eq!(p.wire(), 8);
        assert_eq!(p.sent_and_confirmed(), Some((100, 40)));
        p.confirmed.store(100, Ordering::Relaxed);
        assert_eq!(p.snapshot(), (100, 100, Phase::Finishing));
    }

    #[test]
    fn phase_roundtrip() {
        let p = Progress::default();
        assert_eq!(p.phase(), Phase::Waiting);
        p.set_phase(Phase::Finishing);
        assert_eq!(p.snapshot().2, Phase::Finishing);
    }

    /// T6처럼 2 MiB 청크가 0.5초마다 0~4개씩 들어와도 3초 평균은 고르게 나온다.
    #[test]
    fn smooths_chunky_counter() {
        let t0 = Instant::now();
        let mut m = SpeedMeter::new(Duration::from_secs(3));
        // 0.5초마다 청크 수: 평균 2.5개 = 초당 5개 = 10.49 MB/s
        let pattern = [2u64, 3, 2, 3, 4, 1, 3, 2, 2, 3, 0, 5, 2, 3, 3, 2, 2, 3, 3, 2];
        let mut done = 0;
        let mut rates = vec![];
        for (i, c) in pattern.iter().enumerate() {
            done += c * 2 * MIB;
            let now = t0 + Duration::from_millis(500 * (i as u64 + 1));
            let r = m.sample(now, done);
            if i == 0 {
                assert!(r.is_none(), "1초 전에는 숫자를 안 보여 준다");
            }
            if i >= 6 {
                rates.push(r.unwrap() / 1e6);
            }
        }
        let (lo, hi) = rates.iter().fold((f64::MAX, 0f64), |(a, b), &r| (a.min(r), b.max(r)));
        // 0.5초 단위 원래 값은 0 ~ 21 MB/s로 출렁이는 패턴이다.
        assert!(lo > 7.0 && hi < 14.0, "3초 평균이 7~14 MB/s 안에 있어야 함: {lo:.1}~{hi:.1}");
    }

    #[test]
    fn restarts_on_new_transfer() {
        let t0 = Instant::now();
        let mut m = SpeedMeter::new(Duration::from_secs(3));
        m.sample(t0, 100 * MIB);
        assert!(m.sample(t0 + Duration::from_secs(2), 0).is_none());
    }

    #[test]
    fn eta_and_durations() {
        assert_eq!(eta(10_000_000, 1_000_000.0), Some(Duration::from_secs(10)));
        assert_eq!(eta(1, 0.0), None);
        assert_eq!(eta(1, f64::NAN), None);
        assert_eq!(human_duration(Duration::from_secs(35)), "35초");
        assert_eq!(human_duration(Duration::from_secs(290)), "4분 50초");
        assert_eq!(human_duration(Duration::from_secs(3720)), "1시간 2분");
    }

    #[test]
    fn bytes_and_meaningful() {
        assert_eq!(human_bytes(999), "999 B");
        assert_eq!(human_bytes(1_500_000), "1.50 MB");
        assert_eq!(human_bytes(2_000_000_000), "2.00 GB");
        assert!(!speed_is_meaningful(2_310, Duration::from_millis(30)));
        assert!(speed_is_meaningful(104_857_600, Duration::from_secs(10)));
    }
}
