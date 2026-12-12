//! 청크 압축 (v0.5.0, 1단계: lz4·zstd + 계산형 자동 선택).
//!
//! 설계·실측 근거: 프로젝트 문서 `claude/P2PS-compression-v1.md`.
//!
//! - **협상:** HELLO `caps`에 해제할 수 있는 코덱 이름(`lz4-block`, `zstd`)을 넣는다. 보내는 쪽은 상대 caps에
//!   있는 코덱만 쓴다. 압축을 끈 PC는 caps를 비워서 보내지도 받지도 않는다.
//! - **청크 헤더:** `codec`(0 = 원본, 1 = lz4-block, 2 = zstd). `len`·`blake3`는 **원본 기준** 그대로라
//!   루트 해시·검증은 바뀌지 않는다.
//! - **해제는 원본 길이까지만** (압축 폭탄 방지, 문서 §8). 정확히 그 길이가 아니면 그 청크는 실패.
//! - **계산형 조절기** ([`Ctrl`]): 파일 세 군데로 코덱마다 압축·해제 속도와 압축률을 재 두고(연결·수락 대기 중),
//!   회선이 바쁠 때(QUIC에 넘기며 기다린 시간이 많을 때) 회선 속도를 재고, 회선이 기다리기만 하면 추정을 올려
//!   시험하고, 8청크마다 `min(압축 × 작업자 수, 회선 × 압축률, 해제 × 작업자 수)`가 가장 큰 코덱을 고른다.

use std::collections::BTreeMap;
use std::sync::RwLock;
use std::time::Instant;

use serde::{Deserialize, Serialize};

/// HELLO caps 이름.
pub const CAP_LZ4: &str = "lz4-block";
pub const CAP_ZSTD: &str = "zstd";

/// 청크 헤더의 `codec` 값.
pub const ID_RAW: u8 = 0;
pub const ID_LZ4: u8 = 1;
pub const ID_ZSTD: u8 = 2;

/// 압축 결과가 원본의 이 비율(%) 이상이면 그 청크는 원본 그대로 보낸다 (문서 C5).
pub const WORTH_PERCENT: usize = 95;

/// 코덱 속도 재기에 쓰는 조각 크기와 개수 (파일 처음 · 1/3 · 2/3).
pub const PROBE_BYTES: usize = 128 * 1024;
pub const PROBE_SPOTS: usize = 3;

/// 이보다 작은 전송은 코덱 속도를 재지 않는다 (재는 시간이 전송보다 길 수 있음).
pub const PROBE_MIN_TOTAL: u64 = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Codec {
    Raw,
    Lz4,
    Zstd(i32),
}

impl Codec {
    pub fn id(self) -> u8 {
        match self {
            Codec::Raw => ID_RAW,
            Codec::Lz4 => ID_LZ4,
            Codec::Zstd(_) => ID_ZSTD,
        }
    }

    /// 이 코덱을 쓰려면 상대 caps에 있어야 하는 이름.
    pub fn cap(self) -> Option<&'static str> {
        match self {
            Codec::Raw => None,
            Codec::Lz4 => Some(CAP_LZ4),
            Codec::Zstd(_) => Some(CAP_ZSTD),
        }
    }

    /// 화면·로그용 이름: `원본`, `lz4`, `zstd 9`.
    pub fn label(self) -> String {
        match self {
            Codec::Raw => "원본".into(),
            Codec::Lz4 => "lz4".into(),
            Codec::Zstd(l) => format!("zstd {l}"),
        }
    }

    pub fn compress(self, data: &[u8]) -> Vec<u8> {
        match self {
            Codec::Raw => data.to_vec(),
            Codec::Lz4 => lz4_flex::block::compress(data),
            // bulk::compress는 메모리 안에서만 동작하고 실패할 일이 거의 없다. 실패하면 원본으로 보낸다.
            Codec::Zstd(l) => zstd::bulk::compress(data, l).unwrap_or_else(|_| data.to_vec()),
        }
    }
}

/// 받은 청크를 푼다. **원본 길이 `want`까지만** 풀고, 결과가 정확히 `want`가 아니면 `None`.
/// 모르는 코덱(나중 버전의 brotli·xz 등)도 `None` → 그 청크는 실패로 처리된다.
pub fn decompress(id: u8, data: &[u8], want: usize) -> Option<Vec<u8>> {
    match id {
        ID_RAW => (data.len() == want).then(|| data.to_vec()),
        ID_LZ4 => {
            // decompress_size_prepended는 앞 4바이트 크기를 믿고 그만큼 먼저 할당하므로 쓰지 않는다 (문서 §8).
            let mut out = vec![0u8; want];
            match lz4_flex::block::decompress_into(data, &mut out) {
                Ok(n) if n == want => Some(out),
                _ => None,
            }
        }
        // 용량 = want. 더 크게 풀리려 하면 오류로 멈춘다.
        ID_ZSTD => zstd::bulk::decompress(data, want).ok().filter(|o| o.len() == want),
        _ => None,
    }
}

/// 압축본을 보낼 만한지 (원본의 95% 미만).
pub fn worth_it(orig: usize, compressed: usize) -> bool {
    compressed * 100 < orig * WORTH_PERCENT
}

// ───────────────────────── 설정 ─────────────────────────

/// 압축 설정 (CLI `--compress`, 앱 설정 "압축").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// 보내지도 받지도 않는다 (HELLO caps 비움).
    Off,
    /// 계산형 자동 선택 (기본).
    Auto,
    /// 시험용: 한 코덱만.
    Fixed(Codec),
}

impl Mode {
    pub fn label(self) -> String {
        match self {
            Mode::Off => "압축 끔".into(),
            Mode::Auto => "압축 자동".into(),
            Mode::Fixed(c) => format!("압축 {} 고정", c.label()),
        }
    }

    /// `off` · `auto` · `lz4` · `zstd` · `zstd:9` (CLI 인자, 앱 설정 값과 같은 글자).
    pub fn parse(s: &str) -> Option<Mode> {
        let s = s.trim().to_ascii_lowercase();
        match s.as_str() {
            "off" | "끔" => Some(Mode::Off),
            "auto" | "자동" => Some(Mode::Auto),
            "lz4" => Some(Mode::Fixed(Codec::Lz4)),
            "zstd" => Some(Mode::Fixed(Codec::Zstd(3))),
            _ => {
                let l: i32 = s.strip_prefix("zstd:").or_else(|| s.strip_prefix("zstd-"))?.parse().ok()?;
                (-7..=19).contains(&l).then_some(Mode::Fixed(Codec::Zstd(l)))
            }
        }
    }
}

static MODE: RwLock<Mode> = RwLock::new(Mode::Auto);

/// 압축 설정을 바꾼다. 다음 전송부터 적용된다.
pub fn set_mode(m: Mode) {
    *MODE.write().expect("compress mode") = m;
}

pub fn mode() -> Mode {
    *MODE.read().expect("compress mode")
}

/// 이 PC가 HELLO로 알릴 caps. 압축을 끄면 비운다.
pub fn local_caps() -> Vec<String> {
    match mode() {
        Mode::Off => vec![],
        _ => vec![CAP_LZ4.into(), CAP_ZSTD.into()],
    }
}

/// 자동 선택 사다리 (빠름 → 세게). 1단계 = lz4·zstd (문서 C2).
pub const LADDER: [Codec; 7] =
    [Codec::Lz4, Codec::Zstd(1), Codec::Zstd(3), Codec::Zstd(6), Codec::Zstd(9), Codec::Zstd(13), Codec::Zstd(19)];

/// 설정과 상대 caps로 이번 전송에 쓸 사다리를 정한다. 비어 있으면 압축하지 않는다.
pub fn ladder_for(mode: Mode, peer_caps: &[String]) -> Vec<Codec> {
    let ok = |c: &Codec| c.cap().is_some_and(|cap| peer_caps.iter().any(|p| p == cap));
    match mode {
        Mode::Off => vec![],
        Mode::Auto => LADDER.iter().copied().filter(ok).collect(),
        Mode::Fixed(c) => [c].into_iter().filter(ok).collect(),
    }
}

// ───────────────────────── 코덱 속도 재기 ─────────────────────────

/// 코덱마다 이 PC에서 잰 값 (원본 바이트/초, 압축률).
#[derive(Debug, Clone, PartialEq)]
pub struct Probe {
    pub sp_c: Vec<f64>,
    pub sp_d: Vec<f64>,
    pub rat: Vec<f64>,
    pub millis: f64,
}

impl Probe {
    /// `full` 사다리로 잰 결과에서 `want` 코덱들만 같은 순서로 골라낸다 (상대 caps로 줄어든 사다리용).
    pub fn subset(&self, full: &[Codec], want: &[Codec]) -> Probe {
        let idx: Vec<usize> = want.iter().filter_map(|c| full.iter().position(|f| f == c)).collect();
        Probe {
            sp_c: idx.iter().map(|&i| self.sp_c[i]).collect(),
            sp_d: idx.iter().map(|&i| self.sp_d[i]).collect(),
            rat: idx.iter().map(|&i| self.rat[i]).collect(),
            millis: self.millis,
        }
    }
}

/// 조각들로 사다리의 코덱마다 압축·해제 속도와 압축률을 잰다 (보통 0.1~0.3초).
pub fn probe(samples: &[Vec<u8>], ladder: &[Codec]) -> Probe {
    let t = Instant::now();
    let total: usize = samples.iter().map(|s| s.len()).sum::<usize>().max(1);
    let mut p = Probe { sp_c: vec![], sp_d: vec![], rat: vec![], millis: 0.0 };
    for &c in ladder {
        let (mut ct, mut dt, mut zl) = (0f64, 0f64, 0usize);
        for s in samples {
            let a = Instant::now();
            let z = c.compress(s);
            ct += a.elapsed().as_secs_f64();
            let b = Instant::now();
            let _ = decompress(c.id(), &z, s.len());
            dt += b.elapsed().as_secs_f64();
            zl += z.len();
        }
        p.sp_c.push(total as f64 / ct.max(1e-6));
        p.sp_d.push(total as f64 / dt.max(1e-6));
        p.rat.push(total as f64 / zl.max(1) as f64);
    }
    p.millis = t.elapsed().as_secs_f64() * 1e3;
    p
}

/// 전체 데이터에서 균등한 위치 세 군데를 고른다: `(파일 번호, 시작 위치, 길이)`.
pub fn probe_spots(sizes: &[u64]) -> Vec<(usize, u64, usize)> {
    let total: u64 = sizes.iter().sum();
    if total == 0 {
        return vec![];
    }
    let mut out = Vec::new();
    for k in 0..PROBE_SPOTS as u64 {
        let mut at = total * k / PROBE_SPOTS as u64;
        for (i, &s) in sizes.iter().enumerate() {
            if at < s {
                let start = at.min(s.saturating_sub(PROBE_BYTES as u64));
                let len = (s - start).min(PROBE_BYTES as u64) as usize;
                if len > 0 && !out.iter().any(|&(fi, st, _)| fi == i && st == start) {
                    out.push((i, start, len));
                }
                break;
            }
            at -= s;
        }
    }
    out
}

// ───────────────────────── 계산형 조절기 ─────────────────────────

/// 판단 주기 (청크). 시뮬레이션과 같은 값.
const EVERY: u32 = 8;
/// 판단 구간의 최소 시간. 1 Gbps에서 8청크는 몇 ms라 너무 출렁인다.
const MIN_WINDOW_SECS: f64 = 0.05;
/// QUIC에 넘기며 기다린 시간 비율이 이 이상이면 "회선이 바쁨" → 잰 회선 속도를 믿는다.
const BUSY_FRACTION: f64 = 0.2;
/// 이 미만이면 "회선이 기다리기만 함"(압축이 병목) → 회선 추정을 올려 더 빠른 코덱을 시험한다.
const IDLE_FRACTION: f64 = 0.05;
/// 회선 추정 상한 10 Gbps (바이트/초).
const LINK_CAP: f64 = 1.25e9;

/// 실시간 상태 (로그·화면용).
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Live {
    pub active: bool,
    pub codec: String,
    pub link_mbps: Option<f64>,
}

/// 한 번의 전송에서 압축한 결과 요약 (기록·로그용). 앱 기록(JSON)에도 그대로 들어간다.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct Stats {
    /// `압축 자동` / `압축 zstd 9 고정` / 받는 쪽은 `상대가 압축함`.
    pub mode: String,
    /// 상대가 압축을 지원했는지 (보내는 쪽). 지원 안 하면 전부 원본.
    pub negotiated: bool,
    /// 청크 원본 바이트 합 / 실제로 보낸(받은) 데이터 바이트 합.
    pub orig_bytes: u64,
    pub wire_bytes: u64,
    /// 코덱 이름 → 청크 수 (`원본` 포함).
    pub chunks: BTreeMap<String, u64>,
    /// 마지막 회선 추정 (Mbps, 보내는 쪽만).
    pub link_mbps: Option<f64>,
    /// 코덱 속도 재기에 걸린 시간 (ms, 보내는 쪽만).
    pub probe_ms: Option<f64>,
}

impl Stats {
    pub fn ratio(&self) -> f64 {
        if self.wire_bytes == 0 { 1.0 } else { self.orig_bytes as f64 / self.wire_bytes as f64 }
    }

    pub fn add(&mut self, label: String, orig: u64, wire: u64) {
        self.orig_bytes += orig;
        self.wire_bytes += wire;
        *self.chunks.entry(label).or_default() += 1;
    }

    /// CLI·앱 로그 한 줄. `eff_mbps` = 원본 기준 평균 속도(체감, Mbps). 예:
    /// `압축: 자동 · 6.10배 (원본 100 MB → 회선 16.4 MB) · 회선 93 Mbps · 체감 567 Mbps · zstd 9 700 · 원본 68 · …`
    pub fn describe(&self, eff_mbps: Option<f64>, sending: bool) -> String {
        if sending && !self.negotiated {
            return format!("압축: {} — 상대가 압축을 지원하지 않거나 껐어요. 원본으로 보냈어요.", self.mode);
        }
        let ratio = self.ratio();
        let mut parts = vec![format!(
            "압축: {} · {:.2}배 (원본 {} → 회선 {})",
            self.mode.trim_start_matches("압축 "),
            ratio,
            crate::progress::human_bytes(self.orig_bytes),
            crate::progress::human_bytes(self.wire_bytes)
        )];
        if let Some(eff) = eff_mbps {
            parts.push(format!("회선 {:.0} Mbps · 체감 {:.0} Mbps", eff / ratio, eff));
        }
        if !self.chunks.is_empty() {
            parts.push(self.chunks_text());
        }
        if let Some(l) = self.link_mbps {
            parts.push(format!("마지막 회선 추정 {l:.0} Mbps"));
        }
        if let Some(ms) = self.probe_ms {
            parts.push(format!("코덱 속도 재기 {ms:.0} ms"));
        }
        parts.join(" · ")
    }

    /// `zstd 9 712 · lz4 40 · 원본 3` (많은 순).
    pub fn chunks_text(&self) -> String {
        let mut v: Vec<(&String, &u64)> = self.chunks.iter().collect();
        v.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
        v.iter().map(|(k, n)| format!("{k} {n}")).collect::<Vec<_>>().join(" · ")
    }
}

/// 계산형 조절기. 보내기 작업자들이 `Mutex`로 같이 쓴다.
pub struct Ctrl {
    ladder: Vec<Codec>,
    probe: Option<Probe>,
    lv: usize,
    /// 동시에 압축하는 작업자 수 = min(데이터 스트림 수, CPU 코어 수).
    par: f64,
    streams: f64,
    cpu_f: f64,
    link: f64,
    win_start: Instant,
    win_chunks: u32,
    win_wire: u64,
    win_wait: f64,
    stats: Stats,
}

impl Ctrl {
    /// `link_guess`: 회선을 모를 때 가정 (바이트/초).
    pub fn new(mode: Mode, ladder: Vec<Codec>, streams: u32, link_guess: f64) -> Self {
        let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(2) as f64;
        let streams_f = streams.max(1) as f64;
        // 속도를 재기 전에는 zstd 3 (사다리에 없으면 첫 단계).
        let lv = ladder.iter().position(|c| *c == Codec::Zstd(3)).unwrap_or(0);
        Ctrl {
            stats: negotiated_stats(mode, !ladder.is_empty()),
            ladder,
            probe: None,
            lv,
            par: streams_f.min(cores),
            streams: streams_f,
            cpu_f: 1.0,
            link: link_guess,
            win_start: Instant::now(),
            win_chunks: 0,
            win_wire: 0,
            win_wait: 0.0,
        }
    }

    pub fn enabled(&self) -> bool {
        !self.ladder.is_empty()
    }

    pub fn ladder(&self) -> &[Codec] {
        &self.ladder
    }

    /// 코덱 속도 재기 결과를 넣는다 (사다리 순서와 같아야 함).
    pub fn set_probe(&mut self, p: Probe) {
        if p.rat.len() == self.ladder.len() {
            self.stats.probe_ms = Some(p.millis);
            self.probe = Some(p);
            self.lv = self.best(self.link);
        }
    }

    fn score(&self, j: usize, link: f64) -> f64 {
        let p = self.probe.as_ref().expect("probe");
        (p.sp_c[j] * self.par * self.cpu_f).min(link * p.rat[j]).min(p.sp_d[j] * self.par)
    }

    fn best(&self, link: f64) -> usize {
        if self.probe.is_none() {
            return self.lv;
        }
        (0..self.ladder.len())
            .max_by(|&a, &b| self.score(a, link).partial_cmp(&self.score(b, link)).unwrap_or(std::cmp::Ordering::Equal))
            .unwrap_or(0)
    }

    /// 다음 청크에 쓸 코덱. 압축하지 않는 전송이면 `Raw`.
    pub fn pick(&self) -> Codec {
        self.ladder.get(self.lv).copied().unwrap_or(Codec::Raw)
    }

    /// 청크 하나를 보낸 뒤 부른다.
    /// - `tried`: 압축을 시도한 코덱 (`Raw`면 시도 안 함), `sent`: 실제로 보낸 형식(95% 규칙으로 원본일 수 있음)
    /// - `orig`: 원본 길이, `compressed`: 압축 결과 길이(시도했을 때), `wire`: 실제로 보낸 길이
    /// - `comp_secs`: 압축에 걸린 시간, `write_wait`: QUIC에 넘기며 기다린 시간
    #[allow(clippy::too_many_arguments)]
    pub fn observe(&mut self, tried: Codec, sent: Codec, orig: usize, compressed: usize, wire: usize, comp_secs: f64, write_wait: f64) {
        let label = if sent == Codec::Raw { "원본".to_string() } else { sent.label() };
        self.stats.add(label, orig as u64, wire as u64);
        if let (Some(j), Some(p)) = (self.ladder.iter().position(|c| *c == tried), self.probe.as_mut())
            && tried != Codec::Raw
            && comp_secs > 0.0
            && orig > 0
        {
            // CPU가 느려지면(다른 프로그램, 절전) 모든 코덱 추정을 같은 비율로 낮춘다.
            let f = ((orig as f64 / comp_secs) / p.sp_c[j]).clamp(0.05, 4.0);
            self.cpu_f = 0.7 * self.cpu_f + 0.3 * f;
            if compressed > 0 {
                p.rat[j] = 0.8 * p.rat[j] + 0.2 * (orig as f64 / compressed as f64);
            }
        }
        self.win_chunks += 1;
        self.win_wire += wire as u64;
        self.win_wait += write_wait;
        let wall = self.win_start.elapsed().as_secs_f64();
        if self.win_chunks >= EVERY && wall >= MIN_WINDOW_SECS {
            let measured = self.win_wire as f64 / wall;
            let busy = self.win_wait / (self.streams * wall);
            if busy >= BUSY_FRACTION {
                self.link = measured.max(1.0);
            } else if busy < IDLE_FRACTION {
                self.link = (self.link.max(measured) * 2.0).min(LINK_CAP);
            }
            self.lv = self.best(self.link);
            self.stats.link_mbps = Some(self.link * 8.0 / 1e6);
            self.win_start = Instant::now();
            self.win_chunks = 0;
            self.win_wire = 0;
            self.win_wait = 0.0;
        }
    }

    pub fn live(&self) -> Live {
        Live { active: self.enabled(), codec: self.pick().label(), link_mbps: self.stats.link_mbps }
    }

    pub fn stats(&self) -> Stats {
        self.stats.clone()
    }

    #[cfg(test)]
    fn link(&self) -> f64 {
        self.link
    }
}

fn negotiated_stats(mode: Mode, negotiated: bool) -> Stats {
    Stats { mode: mode.label(), negotiated, ..Default::default() }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(n: usize) -> Vec<u8> {
        let words = ["fn ", "let ", "mut ", "self", ".await", "Result<()>", "{\n    ", "}\n", "// 청크 압축 ", "transfer"];
        let mut v = Vec::with_capacity(n);
        let mut i = 7usize;
        while v.len() < n {
            i = i.wrapping_mul(1103515245).wrapping_add(12345);
            v.extend_from_slice(words[(i >> 8) % words.len()].as_bytes());
        }
        v.truncate(n);
        v
    }

    fn noise(n: usize) -> Vec<u8> {
        let mut x: u64 = 0x9E3779B97F4A7C15;
        (0..n)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect()
    }

    #[test]
    fn roundtrip_every_codec() {
        for data in [text(300_000), noise(200_000), vec![0u8; 131_072], vec![], vec![42u8]] {
            for c in LADDER.iter().copied().chain([Codec::Zstd(-3)]) {
                let z = c.compress(&data);
                assert_eq!(decompress(c.id(), &z, data.len()).as_deref(), Some(&data[..]), "{c:?} len {}", data.len());
            }
            assert_eq!(decompress(ID_RAW, &data, data.len()).as_deref(), Some(&data[..]));
        }
    }

    #[test]
    fn text_shrinks_noise_does_not() {
        let t = text(131_072);
        let n = noise(131_072);
        assert!(worth_it(t.len(), Codec::Zstd(3).compress(&t).len()));
        assert!(!worth_it(n.len(), Codec::Zstd(3).compress(&n).len()));
        assert!(!worth_it(n.len(), Codec::Lz4.compress(&n).len()));
    }

    /// 문서 §8: 작은 데이터가 크게 풀리려 해도 원본 길이에서 멈춘다.
    #[test]
    fn bombs_stop_at_chunk_length() {
        let big = vec![0u8; 64 << 20];
        let want = 128 * 1024;
        let z = Codec::Zstd(19).compress(&big);
        assert!(z.len() < 10_000);
        assert_eq!(decompress(ID_ZSTD, &z, want), None);
        let l = Codec::Lz4.compress(&big);
        assert_eq!(decompress(ID_LZ4, &l, want), None);
        // lz4: "1 GiB짜리"라고 주장하는 앞 4바이트가 있어도 decompress_into는 버퍼 크기만 쓴다.
        let mut evil = (1u32 << 30).to_le_bytes().to_vec();
        evil.extend_from_slice(&[0x10, 0x00]);
        assert_eq!(decompress(ID_LZ4, &evil, want), None);
        // 길이가 모자라게 풀려도 실패
        let small = Codec::Zstd(3).compress(&text(1000));
        assert_eq!(decompress(ID_ZSTD, &small, 2000), None);
        // 원본이라면서 길이가 다르면 실패, 모르는 코덱도 실패
        assert_eq!(decompress(ID_RAW, &[1, 2, 3], 4), None);
        assert_eq!(decompress(3, &z, want), None);
        assert_eq!(decompress(4, &z, want), None);
    }

    #[test]
    fn modes_and_ladders() {
        assert_eq!(Mode::parse("auto"), Some(Mode::Auto));
        assert_eq!(Mode::parse("OFF"), Some(Mode::Off));
        assert_eq!(Mode::parse("lz4"), Some(Mode::Fixed(Codec::Lz4)));
        assert_eq!(Mode::parse("zstd:9"), Some(Mode::Fixed(Codec::Zstd(9))));
        assert_eq!(Mode::parse("zstd-19"), Some(Mode::Fixed(Codec::Zstd(19))));
        assert_eq!(Mode::parse("zstd:30"), None);
        assert_eq!(Mode::parse("brotli"), None);
        assert_eq!(Mode::Fixed(Codec::Zstd(9)).label(), "압축 zstd 9 고정");

        let both = vec![CAP_LZ4.to_string(), CAP_ZSTD.to_string()];
        assert_eq!(ladder_for(Mode::Auto, &both).len(), 7);
        assert_eq!(ladder_for(Mode::Auto, &[]), vec![], "옛 버전(caps 없음)에는 압축하지 않는다");
        assert_eq!(ladder_for(Mode::Off, &both), vec![]);
        assert_eq!(ladder_for(Mode::Auto, &[CAP_ZSTD.to_string()]).len(), 6);
        assert_eq!(ladder_for(Mode::Fixed(Codec::Lz4), &[CAP_ZSTD.to_string()]), vec![]);
        assert_eq!(ladder_for(Mode::Fixed(Codec::Zstd(9)), &both), vec![Codec::Zstd(9)]);
        // 나중 버전의 caps(brotli 등)가 섞여 있어도 아는 것만
        assert_eq!(ladder_for(Mode::Auto, &["brotli".into(), CAP_LZ4.into()]), vec![Codec::Lz4]);
    }

    #[test]
    fn spots_cover_the_data() {
        assert!(probe_spots(&[]).is_empty());
        assert!(probe_spots(&[0, 0]).is_empty());
        assert_eq!(probe_spots(&[1000]), vec![(0, 0, 1000)], "작은 파일은 한 번만");
        let s = probe_spots(&[10 << 20]);
        assert_eq!(s.len(), 3);
        assert_eq!(s[0], (0, 0, PROBE_BYTES));
        assert!(s.iter().all(|&(_, st, len)| st + len as u64 <= 10 << 20));
        // 첫 조각은 데이터 맨 앞(작은 첫 파일), 나머지는 큰 파일 안에서
        let s = probe_spots(&[100, 50 << 20, 100]);
        assert_eq!(s[0], (0, 0, 100));
        assert!(s[1..].iter().all(|&(fi, _, len)| fi == 1 && len == PROBE_BYTES));
    }

    fn fake_probe() -> Probe {
        // 사다리 순서: lz4, zstd 1, 3, 6, 9, 13, 19 (원본 바이트/초)
        Probe {
            sp_c: vec![640e6, 600e6, 430e6, 200e6, 92e6, 30e6, 3.7e6],
            sp_d: vec![2800e6, 1900e6, 2000e6, 2000e6, 2000e6, 2000e6, 1900e6],
            rat: vec![3.5, 5.0, 5.3, 5.8, 6.4, 6.5, 6.6],
            millis: 1.0,
        }
    }

    fn feed(c: &mut Ctrl, n: usize, orig: usize, wire: usize, comp_secs: f64, wait: f64) {
        for _ in 0..n {
            let k = c.pick();
            c.observe(k, k, orig, wire, wire, comp_secs, wait);
        }
    }

    #[test]
    fn controller_follows_the_bottleneck() {
        let both = vec![CAP_LZ4.to_string(), CAP_ZSTD.to_string()];
        let mut c = Ctrl::new(Mode::Auto, ladder_for(Mode::Auto, &both), 4, 100e6 / 8.0);
        assert_eq!(c.pick(), Codec::Zstd(3), "재기 전에는 zstd 3");
        c.set_probe(fake_probe());
        c.par = 4.0;
        // 100 Mbps 가정: zstd 9(92×4=368 MB/s 압축, 12.5×6.4=80 MB/s)보다 13(120, 81)·19(14.8)…
        // → 회선이 상한인 동안엔 압축률이 높으면서 압축이 따라가는 단계
        let p = c.pick();
        assert!(matches!(p, Codec::Zstd(9) | Codec::Zstd(13)), "100 Mbps면 센 쪽: {p:?}");

        // 회선이 계속 기다리기만 함(압축이 병목) → 추정을 올려 가볍게
        std::thread::sleep(std::time::Duration::from_millis(60));
        let before = c.link();
        feed(&mut c, 8, 131_072, 20_000, 0.001, 0.0);
        assert!(c.link() > before, "회선 추정을 올림");

        // 회선이 바쁨(기다린 시간 비율 높음) + 실제로 1 Gbps 흐름 → 그 값을 믿고 가벼운 쪽
        let mut c2 = Ctrl::new(Mode::Auto, ladder_for(Mode::Auto, &both), 4, 100e6 / 8.0);
        c2.set_probe(fake_probe());
        c2.par = 4.0;
        // 8청크 × 25 KB = 200 KB 를 0.0016초에… 대신 시간은 실제로 흐르게 하고 대기 비율로 판정
        std::thread::sleep(std::time::Duration::from_millis(60));
        for _ in 0..8 {
            let k = c2.pick();
            c2.observe(k, k, 131_072, 25_000, 25_000, 0.0003, 0.05); // 4개 작업자 × 60ms 중 대부분 기다림
        }
        let mbps = c2.link() * 8.0 / 1e6;
        assert!(mbps < 100.0, "아주 느린 회선으로 잼: {mbps:.1} Mbps");
        assert!(matches!(c2.pick(), Codec::Zstd(13) | Codec::Zstd(9) | Codec::Zstd(19)), "느린 회선이면 센 쪽: {:?}", c2.pick());
    }

    #[test]
    fn controller_backs_off_when_cpu_is_stolen() {
        let both = vec![CAP_LZ4.to_string(), CAP_ZSTD.to_string()];
        let mut c = Ctrl::new(Mode::Auto, ladder_for(Mode::Auto, &both), 4, 1e9 / 8.0);
        c.set_probe(fake_probe());
        c.par = 4.0;
        c.link = 1e9 / 8.0;
        c.lv = c.best(c.link);
        let before = c.pick();
        // 실제 압축 속도가 재 둔 값의 1/10 → 같은 회선에서도 더 가벼운 코덱
        for _ in 0..20 {
            let k = c.pick();
            let j = c.ladder.iter().position(|x| *x == k).unwrap();
            let secs = 131_072.0 / (fake_probe().sp_c[j] / 10.0);
            c.observe(k, k, 131_072, 25_000, 25_000, secs, 0.0);
        }
        c.link = 1e9 / 8.0;
        c.lv = c.best(c.link);
        let after = c.pick();
        let idx = |x: Codec| LADDER.iter().position(|y| *y == x).unwrap();
        assert!(idx(after) < idx(before), "CPU가 느려지면 가볍게: {before:?} → {after:?}");
    }

    #[test]
    fn stats_text() {
        let mut s = Stats::default();
        s.add("zstd 9".into(), 100, 20);
        s.add("zstd 9".into(), 100, 20);
        s.add("원본".into(), 100, 100);
        assert_eq!(s.chunks_text(), "zstd 9 2 · 원본 1");
        assert!((s.ratio() - 300.0 / 140.0).abs() < 1e-9);
    }
}
