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
//! - **(v0.6.0) 스트림 문맥** (설계 `claude/P2PS-stage2-design-v1.md` §3, C13): 상대 caps에 `zstd-stream`이 있으면
//!   데이터 스트림(작업자)마다 zstd 압축기를 하나 두고 청크를 이어 넣으면서 청크마다 flush한다 (codec 5).
//!   앞 청크들이 문맥이 되어 작은 파일이 많을수록 더 줄어든다. 받는 쪽도 스트림마다 풀기 객체 하나 ([`StreamDec`]).
//!   한 번 압축기에 넣은 청크는 결과가 커도 그대로 보낸다(문맥을 맞추려고). 레벨을 바꾸면 새 문맥(`fresh`).

use std::collections::BTreeMap;
use std::sync::RwLock;
use std::time::Instant;

use serde::{Deserialize, Serialize};

/// HELLO caps 이름.
pub const CAP_LZ4: &str = "lz4-block";
pub const CAP_ZSTD: &str = "zstd";
/// (v0.6.0) zstd 스트림 문맥.
pub const CAP_ZSTD_STREAM: &str = "zstd-stream";

/// 청크 헤더의 `codec` 값.
pub const ID_RAW: u8 = 0;
pub const ID_LZ4: u8 = 1;
pub const ID_ZSTD: u8 = 2;
// 3 = brotli (예약, 쓰지 않음 — U38), 4 = xz 스트림 (v0.6.1 예정)
/// (v0.6.0) zstd 스트림 문맥: 스트림마다 이어지는 문맥, 청크마다 flush. 헤더 `fresh`면 새 문맥.
pub const ID_ZSTD_STREAM: u8 = 5;

/// (v0.6.0) 스트림 문맥 받는 쪽 창 상한 2^24 = 16 MiB (zstd 19가 쓰는 창 8 MiB보다 크고, 메모리는 묶어 둠).
pub const STREAM_WINDOW_LOG_MAX: u32 = 24;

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
    /// (v0.6.0) zstd 스트림 문맥, 레벨.
    ZstdStream(i32),
}

impl Codec {
    pub fn id(self) -> u8 {
        match self {
            Codec::Raw => ID_RAW,
            Codec::Lz4 => ID_LZ4,
            Codec::Zstd(_) => ID_ZSTD,
            Codec::ZstdStream(_) => ID_ZSTD_STREAM,
        }
    }

    /// 스트림 문맥 코덱인지 (청크마다 따로가 아니라 데이터 스트림마다 이어지는 문맥).
    pub fn is_stream(self) -> bool {
        matches!(self, Codec::ZstdStream(_))
    }

    /// 코덱 속도 재기(청크마다 따로)에서 이 코덱 대신 쓰는 값: zstd 스트림 N → zstd N.
    /// 압축·풀기 속도는 거의 같고, 압축률은 조절기가 "문맥 보너스"로 고친다.
    pub fn probe_twin(self) -> Codec {
        match self {
            Codec::ZstdStream(l) => Codec::Zstd(l),
            c => c,
        }
    }

    /// 이 코덱을 쓰려면 상대 caps에 있어야 하는 이름.
    pub fn cap(self) -> Option<&'static str> {
        match self {
            Codec::Raw => None,
            Codec::Lz4 => Some(CAP_LZ4),
            Codec::Zstd(_) => Some(CAP_ZSTD),
            Codec::ZstdStream(_) => Some(CAP_ZSTD_STREAM),
        }
    }

    /// 화면·로그용 이름: `원본`, `lz4`, `zstd 9`, `zstd 스트림 9`.
    pub fn label(self) -> String {
        match self {
            Codec::Raw => "원본".into(),
            Codec::Lz4 => "lz4".into(),
            Codec::Zstd(l) => format!("zstd {l}"),
            Codec::ZstdStream(l) => format!("zstd 스트림 {l}"),
        }
    }

    /// 청크 하나를 따로 압축한다. 스트림 코덱은 문맥 없이 같은 레벨 zstd로 (속도 재기용 — 전송은 [`StreamEnc`]).
    pub fn compress(self, data: &[u8]) -> Vec<u8> {
        match self {
            Codec::Raw => data.to_vec(),
            Codec::Lz4 => lz4_flex::block::compress(data),
            // bulk::compress는 메모리 안에서만 동작하고 실패할 일이 거의 없다. 실패하면 원본으로 보낸다.
            Codec::Zstd(l) | Codec::ZstdStream(l) => zstd::bulk::compress(data, l).unwrap_or_else(|_| data.to_vec()),
        }
    }
}

// ───────────────────────── 스트림 문맥 (v0.6.0) ─────────────────────────

/// 보내는 쪽: 데이터 스트림(작업자) 하나의 zstd 압축 문맥. 청크를 넣을 때마다 flush해서 청크마다 조각 하나를 낸다.
/// 레벨은 문맥 안에서 바꿀 수 없다 (단일 스레드 zstd는 프레임 중간 레벨 변경을 무시함 — 설계 §12.1 실험).
pub struct StreamEnc {
    level: i32,
    enc: zstd::stream::raw::Encoder<'static>,
}

impl StreamEnc {
    pub fn new(level: i32) -> std::io::Result<Self> {
        Ok(StreamEnc { level, enc: zstd::stream::raw::Encoder::new(level)? })
    }

    pub fn level(&self) -> i32 {
        self.level
    }

    /// 청크 하나를 문맥에 넣고 flush한 결과. 오류가 나면 이 문맥은 버려야 한다(받는 쪽과 어긋날 수 있음).
    pub fn pack(&mut self, data: &[u8]) -> std::io::Result<Vec<u8>> {
        use zstd::stream::raw::{InBuffer, Operation, OutBuffer};
        let mut out: Vec<u8> = Vec::with_capacity(zstd::zstd_safe::compress_bound(data.len()) + 64);
        let mut inb = InBuffer::around(data);
        while inb.pos() < data.len() {
            if out.len() == out.capacity() {
                out.reserve(4096);
            }
            let pos = out.len();
            let mut ob = OutBuffer::around_pos(&mut out, pos);
            self.enc.run(&mut inb, &mut ob)?;
        }
        loop {
            if out.len() == out.capacity() {
                out.reserve(4096);
            }
            let pos = out.len();
            let mut ob = OutBuffer::around_pos(&mut out, pos);
            if self.enc.flush(&mut ob)? == 0 {
                break;
            }
        }
        Ok(out)
    }
}

/// 받는 쪽: 데이터 스트림 하나의 zstd 풀기 문맥. `fresh` 청크에서 새로 만든다.
pub struct StreamDec {
    dec: zstd::stream::raw::Decoder<'static>,
}

impl StreamDec {
    pub fn new() -> Option<Self> {
        let mut dec = zstd::stream::raw::Decoder::new().ok()?;
        dec.set_parameter(zstd::zstd_safe::DParameter::WindowLogMax(STREAM_WINDOW_LOG_MAX)).ok()?;
        Some(StreamDec { dec })
    }

    /// 조각 하나를 푼다. **정확히 `want` 바이트**가 나오고 입력을 다 써야 성공 (원본 길이까지만 — 압축 폭탄 방지).
    /// 실패하면 `None` — 이 문맥은 더 믿을 수 없다.
    pub fn unpack(&mut self, data: &[u8], want: usize) -> Option<Vec<u8>> {
        use zstd::stream::raw::{InBuffer, Operation, OutBuffer};
        // 한 바이트 여유: 원본보다 크게 풀리려 하면 그 바이트가 채워져 실패로 드러난다.
        let mut out: Vec<u8> = Vec::with_capacity(want + 1);
        let mut inb = InBuffer::around(data);
        loop {
            let pos = out.len();
            let before = (inb.pos(), pos);
            {
                let mut ob = OutBuffer::around_pos(&mut out, pos);
                self.dec.run(&mut inb, &mut ob).ok()?;
            }
            if out.len() > want {
                return None;
            }
            // 입력을 다 먹고 더 나올 것도 없을 때까지 (flush한 조각이라 이 청크 몫은 모두 나온다).
            if (inb.pos(), out.len()) == before {
                break;
            }
        }
        (inb.pos() == data.len() && out.len() == want).then_some(out)
    }
}

/// 스트림 코덱 청크의 길이 상한: 원본보다 조금 클 수 있다(안 줄어드는 데이터는 zstd raw 블록 + 헤더).
/// 그래도 원본 + 0.1% + 256바이트를 넘으면 규칙 위반으로 본다.
pub fn stream_len_ok(want: u64, wire: u64) -> bool {
    wire <= want + want / 1024 + 256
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
        // 스트림 문맥은 앞 청크들이 있어야 풀린다 → StreamDec으로만.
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
            "zstd-stream" | "zstd스트림" => Some(Mode::Fixed(Codec::ZstdStream(9))),
            _ => {
                if let Some(rest) = s.strip_prefix("zstd-stream:").or_else(|| s.strip_prefix("zstd-stream-")) {
                    let l: i32 = rest.parse().ok()?;
                    return (1..=19).contains(&l).then_some(Mode::Fixed(Codec::ZstdStream(l)));
                }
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
        _ => vec![CAP_LZ4.into(), CAP_ZSTD.into(), CAP_ZSTD_STREAM.into()],
    }
}

/// 자동 선택 사다리 (빠름 → 세게). 1단계 = lz4·zstd (문서 C2). 옛 버전 상대(v0.5.x)용이자, 코덱 속도 재기 목록.
pub const LADDER: [Codec; 7] =
    [Codec::Lz4, Codec::Zstd(1), Codec::Zstd(3), Codec::Zstd(6), Codec::Zstd(9), Codec::Zstd(13), Codec::Zstd(19)];

/// (v0.6.0) 상대가 `zstd-stream`을 풀 수 있을 때의 사다리: lz4(청크마다) + zstd 스트림 1·3·6·9·13·19.
/// lz4 청크는 zstd 문맥에 안 들어가므로 lz4 ↔ zstd 스트림을 오가도 문맥이 살아 있다.
pub const STREAM_LADDER: [Codec; 7] = [
    Codec::Lz4,
    Codec::ZstdStream(1),
    Codec::ZstdStream(3),
    Codec::ZstdStream(6),
    Codec::ZstdStream(9),
    Codec::ZstdStream(13),
    Codec::ZstdStream(19),
];

/// 설정과 상대 caps로 이번 전송에 쓸 사다리를 정한다. 비어 있으면 압축하지 않는다.
pub fn ladder_for(mode: Mode, peer_caps: &[String]) -> Vec<Codec> {
    let has = |cap: &str| peer_caps.iter().any(|p| p == cap);
    let ok = |c: &Codec| c.cap().is_some_and(has);
    match mode {
        Mode::Off => vec![],
        Mode::Auto if has(CAP_ZSTD_STREAM) => STREAM_LADDER.iter().copied().filter(ok).collect(),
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
    /// 스트림 코덱은 같은 레벨 zstd 값을 쓴다 ([`Codec::probe_twin`]).
    pub fn subset(&self, full: &[Codec], want: &[Codec]) -> Probe {
        let idx: Vec<usize> = want.iter().filter_map(|c| full.iter().position(|f| *f == c.probe_twin())).collect();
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
/// (v0.5.1) 회선에 쌓인 대기 시간이 이 이상이면 회선이 꽉 찬 것 (RTT − 가장 낮았던 RTT, 초).
const QUEUE_SECS: f64 = 0.05;
/// (v0.5.1) 실제로 흘린 양이 혼잡 창이 허락한 속도(cwnd/RTT)(또는 BBR3 대역폭 추정)의 이 비율 미만일 때만
/// "받는 쪽이 느림"으로 본다. 50 ms 구간의 잰 값은 출렁이므로 넉넉하게 30%.
const CWND_USED: f64 = 0.3;
/// (v0.5.1) 구간 안에서 잃은 패킷 비율이 이 이상이면 회선(또는 받는 쪽 소켓)이 넘친 것 → 회선으로 본다.
const LOSS_FRACTION: f64 = 0.005;
/// (v0.5.1) 더 무거운 코덱은 지금 고른 것보다 점수가 이만큼(2%) 높아야 고른다.
/// 안 줄어드는 데이터처럼 점수가 같으면 가벼운 쪽(lz4)이 남는다.
const HEAVIER_GAIN: f64 = 1.02;
/// (v0.5.1) 연달아 원본으로 보낸 청크가 이만큼이면 화면·로그에 "원본(안 줄어듦)"으로 보인다.
const RAW_STREAK: u32 = 4;
/// (v0.6.0) 스트림 문맥의 레벨을 바꾸면 문맥이 끊겨 압축률이 1.4~3.5% 떨어진다(설계 §12.1). 그래서 다른 레벨이
/// 점수가 5% 넘게 높고, **두 판단 구간 연달아** 같은 답일 때만 바꾼다. 실제 바꾸기는 작업자가 묶음 경계에서 한다.
const LEVEL_GAIN: f64 = 1.05;
/// (v0.6.0) 처음 회선 추정이 이 이하(2 Mbps)면 코덱 속도를 재기 전에도 사다리 맨 끝(가장 센 칸)으로 시작한다.
const SLOW_START_BPS: f64 = 2e6 / 8.0;
/// (v0.6.0) 문맥 보너스(실제 스트림 압축률 ÷ 청크마다 따로 잰 압축률)의 범위.
const BONUS_RANGE: (f64, f64) = (0.5, 3.0);

/// QUIC가 본 회선 상태. 판단 구간이 끝날 때 한 번 읽는다 (v0.5.1).
/// 보내기가 막힌 이유가 회선인지 받는 쪽인지 가르는 데 쓴다.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct NetSample {
    /// 평활 RTT (초).
    pub rtt: f64,
    /// 혼잡 창 (바이트).
    pub cwnd: u64,
    /// 혼잡 제어가 추정한 회선 대역폭 (바이트/초). BBR3만 알려 준다.
    pub bw_est: Option<f64>,
    /// 지금까지 보낸·잃은 QUIC 패킷 수 (구간마다 차이로 손실률을 본다).
    pub sent_packets: u64,
    pub lost_packets: u64,
}

/// 판단 구간 하나에서 무엇이 병목이었나 (v0.5.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Limit {
    /// 회선이 꽉 참 → 잰 속도(또는 BBR3 추정)를 회선 속도로 믿는다.
    Link,
    /// QUIC에 넘기며 기다렸지만 회선은 여유 → 받는 쪽(디스크·백신·CPU)이 느림. 회선 추정을 낮추지 않는다.
    Peer,
    /// 거의 안 기다림 → 압축 계산이 병목. 회선 추정을 올려 가벼운 코덱을 시험한다.
    Compute,
    /// 애매한 구간 (기다린 비율 5~20%). 그대로 둔다.
    Mid,
    /// (v0.5.3) 거의 안 기다렸는데 압축보다 **파일 읽기**에 시간이 더 걸림 → 보내는 PC 디스크·백신이 병목.
    /// 코덱을 바꿔도 빨라지지 않으므로 회선 추정을 그대로 둔다 (v0.5.2는 이걸 "압축 계산"으로 보고 lz4로 내려갔다:
    /// 12/13 그날 첫 전송, 파일이 디스크 캐시에 없을 때).
    Read,
}

impl Limit {
    pub fn label(self) -> Option<&'static str> {
        match self {
            Limit::Link => Some("회선"),
            Limit::Peer => Some("받는 쪽"),
            Limit::Compute => Some("압축 계산"),
            Limit::Read => Some("파일 읽기"),
            Limit::Mid => None,
        }
    }
}

/// 기다린 비율·잰 속도·QUIC 상태로 병목을 가른다. `loss` = 이번 구간에 잃은 패킷 비율.
///
/// "받는 쪽이 느림"은 조심스럽게만 고른다 — 패킷 손실이 거의 없고(0.5% 미만), 회선에 쌓인 대기가 50 ms 미만이고,
/// 혼잡 창(BBR3면 대역폭 추정)이 허락한 속도의 30%도 안 흘렸을 때. 이때만 회선 추정을 낮추지 않는다.
/// 나머지는 v0.5.0처럼 회선이 바쁜 것으로 본다 (손실이 있으면 실제로 회선에 실을 수 있는 양이 줄어든 것이라
/// 더 세게 압축하는 편이 낫다). QUIC 상태를 못 읽어도 회선.
pub fn classify(busy: f64, measured: f64, net: Option<NetSample>, min_rtt: f64, loss: f64) -> Limit {
    if busy < IDLE_FRACTION {
        return Limit::Compute;
    }
    if busy < BUSY_FRACTION {
        return Limit::Mid;
    }
    let Some(n) = net else { return Limit::Link };
    if loss >= LOSS_FRACTION || n.rtt <= 0.0 {
        return Limit::Link;
    }
    let allowed = match n.bw_est.filter(|b| *b > 0.0) {
        Some(bw) => bw,
        None => {
            let queued = n.rtt - min_rtt.min(n.rtt);
            if queued >= QUEUE_SECS {
                return Limit::Link;
            }
            n.cwnd as f64 / n.rtt
        }
    };
    if measured < CWND_USED * allowed { Limit::Peer } else { Limit::Link }
}

/// 실시간 상태 (로그·화면용).
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Live {
    pub active: bool,
    pub codec: String,
    pub link_mbps: Option<f64>,
    /// 마지막으로 판단한 병목: `회선` / `받는 쪽` / `압축 계산` (v0.5.1).
    pub bottleneck: Option<String>,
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
    /// 판단 구간마다 고른 병목 횟수 (보내는 쪽만, v0.5.1): 회선 / 받는 쪽 / 압축 계산.
    pub win_link: u32,
    pub win_peer: u32,
    pub win_compute: u32,
    /// (v0.5.3) 파일 읽기가 병목이었던 구간 수 (보내는 쪽만).
    pub win_read: u32,
    /// 처음 회선 추정 (Mbps, 보내는 쪽만, v0.5.2). `link_remembered`면 같은 기기와의 지난 전송에서 기억한 값.
    pub link_start_mbps: Option<f64>,
    pub link_remembered: bool,
    /// 잘 줄어드는 큰 파일이라 청크를 키운(1 MiB) 파일 수 (보내는 쪽만, v0.5.2).
    pub wide_files: u32,
    /// (v0.6.0) 데이터 시작 때 경로 종류 (`중계`/`LAN`/`직통`, 보내는 쪽만)와, 보내는 중 경로가 바뀌어 회선 추정을 다시 시작한 횟수.
    pub path_start: String,
    pub path_changes: u32,
    /// (v0.6.0) 스트림 문맥으로 보냈는지 (상대가 `zstd-stream`을 지원) · 새 문맥을 연 횟수(작업자 시작·레벨 변경).
    pub stream: bool,
    pub stream_fresh: u32,
    /// (v0.6.0) 문맥 보너스 마지막 값 (보내는 쪽만).
    pub stream_bonus: Option<f64>,
    /// (v0.6.0) 받는 쪽 확인(PROGRESS)을 받았는지 · 중계에서 날아가는 양 상한 때문에 기다린 시간(초) (보내는 쪽만).
    pub rx_progress: bool,
    pub gate_wait_secs: f64,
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
        if self.win_link + self.win_peer + self.win_compute + self.win_read > 0 {
            let read = if self.win_read > 0 { format!(" · 파일 읽기 {}", self.win_read) } else { String::new() };
            parts.push(format!("병목 판단 회선 {} · 받는 쪽 {} · 압축 계산 {}{read}", self.win_link, self.win_peer, self.win_compute));
        }
        if self.link_remembered
            && let Some(l) = self.link_start_mbps
        {
            parts.push(format!("처음 회선 추정 {l:.0} Mbps(지난 전송에서 기억)"));
        }
        if self.wide_files > 0 {
            parts.push(format!("큰 파일 {}개는 청크 1 MiB", self.wide_files));
        }
        if self.stream {
            let bonus = self.stream_bonus.map(|b| format!(", 문맥 보너스 {b:.2}배")).unwrap_or_default();
            parts.push(format!("스트림 문맥(새 문맥 {}번{bonus})", self.stream_fresh));
        }
        if !self.path_start.is_empty() {
            let ch = if self.path_changes > 0 { format!(" → 경로 바뀜 {}번", self.path_changes) } else { String::new() };
            parts.push(format!("시작 경로 {}{ch}", self.path_start));
        }
        if self.gate_wait_secs >= 0.05 {
            parts.push(format!("중계 대기열 상한으로 기다림 {:.1}초", self.gate_wait_secs));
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
    /// (v0.5.3) 이번 구간의 파일 읽기·압축 시간 합계 (작업자들 합).
    win_read: f64,
    win_comp: f64,
    stats: Stats,
    /// 지금까지 본 가장 낮은 RTT (초). 회선에 쌓인 대기 시간 = RTT − 이 값.
    min_rtt: f64,
    /// 연달아 원본으로 보낸 청크 수 (화면 표시용).
    raw_streak: u32,
    /// 마지막으로 판단한 병목 (애매한 구간은 건너뜀).
    last_limit: Option<Limit>,
    /// 지난 구간 끝의 QUIC 상태 (손실률 계산용).
    last_net: Option<NetSample>,
    /// 회선·받는 쪽 판단 구간에서 잰 회선 추정들 (압축 계산 구간의 "2배 시험"은 뺌). 다음 전송의 처음 추정으로
    /// 기억할 값은 이들의 **중간값** (v0.5.3 — v0.5.2는 마지막 값이라 흐름이 줄어드는 끝부분의 낮은 값이 들어갔다:
    /// 12/13 실측 세트 3 처음 추정 54 Mbps, 실제 회선 약 93 Mbps).
    trusted: Vec<f64>,
    /// (v0.6.0) 문맥 보너스: 스트림 코덱의 실제 압축률 ÷ 탐색(청크마다 따로) 압축률, 이동 평균. 모든 스트림 칸에 곱한다.
    bonus: f64,
    /// (v0.6.0) 지난 판단 구간에서 "바꾸자"고 나온 스트림 레벨 (두 번 연달아일 때만 바꾼다).
    pending: Option<usize>,
}

/// 회선 추정 기억용으로 모아 두는 구간 수 상한 (아주 긴 전송).
const TRUSTED_KEEP: usize = 512;

impl Ctrl {
    /// `link_guess`: 회선을 모를 때 가정 (바이트/초).
    pub fn new(mode: Mode, ladder: Vec<Codec>, streams: u32, link_guess: f64) -> Self {
        let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(2) as f64;
        let streams_f = streams.max(1) as f64;
        // 속도를 재기 전에는 zstd 3 (스트림 사다리면 zstd 스트림 3, 사다리에 없으면 첫 단계).
        // (v0.6.0) 단, 처음 회선 추정이 아주 낮으면(중계로 시작, C28) 가장 센 칸 — 그 회선에서는 zstd 19도 압축이 병목이
        // 아니고, 스트림 문맥은 레벨을 바꾸면 끊기므로 처음부터 센 칸이 낫다 (중계 흉내 세트 2: 첫 16청크가 zstd 스트림 3).
        let lv = if link_guess <= SLOW_START_BPS && !ladder.is_empty() {
            ladder.len() - 1
        } else {
            ladder.iter().position(|c| matches!(c, Codec::Zstd(3) | Codec::ZstdStream(3))).unwrap_or(0)
        };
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
            win_read: 0.0,
            win_comp: 0.0,
            min_rtt: f64::INFINITY,
            raw_streak: 0,
            last_limit: None,
            last_net: None,
            trusted: Vec::new(),
            bonus: 1.0,
            pending: None,
        }
    }

    /// (v0.6.0, C28) 경로가 바뀌었을 때(중계 → 직통 등) 회선 추정을 그 경로의 기억 값·기본값으로 다시 시작한다.
    /// 앞 경로에서 잰 값은 다음 전송 기억에 섞지 않는다. 코덱도 바로 다시 고른다(레벨을 실제로 바꾸는 건 묶음 경계).
    pub fn rebase_link(&mut self, bytes_per_sec: f64) {
        self.link = bytes_per_sec.max(1.0);
        self.trusted.clear();
        self.pending = None;
        self.stats.path_changes += 1;
        self.lv = self.best(self.link);
        self.stats.link_mbps = Some(self.link * 8.0 / 1e6);
    }

    /// 처음 회선 추정이 어디서 왔는지 기록에 남긴다 (v0.5.2).
    pub fn note_link_start(&mut self, remembered: bool) {
        self.stats.link_start_mbps = Some(self.link * 8.0 / 1e6);
        self.stats.link_remembered = remembered;
    }

    /// 다음 전송의 처음 추정으로 기억해도 될 회선 추정 (바이트/초): 회선·받는 쪽 판단 구간들의 중간값.
    /// 그런 구간이 2번 이상 있었을 때만.
    pub fn trusted_link(&self) -> Option<f64> {
        if self.stats.win_link + self.stats.win_peer < 2 || self.trusted.is_empty() {
            return None;
        }
        let mut v = self.trusted.clone();
        v.sort_by(|a, b| a.total_cmp(b));
        let n = v.len();
        Some(if n % 2 == 1 { v[n / 2] } else { (v[n / 2 - 1] + v[n / 2]) / 2.0 })
    }

    fn note_trusted(&mut self) {
        if self.trusted.len() >= TRUSTED_KEEP {
            self.trusted.remove(0);
        }
        self.trusted.push(self.link);
    }

    /// 데이터를 보내기 전(연결이 한가할 때)의 RTT (초). 회선에 쌓인 대기 시간을 재는 기준.
    pub fn set_base_rtt(&mut self, rtt: f64) {
        if rtt > 0.0 {
            self.min_rtt = self.min_rtt.min(rtt);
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
        (p.sp_c[j] * self.par * self.cpu_f).min(link * self.ratio_est(j)).min(p.sp_d[j] * self.par)
    }

    /// 칸 `j`의 압축률 추정. 스트림 코덱은 탐색 값 × 문맥 보너스.
    fn ratio_est(&self, j: usize) -> f64 {
        let p = self.probe.as_ref().expect("probe");
        if self.ladder[j].is_stream() { p.rat[j] * self.bonus } else { p.rat[j] }
    }

    /// (v0.6.0) 스트림 레벨끼리 바꾸는 건 드물게: 5% 넘게 낫고 두 번 연달아일 때만. lz4 ↔ 스트림은 바로.
    fn settle(&mut self, cand: usize) -> usize {
        let cur = self.lv;
        if cand == cur || self.probe.is_none() {
            self.pending = None;
            return cand;
        }
        if !(self.ladder[cur].is_stream() && self.ladder[cand].is_stream()) {
            self.pending = None;
            return cand;
        }
        let gain = self.score(cand, self.link) > self.score(cur, self.link) * LEVEL_GAIN;
        if gain && self.pending == Some(cand) {
            self.pending = None;
            cand
        } else {
            self.pending = gain.then_some(cand);
            cur
        }
    }

    /// 사다리는 가벼운 것부터 무거운 것 순서. 무거운 코덱은 점수가 2% 이상 높을 때만 고른다
    /// (v0.5.0은 점수가 같으면 맨 끝 zstd 19를 골랐다 — 안 줄어드는 사진·ZIP에서 실측으로 확인).
    fn best(&self, link: f64) -> usize {
        if self.probe.is_none() || self.ladder.is_empty() {
            return self.lv;
        }
        let mut best = 0;
        let mut best_score = self.score(0, link);
        for j in 1..self.ladder.len() {
            let s = self.score(j, link);
            if s > best_score * HEAVIER_GAIN {
                best = j;
                best_score = s;
            }
        }
        best
    }

    /// 다음 청크에 쓸 코덱. 압축하지 않는 전송이면 `Raw`.
    pub fn pick(&self) -> Codec {
        self.ladder.get(self.lv).copied().unwrap_or(Codec::Raw)
    }

    /// 청크 하나를 보낸 뒤 부른다.
    /// - `tried`: 압축을 시도한 코덱 (`Raw`면 시도 안 함), `sent`: 실제로 보낸 형식(95% 규칙으로 원본일 수 있음)
    /// - `orig`: 원본 길이, `compressed`: 압축 결과 길이(시도했을 때), `wire`: 실제로 보낸 길이
    /// - `comp_secs`: 압축에 걸린 시간, `read_secs`: 파일을 열고 읽는 데 걸린 시간 (v0.5.3),
    ///   `write_wait`: QUIC에 넘기며 기다린 시간
    /// - `net`: 판단 구간이 끝날 때만 부른다 — QUIC 상태 (못 읽으면 `None`)
    #[allow(clippy::too_many_arguments)]
    pub fn observe(
        &mut self,
        tried: Codec,
        sent: Codec,
        orig: usize,
        compressed: usize,
        wire: usize,
        comp_secs: f64,
        read_secs: f64,
        write_wait: f64,
        net: impl FnOnce() -> Option<NetSample>,
    ) {
        let label = if sent == Codec::Raw { "원본".to_string() } else { sent.label() };
        self.stats.add(label, orig as u64, wire as u64);
        self.raw_streak = if sent == Codec::Raw { self.raw_streak.saturating_add(1) } else { 0 };
        if let (Some(j), Some(p)) = (self.ladder.iter().position(|c| *c == tried), self.probe.as_mut())
            && tried != Codec::Raw
            && comp_secs > 0.0
            && orig > 0
        {
            // CPU가 느려지면(다른 프로그램, 절전) 모든 코덱 추정을 같은 비율로 낮춘다.
            let f = ((orig as f64 / comp_secs) / p.sp_c[j]).clamp(0.05, 4.0);
            self.cpu_f = 0.7 * self.cpu_f + 0.3 * f;
            if compressed > 0 {
                let got = orig as f64 / compressed as f64;
                if tried.is_stream() {
                    // 스트림 칸은 탐색 값을 그대로 두고 "문맥 보너스"를 배운다 → 다른 레벨 추정에도 같이 쓰인다.
                    let b = (got / p.rat[j].max(1e-9)).clamp(BONUS_RANGE.0, BONUS_RANGE.1);
                    self.bonus = 0.8 * self.bonus + 0.2 * b;
                } else {
                    p.rat[j] = 0.8 * p.rat[j] + 0.2 * got;
                }
            }
        }
        self.win_chunks += 1;
        self.win_wire += wire as u64;
        self.win_wait += write_wait;
        self.win_read += read_secs;
        self.win_comp += comp_secs;
        let wall = self.win_start.elapsed().as_secs_f64();
        if self.win_chunks >= EVERY && wall >= MIN_WINDOW_SECS {
            let measured = self.win_wire as f64 / wall;
            let busy = self.win_wait / (self.streams * wall);
            let net = if busy >= BUSY_FRACTION { net() } else { None };
            let mut loss = 0.0;
            if let Some(n) = net {
                self.set_base_rtt(n.rtt);
                if let Some(prev) = self.last_net {
                    let sent = n.sent_packets.saturating_sub(prev.sent_packets);
                    if sent > 0 {
                        loss = n.lost_packets.saturating_sub(prev.lost_packets) as f64 / sent as f64;
                    }
                }
                self.last_net = Some(n);
            }
            let mut limit = classify(busy, measured, net, self.min_rtt, loss);
            if limit == Limit::Compute && self.win_read > self.win_comp {
                // 안 기다렸는데 압축보다 읽기가 더 걸렸다 → 병목은 보내는 PC의 파일 읽기 (v0.5.3)
                limit = Limit::Read;
            }
            let bw = net.and_then(|n| n.bw_est).filter(|b| *b > 0.0);
            match limit {
                Limit::Link => {
                    self.link = bw.unwrap_or(measured).max(1.0);
                    self.note_trusted();
                    self.stats.win_link += 1;
                }
                Limit::Peer => {
                    // 받는 쪽이 느려서 기다린 것 → 회선 추정을 낮추지 않는다 (v0.5.0은 여기서 15 Mbps로 착각).
                    self.link = bw.unwrap_or(self.link.max(measured)).max(1.0);
                    self.note_trusted();
                    self.stats.win_peer += 1;
                }
                Limit::Compute => {
                    self.link = (self.link.max(measured) * 2.0).min(LINK_CAP);
                    self.stats.win_compute += 1;
                }
                Limit::Read => {
                    // 코덱을 바꿔도 안 빨라진다 → 회선 추정·코덱을 그대로 둔다.
                    self.stats.win_read += 1;
                }
                Limit::Mid => {}
            }
            if limit != Limit::Mid {
                self.last_limit = Some(limit);
            }
            let cand = self.best(self.link);
            self.lv = self.settle(cand);
            self.stats.link_mbps = Some(self.link * 8.0 / 1e6);
            self.win_start = Instant::now();
            self.win_chunks = 0;
            self.win_wire = 0;
            self.win_wait = 0.0;
            self.win_read = 0.0;
            self.win_comp = 0.0;
        }
    }

    pub fn live(&self) -> Live {
        // 파일별 건너뛰기(안 줄어드는 파일)로 원본만 나가는 중이면 고른 코덱 대신 그렇게 보여 준다.
        let codec = if self.raw_streak >= RAW_STREAK { "원본(안 줄어듦)".to_string() } else { self.pick().label() };
        Live {
            active: self.enabled(),
            codec,
            link_mbps: self.stats.link_mbps,
            bottleneck: self.last_limit.and_then(|l| l.label()).map(str::to_string),
        }
    }

    pub fn stats(&self) -> Stats {
        let mut st = self.stats.clone();
        if self.ladder.iter().any(|c| c.is_stream()) {
            st.stream = true;
            st.stream_bonus = Some(self.bonus);
        }
        st
    }

    /// (v0.6.0) 작업자가 새 스트림 문맥을 열 때마다.
    pub fn note_fresh(&mut self) {
        self.stats.stream_fresh += 1;
    }

    /// (v0.6.0) 데이터 시작 때 경로 이름.
    pub fn note_path_start(&mut self, label: &str) {
        self.stats.path_start = label.to_string();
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
            c.observe(k, k, orig, wire, wire, comp_secs, 0.0, wait, || None);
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
            c2.observe(k, k, 131_072, 25_000, 25_000, 0.0003, 0.0, 0.05, || None); // 4개 작업자 × 60ms 중 대부분 기다림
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
            c.observe(k, k, 131_072, 25_000, 25_000, secs, 0.0, 0.0, || None);
        }
        c.link = 1e9 / 8.0;
        c.lv = c.best(c.link);
        let after = c.pick();
        let idx = |x: Codec| LADDER.iter().position(|y| *y == x).unwrap();
        assert!(idx(after) < idx(before), "CPU가 느려지면 가볍게: {before:?} → {after:?}");
    }

    #[test]
    fn trusted_link_needs_real_measurements() {
        // v0.5.2: 처음 가정·압축 계산 구간의 "2배 시험" 값은 다음 전송에 기억하지 않는다.
        let both = vec![CAP_LZ4.to_string(), CAP_ZSTD.to_string()];
        let mut c = Ctrl::new(Mode::Auto, ladder_for(Mode::Auto, &both), 4, 1e9 / 8.0);
        c.note_link_start(true);
        assert_eq!(c.trusted_link(), None);
        let st = c.stats();
        assert!(st.link_remembered && (st.link_start_mbps.unwrap() - 1000.0).abs() < 1e-6);
        assert!(st.describe(None, true).contains("처음 회선 추정 1000 Mbps(지난 전송에서 기억)"));
    }

    #[test]
    fn slow_file_reads_are_not_compute() {
        // v0.5.3: 12/13 그날 첫 전송 — 쓰기 대기는 거의 없고, 압축(lz4·zstd 3)보다 파일 읽기(디스크·백신)가 오래 걸림.
        // v0.5.2는 "압축 계산"으로 보고 회선 추정을 2배씩 올려 lz4로 내려갔다(3.16배). 이제는 "파일 읽기"로 보고 그대로 둔다.
        let both = vec![CAP_LZ4.to_string(), CAP_ZSTD.to_string()];
        let mut c = Ctrl::new(Mode::Auto, ladder_for(Mode::Auto, &both), 4, 100e6 / 8.0);
        c.par = 4.0;
        c.set_probe(fake_probe());
        let before = (c.pick(), c.link());
        for _ in 0..3 {
            std::thread::sleep(std::time::Duration::from_millis(60));
            for _ in 0..8 {
                let k = c.pick();
                // 읽기 8 ms, 압축 0.3 ms, 쓰기 대기 0
                c.observe(k, k, 131_072, 25_000, 25_000, 0.0003, 0.008, 0.0, || None);
            }
        }
        let st = c.stats();
        assert_eq!((st.win_read, st.win_compute), (3, 0), "{st:?}");
        assert_eq!((c.pick(), c.link()), before, "읽기가 병목이면 코덱·회선 추정을 바꾸지 않는다");
        assert_eq!(c.live().bottleneck.as_deref(), Some("파일 읽기"));
        assert!(st.describe(None, true).contains("파일 읽기 3"), "{}", st.describe(None, true));
        // 압축이 읽기보다 오래 걸리면 여전히 "압축 계산"
        std::thread::sleep(std::time::Duration::from_millis(60));
        for _ in 0..8 {
            let k = c.pick();
            c.observe(k, k, 131_072, 25_000, 25_000, 0.004, 0.0002, 0.0, || None);
        }
        assert_eq!(c.stats().win_compute, 1);
    }

    #[test]
    fn remembered_link_is_the_median_of_real_windows() {
        // v0.5.3: v0.5.2는 마지막 회선 구간 값을 기억해서, 흐름이 줄어드는 끝부분(54 Mbps)이 들어갔다(12/13 세트 3).
        let both = vec![CAP_LZ4.to_string(), CAP_ZSTD.to_string()];
        let mut c = Ctrl::new(Mode::Auto, ladder_for(Mode::Auto, &both), 4, 100e6 / 8.0);
        c.set_base_rtt(0.002);
        for mbps in [90.0, 92.0, 91.0, 54.0] {
            c.link = mbps * 1e6 / 8.0;
            c.note_trusted();
            c.stats.win_link += 1;
        }
        let got = c.trusted_link().unwrap() * 8.0 / 1e6;
        assert!((got - 90.5).abs() < 1e-6, "{got}");
        // 홀수 개면 가운데 값
        c.link = 93e6 / 8.0;
        c.note_trusted();
        assert!((c.trusted_link().unwrap() * 8.0 / 1e6 - 91.0).abs() < 1e-6);
    }

    #[test]
    fn ties_prefer_the_lighter_codec() {
        // 안 줄어드는 데이터(사진·ZIP): 모든 코덱의 압축률이 1.0 → 점수가 같다 → v0.5.0은 zstd 19를 골랐다.
        let both = vec![CAP_LZ4.to_string(), CAP_ZSTD.to_string()];
        for link in [10e6 / 8.0, 100e6 / 8.0, 1e9 / 8.0] {
            let mut c = Ctrl::new(Mode::Auto, ladder_for(Mode::Auto, &both), 4, link);
            let mut p = fake_probe();
            p.rat = vec![1.0, 1.003, 1.003, 1.004, 1.004, 1.005, 1.005];
            c.par = 4.0;
            c.set_probe(p);
            assert_eq!(c.pick(), Codec::Lz4, "{} Mbps", link * 8.0 / 1e6);
        }
    }

    #[test]
    fn classify_matches_the_real_logs() {
        let n = |rtt: f64, cwnd: u64| Some(NetSample { rtt, cwnd, ..Default::default() });
        // 실측(12/12) 1번 세트(작은 파일 289개) 압축 자동: RTT 11.5 ms(가장 낮을 때 1.9 ms), 혼잡 창 113 KB,
        // 15 Mbps만 흘렸지만 패킷을 9% 잃음 → 실제로 회선에 실을 수 있는 양이 줄어든 것 → 회선 (v0.5.0과 같음).
        assert_eq!(classify(0.5, 15e6 / 8.0, n(0.0115, 113_400), 0.0019, 0.093), Limit::Link);
        // 같은 상황에서 손실이 없으면 → 받는 쪽이 느림 (혼잡 창이 허락한 속도의 19%만 흘림).
        assert_eq!(classify(0.5, 15e6 / 8.0, n(0.0115, 113_400), 0.0019, 0.0), Limit::Peer);
        // 2번 세트 압축 끔: RTT 390 ms(버퍼 부풀림) → 회선이 꽉 참.
        assert_eq!(classify(0.5, 93e6 / 8.0, n(0.390, 21_000_000), 0.002, 0.0), Limit::Link);
        // 시뮬레이션(93 Mbps 제한): 대기 40 ms, 혼잡 창의 44~50%를 씀 → 회선.
        assert_eq!(classify(0.9, 69e6 / 8.0, n(0.048, 948_719), 0.0004, 0.0), Limit::Link);
        assert_eq!(classify(0.9, 45.7e6 / 8.0, n(0.041, 468_429), 0.0004, 0.0), Limit::Link);
        // BBR3는 대역폭 추정과 비교한다.
        let bbr = |bw: f64| Some(NetSample { rtt: 0.003, cwnd: 100_000, bw_est: Some(bw), ..Default::default() });
        assert_eq!(classify(0.5, 11e6, bbr(11.6e6), 0.002, 0.0), Limit::Link);
        assert_eq!(classify(0.5, 2e6, bbr(11.6e6), 0.002, 0.0), Limit::Peer);
        // QUIC 상태를 못 읽으면 v0.5.0처럼 회선. 덜 기다렸으면 계산·애매.
        assert_eq!(classify(0.5, 2e6, None, 0.002, 0.0), Limit::Link);
        assert_eq!(classify(0.01, 2e6, n(0.01, 1), 0.002, 0.0), Limit::Compute);
        assert_eq!(classify(0.1, 2e6, n(0.01, 1), 0.002, 0.0), Limit::Mid);
    }

    #[test]
    fn slow_receiver_does_not_drag_the_link_estimate_down() {
        let both = vec![CAP_LZ4.to_string(), CAP_ZSTD.to_string()];
        let mut c = Ctrl::new(Mode::Auto, ladder_for(Mode::Auto, &both), 4, 1e9 / 8.0);
        c.par = 4.0;
        c.set_probe(fake_probe());
        c.set_base_rtt(0.002);
        let window = |c: &mut Ctrl, net: NetSample| {
            std::thread::sleep(std::time::Duration::from_millis(60));
            for _ in 0..8 {
                let k = c.pick();
                // 4개 작업자 × 60 ms 동안 거의 기다림, 8청크 × 20 KB만 흘림 (≈ 21 Mbps)
                c.observe(k, k, 131_072, 20_000, 20_000, 0.0003, 0.0, 0.05, || Some(net));
            }
        };
        // 받는 쪽이 느림: RTT 11 ms, 혼잡 창 넉넉 → 회선 추정 그대로, 무거운 코덱으로 가지 않음
        window(&mut c, NetSample { rtt: 0.011, cwnd: 200_000, ..Default::default() });
        assert!(c.link() >= 1e9 / 8.0 * 0.99, "회선 추정 유지: {:.0} Mbps", c.link() * 8.0 / 1e6);
        assert!(!matches!(c.pick(), Codec::Zstd(13) | Codec::Zstd(19)), "가벼운 쪽 유지: {:?}", c.pick());
        assert_eq!(c.live().bottleneck.as_deref(), Some("받는 쪽"));
        assert_eq!((c.stats().win_peer, c.stats().win_link), (1, 0));
        // 진짜로 회선이 꽉 참: RTT 300 ms → 잰 값으로 내림
        window(&mut c, NetSample { rtt: 0.300, cwnd: 5_000_000, ..Default::default() });
        assert!(c.link() * 8.0 / 1e6 < 100.0, "회선 추정을 내림: {:.0} Mbps", c.link() * 8.0 / 1e6);
        assert_eq!(c.live().bottleneck.as_deref(), Some("회선"));
        assert!(c.stats().describe(None, true).contains("병목 판단 회선 1 · 받는 쪽 1"));
    }

    #[test]
    fn live_says_raw_when_files_do_not_shrink() {
        let both = vec![CAP_LZ4.to_string(), CAP_ZSTD.to_string()];
        let mut c = Ctrl::new(Mode::Auto, ladder_for(Mode::Auto, &both), 4, 1e9 / 8.0);
        for _ in 0..RAW_STREAK {
            c.observe(Codec::Raw, Codec::Raw, 131_072, 0, 131_072, 0.0, 0.0, 0.0, || None);
        }
        assert_eq!(c.live().codec, "원본(안 줄어듦)");
        c.observe(Codec::Zstd(3), Codec::Zstd(3), 131_072, 20_000, 20_000, 0.001, 0.0, 0.0, || None);
        assert_eq!(c.live().codec, "zstd 3");
    }

    // ───── v0.6.0 스트림 문맥 ─────

    /// 청크마다 flush한 조각을 같은 순서로 풀면 원본이 나온다 (작은 청크·안 줄어드는 청크·빈 청크 섞어서).
    #[test]
    fn stream_roundtrip_and_context_helps() {
        let t = text(1_000_000);
        let chunks: Vec<&[u8]> = t.chunks(131_072).collect();
        let mut e = StreamEnc::new(9).unwrap();
        let mut d = StreamDec::new().unwrap();
        let mut packed = 0;
        for c in &chunks {
            let z = e.pack(c).unwrap();
            packed += z.len();
            assert_eq!(d.unpack(&z, c.len()).as_deref(), Some(*c));
        }
        let each: usize = chunks.iter().map(|c| Codec::Zstd(9).compress(c).len()).sum();
        assert!(packed < each, "문맥이 이어지면 청크마다 따로보다 작다: {packed} vs {each}");
        // 안 줄어드는 데이터: 결과가 원본보다 조금 클 수 있지만 상한 안
        let n = noise(131_072);
        let z = e.pack(&n).unwrap();
        assert!(stream_len_ok(n.len() as u64, z.len() as u64), "{} vs {}", z.len(), n.len());
        assert_eq!(d.unpack(&z, n.len()).as_deref(), Some(&n[..]));
        assert!(!stream_len_ok(131_072, 131_072 + 131_072 / 1024 + 257));
    }

    /// 원본·lz4 청크가 끼어도(문맥에 안 넣음) 스트림 문맥은 양쪽이 같이 이어진다.
    #[test]
    fn raw_and_lz4_chunks_do_not_touch_the_context() {
        let t = text(600_000);
        let mut e = StreamEnc::new(3).unwrap();
        let mut d = StreamDec::new().unwrap();
        for (i, c) in t.chunks(100_000).enumerate() {
            if i % 2 == 1 {
                // 홀수 번째는 lz4로 따로 (스트림 문맥 밖)
                let z = Codec::Lz4.compress(c);
                assert_eq!(decompress(ID_LZ4, &z, c.len()).as_deref(), Some(c));
                continue;
            }
            let z = e.pack(c).unwrap();
            assert_eq!(d.unpack(&z, c.len()).as_deref(), Some(c));
        }
    }

    /// 길이가 하나라도 다르면 실패, 문맥 없이 중간 조각만 풀면 실패, 폭탄도 원본 길이에서 멈춘다.
    #[test]
    fn stream_rejects_wrong_lengths_and_missing_context() {
        let t = text(400_000);
        let mut e = StreamEnc::new(19).unwrap();
        let a = e.pack(&t[..200_000]).unwrap();
        let b = e.pack(&t[200_000..]).unwrap();
        // 원본 길이 ±1
        assert_eq!(StreamDec::new().unwrap().unpack(&a, 200_001), None);
        assert_eq!(StreamDec::new().unwrap().unpack(&a, 199_999), None);
        // 두 번째 조각만(fresh 없이 새 풀기 객체) → 프레임 헤더가 없어 못 푼다
        assert_eq!(StreamDec::new().unwrap().unpack(&b, 200_000), None);
        // 순서대로면 된다
        let mut d = StreamDec::new().unwrap();
        assert!(d.unpack(&a, 200_000).is_some() && d.unpack(&b, 200_000).is_some());
        // 폭탄: 64 MiB 0을 한 조각으로 → 128 KiB만 원한다고 하면 실패
        let mut e = StreamEnc::new(19).unwrap();
        let bomb = e.pack(&vec![0u8; 64 << 20]).unwrap();
        assert!(bomb.len() < 10_000);
        assert_eq!(StreamDec::new().unwrap().unpack(&bomb, 128 * 1024), None);
        // 일반 decompress는 스트림 코덱을 못 푼다 (문맥이 필요)
        assert_eq!(decompress(ID_ZSTD_STREAM, &a, 200_000), None);
    }

    /// 조각 하나가 깨지면 그 뒤 조각도 (새 문맥 전까지) 믿을 수 없다 — 받는 쪽이 스트림을 "고장"으로 두는 이유.
    #[test]
    fn corrupt_piece_poisons_the_rest_until_fresh() {
        let t = text(600_000);
        let mut e = StreamEnc::new(6).unwrap();
        let mut pieces: Vec<Vec<u8>> = t.chunks(150_000).map(|c| e.pack(c).unwrap()).collect();
        let mid = pieces[1].len() / 2;
        pieces[1][mid] ^= 0xFF;
        let mut d = StreamDec::new().unwrap();
        assert!(d.unpack(&pieces[0], 150_000).is_some());
        let second = d.unpack(&pieces[1], 150_000);
        assert!(second.as_deref() != Some(&t[150_000..300_000]), "깨진 조각은 원본이 안 나옴");
        // 새 문맥(레벨 변경과 같음)으로 다시 시작하면 다시 된다
        let mut e2 = StreamEnc::new(9).unwrap();
        let z = e2.pack(&t[300_000..450_000]).unwrap();
        assert_eq!(StreamDec::new().unwrap().unpack(&z, 150_000).as_deref(), Some(&t[300_000..450_000]));
    }

    #[test]
    fn stream_modes_and_ladders() {
        assert_eq!(Mode::parse("zstd-stream:19"), Some(Mode::Fixed(Codec::ZstdStream(19))));
        assert_eq!(Mode::parse("zstd-stream-3"), Some(Mode::Fixed(Codec::ZstdStream(3))));
        assert_eq!(Mode::parse("zstd-stream"), Some(Mode::Fixed(Codec::ZstdStream(9))));
        assert_eq!(Mode::parse("zstd-stream:0"), None);
        assert_eq!(Mode::parse("zstd-stream:20"), None);
        assert_eq!(Mode::parse("zstd-19"), Some(Mode::Fixed(Codec::Zstd(19))), "옛 글자는 그대로");
        assert_eq!(Mode::Fixed(Codec::ZstdStream(9)).label(), "압축 zstd 스트림 9 고정");

        let v05 = vec![CAP_LZ4.to_string(), CAP_ZSTD.to_string()];
        let v06 = vec![CAP_LZ4.to_string(), CAP_ZSTD.to_string(), CAP_ZSTD_STREAM.to_string()];
        assert_eq!(ladder_for(Mode::Auto, &v05), LADDER.to_vec(), "v0.5 상대에게는 v0.5와 똑같이");
        assert_eq!(ladder_for(Mode::Auto, &v06), STREAM_LADDER.to_vec());
        let c = Ctrl::new(Mode::Auto, ladder_for(Mode::Auto, &v06), 4, 100e6 / 8.0);
        assert_eq!(c.pick(), Codec::ZstdStream(3), "재기 전에는 zstd 스트림 3 (lz4가 아니라)");
        let c = Ctrl::new(Mode::Auto, ladder_for(Mode::Auto, &v06), 4, 1.5e6 / 8.0);
        assert_eq!(c.pick(), Codec::ZstdStream(19), "중계로 시작하면 재기 전에도 가장 센 칸");
        let c = Ctrl::new(Mode::Auto, ladder_for(Mode::Auto, &v05), 4, 1.5e6 / 8.0);
        assert_eq!(c.pick(), Codec::Zstd(19), "옛 상대에게도 중계면 센 칸");
        assert_eq!(ladder_for(Mode::Fixed(Codec::ZstdStream(9)), &v05), vec![], "옛 상대에게 스트림 고정은 원본");
        assert_eq!(ladder_for(Mode::Fixed(Codec::Zstd(9)), &v06), vec![Codec::Zstd(9)], "청크마다 zstd 고정도 그대로 됨");
        assert!(local_caps().contains(&CAP_ZSTD_STREAM.to_string()) || mode() == Mode::Off);
        // 탐색 값은 같은 레벨 zstd에서 가져온다
        let sub = fake_probe().subset(&LADDER, &STREAM_LADDER);
        assert_eq!(sub, fake_probe());
        assert_eq!(Codec::ZstdStream(13).probe_twin(), Codec::Zstd(13));
        assert_eq!((Codec::ZstdStream(1).id(), Codec::ZstdStream(1).label()), (ID_ZSTD_STREAM, "zstd 스트림 1".to_string()));
    }

    /// 문맥 보너스: 스트림 칸에서 실제로 더 줄면, 그 비율을 다른 스트림 칸 추정에도 곱한다.
    #[test]
    fn context_bonus_is_learned_and_shared() {
        let v06 = vec![CAP_LZ4.to_string(), CAP_ZSTD.to_string(), CAP_ZSTD_STREAM.to_string()];
        let mut c = Ctrl::new(Mode::Auto, ladder_for(Mode::Auto, &v06), 4, 100e6 / 8.0);
        c.par = 4.0;
        c.set_probe(fake_probe());
        let j9 = c.ladder.iter().position(|x| *x == Codec::ZstdStream(9)).unwrap();
        let j19 = c.ladder.iter().position(|x| *x == Codec::ZstdStream(19)).unwrap();
        let (r9, r19) = (c.ratio_est(j9), c.ratio_est(j19));
        for _ in 0..30 {
            // zstd 스트림 9로 탐색(6.4배)보다 1.3배 더 줄었다
            let orig = 131_072;
            let comp = (orig as f64 / (6.4 * 1.3)) as usize;
            c.observe(Codec::ZstdStream(9), Codec::ZstdStream(9), orig, comp, comp, orig as f64 / 92e6, 0.0, 0.0, || None);
        }
        assert!((c.bonus - 1.3).abs() < 0.02, "{}", c.bonus);
        assert!((c.ratio_est(j9) / r9 - 1.3).abs() < 0.02);
        assert!((c.ratio_est(j19) / r19 - 1.3).abs() < 0.02, "다른 레벨에도 같이");
        let st = c.stats();
        assert!(st.stream && (st.stream_bonus.unwrap() - 1.3).abs() < 0.02);
        assert!(st.describe(None, true).contains("스트림 문맥"), "{}", st.describe(None, true));
    }

    /// 스트림 레벨끼리는 5% 넘게 낫고 두 판단 연달아일 때만 바꾼다. lz4 ↔ 스트림은 바로.
    #[test]
    fn stream_level_changes_are_rare() {
        let v06 = vec![CAP_LZ4.to_string(), CAP_ZSTD.to_string(), CAP_ZSTD_STREAM.to_string()];
        let mut c = Ctrl::new(Mode::Auto, ladder_for(Mode::Auto, &v06), 4, 1.5e6 / 8.0);
        c.par = 4.0;
        c.set_probe(fake_probe());
        assert_eq!(c.pick(), Codec::ZstdStream(19), "중계(1.5 Mbps)로 시작하면 처음부터 가장 센 칸");
        // 회선이 100 Mbps로 바뀜 → 한 번은 그대로, 두 번째에 바꿈
        c.link = 100e6 / 8.0;
        let cand = c.best(c.link);
        assert_ne!(c.ladder[cand], Codec::ZstdStream(19));
        assert_eq!(c.settle(cand), c.lv, "한 번은 기다림");
        let lv2 = c.settle(cand);
        assert_eq!(lv2, cand, "두 번 연달아면 바꿈");
        c.lv = lv2;
        // 이득이 5% 안이면 안 바꿈: 지금 칸과 바로 옆 칸 점수가 거의 같도록
        let mut p = fake_probe();
        p.rat = vec![3.5, 6.0, 6.0, 6.0, 6.0, 6.01, 6.02];
        p.sp_c = vec![640e6; 7];
        c.set_probe(p);
        c.link = 10e6 / 8.0;
        c.lv = 4;
        assert_eq!(c.settle(6), 4);
        assert_eq!(c.settle(6), 4, "5% 안이면 몇 번이고 그대로");
        // lz4로 가는 건 바로 (문맥이 안 끊김)
        assert_eq!(c.settle(0), 0);
    }

    /// 경로가 바뀌면(중계 → 직통) 회선 추정을 다시 시작하고 앞 경로 값은 기억에 안 섞는다.
    #[test]
    fn path_change_rebases_the_link() {
        let v06 = vec![CAP_LZ4.to_string(), CAP_ZSTD.to_string(), CAP_ZSTD_STREAM.to_string()];
        let mut c = Ctrl::new(Mode::Auto, ladder_for(Mode::Auto, &v06), 4, 1.5e6 / 8.0);
        c.par = 4.0;
        c.set_probe(fake_probe());
        for _ in 0..3 {
            c.note_trusted();
            c.stats.win_link += 1;
        }
        assert!(c.trusted_link().is_some());
        c.rebase_link(1e9 / 8.0);
        assert_eq!(c.trusted_link(), None, "중계에서 잰 값은 버림");
        assert_ne!(c.pick(), Codec::ZstdStream(19), "1 Gbps면 가벼운 쪽");
        assert_eq!(c.stats().path_changes, 1);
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
