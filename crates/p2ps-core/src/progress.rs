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

    /// (v0.6.2, ④) SP: 받는 쪽 확인 기준인데 **아직 첫 확인이 안 왔고** 이미 보내고 있으면, 지금까지 보낸 회선 바이트.
    /// 화면은 이때 "0%" 대신 "보내는 중 · 회선 X"를 보여 준다 (중계 1 Mbps에서 첫 1 MiB 청크가 도착·확인될 때까지
    /// 4~8초 동안 0%로 멈춰 보이던 것 — compression v1.6 §2.2, v1.8 §2.2).
    pub fn wire_before_confirm(&self) -> Option<u64> {
        if !self.confirming.load(Ordering::Relaxed) || self.confirmed.load(Ordering::Relaxed) > 0 {
            return None;
        }
        let w = self.wire.load(Ordering::Relaxed);
        (w > 0 && self.phase() == Phase::Transferring).then_some(w)
    }
}

/// (v0.6.2, ④) 남은 시간을 [`EtaMeter`]로 고른 결과.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Eta {
    /// 아직 고르게 잴 만큼 보지 못함 → 화면에 "계산 중".
    Calculating,
    /// 남은 시간 (초).
    Left(Duration),
    /// 너무 느려서 모름 (100시간 넘음 등).
    Unknown,
}

/// 남은 시간 평균 폭의 최소. 짧은 폭(3초)은 1 MiB 청크가 띄엄띄엄 확인될 때마다 튄다 (중계 세트 2: 1분 16초 ↔ 5분 36초).
/// 실제 폭은 max(10초, 시작부터 지난 시간의 절반) — 긴 전송일수록 넓게 봐서 고르게.
pub const ETA_WINDOW: Duration = Duration::from_secs(10);
const ETA_WINDOW_SHARE: f64 = 0.5;
/// 처음 늘어난 때부터 이만큼은 "계산 중".
const ETA_WARMUP: Duration = Duration::from_secs(10);
/// 빠르고 고른 전송(LAN): 늘어난 횟수가 이만큼이고 이만큼 지났으면 일찍 보여 준다.
const ETA_FAST_STEPS: u32 = 8;
const ETA_FAST_SPAN: Duration = Duration::from_secs(2);
/// 한 번에 바뀌는 폭 상한 (초당 비율). 0.5초마다 부르면 한 번에 ±15%, 1초면 ±30%.
const ETA_STEP_PER_SEC: f64 = 0.3;

/// (v0.6.2, ④) 남은 시간 계산기: 이동 평균 속도(폭 = max(10초, 지난 시간의 절반)) + 처음 10초 "계산 중" +
/// 한 번에 바뀌는 폭 제한.
///
/// 원본 기준 속도로 나누므로 압축률(남은 원본 ÷ 압축률 ÷ 회선 속도)이 저절로 들어간다.
/// 보여 준 값은 시간이 지나는 만큼 줄어든 값을 기준으로 위아래 폭을 제한한다 → 새 추정이 튀어도 천천히 따라간다.
#[derive(Debug, Clone)]
pub struct EtaMeter {
    samples: VecDeque<(Instant, u64)>,
    first: Option<Instant>,
    steps: u32,
    last_done: u64,
    shown: Option<(Instant, f64)>,
}

impl Default for EtaMeter {
    fn default() -> Self {
        Self::new()
    }
}

impl EtaMeter {
    pub fn new() -> Self {
        Self { samples: VecDeque::new(), first: None, steps: 0, last_done: 0, shown: None }
    }

    /// 0.5초쯤마다 부른다. `done`·`total`은 화면 진행률과 같은 값([`Progress::snapshot`]).
    pub fn update(&mut self, now: Instant, done: u64, total: u64) -> Eta {
        if done < self.last_done {
            *self = Self::new();
        }
        if done > self.last_done {
            self.first.get_or_insert(now);
            self.steps = self.steps.saturating_add(1);
        }
        self.last_done = done;
        let Some(first) = self.first else { return Eta::Calculating };
        let span = now.saturating_duration_since(first);
        // 이동 평균: 폭 = max(10초, 지난 시간의 절반). 표본은 **늘어난 순간**만 둔다 — 0.5초마다 재면 청크가
        // 띄엄띄엄 확인될 때 "마지막 확인 뒤 지난 시간"만큼 속도가 톱니처럼 내려갔다 올라간다. 다만 10초 넘게
        // 안 늘면(멈춤) 지금까지 기다린 시간도 넣는다.
        if self.samples.back().is_none_or(|&(_, d)| done > d) {
            self.samples.push_back((now, done));
        }
        let window = ETA_WINDOW.max(span.mul_f64(ETA_WINDOW_SHARE));
        while self.samples.len() >= 3 && now.saturating_duration_since(self.samples[1].0) >= window {
            self.samples.pop_front();
        }
        let rate = match (self.samples.front(), self.samples.back()) {
            (Some(&(t0, b0)), Some(&(t1, b1))) => {
                let end = if now.saturating_duration_since(t1) > ETA_WINDOW { now } else { t1 };
                let dt = end.saturating_duration_since(t0);
                (dt >= MIN_SPAN).then(|| b1.saturating_sub(b0) as f64 / dt.as_secs_f64())
            }
            _ => None,
        };
        if span < ETA_WARMUP && !(self.steps >= ETA_FAST_STEPS && span >= ETA_FAST_SPAN) {
            return Eta::Calculating;
        }
        let Some(r) = rate.filter(|r| *r >= 1.0) else {
            return match self.shown {
                Some((t, v)) => Eta::Left(Duration::from_secs_f64((v - now.saturating_duration_since(t).as_secs_f64()).max(0.0))),
                None => Eta::Calculating,
            };
        };
        let raw = total.saturating_sub(done) as f64 / r;
        if raw > 100.0 * 3600.0 {
            self.shown = None;
            return Eta::Unknown;
        }
        let v = match self.shown {
            Some((t, prev)) => {
                let dt = now.saturating_duration_since(t).as_secs_f64();
                let expect = (prev - dt).max(0.0);
                let k = (ETA_STEP_PER_SEC * dt).min(ETA_STEP_PER_SEC);
                // 0 근처에서 멈추지 않게 위쪽은 1초 더 허용.
                raw.clamp(expect * (1.0 - k), expect * (1.0 + k) + 1.0)
            }
            None => raw,
        };
        self.shown = Some((now, v));
        Eta::Left(Duration::from_secs_f64(v.ceil()))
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

    /// 중계 세트 2 흉내: 1 MiB 청크가 들쭉날쭉(0.4~2.6초 간격)으로 확인된다. 3초 평균 남은 시간은 크게 튀고,
    /// [`EtaMeter`]는 처음 "계산 중" 뒤 최대/최소 비가 훨씬 작다.
    #[test]
    fn eta_meter_is_calm_on_bursty_confirms() {
        let t0 = Instant::now();
        let total = 120 * MIB;
        let gaps = [0.4, 2.6, 0.9, 1.8, 0.5, 2.2, 1.1, 1.5];
        let mut events = vec![];
        let (mut t, mut d) = (5.0, 0u64); // 처음 5초 0
        while d < total {
            t += gaps[events.len() % gaps.len()];
            d = (d + MIB).min(total);
            events.push((t, d));
        }
        let mut old = SpeedMeter::new(Duration::from_secs(3));
        let mut em = EtaMeter::new();
        let (mut old_v, mut new_v) = (vec![], vec![]);
        let mut calc_seen = false;
        let mut k = 0;
        let mut now = 0.0;
        let end = events.last().unwrap().0;
        while now < end {
            now += 0.5;
            while k < events.len() && events[k].0 <= now {
                k += 1;
            }
            let done = if k == 0 { 0 } else { events[k - 1].1 };
            let at = t0 + Duration::from_secs_f64(now);
            if let Some(r) = old.sample(at, done)
                && let Some(e) = eta(total - done, r)
                && now > 20.0
                && now < end - 20.0
            {
                old_v.push(e.as_secs_f64() + now);
            }
            match em.update(at, done, total) {
                Eta::Calculating => calc_seen = true,
                Eta::Left(e) if now > 20.0 && now < end - 20.0 => new_v.push(e.as_secs_f64() + now),
                _ => {}
            }
        }
        assert!(calc_seen);
        // 끝나는 예상 시각(지금 + 남은 시간)이 얼마나 흔들리나: 최대 ÷ 최소
        let spread = |v: &[f64]| v.iter().cloned().fold(0.0, f64::max) / v.iter().cloned().fold(f64::INFINITY, f64::min);
        let (so, sn) = (spread(&old_v), spread(&new_v));
        assert!(sn < so, "새 {sn:.3} vs 3초 평균 {so:.3}");
        // 샌드박스 값(12/20): 새 1.154 · 3초 평균 2.598
        assert!(sn < 1.2 && (sn - 1.0) < (so - 1.0) / 2.0, "끝나는 예상 시각 흔들림 새 {sn:.3} · 3초 평균 {so:.3}");
    }

    /// LAN처럼 빠르고 고르면 2초쯤에 바로 보여 준다.
    #[test]
    fn eta_meter_shows_early_on_steady_fast_links() {
        let t0 = Instant::now();
        let mut em = EtaMeter::new();
        let mut got = None;
        for i in 1..=10u64 {
            let at = t0 + Duration::from_millis(250 * i);
            if let Eta::Left(e) = em.update(at, i * 10 * MIB, 1000 * MIB) {
                got = Some((i, e));
                break;
            }
        }
        let (i, e) = got.expect("빠른 전송은 일찍 보여 줌");
        assert!(i <= 9, "{i}");
        assert!((e.as_secs_f64() - 22.5).abs() < 3.0, "{e:?}");
    }

    #[test]
    fn wire_before_first_confirm() {
        let p = Progress::default();
        p.total.store(100, Ordering::Relaxed);
        p.set_phase(Phase::Transferring);
        assert_eq!(p.wire_before_confirm(), None, "확인 기준이 아니면 없음");
        p.confirming.store(true, Ordering::Relaxed);
        assert_eq!(p.wire_before_confirm(), None, "아직 보낸 게 없음");
        p.wire.store(40_000, Ordering::Relaxed);
        assert_eq!(p.wire_before_confirm(), Some(40_000));
        p.confirmed.store(1, Ordering::Relaxed);
        assert_eq!(p.wire_before_confirm(), None, "첫 확인이 오면 보통 표시");
    }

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
