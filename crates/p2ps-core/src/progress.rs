//! 진행률·속도·남은 시간 계산. CLI와 나중의 UI(Tauri)가 같이 쓴다.
//!
//! - [`Progress`]: 전송 코드가 쓰고 UI가 0.5초마다 읽는 공유 카운터 + 단계([`Phase`])
//! - [`SpeedMeter`]: 최근 몇 초의 **이동 평균** 속도. 청크(최대 16 MiB) 단위로 늘어나는 카운터를
//!   0.5초 간격으로 그대로 나누면 4.2 / 8.4 / 12.6 MB/s처럼 계단으로 출렁여서(실측 L8), 창을 넓혀 고르게 만든다.
//! - [`EtaMeter`]: 남은 시간. 남은 **회선** 바이트(파일별 예상 비율과 실제로 오간 양 [`FileState`]) ÷ 회선 속도 (v0.6.3, v0.6.4).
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
    /// (v0.6.3, ①) 보내는 순서대로 파일별 (크기, 예상 회선 비율). 비어 있으면 모름 → 원본 기준으로 남은 시간을 잰다.
    plan: std::sync::Mutex<std::sync::Arc<Vec<PlanItem>>>,
    /// (v0.6.4, ②) 같은 순서로 파일별 실제로 오간 양. SP는 QUIC에 넘긴 양, RP는 받은 양.
    tally: std::sync::Mutex<std::sync::Arc<Vec<Tally>>>,
}

/// 파일 하나에서 지금까지 오간 (원본, 회선) 바이트.
#[derive(Debug, Default)]
struct Tally {
    raw: AtomicU64,
    wire: AtomicU64,
}

/// (v0.6.3, ①) 남은 시간 계산용: 파일 하나의 크기와 예상 회선 비율.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlanItem {
    pub size: u64,
    /// 회선 바이트 ÷ 원본 바이트의 천분율 (1~1000). 1000이면 안 줄어드는 파일(원본으로 감).
    pub est: u16,
}

/// (v0.6.4, ②) 남은 시간 계산용: 파일 하나의 지금 상태 ([`Progress::files`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileState {
    pub size: u64,
    /// 예상 회선 비율 ([`PlanItem::est`]).
    pub est: u16,
    /// 지금까지 실제로 오간 원본·회선 바이트.
    pub raw: u64,
    pub wire: u64,
}

/// 줄어들지 않는 파일의 예상 비율 ([`PlanItem::est`]).
pub const EST_RAW: u16 = 1000;

impl Progress {
    /// (v0.6.3, ①) 파일별 예상 비율을 넣는다. 하나라도 모르면(`est` 0) 쓰지 않는다 — 남은 시간은 v0.6.2처럼 원본 기준.
    ///
    /// 같은 파일들의 예상을 나중에 바로잡을 때도 부르므로, 파일 수가 같으면 지금까지 센 양은 그대로 둔다.
    pub fn set_plan(&self, items: Vec<PlanItem>) {
        if let Ok(mut t) = self.tally.lock()
            && t.len() != items.len()
        {
            *t = std::sync::Arc::new(items.iter().map(|_| Tally::default()).collect());
        }
        let known = items.iter().all(|i| i.est > 0 || i.size == 0);
        let items = if known { items.into_iter().map(|i| PlanItem { est: i.est.clamp(1, EST_RAW), ..i }).collect() } else { vec![] };
        if let Ok(mut p) = self.plan.lock() {
            *p = std::sync::Arc::new(items);
        }
    }

    /// 청크 하나가 오갔다 (v0.6.4, ②). `idx` = [`Progress::set_plan`]에 넣은 순서.
    pub fn note_file(&self, idx: usize, raw: u64, wire: u64) {
        let Ok(t) = self.tally.lock().map(|t| t.clone()) else { return };
        if let Some(t) = t.get(idx) {
            t.raw.fetch_add(raw, Ordering::Relaxed);
            t.wire.fetch_add(wire, Ordering::Relaxed);
        }
    }

    /// 파일별 예상과 지금까지 실제로 오간 양 (v0.6.4, ②). 예상을 모르면 비어 있다.
    pub fn files(&self) -> Vec<FileState> {
        let plan = self.plan.lock().map(|p| p.clone()).unwrap_or_default();
        let tally = self.tally.lock().map(|t| t.clone()).unwrap_or_default();
        let get = |a: &AtomicU64| a.load(Ordering::Relaxed);
        plan.iter().zip(tally.iter()).map(|(p, t)| FileState { size: p.size, est: p.est, raw: get(&t.raw).min(p.size), wire: get(&t.wire) }).collect()
    }

    /// (v0.6.4, ②) SP: QUIC에 넘겼지만 받는 쪽이 아직 확인하지 않은 회선 바이트. 확인을 안 받는 전송과 RP는 0.
    pub fn in_flight(&self) -> u64 {
        if !self.confirming.load(Ordering::Relaxed) {
            return 0;
        }
        self.wire.load(Ordering::Relaxed).saturating_sub(self.confirmed_wire.load(Ordering::Relaxed))
    }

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

/// 회선 속도 평균 폭의 최소. 실제 폭은 max(20초, 시작부터 지난 시간의 절반) — 긴 전송일수록 넓게 봐서 고르게.
/// 중계 0.4 Mbps에서 1 MiB 청크 하나가 확인되는 데 5초 넘게 걸려서 v0.6.2의 10초로는 짧았다 (12/25 실측).
pub const ETA_WINDOW: Duration = Duration::from_secs(20);
const ETA_WINDOW_SHARE: f64 = 0.5;
/// 처음 늘어난 때부터 이만큼, 그리고 이 횟수만큼 늘 때까지는 "계산 중".
/// (v0.6.2는 두 번째 확인 하나로 속도를 내서 실제 5분 전송에 "22분 6초"가 떴다.)
const ETA_WARMUP: Duration = Duration::from_secs(10);
const ETA_MIN_STEPS: u32 = 3;
/// 빠르고 고른 전송(LAN): 늘어난 횟수가 이만큼이고 이만큼 지났으면 일찍 보여 준다.
const ETA_FAST_STEPS: u32 = 8;
const ETA_FAST_SPAN: Duration = Duration::from_secs(2);
/// 한 번에 바뀌는 폭 상한 (초당 비율). 0.5초마다 부르면 한 번에 ±15%, 1초면 ±30%.
const ETA_STEP_PER_SEC: f64 = 0.3;
/// 예상 비율 보정값(실제 회선 바이트 ÷ 예상)의 범위.
const ETA_FIX: (f64, f64) = (0.2, 1.5);
/// 파일 하나에서 이만큼 오갈 때까지는 예상 쪽에 무게를 둔다 (첫 청크 하나로 비율이 튀지 않게).
const ETA_PRIOR: f64 = 2.0 * 1024.0 * 1024.0;
/// (v0.7.3) 파일 하나의 실제 비율은 최근에 오간 쪽에 무게를 둔다: 원본이 이만큼(또는 파일의 1/16) 오갈 때마다 옛 값의 무게가
/// 1/e로 준다. 앞은 잘 줄고 뒤는 안 줄어드는 큰 파일에서 앞의 비율로 끝까지 어림했다 (12/29 실측: 120초 남았는데 "43초").
const ETA_RECENT: f64 = 32.0 * 1024.0 * 1024.0;

/// [`EtaMeter::update`]에 넣는 지금 상태.
#[derive(Debug, Clone, Copy)]
pub struct EtaInput<'a> {
    /// 화면 진행률과 같은 값([`Progress::snapshot`]).
    pub done: u64,
    pub total: u64,
    /// 회선 바이트 ([`Progress::wire`]).
    pub wire: u64,
    /// 파일별 예상 비율과 실제로 오간 양 ([`Progress::files`]). 비어 있으면 원본 기준으로 잰다.
    pub files: &'a [FileState],
    /// 보냈지만 아직 확인 안 된 회선 바이트 ([`Progress::in_flight`]).
    pub in_flight: u64,
    /// 지금 경로가 중계인지 (모르면 `None`). 중계 ↔ 직통이 바뀌면 속도 평균을 새로 시작한다.
    pub relay: Option<bool>,
}

/// 아직 안 보낸(안 받은) 원본이 회선에서 몇 바이트가 될지 (v0.6.3 ①, v0.6.4 ②).
///
/// 파일별로 **실제로 오간 양**을 센다. v0.6.3은 "앞 파일부터 차례로 끝났다"고 어림했는데, 작업자 4개가 섞어 보내므로
/// 안 줄어드는 파일이 앞, 잘 줄어드는 파일이 뒤이면 뒤 파일에 쓴 회선 양이 거의 0으로 계산돼 보정값이 바닥에 걸렸다
/// (12/26 중계 실측: 실제 146초 남았는데 37초로 뚝 떨어짐).
///
/// - 예상 비율(zstd 3 조각)과 실제(zstd 19·xz·문맥)의 차이 = 줄어드는 파일 전체의 실제 ÷ 예상으로 맞춘다.
/// - 이미 오간 게 있는 파일은 그 파일의 실제 비율에 무게를 옮긴다 ([`ETA_PRIOR`]). (v0.7.3) 그 비율은 최근 것 위주
///   (`recent`: 파일별로 무게를 줄여 가며 더한 원본·회선 바이트, [`EtaMeter::note_recent`]).
fn wire_left(files: &[FileState], recent: &[Recent]) -> f64 {
    let est = |f: &FileState| f.est as f64 / EST_RAW as f64;
    let shrinks = || files.iter().filter(|f| f.est < EST_RAW);
    let (real, expected) = shrinks().fold((0f64, 0f64), |(r, e), f| (r + f.wire as f64, e + f.raw as f64 * est(f)));
    let fix = if expected > 0.0 { (real / expected).clamp(ETA_FIX.0, ETA_FIX.1) } else { 1.0 };
    files
        .iter()
        .zip(recent)
        .map(|(f, n)| {
            let prior = if f.est < EST_RAW { (est(f) * fix).min(1.0) } else { 1.0 };
            let ratio = (n.wire + prior * ETA_PRIOR) / (n.raw + ETA_PRIOR);
            f.size.saturating_sub(f.raw) as f64 * ratio
        })
        .sum()
}

/// 파일 하나의 최근 비율 재료 ([`ETA_RECENT`]).
#[derive(Debug, Clone, Copy, Default)]
struct Recent {
    /// 지난번에 본 합계.
    seen: (u64, u64),
    raw: f64,
    wire: f64,
}

/// 남은 시간 계산기 (v0.6.2 ④, v0.6.3 ①): **남은 회선 바이트 ÷ 회선 속도**.
///
/// v0.6.2는 남은 원본 바이트를 원본 속도로 나눠서, 파일마다 줄어드는 정도가 다르면 크게 틀렸다(12/25 중계 실측:
/// 잘 안 줄어드는 파일이 뒤에 오면 실제의 1/3, 잘 줄어드는 파일이 뒤에 오면 2배 넘게). 지금은 파일별 예상 비율로 남은 회선
/// 바이트를 구한다. 예상 비율을 모르면(옛 보내는 쪽) 원본 기준 그대로.
///
/// 보여 준 값은 시간이 지나는 만큼 줄어든 값을 기준으로 위아래 폭을 제한한다 → 새 추정이 튀어도 천천히 따라간다.
#[derive(Debug, Clone, Default)]
pub struct EtaMeter {
    /// (때, 바이트). 처음 하나는 재기 시작한 때, 그 뒤는 **늘어난 순간**만.
    samples: VecDeque<(Instant, u64)>,
    begin: Option<Instant>,
    first: Option<Instant>,
    steps: u32,
    last_done: u64,
    shown: Option<(Instant, f64)>,
    relay: Option<bool>,
    recent: Vec<Recent>,
}

impl EtaMeter {
    pub fn new() -> Self {
        Self::default()
    }

    fn note_recent(&mut self, files: &[FileState]) {
        self.recent.resize(files.len(), Recent::default());
        for (f, n) in files.iter().zip(&mut self.recent) {
            let (raw, wire) = (f.raw.saturating_sub(n.seen.0) as f64, f.wire.saturating_sub(n.seen.1) as f64);
            let keep = (-raw / ETA_RECENT.max(f.size as f64 / 16.0)).exp();
            *n = Recent { seen: (f.raw, f.wire), raw: n.raw * keep + raw, wire: n.wire * keep + wire };
        }
    }

    /// 0.5초쯤마다 부른다 (데이터를 보내기 시작한 때부터 — 첫 확인 전에도).
    pub fn update(&mut self, now: Instant, x: EtaInput<'_>) -> Eta {
        // 새 전송이거나, 중계 ↔ 직통이 바뀌었으면 처음부터 다시 잰다 (느린 중계 속도가 직통에 섞이지 않게).
        let switched = matches!((self.relay, x.relay), (Some(a), Some(b)) if a != b);
        if x.done < self.last_done || switched {
            *self = Self::new();
            self.last_done = x.done;
        }
        self.relay = x.relay.or(self.relay);
        let by_wire = !x.files.is_empty();
        self.note_recent(x.files);
        let bytes = if by_wire { x.wire } else { x.done };
        if self.samples.is_empty() {
            self.samples.push_back((now, bytes));
        }
        if x.done > self.last_done {
            self.first.get_or_insert(now);
            self.steps = self.steps.saturating_add(1);
        }
        self.last_done = x.done;
        let begin = *self.begin.get_or_insert(now);
        if self.samples.back().is_none_or(|&(_, b)| bytes > b) {
            self.samples.push_back((now, bytes));
        }
        let Some(first) = self.first else { return Eta::Calculating };
        let span = now.saturating_duration_since(first);
        let window = ETA_WINDOW.max(now.saturating_duration_since(begin).mul_f64(ETA_WINDOW_SHARE));
        while self.samples.len() >= 3 && now.saturating_duration_since(self.samples[1].0) >= window {
            self.samples.pop_front();
        }
        let ready = (self.steps >= ETA_MIN_STEPS && span >= ETA_WARMUP) || (self.steps >= ETA_FAST_STEPS && span >= ETA_FAST_SPAN);
        if !ready {
            return Eta::Calculating;
        }
        let rate = match (self.samples.front(), self.samples.back()) {
            (Some(&(t0, b0)), Some(&(t1, b1))) => {
                // 확인이 오래 안 와도 기다린 시간을 넣지 않는다 → 멈춘 동안에는 값이 그대로 있다. 느린 중계에서는 데이터는
                // 잘 가는데 확인만 수십 초 밀릴 때가 있어서, 넣으면 실제 2분을 "17분"으로 보여 줬다(390 kbit 흉내).
                // 다음 확인이 오면 그 간격은 저절로 평균에 들어간다.
                let dt = t1.saturating_duration_since(t0);
                (dt >= MIN_SPAN).then(|| b1.saturating_sub(b0) as f64 / dt.as_secs_f64())
            }
            _ => None,
        };
        let Some(r) = rate.filter(|r| *r >= 1.0) else {
            return match self.shown {
                Some((t, v)) => Eta::Left(Duration::from_secs_f64((v - now.saturating_duration_since(t).as_secs_f64()).max(0.0))),
                None => Eta::Calculating,
            };
        };
        let left = if by_wire { x.in_flight as f64 + wire_left(x.files, &self.recent) } else { x.total.saturating_sub(x.done) as f64 };
        let raw = left / r;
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
///
/// (v0.6.3, ②) 표본은 **늘어난 순간**만 두고, 폭 안에 늘어난 게 [`SPEED_MIN_STEPS`]번이 안 되면 [`SPEED_WINDOW_MAX`]까지
/// 넓힌다. 중계 0.4 Mbps에서는 1 MiB 청크 확인이 3초보다 띄엄띄엄 와서 "0.0 MB/s"가 절반 넘게 떴다(12/25 실측).
/// LAN처럼 자주 늘면 예전과 같은 폭이다.
#[derive(Debug, Clone)]
pub struct SpeedMeter {
    window: Duration,
    samples: VecDeque<(Instant, u64)>,
}

/// 속도 이동 평균의 기본 폭 (CLI·앱 공용).
pub const SPEED_WINDOW: Duration = Duration::from_secs(3);
/// 띄엄띄엄 늘 때 넓히는 상한. 이만큼 안 늘면 정말 멈춘 것으로 보고 0.
pub const SPEED_WINDOW_MAX: Duration = Duration::from_secs(20);
const SPEED_MIN_STEPS: usize = 3;

/// 속도를 보여 주기 시작하는 최소 관측 시간.
const MIN_SPAN: Duration = Duration::from_secs(1);

impl SpeedMeter {
    /// `window`: 평균을 낼 기본 시간 폭 (보통 [`SPEED_WINDOW`]).
    pub fn new(window: Duration) -> Self {
        Self { window, samples: VecDeque::new() }
    }

    /// 지금 바이트 수를 넣고 최근 속도(바이트/초)를 돌려준다.
    /// 아직 한 번도 안 늘었거나 관측이 1초 미만이면 `None` (숫자를 보여 주지 않는다).
    pub fn sample(&mut self, now: Instant, done: u64) -> Option<f64> {
        if let Some(&(_, last)) = self.samples.back()
            && done < last
        {
            // 카운터가 줄었다 = 새 전송. 처음부터 다시 잰다.
            self.samples.clear();
        }
        if self.samples.back().is_none_or(|&(_, b)| done > b) {
            self.samples.push_back((now, done));
        }
        let age = |t: Instant| now.saturating_duration_since(t);
        // 창 밖 표본은 버리되 창 경계 바로 바깥 하나는 남긴다. 남은 표본이 적으면 상한까지 넓혀 둔다.
        while self.samples.len() >= 2 {
            let next = age(self.samples[1].0);
            let enough = self.samples.len() - 1 > SPEED_MIN_STEPS;
            if next >= SPEED_WINDOW_MAX.max(self.window) || (next >= self.window && enough) {
                self.samples.pop_front();
            } else {
                break;
            }
        }
        let &(t1, b1) = self.samples.back()?;
        let &(t0, b0) = self.samples.front()?;
        if self.samples.len() < 2 {
            // 기준점 하나뿐: 처음이면 모름, 오래 안 늘어 다 버렸으면 멈춘 것.
            return (b1 > 0 && age(t1) >= SPEED_WINDOW_MAX).then_some(0.0);
        }
        // 평소 간격보다 오래 안 늘면 기다린 시간도 넣어 천천히 내려가게.
        let gap = t1.saturating_duration_since(t0) / (self.samples.len() - 1) as u32;
        let end = if age(t1) > self.window.max(gap * 2) { now } else { t1 };
        let span = end.saturating_duration_since(t0);
        if span < MIN_SPAN {
            return None;
        }
        Some(b1.saturating_sub(b0) as f64 / span.as_secs_f64())
    }

    pub fn reset(&mut self) {
        self.samples.clear();
    }
}

/// Mbps 숫자 (v0.6.3, ②): 1 아래는 소수 둘째, 10 아래는 첫째 자리, 그 위는 정수 — `0.39 Mbps`, `3.1 Mbps`, `93 Mbps`.
/// 앱 화면의 `app.js::fmtMbps`와 같은 규칙.
pub fn human_mbps(mbps: f64) -> String {
    let v = if mbps.is_finite() { mbps.max(0.0) } else { 0.0 };
    if v == 0.0 {
        "0 Mbps".into()
    } else if v < 0.995 {
        format!("{v:.2} Mbps")
    } else if v < 9.95 {
        format!("{v:.1} Mbps")
    } else {
        format!("{v:.0} Mbps")
    }
}

/// 바이트/초 → `0.05 MB/s`(1 아래는 소수 둘째 자리), `11.6 MB/s` (v0.6.3, ②). `app.js::fmtMBps`와 같은 규칙.
pub fn human_mbytes_per_s(bytes_per_sec: f64) -> String {
    let v = if bytes_per_sec.is_finite() { bytes_per_sec.max(0.0) / 1e6 } else { 0.0 };
    if v > 0.0 && v < 0.995 { format!("{v:.2} MB/s") } else { format!("{v:.1} MB/s") }
}

/// 보내는·받는 중 진행 줄의 뒷부분 (CLI 화면·로그, 앱 로그가 같이 쓴다).
///
/// - `speed`·`wire_speed`: [`SpeedMeter`] 값 (원본 기준 = 체감, 회선)
/// - `pre_confirm`: [`Progress::wire_before_confirm`], `sent`: [`Progress::sent_and_confirmed`]
pub fn moving_text(speed: Option<f64>, wire_speed: Option<f64>, left: Eta, pre_confirm: Option<u64>, sent: Option<(u64, u64)>) -> String {
    // (v0.6.2, ④) 받는 쪽 첫 확인 전: 0%로 멈춰 보이지 않게 보낸 회선 바이트를 보여 준다.
    if let Some(w) = pre_confirm {
        return format!("보내는 중 · 회선 {}", human_bytes(w));
    }
    let Some(r) = speed else { return "속도 재는 중...".to_string() };
    let mut tail = match left {
        Eta::Left(d) => format!(" · 남은 약 {}", human_duration(d)),
        Eta::Calculating => " · 남은 시간 계산 중".to_string(),
        Eta::Unknown => String::new(),
    };
    // (v0.6.0) 받는 쪽 확인 기준일 때, 보낸 양이 1초어치 넘게 앞서 있으면 같이 보여 준다.
    if let Some((sent, ok)) = sent
        && sent.saturating_sub(ok) as f64 > r.max(1.0)
    {
        tail.push_str(&format!(" · 보냄 {}", human_bytes(sent)));
    }
    // 압축으로 회선보다 빨라 보이면 둘 다 보여 준다 (체감 = 원본 기준, 회선 = 실제로 오간 바이트).
    match wire_speed {
        Some(w) if w > 0.0 && r > w * 1.05 => format!("체감 {:>9} · 회선 {}{tail}", human_mbytes_per_s(r), human_mbytes_per_s(w)),
        _ => format!("{:>9}{tail}", human_mbytes_per_s(r)),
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

    const TICK: f64 = 0.5;

    /// 앞 파일부터 차례로 `done`만큼 오간 상태. 파일 = (크기, 실제 회선 비율, 예상 천분율).
    fn in_order(files: &[(u64, f64, u16)], done: u64) -> Vec<FileState> {
        let mut left = done;
        files
            .iter()
            .map(|&(size, ratio, est)| {
                let raw = left.min(size);
                left -= raw;
                FileState { size, est, raw, wire: (raw as f64 * ratio) as u64 }
            })
            .collect()
    }

    /// 보내는 쪽·받는 쪽을 진짜처럼 흉내: 묶음(이어진 청크 `run`개)을 작업자 4개가 큐에서 꺼내고, 네 스트림이 회선을 나눠
    /// 쓴다. 보내는 쪽은 회선에서 `ahead`바이트 앞서 넘긴다. 돌려주는 값 = 보내는 쪽·받는 쪽 (지난 시간, 표시, 실제 남은 시간).
    #[allow(clippy::type_complexity)]
    fn simulate_workers(files: &[(u64, f64, u16)], run: usize, bps: f64, ahead: f64) -> [Vec<(f64, Eta, f64)>; 2] {
        let mut queue: VecDeque<VecDeque<(usize, u64)>> = VecDeque::new();
        for (i, &(size, _, _)) in files.iter().enumerate() {
            let mut left = size;
            while left > 0 {
                let c = left.min(MIB);
                left -= c;
                match queue.back_mut() {
                    Some(q) if q.len() < run => q.push_back((i, c)),
                    _ => queue.push_back(VecDeque::from([(i, c)])),
                }
            }
        }
        // 네 스트림이 번갈아 청크 하나씩: 회선에 나가는 순서 = 도착 순서.
        let (mut hands, mut order): ([VecDeque<(usize, u64)>; 4], Vec<(usize, u64)>) = (Default::default(), vec![]);
        loop {
            let mut any = false;
            for h in &mut hands {
                if h.is_empty() {
                    *h = queue.pop_front().unwrap_or_default();
                }
                if let Some(c) = h.pop_front() {
                    order.push(c);
                    any = true;
                }
            }
            if !any {
                break;
            }
        }
        let total: u64 = files.iter().map(|f| f.0).sum();
        // 누적 회선 바이트가 이만큼일 때 그 청크가 끝난다.
        let mut acc = 0.0;
        let ends: Vec<(f64, usize, u64)> = order
            .iter()
            .map(|&(i, c)| {
                acc += c as f64 * files[i].1;
                (acc, i, c)
            })
            .collect();
        let (all, end) = (acc, acc / bps);
        let state = |upto: f64| {
            let mut st: Vec<FileState> = files.iter().map(|&(size, _, est)| FileState { size, est, raw: 0, wire: 0 }).collect();
            for &(_, i, c) in ends.iter().take_while(|e| e.0 <= upto + 0.5) {
                st[i].raw += c;
                st[i].wire += (c as f64 * files[i].1) as u64;
            }
            let (raw, wire) = st.iter().fold((0, 0), |(r, w), f| (r + f.raw, w + f.wire));
            (st, raw, wire)
        };
        let (t0, mut now) = (Instant::now(), 0.0);
        let (mut ms, mut mr, mut out) = (EtaMeter::new(), EtaMeter::new(), [vec![], vec![]]);
        while now < end {
            let at = t0 + Duration::from_secs_f64(now);
            let (rx, raw, wire) = state(now * bps);
            let (tx, _, sent) = state((now * bps + ahead).min(all));
            let s = ms.update(at, EtaInput { done: raw, total, wire, files: &tx, in_flight: sent - wire, relay: Some(true) });
            let r = mr.update(at, EtaInput { done: raw, total, wire, files: &rx, in_flight: 0, relay: Some(true) });
            out[0].push((now, s, end - now));
            out[1].push((now, r, end - now));
            now += TICK;
        }
        out
    }

    /// (v0.6.4, ②) 12/26 중계 exe 그대로: 안 줄어드는 setup(6.97 MB)이 앞, 줄어드는 portable(27.86 MB)이 뒤, 작업자 4개.
    /// v0.6.3은 실제 146초 남았을 때 37초로 떨어졌다(오차 27%, 2배 넘게 틀린 줄 8%). 앞뒤를 바꿔도, 묶음 크기가 달라도 맞아야 한다.
    #[test]
    fn eta_counts_each_file_when_workers_interleave() {
        let (setup, portable) = ((6_974_411, 1.0, EST_RAW), (27_859_456, 0.256, 367));
        for files in [[setup, portable], [portable, setup]] {
            for run in [1, 2, 8] {
                for (who, out) in ["보냄", "받음"].iter().zip(simulate_workers(&files, run, 46_000.0, 1_500_000.0)) {
                    let (med, bad, n) = eta_error(&out);
                    assert!(n > 100 && med < 0.2 && bad < 0.05, "{who} 묶음 {run} 첫 파일 {}: 가운데 {med:.2} · 2배 {bad:.2}", files[0].0);
                    let worst = out.iter().filter(|o| o.2 > 60.0).filter_map(|o| if let Eta::Left(d) = o.1 { Some(d.as_secs_f64() / o.2) } else { None });
                    let (lo, hi) = worst.fold((f64::MAX, 0f64), |(a, b), x| (a.min(x), b.max(x)));
                    assert!(lo > 0.6 && hi < 1.7, "{who} 묶음 {run}: 표시÷실제 {lo:.2}~{hi:.2}");
                }
            }
        }
        // 작은 파일 289개를 섞어 보낼 때, 예상이 파일마다 ±20% 빗나가도.
        let many: Vec<(u64, f64, u16)> = (0..289).map(|i| (100_000 + (i * 7919) % 240_000, 0.13, 145 + (i % 60) as u16)).collect();
        for out in simulate_workers(&many, 8, 46_000.0, 500_000.0) {
            let (med, bad, _) = eta_error(&out);
            assert!(med < 0.15 && bad == 0.0, "289개: 가운데 {med:.2} · 2배 {bad:.2}");
        }
    }

    /// 파일별로 센 양은 예상을 나중에 바로잡아도 남고, 확인을 받는 중이면 아직 확인 안 된 양을 따로 낸다.
    #[test]
    fn tally_survives_a_late_plan() {
        let p = Progress::default();
        let plan = |a, b| vec![PlanItem { size: 100, est: a }, PlanItem { size: 50, est: b }];
        p.set_plan(plan(0, 300));
        p.note_file(0, 40, 40);
        p.note_file(1, 10, 4);
        p.note_file(7, 1, 1); // 범위 밖은 무시
        assert!(p.files().is_empty(), "예상을 모르면 비어 있음");
        p.set_plan(plan(EST_RAW, 300));
        assert_eq!(p.files(), vec![FileState { size: 100, est: EST_RAW, raw: 40, wire: 40 }, FileState { size: 50, est: 300, raw: 10, wire: 4 }]);
        p.wire.store(44, Ordering::Relaxed);
        assert_eq!(p.in_flight(), 0, "확인을 안 받는 전송");
        p.confirming.store(true, Ordering::Relaxed);
        p.confirmed_wire.store(30, Ordering::Relaxed);
        assert_eq!(p.in_flight(), 14);
    }

    /// 파일들을 차례로 보내는 흉내: 회선 `bps`(바이트/초), 청크 1 MiB(작은 파일은 파일 하나), 확인은 청크가 다 온 뒤.
    /// 파일 = (크기, 실제 회선 비율, 예상 천분율). 돌려주는 값 = (지난 시간, 표시, 실제 남은 시간).
    fn simulate(files: &[(u64, f64, u16)], bps: f64, with_plan: bool) -> (Vec<(f64, Eta, f64)>, f64) {
        let mut ev = vec![]; // (때, 원본, 회선)
        let (mut t, mut raw, mut wire) = (0.0, 0u64, 0f64);
        for &(size, ratio, _) in files {
            let mut left = size;
            while left > 0 {
                let c = left.min(MIB);
                t += c as f64 * ratio / bps;
                raw += c;
                wire += c as f64 * ratio;
                left -= c;
                ev.push((t, raw, wire as u64));
            }
        }
        let (end, total) = (t, raw);
        let (t0, mut m, mut out, mut k, mut now) = (Instant::now(), EtaMeter::new(), vec![], 0, 0.0);
        while now < end {
            while k < ev.len() && ev[k].0 <= now {
                k += 1;
            }
            let (done, w) = if k == 0 { (0, 0) } else { (ev[k - 1].1, ev[k - 1].2) };
            let st = if with_plan { in_order(files, done) } else { vec![] };
            let e = m.update(t0 + Duration::from_secs_f64(now), EtaInput { done, total, wire: w, files: &st, in_flight: 0, relay: Some(true) });
            out.push((now, e, end - now));
            now += TICK;
        }
        (out, end)
    }

    /// "계산 중"이 끝난 뒤 ~ 끝 10초 전의 표시 ÷ 실제: (오차 가운데값, 2배 넘게 틀린 비율, 표본 수)
    fn eta_error(out: &[(f64, Eta, f64)]) -> (f64, f64, usize) {
        let mut v: Vec<f64> = out
            .iter()
            .filter(|(_, _, left)| *left > 10.0)
            .filter_map(|(_, e, left)| if let Eta::Left(d) = e { Some(d.as_secs_f64() / left) } else { None })
            .collect();
        let bad = v.iter().filter(|x| **x > 2.0 || **x < 0.5).count() as f64 / v.len().max(1) as f64;
        v.iter_mut().for_each(|x| *x = (*x - 1.0).abs());
        v.sort_by(|a, b| a.total_cmp(b));
        (v[v.len() / 2], bad, v.len())
    }

    /// (v0.6.3, ①) 12/25 중계 exe 묶음 모양: 줄어드는 파일(3.7배) 뒤에 안 줄어드는 파일. 원본 기준은 너무 짧게 나왔다.
    #[test]
    fn eta_shrinking_then_raw_file() {
        let files = [(27 * MIB, 0.25, 300), (7 * MIB, 1.0, EST_RAW)];
        let (new, _) = simulate(&files, 48_000.0, true);
        let (med, bad, n) = eta_error(&new);
        assert!(n > 100 && med < 0.2 && bad < 0.05, "가운데 {med:.2} · 2배 넘게 {bad:.2}");
        let (old_med, _, _) = eta_error(&simulate(&files, 48_000.0, false).0);
        assert!(old_med > 0.3 && med < old_med / 2.0, "원본 기준 {old_med:.2} vs {med:.2}");
    }

    /// (v0.7.3) 12/29 실측 모양: 1.32 GB 파일 하나, 앞 219 MB는 4배 줄고 나머지는 원본, 회선 약 9 MB/s.
    /// v0.7.2는 앞의 비율을 끝까지 끌고 가서 120초 남았을 때 43초, 90초 남았을 때 63초로 보였다.
    #[test]
    fn eta_follows_a_file_that_stops_shrinking() {
        let (size, head, bps) = (1_325_400_064u64, 219_152_384u64, 8.98e6);
        let wire_at = |raw: u64| raw.min(head) / 4 + raw.saturating_sub(head);
        let end = wire_at(size) as f64 / bps;
        let (t0, mut m, mut now, mut out) = (Instant::now(), EtaMeter::new(), 0.0, vec![]);
        while now < end {
            let w = now * bps;
            let raw = if w < head as f64 / 4.0 { (w * 4.0) as u64 } else { head + (w - head as f64 / 4.0) as u64 } / MIB * MIB;
            let st = [FileState { size, est: 700, raw, wire: wire_at(raw) }];
            let e = m.update(t0 + Duration::from_secs_f64(now), EtaInput { done: raw, total: size, wire: wire_at(raw), files: &st, in_flight: 0, relay: Some(false) });
            if let Eta::Left(d) = e {
                out.push((now, d.as_secs_f64() / (end - now)));
            }
            now += TICK;
        }
        let at = |s: f64| out.iter().find(|x| x.0 >= s).unwrap().1;
        assert!(at(20.0) > 0.7, "14초 뒤 표시÷실제 {:.2}", at(20.0));
        assert!((0.85..1.15).contains(&at(40.0)), "{:.2}", at(40.0));
        assert!((0.9..1.1).contains(&at(80.0)), "{:.2}", at(80.0));
    }

    /// 반대로 뒤쪽 파일이 훨씬 잘 줄어드는 경우. 세트 2의 크기·예상 비율(3.8·3.5·4.1·10.6·10.2배)과, 전체가 예상보다 35% 더
    /// 줄어든 12/25 결과(8.14배)에 파일마다 ±15% 차이를 준 값. 원본 기준은 너무 길게 나왔다.
    #[test]
    fn eta_better_shrinking_file_last() {
        let files = [(35 * MIB, 0.18, 264), (4 * MIB, 0.16, 282), (28 * MIB, 0.17, 246), (22 * MIB, 0.054, 94), (28 * MIB, 0.056, 98)];
        let (med, bad, _) = eta_error(&simulate(&files, 48_000.0, true).0);
        assert!(med < 0.2 && bad < 0.05, "가운데 {med:.2} · 2배 넘게 {bad:.2}");
        let (old_med, old_bad, _) = eta_error(&simulate(&files, 48_000.0, false).0);
        assert!(old_med > med * 2.0, "원본 기준 {old_med:.2}({old_bad:.2}) vs {med:.2}");
    }

    /// 작은 파일 289개 (세트 1 모양): 확인이 잦고 고르다.
    #[test]
    fn eta_many_small_files() {
        let files: Vec<(u64, f64, u16)> = (0..289).map(|i| (100_000 + (i * 7919) % 240_000, 0.13, 180 + (i % 40) as u16)).collect();
        let (med, bad, _) = eta_error(&simulate(&files, 48_000.0, true).0);
        assert!(med < 0.1 && bad == 0.0, "가운데 {med:.2} · 2배 넘게 {bad:.2}");
    }

    /// 확인이 세 번 늘고 10초가 지나기 전에는 숫자를 내지 않는다 (v0.6.2: 두 번째 확인 하나로 "22분 6초").
    #[test]
    fn eta_waits_for_three_confirms() {
        let t0 = Instant::now();
        let mut m = EtaMeter::new();
        let files = |done| [FileState { size: 100 * MIB, est: 250, raw: done, wire: done / 4 }];
        let mut at = |s: f64, chunks: u64| {
            let done = chunks * MIB;
            m.update(t0 + Duration::from_secs_f64(s), EtaInput { done, total: 100 * MIB, wire: done / 4, files: &files(done), in_flight: 0, relay: None })
        };
        assert_eq!(at(0.0, 0), Eta::Calculating);
        assert_eq!(at(12.0, 1), Eta::Calculating);
        assert_eq!(at(30.0, 1), Eta::Calculating, "확인 하나만 온 상태");
        assert_eq!(at(31.0, 2), Eta::Calculating);
        assert!(matches!(at(33.0, 3), Eta::Left(_)));
    }

    /// 확인만 한참 밀리면(데이터는 가는 중) 남은 시간을 부풀리지 않고 그대로 둔다.
    #[test]
    fn eta_holds_while_confirms_are_late() {
        let t0 = Instant::now();
        let mut m = EtaMeter::new();
        let total = 40 * MIB;
        let files = |done| [FileState { size: total, est: EST_RAW, raw: done, wire: done }];
        let mut at = |s: u64, chunks: u64| {
            let done = chunks * MIB;
            m.update(t0 + Duration::from_secs(s), EtaInput { done, total, wire: done, files: &files(done), in_flight: 0, relay: Some(true) })
        };
        let mut before = Eta::Unknown;
        for s in 0..=100 {
            before = at(s, s / 5);
        }
        let Eta::Left(a) = before else { panic!("{before:?}") };
        for s in 101..160 {
            let Eta::Left(b) = at(s, 20) else { panic!() };
            assert!(b <= a + Duration::from_secs(1) && b.as_secs_f64() > a.as_secs_f64() * 0.8, "{s}초: {a:?} → {b:?}");
        }
    }

    /// 중계 → 직통으로 바뀌면 느린 중계 속도를 버리고 새로 잰다.
    #[test]
    fn eta_restarts_when_the_path_changes() {
        let t0 = Instant::now();
        let mut m = EtaMeter::new();
        let total = 2000 * MIB;
        let files = |done| [FileState { size: total, est: EST_RAW, raw: done, wire: done }];
        let mut done = 0;
        let mut now = 0.0;
        for _ in 0..200 {
            now += TICK;
            done += 25_000; // 50 KB/s
            m.update(t0 + Duration::from_secs_f64(now), EtaInput { done, total, wire: done, files: &files(done), in_flight: 0, relay: Some(true) });
        }
        let mut last = Eta::Unknown;
        for i in 0..12 {
            now += TICK;
            done += 5_000_000; // 10 MB/s
            last = m.update(t0 + Duration::from_secs_f64(now), EtaInput { done, total, wire: done, files: &files(done), in_flight: 0, relay: Some(false) });
            if i == 0 {
                assert_eq!(last, Eta::Calculating, "바뀐 직후에는 다시 계산 중");
            }
        }
        let Eta::Left(d) = last else { panic!("{last:?}") };
        let real = (total - done) as f64 / 10e6;
        assert!((d.as_secs_f64() / real - 1.0).abs() < 0.2, "{d:?} vs {real:.0}초");
    }

    /// 예상 비율이 하나라도 없으면(옛 보내는 쪽) 계획을 쓰지 않는다. 범위 밖 값은 1~1000으로.
    #[test]
    fn plan_needs_every_estimate() {
        let p = Progress::default();
        p.set_plan(vec![PlanItem { size: 10, est: 300 }, PlanItem { size: 10, est: 0 }]);
        assert!(p.files().is_empty());
        p.set_plan(vec![PlanItem { size: 10, est: 300 }, PlanItem { size: 0, est: 0 }, PlanItem { size: 5, est: u16::MAX }]);
        assert_eq!(p.files().iter().map(|i| i.est).collect::<Vec<_>>(), vec![300, 1, EST_RAW]);
    }

    /// 중계 세트 2 흉내: 1 MiB 청크가 들쭉날쭉(0.4~2.6초 간격)으로 확인돼도 끝나는 예상 시각이 거의 안 흔들린다.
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
        let mut em = EtaMeter::new();
        let (mut v, mut calc_seen, mut k, mut now) = (vec![], false, 0, 0.0);
        let end = events.last().unwrap().0;
        while now < end {
            now += TICK;
            while k < events.len() && events[k].0 <= now {
                k += 1;
            }
            let done = if k == 0 { 0 } else { events[k - 1].1 };
            let at = t0 + Duration::from_secs_f64(now);
            match em.update(at, EtaInput { done, total, wire: done, files: &[], in_flight: 0, relay: None }) {
                Eta::Calculating => calc_seen = true,
                Eta::Left(e) if now > 30.0 && now < end - 20.0 => v.push(e.as_secs_f64() + now),
                _ => {}
            }
        }
        assert!(calc_seen);
        let spread = v.iter().cloned().fold(0.0, f64::max) / v.iter().cloned().fold(f64::INFINITY, f64::min);
        assert!(spread < 1.2, "끝나는 예상 시각 흔들림 {spread:.3}");
    }

    /// LAN처럼 빠르고 고르면 2초쯤에 바로 보여 준다.
    #[test]
    fn eta_meter_shows_early_on_steady_fast_links() {
        let t0 = Instant::now();
        let mut em = EtaMeter::new();
        let mut got = None;
        for i in 0..=10u64 {
            let at = t0 + Duration::from_millis(250 * i);
            let done = i * 10 * MIB;
            if let Eta::Left(e) = em.update(at, EtaInput { done, total: 1000 * MIB, wire: done, files: &[], in_flight: 0, relay: Some(false) }) {
                got = Some((i, e));
                break;
            }
        }
        let (i, e) = got.expect("빠른 전송은 일찍 보여 줌");
        assert!(i <= 9, "{i}");
        assert!((e.as_secs_f64() - 22.5).abs() < 3.0, "{e:?}");
    }

    /// (v0.6.3, ②) 확인이 6초마다 와도 속도가 0으로 떨어지지 않고, 정말 멈추면 20초 뒤 0.
    #[test]
    fn slow_confirms_do_not_read_as_zero() {
        let t0 = Instant::now();
        let mut m = SpeedMeter::new(SPEED_WINDOW);
        let (mut zeros, mut seen) = (0, vec![]);
        for i in 0..240u64 {
            let s = i as f64 * TICK;
            let done = (s / 6.0) as u64 * 300_000; // 6초마다 300 KB = 0.4 Mbps
            if let Some(r) = m.sample(t0 + Duration::from_secs_f64(s), done) {
                zeros += (r < 1.0) as u32;
                seen.push(r);
            }
        }
        assert_eq!(zeros, 0);
        let (lo, hi) = seen.iter().fold((f64::MAX, 0f64), |(a, b), &r| (a.min(r), b.max(r)));
        assert!(lo > 40_000.0 && hi < 60_000.0, "{lo:.0}~{hi:.0}");
        let last = seen[seen.len() - 1];
        let mid = m.sample(t0 + Duration::from_secs(120 + 9), 19 * 300_000).unwrap();
        assert!(mid > 0.0 && mid < last, "멈추면 천천히 내려감: {mid:.0}");
        assert_eq!(m.sample(t0 + Duration::from_secs(120 + 40), 19 * 300_000), Some(0.0));
    }

    #[test]
    fn small_speeds_keep_decimals() {
        assert_eq!(human_mbps(0.0), "0 Mbps");
        assert_eq!(human_mbps(0.392), "0.39 Mbps");
        assert_eq!(human_mbps(0.997), "1.0 Mbps");
        assert_eq!(human_mbps(3.12), "3.1 Mbps");
        assert_eq!(human_mbps(9.96), "10 Mbps");
        assert_eq!(human_mbps(93.4), "93 Mbps");
        assert_eq!(human_mbytes_per_s(48_000.0), "0.05 MB/s");
        assert_eq!(human_mbytes_per_s(11_640_000.0), "11.6 MB/s");
        assert_eq!(human_mbytes_per_s(0.0), "0.0 MB/s");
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
        let mut m = SpeedMeter::new(SPEED_WINDOW);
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
        let mut m = SpeedMeter::new(SPEED_WINDOW);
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
