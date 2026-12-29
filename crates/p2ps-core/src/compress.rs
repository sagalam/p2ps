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
//! - **(v0.6.1) xz 스트림** (설계 §5, codec 4): 상대 caps에 `xz-stream`이 있고 HELLO로 풀기 속도(`dec`, C10)를
//!   알려 왔을 때만 사다리에 xz 스트림 1·6을 붙인다. 청크마다 SYNC_FLUSH. 들어가는 조건은 [`Ctrl`]의 `xz_ok`.
//!   (v0.6.3) 중계가 아닌데 회선이 30 Mbps 이상이면 쓰지 않는다 ([`XZ_LINK_MAX`]).

use std::collections::BTreeMap;
use std::sync::RwLock;
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::progress::human_mbps;

/// HELLO caps 이름.
pub const CAP_LZ4: &str = "lz4-block";
pub const CAP_ZSTD: &str = "zstd";
/// (v0.6.0) zstd 스트림 문맥.
pub const CAP_ZSTD_STREAM: &str = "zstd-stream";
/// (v0.6.1) xz 스트림 문맥.
pub const CAP_XZ_STREAM: &str = "xz-stream";

/// 청크 헤더의 `codec` 값.
pub const ID_RAW: u8 = 0;
pub const ID_LZ4: u8 = 1;
pub const ID_ZSTD: u8 = 2;
// 3 = brotli (예약, 쓰지 않음 — U38)
/// (v0.6.1) xz 스트림 문맥: 스트림마다 이어지는 문맥, 청크마다 SYNC_FLUSH. 헤더 `fresh`면 새 문맥.
pub const ID_XZ_STREAM: u8 = 4;
/// (v0.6.0) zstd 스트림 문맥: 스트림마다 이어지는 문맥, 청크마다 flush. 헤더 `fresh`면 새 문맥.
pub const ID_ZSTD_STREAM: u8 = 5;

/// (v0.6.0) 스트림 문맥 받는 쪽 창 상한 2^24 = 16 MiB (zstd 19가 쓰는 창 8 MiB보다 크고, 메모리는 묶어 둠).
pub const STREAM_WINDOW_LOG_MAX: u32 = 24;
/// (v0.6.1) xz 스트림 받는 쪽 메모리 상한 32 MiB (xz 6 풀기 약 9 MiB, 사전 8 MiB — xz 문서 값).
pub const XZ_DEC_MEMLIMIT: u64 = 32 << 20;
/// (v0.6.1) xz 스트림 프리셋 범위 (0~9, 극단 모드 없음). 9는 압축 메모리가 스트림당 약 674 MiB라 사다리에는 안 넣는다.
pub const XZ_PRESETS: std::ops::RangeInclusive<u32> = 0..=9;

/// 압축 결과가 원본의 이 비율(%) 이상이면 그 청크는 원본 그대로 보낸다 (문서 C5).
pub const WORTH_PERCENT: usize = 95;

/// 코덱 속도 재기에 쓰는 조각 크기와 개수 (파일 처음 · 1/3 · 2/3).
pub const PROBE_BYTES: usize = 128 * 1024;
pub const PROBE_SPOTS: usize = 3;
/// (v0.7.3) 재기 전에 살짝 떠볼 자리 수. 이 가운데 **줄어드는** 조각 [`PROBE_SPOTS`]개로 코덱을 잰다 ([`pick_samples`]).
/// 세 곳만 보면 사진 많은 폴더에서 세 곳이 모두 사진에 걸려, 뒤의 문서까지 lz4로만 갔다 (12/29 측정).
pub const SCOUT_SPOTS: usize = 12;

/// 이보다 작은 전송은 코덱 속도를 재지 않는다 (재는 시간이 전송보다 길 수 있음).
pub const PROBE_MIN_TOTAL: u64 = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Codec {
    Raw,
    Lz4,
    Zstd(i32),
    /// (v0.6.0) zstd 스트림 문맥, 레벨.
    ZstdStream(i32),
    /// (v0.6.1) xz 스트림 문맥, 프리셋.
    XzStream(u32),
}

impl Codec {
    pub fn id(self) -> u8 {
        match self {
            Codec::Raw => ID_RAW,
            Codec::Lz4 => ID_LZ4,
            Codec::Zstd(_) => ID_ZSTD,
            Codec::ZstdStream(_) => ID_ZSTD_STREAM,
            Codec::XzStream(_) => ID_XZ_STREAM,
        }
    }

    /// (v0.6.1) HELLO `dec`(받는 쪽 풀기 속도, C10)의 이름: `lz4` · `zstd` · `xz`.
    pub fn family(self) -> Option<&'static str> {
        match self {
            Codec::Raw => None,
            Codec::Lz4 => Some("lz4"),
            Codec::Zstd(_) | Codec::ZstdStream(_) => Some("zstd"),
            Codec::XzStream(_) => Some("xz"),
        }
    }

    pub fn is_xz(self) -> bool {
        matches!(self, Codec::XzStream(_))
    }

    /// 스트림 문맥 코덱인지 (청크마다 따로가 아니라 데이터 스트림마다 이어지는 문맥).
    pub fn is_stream(self) -> bool {
        matches!(self, Codec::ZstdStream(_) | Codec::XzStream(_))
    }

    /// 코덱 속도 재기(청크마다 따로)에서 이 코덱 대신 쓰는 값: zstd 스트림 N → zstd N.
    /// 압축·풀기 속도는 거의 같고, 압축률은 조절기가 "문맥 보너스"로 고친다. xz 스트림은 그대로(청크마다 따로 xz).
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
            Codec::XzStream(_) => Some(CAP_XZ_STREAM),
        }
    }

    /// 화면·로그용 이름: `원본`, `lz4`, `zstd 9`, `zstd 스트림 9`.
    pub fn label(self) -> String {
        match self {
            Codec::Raw => "원본".into(),
            Codec::Lz4 => "lz4".into(),
            Codec::Zstd(l) => format!("zstd {l}"),
            Codec::ZstdStream(l) => format!("zstd 스트림 {l}"),
            Codec::XzStream(p) => format!("xz 스트림 {p}"),
        }
    }

    /// 청크 하나를 따로 압축한다. 스트림 코덱은 문맥 없이 같은 레벨 zstd로 (속도 재기용 — 전송은 [`StreamEnc`]).
    pub fn compress(self, data: &[u8]) -> Vec<u8> {
        match self {
            Codec::Raw => data.to_vec(),
            Codec::Lz4 => lz4_flex::block::compress(data),
            // bulk::compress는 메모리 안에서만 동작하고 실패할 일이 거의 없다. 실패하면 원본으로 보낸다.
            Codec::Zstd(l) | Codec::ZstdStream(l) => zstd::bulk::compress(data, l).unwrap_or_else(|_| data.to_vec()),
            // 속도 재기용: 청크 하나를 완결된 xz 스트림으로 (전송은 StreamEnc).
            Codec::XzStream(_) => StreamEnc::new(self)
                .and_then(|mut e| {
                    let mut z = e.pack(data)?;
                    e.finish_into(&mut z)?;
                    Ok(z)
                })
                .unwrap_or_else(|_| data.to_vec()),
        }
    }
}

/// (속도 재기 전용) [`Codec::compress`]로 만든 조각을 푼다. 스트림 코덱은 새 문맥 하나로.
fn probe_unpack(c: Codec, z: &[u8], want: usize) -> Option<Vec<u8>> {
    match c {
        Codec::XzStream(_) => StreamDec::for_id(ID_XZ_STREAM)?.unpack(z, want),
        c => decompress(c.id(), z, want),
    }
}

// ───────────────────────── 스트림 문맥 (v0.6.0) ─────────────────────────

/// 보내는 쪽: 데이터 스트림(작업자) 하나의 스트림 압축 문맥. 청크를 넣을 때마다 flush해서 청크마다 조각 하나를 낸다.
/// 레벨은 문맥 안에서 바꿀 수 없다 (단일 스레드 zstd는 프레임 중간 레벨 변경을 무시함 — 설계 §12.1 실험).
/// 코덱(zstd ↔ xz)이나 레벨을 바꾸려면 새 문맥을 만들고 첫 청크에 `fresh`를 단다.
pub struct StreamEnc {
    codec: Codec,
    inner: EncInner,
}

enum EncInner {
    Zstd(Box<zstd::stream::raw::Encoder<'static>>),
    Xz(liblzma::stream::Stream),
}

/// liblzma 스트림에 입력을 다 넣거나(Run) flush·끝내기가 끝날 때까지(StreamEnd) 돌린다.
fn xz_drive(s: &mut liblzma::stream::Stream, mut input: &[u8], out: &mut Vec<u8>, action: liblzma::stream::Action) -> std::io::Result<()> {
    use liblzma::stream::{Action, Status};
    loop {
        if out.capacity() - out.len() < 1 << 15 {
            out.reserve(1 << 16);
        }
        let before = s.total_in();
        let st = s.process_vec(input, out, action).map_err(std::io::Error::other)?;
        input = &input[(s.total_in() - before) as usize..];
        match action {
            Action::Run if input.is_empty() => return Ok(()),
            Action::Run => {}
            _ if st == Status::StreamEnd => return Ok(()),
            _ => {}
        }
    }
}

impl StreamEnc {
    /// `codec`은 스트림 코덱이어야 한다 (`ZstdStream`·`XzStream`).
    pub fn new(codec: Codec) -> std::io::Result<Self> {
        let inner = match codec {
            Codec::ZstdStream(l) => EncInner::Zstd(Box::new(zstd::stream::raw::Encoder::new(l)?)),
            Codec::XzStream(p) if XZ_PRESETS.contains(&p) => EncInner::Xz(
                liblzma::stream::Stream::new_easy_encoder(p, liblzma::stream::Check::None).map_err(std::io::Error::other)?,
            ),
            _ => return Err(std::io::Error::other("스트림 코덱이 아니에요")),
        };
        Ok(StreamEnc { codec, inner })
    }

    pub fn codec(&self) -> Codec {
        self.codec
    }

    /// 청크 하나를 문맥에 넣고 flush한 결과. 오류가 나면 이 문맥은 버려야 한다(받는 쪽과 어긋날 수 있음).
    pub fn pack(&mut self, data: &[u8]) -> std::io::Result<Vec<u8>> {
        match &mut self.inner {
            EncInner::Zstd(enc) => {
                use zstd::stream::raw::{InBuffer, Operation, OutBuffer};
                let mut out: Vec<u8> = Vec::with_capacity(zstd::zstd_safe::compress_bound(data.len()) + 64);
                let mut inb = InBuffer::around(data);
                while inb.pos() < data.len() {
                    if out.len() == out.capacity() {
                        out.reserve(4096);
                    }
                    let pos = out.len();
                    let mut ob = OutBuffer::around_pos(&mut out, pos);
                    enc.run(&mut inb, &mut ob)?;
                }
                loop {
                    if out.len() == out.capacity() {
                        out.reserve(4096);
                    }
                    let pos = out.len();
                    let mut ob = OutBuffer::around_pos(&mut out, pos);
                    if enc.flush(&mut ob)? == 0 {
                        break;
                    }
                }
                Ok(out)
            }
            EncInner::Xz(st) => {
                use liblzma::stream::Action;
                let mut out: Vec<u8> = Vec::with_capacity(data.len() / 2 + 4096);
                xz_drive(st, data, &mut out, Action::Run)?;
                // SYNC_FLUSH: 이 청크까지의 데이터를 받는 쪽이 모두 풀 수 있게 (비용 거의 0 — v1.3 §8.6).
                xz_drive(st, &[], &mut out, Action::SyncFlush)?;
                Ok(out)
            }
        }
    }

    /// (속도 재기 전용) 문맥을 끝내 완결된 스트림으로 만든다.
    fn finish_into(&mut self, out: &mut Vec<u8>) -> std::io::Result<()> {
        match &mut self.inner {
            EncInner::Xz(st) => xz_drive(st, &[], out, liblzma::stream::Action::Finish),
            EncInner::Zstd(_) => Ok(()),
        }
    }
}

/// 받는 쪽: 데이터 스트림 하나의 풀기 문맥. `fresh` 청크에서 그 청크의 코덱으로 새로 만든다.
pub struct StreamDec {
    id: u8,
    inner: DecInner,
}

enum DecInner {
    Zstd(Box<zstd::stream::raw::Decoder<'static>>),
    Xz(liblzma::stream::Stream),
}

impl StreamDec {
    /// zstd 스트림 풀기 문맥 (v0.6.0과 같음).
    pub fn new() -> Option<Self> {
        Self::for_id(ID_ZSTD_STREAM)
    }

    /// 청크 헤더 `codec` 값에 맞는 풀기 문맥. 스트림 코덱이 아니면 `None`.
    pub fn for_id(id: u8) -> Option<Self> {
        let inner = match id {
            ID_ZSTD_STREAM => {
                let mut dec = zstd::stream::raw::Decoder::new().ok()?;
                dec.set_parameter(zstd::zstd_safe::DParameter::WindowLogMax(STREAM_WINDOW_LOG_MAX)).ok()?;
                DecInner::Zstd(Box::new(dec))
            }
            ID_XZ_STREAM => DecInner::Xz(liblzma::stream::Stream::new_stream_decoder(XZ_DEC_MEMLIMIT, 0).ok()?),
            _ => return None,
        };
        Some(StreamDec { id, inner })
    }

    /// 이 문맥이 푸는 청크 헤더 `codec` 값.
    pub fn id(&self) -> u8 {
        self.id
    }

    /// 조각 하나를 푼다. **정확히 `want` 바이트**가 나오고 입력을 다 써야 성공 (원본 길이까지만 — 압축 폭탄 방지).
    /// 실패하면 `None` — 이 문맥은 더 믿을 수 없다.
    pub fn unpack(&mut self, data: &[u8], want: usize) -> Option<Vec<u8>> {
        // 한 바이트 여유: 원본보다 크게 풀리려 하면 그 바이트가 채워져 실패로 드러난다.
        let mut out: Vec<u8> = Vec::with_capacity(want + 1);
        match &mut self.inner {
            DecInner::Zstd(dec) => {
                use zstd::stream::raw::{InBuffer, Operation, OutBuffer};
                let mut inb = InBuffer::around(data);
                loop {
                    let pos = out.len();
                    let before = (inb.pos(), pos);
                    {
                        let mut ob = OutBuffer::around_pos(&mut out, pos);
                        dec.run(&mut inb, &mut ob).ok()?;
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
            DecInner::Xz(st) => {
                use liblzma::stream::{Action, Status};
                let mut input = data;
                loop {
                    let (bi, bo) = (st.total_in(), out.len());
                    if out.len() == out.capacity() {
                        // 용량(want + 1)을 다 채웠다 = 원본보다 크게 풀리려 함
                        return None;
                    }
                    let s = st.process_vec(input, &mut out, Action::Run).ok()?;
                    input = &input[(st.total_in() - bi) as usize..];
                    if out.len() > want {
                        return None;
                    }
                    if s == Status::StreamEnd || (st.total_in() == bi && out.len() == bo) {
                        break;
                    }
                }
                (input.is_empty() && out.len() == want).then_some(out)
            }
        }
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
            "xz-stream" | "xz스트림" | "xz" => Some(Mode::Fixed(Codec::XzStream(6))),
            _ => {
                if let Some(rest) = s.strip_prefix("xz-stream:").or_else(|| s.strip_prefix("xz-stream-")) {
                    let p: u32 = rest.parse().ok()?;
                    return XZ_PRESETS.contains(&p).then_some(Mode::Fixed(Codec::XzStream(p)));
                }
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
        // (v0.6.2) bcj-x86: x86 필터를 되돌릴 수 있다 (필터는 압축할 때만 쓰므로 압축을 끄면 같이 뺀다).
        _ => vec![
            CAP_LZ4.into(),
            CAP_ZSTD.into(),
            CAP_ZSTD_STREAM.into(),
            CAP_XZ_STREAM.into(),
            crate::bcj::CAP_BCJ_X86.into(),
        ],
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

/// (v0.6.1) 상대가 `xz-stream`을 풀 수 있고 풀기 속도(`dec.xz`, C10)를 알려 왔을 때 스트림 사다리 뒤에 붙는 칸.
/// xz 9는 압축 메모리(스트림당 약 674 MiB) 때문에 뺀다 (설계 §5.2).
pub const XZ_LADDER: [Codec; 2] = [Codec::XzStream(1), Codec::XzStream(6)];

/// 코덱 속도 재기 목록 = [`LADDER`] + xz 스트림 1·6 (청크마다 따로 xz). 상대에 맞춰 [`Probe::subset`]으로 줄인다.
pub const PROBE_LADDER: [Codec; 9] = [
    Codec::Lz4,
    Codec::Zstd(1),
    Codec::Zstd(3),
    Codec::Zstd(6),
    Codec::Zstd(9),
    Codec::Zstd(13),
    Codec::Zstd(19),
    Codec::XzStream(1),
    Codec::XzStream(6),
];

/// 설정과 상대 caps로 이번 전송에 쓸 사다리를 정한다. 비어 있으면 압축하지 않는다.
/// 자동이면 xz 칸은 넣지 않는다 — 상대 풀기 속도를 알 때 [`ladder_with_xz`]로 붙인다.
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

/// (v0.6.1) 자동 + 스트림 사다리이고 상대가 `xz-stream`과 풀기 속도 `dec.xz`(C10)를 알려 왔으면 xz 스트림 1·6을 붙인다.
/// `dec`가 없으면(풀기 속도를 모르면) xz는 후보에서 뺀다 (설계 §5.1 — 노트북이 받을 때 xz 풀기가 병목일 수 있음).
pub fn ladder_with_xz(mode: Mode, peer_caps: &[String], peer_dec: &BTreeMap<String, u32>) -> Vec<Codec> {
    let mut l = ladder_for(mode, peer_caps);
    let has = |cap: &str| peer_caps.iter().any(|p| p == cap);
    if mode == Mode::Auto && has(CAP_ZSTD_STREAM) && has(CAP_XZ_STREAM) && peer_dec.get("xz").is_some_and(|v| *v > 0) {
        l.extend(XZ_LADDER);
    }
    l
}

// ───────────────────────── 받는 쪽 풀기 속도 (C10, v0.6.1) ─────────────────────────

/// xz 프리셋의 사전 크기 (MiB, xz 문서 표): 0 = 0.25, 1 = 1, 2 = 2, 3·4 = 4, 5·6 = 8, 7 = 16, 8 = 32, 9 = 64.
fn xz_dict_mib(p: u32) -> f64 {
    match p {
        0 => 0.25,
        1 => 1.0,
        2 => 2.0,
        3 | 4 => 4.0,
        5 | 6 => 8.0,
        7 => 16.0,
        8 => 32.0,
        _ => 64.0,
    }
}

/// HELLO `cores` 상한.
pub const DEC_CORES_MAX: u32 = 16;

static DEC_SPEEDS: std::sync::OnceLock<BTreeMap<String, u32>> = std::sync::OnceLock::new();

/// (v0.6.1, C10) 이 PC의 코덱별 풀기 속도(원본 MB/s, 코어 1개). 처음 한 번 재고(약 0.1초) 프로세스 안에서 기억한다.
/// 데이터: 이 프로그램 실행 파일 앞부분 512 KiB(실행 파일 성격) + 내장 소스 텍스트(텍스트 성격). 3번 재서 중간값
/// (노트북 P/E 코어가 들쭉날쭉 — compression v1.3 §7.3b). xz는 프리셋 1로 압축한 것을 푼다 (풀기 속도는 프리셋보다
/// 압축률에 따르고, 1은 6보다 덜 줄어 풀기가 조금 느리다 → 보수적인 값).
pub fn dec_speeds() -> BTreeMap<String, u32> {
    DEC_SPEEDS.get_or_init(measure_dec).clone()
}

/// 받기를 기다리는 동안 뒤에서 미리 잰다 (HELLO를 보낼 때 기다리지 않게).
pub fn prewarm_dec() {
    if DEC_SPEEDS.get().is_none() {
        std::thread::spawn(|| {
            let _ = dec_speeds();
        });
    }
}

/// 이 PC의 HELLO `cores` = min(논리 코어, 16).
pub fn dec_cores() -> u32 {
    std::thread::available_parallelism().map(|n| n.get() as u32).unwrap_or(2).clamp(1, DEC_CORES_MAX)
}

fn dec_sample() -> Vec<u8> {
    let mut v = Vec::with_capacity(768 * 1024);
    if let Ok(exe) = std::env::current_exe()
        && let Ok(f) = std::fs::File::open(exe)
    {
        use std::io::Read;
        let _ = f.take(512 * 1024).read_to_end(&mut v);
    }
    // 실행 파일을 못 읽어도 텍스트로는 잰다.
    for t in [include_str!("compress.rs"), include_str!("transfer.rs"), include_str!("proto.rs")] {
        v.extend_from_slice(t.as_bytes());
    }
    v
}

fn measure_dec() -> BTreeMap<String, u32> {
    let data = dec_sample();
    let mut m = BTreeMap::new();
    for (name, c) in [("lz4", Codec::Lz4), ("zstd", Codec::Zstd(3)), ("xz", Codec::XzStream(1))] {
        let z = c.compress(&data);
        let mut v: Vec<f64> = (0..3)
            .map(|_| {
                let t = Instant::now();
                let ok = probe_unpack(c, &z, data.len()).is_some();
                let secs = t.elapsed().as_secs_f64().max(1e-6);
                if ok { data.len() as f64 / secs / 1e6 } else { 0.0 }
            })
            .collect();
        v.sort_by(|a, b| a.total_cmp(b));
        let mbps = v[1].round().clamp(0.0, u32::MAX as f64) as u32;
        if mbps > 0 {
            m.insert(name.to_string(), mbps);
        }
    }
    m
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
    let mut p = Probe { sp_c: vec![], sp_d: vec![], rat: vec![], millis: 0.0 };
    // 첫 조각 하나만의 압축률 (xz 보정용)
    let mut first: Vec<f64> = Vec::with_capacity(ladder.len());
    for &c in ladder {
        // (v0.6.1) xz는 느려서(xz 6 약 3 MB/s) 첫 조각 하나로만 잰다 — 빠른 회선에서는 어차피 안 고르고,
        // 느린 회선(긴 전송)에서는 실제 압축률로 곧 고쳐진다. 재기 시간 +약 50 ms.
        let samples = if c.is_xz() { &samples[..samples.len().min(1)] } else { samples };
        let total: usize = samples.iter().map(|s| s.len()).sum::<usize>().max(1);
        let (mut ct, mut dt, mut zl) = (0f64, 0f64, 0usize);
        let mut r0 = 0.0;
        for (i, s) in samples.iter().enumerate() {
            let a = Instant::now();
            let z = c.compress(s);
            ct += a.elapsed().as_secs_f64();
            let b = Instant::now();
            let _ = probe_unpack(c, &z, s.len());
            dt += b.elapsed().as_secs_f64();
            zl += z.len();
            if i == 0 {
                r0 = s.len() as f64 / z.len().max(1) as f64;
            }
        }
        first.push(r0);
        p.sp_c.push(total as f64 / ct.max(1e-6));
        p.sp_d.push(total as f64 / dt.max(1e-6));
        p.rat.push(total as f64 / zl.max(1) as f64);
    }
    // (v0.6.2) xz 압축률은 첫 조각 하나로만 쟀으니, 같은 첫 조각에서 가장 센 zstd와 비교한 비율을 세 군데 zstd 값에
    // 곱한다. 그냥 쓰면 첫 조각(실행 파일이면 PE 헤더 근처 — 잘 안 줄어듦)만 보고 xz를 낮게 쳐서 실행 파일에서도 xz를
    // 안 골랐다 (12/16 Windows 중계 exe 세트: 포터블 앞 128 KiB zstd 19 2.04배·xz 6 2.18배 vs 파일 전체 3.39·3.67배).
    if let Some(k) = ladder.iter().rposition(|c| matches!(c, Codec::Zstd(_)))
        && first[k] > 0.0
    {
        for (j, c) in ladder.iter().enumerate() {
            if c.is_xz() && first[j] > 0.0 {
                p.rat[j] = first[j] / first[k] * p.rat[k];
            }
        }
    }
    p.millis = t.elapsed().as_secs_f64() * 1e3;
    p
}

/// (v0.7.3) 떠본 조각들에서 코덱을 잴 조각을 고른다: zstd 1로 줄여 봐서 줄어드는 것만, 앞·가운데·뒤에서 최대 [`PROBE_SPOTS`]개.
///
/// 안 줄어드는 청크는 어떤 코덱을 골라도 원본으로 나간다. 그래서 코덱을 고를 때는 줄어드는 데이터만 봐야 한다 — 섞어서 평균을
/// 내면 모든 코덱의 압축률이 1에 가까워져 가벼운 쪽만 고른다. 하나도 안 줄면 고르게 세 개.
pub fn pick_samples(mut all: Vec<Vec<u8>>) -> Vec<Vec<u8>> {
    let good: Vec<usize> = (0..all.len()).filter(|&i| worth_it(all[i].len(), Codec::Zstd(1).compress(&all[i]).len())).collect();
    let from: Vec<usize> = if good.is_empty() { (0..all.len()).collect() } else { good };
    let n = from.len().min(PROBE_SPOTS);
    (0..n).map(|k| std::mem::take(&mut all[from[k * from.len() / n]])).collect()
}

/// 전체 데이터에서 균등한 위치 [`SCOUT_SPOTS`]군데를 고른다: `(파일 번호, 시작 위치, 길이)`.
pub fn probe_spots(sizes: &[u64]) -> Vec<(usize, u64, usize)> {
    let total: u64 = sizes.iter().sum();
    if total == 0 {
        return vec![];
    }
    let mut out = Vec::new();
    for k in 0..SCOUT_SPOTS as u64 {
        let mut at = total * k / SCOUT_SPOTS as u64;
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
/// (v0.7.3) 다시 재기: 재 본 압축률이 모두 [`MISSED_BELOW`]배 아래("안 줄어드는 데이터")인데 실제 청크가 [`MISSED_ABOVE`]배
/// 넘게 줄면 재기가 빗나간 것 → 그 청크로 다시 잰다. 한 전송에 [`REPROBE_MAX`]번까지.
const MISSED_BELOW: f64 = 1.15;
const MISSED_ABOVE: f64 = 1.3;
const REPROBE_MAX: u32 = 3;
/// (v0.6.0) 처음 회선 추정이 이 이하(2 Mbps)면 코덱 속도를 재기 전에도 사다리 맨 끝(가장 센 칸)으로 시작한다.
const SLOW_START_BPS: f64 = 2e6 / 8.0;
/// (v0.6.0) 문맥 보너스(실제 스트림 압축률 ÷ 청크마다 따로 잰 압축률)의 범위.
const BONUS_RANGE: (f64, f64) = (0.5, 3.0);
/// (v0.6.1, B) 안 써 본 스트림 레벨의 문맥 보너스 = 써 본 레벨의 보너스 × 이 값^(레벨 차이).
/// 레벨이 높을수록 먼 문맥을 더 잘 써서 보너스가 크다. 샌드박스 측정(128 KiB 청크, 묶음 배치, 스트림 4개):
/// 세트 1 = 3: 1.172 · 6: 1.236 · 9: 1.257 · 13: 1.282 · 19: 1.365, 세트 2 = 3: 1.049 · 9: 1.092 · 13: 1.155 · 19: 1.176
/// → 3에서 19까지 레벨 하나당 세트 1 ×1.0096, 세트 2 ×1.0072. 조금 낮춰 잡는다(실제로 써 보면 그 칸 값으로 바뀜).
const BONUS_PER_LEVEL: f64 = 1.008;
/// (v0.6.1, A·B) 압축 계산 여유: 그 칸의 압축 속도로 낼 수 있는 회선 바이트가 회선 추정의 이 배수 이상이면
/// "압축이 병목일 리 없음"(중계에서 안 기다린 구간은 착시) · "더 센 레벨로 가도 회선이 병목"으로 본다.
const HEADROOM: f64 = 2.0;
/// (v0.6.1, A) 중계에서 "압축 계산" 구간을 회선 추정에 넣지 않는 범위: 이번 전송에서 보낸 회선 바이트가 이 이하일 때.
/// 중계의 "안 기다림" 착시는 C29(날아가는 양 상한, 처음 512 KiB)와 중계 서버·대기열이 처음 받아 주는 양만큼만 생긴다
/// (12/14 Windows 중계 세트 1: 처음 2초에 원본 4.7 MB ≈ 회선 0.7 MB를 넘김 — 압축 계산 3구간은 이때로 추정, 구간마다
/// 약 0.14 MB). 그 뒤의 "압축 계산"은 진짜 — 빠른 중계(다른 중계 서버)거나 정말 압축이 병목 — 라서 v0.6.0처럼 올린다.
/// 샌드박스 10 Mbps 흉내 세트 2(1 MiB 청크, 구간당 약 1 MB): 연속 2구간을 참거나 2배씩만 올리면 zstd 19에 4~6초 묶였다.
const RELAY_ILLUSION_BYTES: u64 = 1 << 20;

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
    /// (v0.6.1, A) 중계라서 회선 추정을 v0.6.0처럼 올리지 않은 "압축 계산" 구간 수 (`win_compute`에 포함):
    /// 처음 1 MiB 안이라 무시했거나, 받는 쪽 속도(PROGRESS)의 2배까지만 올린 구간.
    pub win_compute_relay: u32,
    /// (v0.6.1, C10) 받는 쪽이 HELLO로 알린 xz 풀기 속도(MB/s, 코어 1개)와 코어 수. 없으면 옛 상대.
    pub peer_dec_xz: Option<u32>,
    pub peer_cores: Option<u32>,
    /// (v0.6.2) x86 필터를 씌워 보낸(받은) 청크 수 (PE 실행 파일, 압축한 청크만).
    pub filter_chunks: u64,
    /// (v0.6.3, ⑤) **로그 파일에만** 쓰는 자세한 줄: 코덱 재기 결과, 코덱을 바꾼 때와 이유. 화면·기록(JSON)에는 없다.
    #[serde(skip)]
    pub log: Vec<String>,
}

/// (v0.6.3, ③) 중계가 아닌 경로에서 회선이 이보다 빠르면 xz를 후보에서 뺀다 (30 Mbps, 사용자 결정 U65).
///
/// 데스크톱 텍스트에서 xz와 zstd가 같아지는 지점(compression v1.3 §8.8). 계산만으로 고르면 회선 추정이 잠깐 낮아졌을 때
/// (12/25 LAN 실측: 실제 약 90 Mbps인데 마지막 추정 51·43) xz 1로 들어가 느려졌다(세트 2 1.83초 vs 1.69·1.72초).
/// 그때도 압축 여유는 2~5배로 계산돼서 "압축 여유" 조건으로는 막을 수 없다.
const XZ_LINK_MAX: f64 = 30e6 / 8.0;
/// 위 판단에 쓰는 최근 회선 추정 개수 (중간값).
const XZ_LINK_RECENT: usize = 15;
/// (v0.6.3, ③) 스트림 코덱을 바꾼 뒤 이만큼의 판단 구간은 다시 바꾸지 않는다 (중계 제외, 압축이 회선을 못 채우면 예외).
const HOLD_WINDOWS: u32 = 3;
/// 회선을 이만큼 재기 전에는 위 규칙을 쓰지 않는다.
const HOLD_AFTER_WINDOWS: usize = 3;

/// 코덱을 바꾼 기록([`Stats::log`])의 상한. LAN은 1~2초에 20번쯤, 긴 전송도 이만큼이면 처음 흐름이 보인다.
const SWITCH_LOG_MAX: u32 = 60;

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
            parts.push(format!("회선 {} · 체감 {}", human_mbps(eff / ratio), human_mbps(eff)));
        }
        if !self.chunks.is_empty() {
            parts.push(self.chunks_text());
        }
        if let Some(l) = self.link_mbps {
            parts.push(format!("마지막 회선 추정 {}", human_mbps(l)));
        }
        if self.win_link + self.win_peer + self.win_compute + self.win_read > 0 {
            let read = if self.win_read > 0 { format!(" · 파일 읽기 {}", self.win_read) } else { String::new() };
            let relay = if self.win_compute_relay > 0 { format!("(중계 판단 {})", self.win_compute_relay) } else { String::new() };
            parts.push(format!(
                "병목 판단 회선 {} · 받는 쪽 {} · 압축 계산 {}{relay}{read}",
                self.win_link, self.win_peer, self.win_compute
            ));
        }
        if self.link_remembered
            && let Some(l) = self.link_start_mbps
        {
            parts.push(format!("처음 회선 추정 {}(지난 전송에서 기억)", human_mbps(l)));
        }
        if self.wide_files > 0 {
            parts.push(format!("큰 파일 {}개는 청크 1 MiB", self.wide_files));
        }
        if self.filter_chunks > 0 {
            parts.push(format!("x86 필터 {}청크", self.filter_chunks));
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
        if let (Some(x), Some(c)) = (self.peer_dec_xz, self.peer_cores) {
            parts.push(format!("받는 쪽 xz 풀기 {x} MB/s × {c}코어"));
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

/// (v0.6.2) 시험 스위치 `P2PS_TEST_NO_FAST_SWITCH=1`: 스트림 레벨 "바로 바꾸기"(v0.6.1 B)를 끈다 ([`Ctrl::settle`]).
fn test_no_fast_switch() -> bool {
    crate::testsw::on("NO_FAST_SWITCH")
}

/// (v0.6.3) 시험 스위치 `P2PS_TEST_LAN_XZ=1`: [`XZ_LINK_MAX`] 문을 끈다 (LAN 실행 파일에서 xz가 이득인지 같은 빌드로 비교).
fn test_lan_xz() -> bool {
    crate::testsw::on("LAN_XZ")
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
    /// (v0.6.0) 문맥 보너스: 스트림 코덱의 실제 압축률 ÷ 탐색(청크마다 따로) 압축률, 이동 평균.
    /// (v0.6.1, B) 사다리 칸마다 따로 배운다(`bonus_seen`). 안 써 본 칸은 써 본 가장 가까운 칸에서 레벨 차이로 늘리거나 줄인다.
    /// v0.6.0은 모든 칸이 한 값을 같이 써서 19와 13의 차이(실제 스트림 +12%)가 탐색 차이(+5%)로만 보였다(중계 세트 1).
    bonus: Vec<f64>,
    bonus_seen: Vec<bool>,
    /// (v0.6.1, A) 지금 경로가 중계인지. 중계에서는 "압축 계산이 병목" 판단으로 회선 추정을 올리지 않는다(압축 여유가 있을 때).
    relay: bool,
    /// (v0.6.1, A) 이번 전송에서 보낸 회선 바이트 합 ([`RELAY_ILLUSION_BYTES`] 판단용).
    wire_total: u64,
    /// (v0.6.1, A) 받는 쪽이 실제로 받은 회선 바이트/초 (PROGRESS, 최근 약 2초). 모르면 `None`.
    peer_rate: Option<f64>,
    /// (v0.6.0) 지난 판단 구간에서 "바꾸자"고 나온 스트림 레벨 (두 번 연달아일 때만 바꾼다).
    pending: Option<usize>,
    /// (v0.6.1, C10) 받는 쪽 풀기 속도(코덱 이름 → MB/s, 코어 1개)와 코어 수. 있으면 탐색의 풀기 칸 대신 쓴다.
    peer_dec: Option<(BTreeMap<String, u32>, u32)>,
    /// (v0.6.3, ⑤) 데이터 시작 때와 코덱을 바꾼 횟수 (로그용).
    born: Instant,
    switches: u32,
    /// (v0.6.3, ③) 스트림 코덱을 다시 바꾸지 않을 남은 판단 구간 수.
    hold: u32,
    /// (v0.7.3) 재기가 빗나가서 다시 재야 하는지, 지금까지 다시 잰 횟수.
    missed: bool,
    reprobes: u32,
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
        // (v0.6.1) "가장 센 칸"은 zstd 스트림 쪽 끝 — xz는 재고(속도·받는 쪽 풀기) 나서 계산으로만 들어간다.
        let strongest_zstd = ladder.iter().rposition(|c| !c.is_xz());
        let lv = if link_guess <= SLOW_START_BPS && !ladder.is_empty() {
            strongest_zstd.unwrap_or(0)
        } else {
            ladder.iter().position(|c| matches!(c, Codec::Zstd(3) | Codec::ZstdStream(3))).unwrap_or(0)
        };
        let n = ladder.len();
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
            bonus: vec![1.0; n],
            bonus_seen: vec![false; n],
            relay: false,
            wire_total: 0,
            peer_rate: None,
            pending: None,
            peer_dec: None,
            born: Instant::now(),
            switches: 0,
            hold: 0,
            missed: false,
            reprobes: 0,
        }
    }

    /// (v0.6.3, ⑤) 고른 칸을 `to`로 바꾸고, 왜 바꿨는지 다시 계산할 수 있게 로그 줄을 남긴다.
    fn move_to(&mut self, to: usize, why: &str) {
        let from = std::mem::replace(&mut self.lv, to);
        if from == to {
            return;
        }
        self.switches += 1;
        if self.switches > SWITCH_LOG_MAX {
            return;
        }
        let mut line = format!(
            "코덱 바꿈 +{:.2}초 {} → {} ({why}) · 회선 추정 {}",
            self.born.elapsed().as_secs_f64(),
            self.ladder[from].label(),
            self.ladder[to].label(),
            human_mbps(self.link * 8.0 / 1e6)
        );
        if self.probe.is_some() {
            let est = |j: usize| format!("{:.0} MB/s({:.2}배, 압축 {:.0})", self.score(j, self.link) / 1e6, self.ratio_est(j), self.comp_speed(j) / 1e6);
            line.push_str(&format!(" · 예상 {} → {} · CPU {:.2}", est(from), est(to), self.cpu_f));
        }
        self.stats.log.push(line);
    }

    /// 칸 `j`의 압축 속도 (원본 바이트/초, 작업자 합).
    fn comp_speed(&self, j: usize) -> f64 {
        self.probe.as_ref().map_or(0.0, |p| p.sp_c[j] * self.par * self.cpu_f)
    }

    /// (v0.6.1, C10) 받는 쪽이 HELLO로 알린 풀기 속도. 탐색보다 먼저 와도 되고 나중에 와도 된다.
    pub fn set_peer_dec(&mut self, dec: BTreeMap<String, u32>, cores: u32) {
        if dec.is_empty() || cores == 0 {
            return;
        }
        self.stats.peer_dec_xz = dec.get("xz").copied();
        self.stats.peer_cores = Some(cores);
        self.peer_dec = Some((dec, cores));
        self.apply_peer_dec();
    }

    /// 탐색의 풀기 칸(`sp_d`, 이 PC 값)을 받는 쪽이 알린 값으로 바꾼다. 점수식은 `sp_d × par`이므로
    /// sp_d = 받는 쪽 코어 1개 값 × min(받는 쪽 코어, 데이터 스트림 수) ÷ par.
    fn apply_peer_dec(&mut self) {
        let (Some((dec, cores)), Some(p)) = (self.peer_dec.as_ref(), self.probe.as_mut()) else { return };
        let workers = (*cores as f64).min(self.streams);
        for (j, c) in self.ladder.iter().enumerate() {
            if let Some(v) = c.family().and_then(|f| dec.get(f))
                && *v > 0
            {
                p.sp_d[j] = *v as f64 * 1e6 * workers / self.par.max(1.0);
            }
        }
    }

    /// (v0.6.1) xz 칸으로 들어가도 되는지 (설계 §5.3): 받는 쪽 풀기 속도를 알고, 받는 쪽이 풀 수 있는 회선 바이트가
    /// 회선 추정의 [`HEADROOM`]배 이상. xz 칸이 아니면 늘 참.
    fn xz_ok(&self, j: usize, link: f64) -> bool {
        if !self.ladder[j].is_xz() {
            return true;
        }
        let Some(p) = self.probe.as_ref() else { return false };
        if !self.relay && self.usual_link() >= XZ_LINK_MAX && !test_lan_xz() {
            return false;
        }
        self.peer_dec.is_some() && p.sp_d[j] * self.par / self.ratio_est(j).max(1.0) >= HEADROOM * link
    }

    /// (v0.6.3, ③) 튀는 값에 흔들리지 않는 회선 추정: 최근 회선·받는 쪽 구간들의 중간값, 아직 없으면 지금 추정.
    fn usual_link(&self) -> f64 {
        let mut v: Vec<f64> = self.trusted.iter().rev().take(XZ_LINK_RECENT).copied().collect();
        if v.is_empty() {
            return self.link;
        }
        v.sort_by(|a, b| a.total_cmp(b));
        v[v.len() / 2]
    }

    /// (v0.6.1, A) 받는 쪽이 알려 온 실제 회선 속도 (바이트/초, PROGRESS로 잰 최근 약 2초). 청크마다 부른다.
    pub fn note_peer_rate(&mut self, r: Option<f64>) {
        self.peer_rate = r.filter(|v| *v > 0.0);
    }

    /// (v0.6.1, A) 지금 경로가 중계인지 알려 준다 (데이터 시작 때·경로가 바뀔 때).
    pub fn set_relay(&mut self, on: bool) {
        self.relay = on;
    }

    /// (v0.6.1, A·B) 칸 `j`의 압축 속도로 낼 수 있는 회선 바이트가 회선 추정의 [`HEADROOM`]배 이상인가.
    /// 탐색 결과가 아직 없으면 판단하지 않는다(`None`).
    fn has_headroom(&self, j: usize, link: f64) -> Option<bool> {
        Some(self.wire_cap(j)? >= HEADROOM * link)
    }

    /// 칸 `j`의 압축 속도로 낼 수 있는 회선 바이트/초 (탐색 전이면 `None`).
    fn wire_cap(&self, j: usize) -> Option<f64> {
        self.probe.as_ref()?;
        Some(self.comp_speed(j) / self.ratio_est(j).max(1.0))
    }

    /// (v0.6.1, B) 칸 `j`의 문맥 보너스 추정.
    fn bonus_for(&self, j: usize) -> f64 {
        if self.bonus_seen.get(j).copied().unwrap_or(false) {
            return self.bonus[j];
        }
        if let Codec::XzStream(p) = self.ladder[j] {
            // 안 써 본 xz: 가장 센 zstd 스트림 칸(창 8 MiB)의 보너스를 사전 크기 비율만큼 빌린다. xz 1은 사전 1 MiB라
            // 청크 하나 정도만 기억해 문맥 이득이 작다 (샌드박스 실행 파일 묶음: zstd 19 보너스 1.10, xz 6 약 1.10,
            // xz 1 약 1.03 — 그대로 빌리면 xz 1을 과대평가해 실제로 xz 1로 갔다가 손해).
            let b19 = match self.ladder.iter().rposition(|c| matches!(c, Codec::ZstdStream(_))) {
                Some(k) => self.bonus_for(k),
                None => return 1.0,
            };
            // (v0.6.3, ③) 1보다 작으면 문맥이 아니라 **데이터가 재 본 것보다 덜 줄어드는 것**이라 xz도 똑같이 깎는다.
            // 전에는 xz 1이 1/8만 깎여, 덜 줄어드는 파일에서 xz 1만 좋아 보였다.
            if b19 < 1.0 {
                return b19;
            }
            return 1.0 + (b19 - 1.0) * (xz_dict_mib(p) / 8.0).min(1.0);
        }
        let Codec::ZstdStream(lj) = self.ladder[j] else { return 1.0 };
        // 써 본 스트림 칸 중 레벨이 가장 가까운 칸
        let near = (0..self.ladder.len())
            .filter(|&k| self.bonus_seen[k])
            .filter_map(|k| match self.ladder[k] {
                Codec::ZstdStream(lk) => Some((k, lk)),
                _ => None,
            })
            .min_by_key(|&(_, lk)| (lk - lj).abs());
        match near {
            Some((k, lk)) => {
                (self.bonus[k] * BONUS_PER_LEVEL.powi(lj - lk)).clamp(BONUS_RANGE.0, BONUS_RANGE.1)
            }
            None => 1.0,
        }
    }

    /// (v0.6.0, C28) 경로가 바뀌었을 때(중계 → 직통 등) 회선 추정을 그 경로의 기억 값·기본값으로 다시 시작한다.
    /// 앞 경로에서 잰 값은 다음 전송 기억에 섞지 않는다. 코덱도 바로 다시 고른다(레벨을 실제로 바꾸는 건 묶음 경계).
    pub fn rebase_link(&mut self, bytes_per_sec: f64, relay: bool) {
        self.relay = relay;
        self.link = bytes_per_sec.max(1.0);
        self.trusted.clear();
        self.pending = None;
        self.stats.path_changes += 1;
        self.move_to(self.best(self.link), "경로 바뀜");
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
            self.apply_peer_dec();
            self.note_probe();
            self.move_to(self.best(self.link), "재기 끝");
        }
    }

    /// (v0.7.3) 재기가 빗나갔으면 한 번만 `true`: 부른 작업자가 지금 청크로 다시 재서 [`Ctrl::reprobe`]에 넣는다.
    pub fn take_missed(&mut self) -> bool {
        std::mem::take(&mut self.missed)
    }

    /// (v0.7.3) 다시 잰 값으로 바꾼다. 배운 문맥 보너스는 옛 재기 값에 대한 배수라 같이 버린다.
    pub fn reprobe(&mut self, p: Probe) {
        if p.rat.len() != self.ladder.len() || self.probe.is_none() {
            return;
        }
        self.bonus.fill(1.0);
        self.bonus_seen.fill(false);
        self.pending = None;
        self.probe = Some(p);
        self.apply_peer_dec();
        self.note_probe();
        self.move_to(self.best(self.link), "다시 재기");
    }

    /// (v0.6.3, ⑤) 코덱 재기 결과 한 줄 (작업자 1개 압축 속도 · 압축률). 로그만 보고 고른 이유를 다시 계산하려고.
    fn note_probe(&mut self) {
        let Some(p) = self.probe.as_ref() else { return };
        let v: Vec<String> =
            self.ladder.iter().enumerate().map(|(j, c)| format!("{} {:.0} MB/s {:.2}배", c.label(), p.sp_c[j] / 1e6, p.rat[j])).collect();
        let line = format!("코덱 재기(작업자 1개, {}개 씀): {}", self.par, v.join(" · "));
        self.stats.log.push(line);
    }

    fn score(&self, j: usize, link: f64) -> f64 {
        let p = self.probe.as_ref().expect("probe");
        self.comp_speed(j).min(link * self.ratio_est(j)).min(p.sp_d[j] * self.par)
    }

    /// 칸 `j`의 압축률 추정. 스트림 코덱은 탐색 값 × 문맥 보너스.
    fn ratio_est(&self, j: usize) -> f64 {
        let p = self.probe.as_ref().expect("probe");
        if self.ladder[j].is_stream() { p.rat[j] * self.bonus_for(j) } else { p.rat[j] * self.data_penalty(j) }
    }

    /// (v0.6.3, ③) 스트림 칸들이 "재 본 것보다 덜 줄어든다"(보너스 < 1)고 배웠으면, 아직 안 써 본 lz4도 똑같이 깎는다.
    /// 안 그러면 덜 줄어드는 실행 파일에서 lz4만 재기 값 그대로라 1 Mbps에서도 lz4가 최선으로 보인다.
    fn data_penalty(&self, j: usize) -> f64 {
        if self.bonus_seen[j] {
            return 1.0;
        }
        let k = self.ladder.iter().rposition(|c| matches!(c, Codec::ZstdStream(_)));
        k.map_or(1.0, |k| self.bonus_for(k).min(1.0))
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
        // (v0.6.3, ③) LAN·직통: 바꾼 지 얼마 안 됐으면 그대로 둔다 — 바꿀 때마다 문맥이 끊겨 1.4~3.5% 손해다
        // (12/25 LAN 세트 2: v0.6.0 새 문맥 10~12번, v0.6.2 19~21번). 압축이 회선을 못 채우면 가벼운 쪽으로는 바로,
        // xz에서 나가는 문도 그대로.
        if self.hold > 0
            && !self.relay
            && !self.ladder[cur].is_xz()
            && !(cand < cur && self.wire_cap(cur).is_some_and(|w| w < self.link))
        {
            return cur;
        }
        // (v0.6.2) 시험 스위치 `P2PS_TEST_NO_FAST_SWITCH=1`이면 아래 두 "바로 바꾸기"(B)를 건너뛰고 v0.6.0처럼
        // 5%·두 번 연달아일 때만 바꾼다 — 같은 빌드로 켜고 끄며 LAN 시간을 비교하려고 (v1.7 §4.4, 세트 1 약 +2%).
        let fast = !test_no_fast_switch();
        // (v0.6.1) 지금 칸의 압축이 회선 추정을 못 채우면(압축이 병목) 가벼운 쪽으로는 5%·한 번이면 바꾼다.
        // 압축이 병목인 동안은 기다릴수록 손해 (샌드박스 10 Mbps 흉내 세트 2: 19에서 13으로 가는 데 약 6초).
        if fast
            && cand < cur
            && !self.ladder[cand].is_xz()
            && self.wire_cap(cur).is_some_and(|w| w < self.link)
            && self.score(cand, self.link) > self.score(cur, self.link) * LEVEL_GAIN
        {
            self.pending = None;
            return cand;
        }
        // (v0.6.1) xz에서 나가는 문은 바로 (설계 §5.3): 들어갈 때는 탐색·빌린 보너스로 추정했으니, 실제 압축률을 보고
        // 더 낫지 않다고 나오면 다음 묶음부터 zstd 스트림.
        if self.ladder[cur].is_xz() && !self.ladder[cand].is_xz() {
            self.pending = None;
            return cand;
        }
        // (v0.6.1, B) 더 센 레벨로 가는데 그 칸도 압축 여유가 넉넉하면(=회선이 병목이라 압축률이 곧 속도) 2%·한 번이면 바꾼다.
        // 문맥이 끊기는 손해(1.4~3.5%)는 한 번뿐이고, 회선 병목에서 압축률 차이는 남은 전송 내내 이득이다.
        if fast
            && cand > cur
            && !self.ladder[cand].is_xz()
            && self.has_headroom(cand, self.link) == Some(true)
            && self.score(cand, self.link) > self.score(cur, self.link) * HEAVIER_GAIN
        {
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
            if !self.xz_ok(j, link) {
                continue;
            }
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
        let jt = self.ladder.iter().position(|c| *c == tried);
        if let Some(j) = jt
            && self.probe.is_some()
            && tried != Codec::Raw
            && comp_secs > 0.0
            && orig > 0
        {
            // CPU가 느려지면(다른 프로그램, 절전) 모든 코덱 추정을 같은 비율로 낮춘다.
            let sp = self.probe.as_ref().map_or(1.0, |p| p.sp_c[j]);
            let f = ((orig as f64 / comp_secs) / sp).clamp(0.05, 4.0);
            self.cpu_f = 0.7 * self.cpu_f + 0.3 * f;
            // (v0.7.3) 안 줄어든 청크로는 배우지 않는다. 어느 코덱이든 안 줄어드는 데이터라 코덱을 견줄 근거가 안 되는데,
            // 배우면 지금 칸(대개 zstd)의 압축률만 깎여 뒤에 문서가 나와도 lz4가 나아 보였다.
            if compressed > 0 && worth_it(orig, compressed) {
                let got = orig as f64 / compressed as f64;
                let flat = self.probe.as_ref().is_some_and(|p| p.rat.iter().all(|r| *r < MISSED_BELOW));
                if flat && got >= MISSED_ABOVE && self.reprobes < REPROBE_MAX {
                    self.missed = true;
                    self.reprobes += 1;
                }
                if tried.is_stream() {
                    // 스트림 칸은 탐색 값을 그대로 두고 "문맥 보너스"를 배운다 (v0.6.1: 칸마다 따로, 안 써 본 칸은 레벨 차이로 추정).
                    let rat = self.probe.as_ref().map_or(1.0, |p| p.rat[j]);
                    let b = (got / rat.max(1e-9)).clamp(BONUS_RANGE.0, BONUS_RANGE.1);
                    let prev = self.bonus_for(j);
                    self.bonus[j] = 0.8 * prev + 0.2 * b;
                    self.bonus_seen[j] = true;
                } else if let Some(p) = self.probe.as_mut() {
                    p.rat[j] = 0.8 * p.rat[j] + 0.2 * got;
                    // 써 봤으니 이제 이 값이 진짜다 ([`Ctrl::data_penalty`]).
                    self.bonus_seen[j] = true;
                }
            }
        }
        self.win_chunks += 1;
        self.win_wire += wire as u64;
        self.wire_total += wire as u64;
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
            // (v0.6.1, A) 중계의 처음 1 MiB 동안은 회선 추정을 한 구간에 2배까지만 올린다. 중계 서버·대기열이 처음 몇백 KB를
            // 한꺼번에 받아 주면(버스트) QUIC 대역폭 추정·잰 속도가 수십 Mbps로 튀는데, 실제 중계는 약 1 Mbps다(12/25에는 약 0.39)
            // (샌드박스 버스트 4 Mbit 흉내에서 1.5 → 92 Mbps로 튀어 zstd 스트림 9로 내려감). 내리는 건 그대로 바로.
            // 그 뒤에는 v0.6.0처럼 (빠른 중계에서 2배씩 올리면 구간이 긴 큰 청크 세트가 압축 병목에 오래 묶임 — 10 Mbps 흉내 세트 2).
            //
            // 받는 쪽이 실제로 받은 속도(PROGRESS)를 알면 중계에서는 그걸 기준으로: 회선 추정은 그 2배까지만 올리고,
            // "압축 계산" 구간은 max(추정, 받은 속도 × 2). 보내는 쪽에서 잰 속도는 중계 서버·대기열이 받아 준 양이라
            // 착시일 수 있지만, 받는 쪽 속도는 진짜다. 정말 압축이 병목이면 받은 속도 = 압축 속도라 2배씩 따라 올라가고,
            // 착시면 진짜 회선(약 1 Mbps)의 2배에서 멈춘다 (v0.6.0처럼 추정 자체를 2배씩 불리지 않음).
            let seen = if self.relay { self.peer_rate } else { None };
            let early_relay = self.relay && seen.is_none() && self.wire_total <= RELAY_ILLUSION_BYTES;
            let up_cap = match seen {
                Some(s) => s * 2.0,
                None if early_relay => self.link * 2.0,
                None => f64::INFINITY,
            };
            match limit {
                Limit::Link => {
                    self.link = bw.unwrap_or(measured).min(up_cap).max(1.0);
                    self.note_trusted();
                    self.stats.win_link += 1;
                }
                Limit::Peer => {
                    // 받는 쪽이 느려서 기다린 것 → 회선 추정을 낮추지 않는다 (v0.5.0은 여기서 15 Mbps로 착각).
                    self.link = bw.unwrap_or(self.link.max(measured)).min(up_cap.max(self.link)).max(1.0);
                    self.note_trusted();
                    self.stats.win_peer += 1;
                }
                Limit::Compute => {
                    self.stats.win_compute += 1;
                    if let Some(s) = seen {
                        // (v0.6.1, A) 중계 + 받는 쪽 속도를 앎 → 받은 속도의 2배까지만 시험 (위 설명).
                        self.link = self.link.max(s * 2.0).min(LINK_CAP);
                        self.stats.win_compute_relay += 1;
                    } else if early_relay && self.has_headroom(self.lv, self.link) != Some(false) {
                        // (v0.6.1, A) 중계에서 안 기다린 구간은 착시(중계 서버가 처음 몇 MB를 빨리 받아 주거나, 상한 안이라
                        // QUIC에 바로 들어감)인 경우가 많다. 지금 칸이 회선 추정의 2배 넘게 압축할 수 있으면 회선 추정을
                        // 올리지 않는다. v0.6.0은 여기서 1.5 → 3 → 6 → 12 Mbps로 올라 zstd 스트림 13으로 내려갔다(중계 세트 1).
                        self.stats.win_compute_relay += 1;
                    } else {
                        // 중계 처음 1 MiB면 한 구간에 2배까지만 (버스트로 잰 속도가 수십 Mbps로 튀어도).
                        self.link = (self.link.max(measured) * 2.0).min(up_cap.max(self.link)).min(LINK_CAP);
                    }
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
            let next = self.settle(cand);
            // 시작 직후(회선 추정이 튀는 때)나 lz4에서 넘어올 때(끊길 문맥이 없음)는 붙잡지 않는다 — 93 Mbit 흉내 세트 1에서
            // 처음 0.1초에 고른 zstd 3을 0.4초 동안 붙잡아 느려졌다.
            let settled = self.trusted.len() >= HOLD_AFTER_WINDOWS;
            let broke = next != self.lv && self.ladder[next].is_stream() && self.pick().is_stream();
            self.hold = if broke && settled { HOLD_WINDOWS } else { self.hold.saturating_sub(1) };
            self.move_to(next, limit.label().unwrap_or("애매함"));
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
        if self.switches > SWITCH_LOG_MAX {
            st.log.push(format!("코덱 바꿈: 모두 {}번 (처음 {SWITCH_LOG_MAX}번만 적음)", self.switches));
        }
        if self.ladder.iter().any(|c| c.is_stream()) {
            st.stream = true;
            st.stream_bonus = Some(self.bonus_for(self.lv.min(self.ladder.len() - 1)));
        }
        st
    }

    /// (v0.6.2) x86 필터를 씌워 보낸 청크 하나.
    pub fn note_filter(&mut self) {
        self.stats.filter_chunks += 1;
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

    /// (v0.7.3) 코덱은 줄어드는 조각으로만 잰다. 하나도 안 줄면 고르게 세 개.
    #[test]
    fn samples_are_the_shrinking_ones() {
        let (t, n) = (text(PROBE_BYTES), noise(PROBE_BYTES));
        let mut v = vec![n.clone(); SCOUT_SPOTS];
        v[7] = t.clone();
        assert_eq!(pick_samples(v), vec![t.clone()], "열두 곳 중 하나만 문서");
        assert_eq!(pick_samples(vec![n.clone(); SCOUT_SPOTS]).len(), PROBE_SPOTS);
        assert_eq!(pick_samples(vec![t.clone(); SCOUT_SPOTS]).len(), PROBE_SPOTS);
        assert_eq!(pick_samples(vec![t.clone()]), vec![t]);
        assert!(pick_samples(vec![]).is_empty());
    }

    /// (v0.7.3) 떠본 곳이 모두 사진이었는데 문서가 나오면 다시 재서 lz4에 갇히지 않는다. 안 줄어든 청크는 가르치지 않는다.
    #[test]
    fn a_missed_probe_is_measured_again() {
        let caps = vec![CAP_LZ4.into(), CAP_ZSTD.into(), CAP_ZSTD_STREAM.into()];
        let ladder = ladder_for(Mode::Auto, &caps);
        let n = ladder.len();
        let sp_c = vec![2e9, 400e6, 200e6, 100e6, 60e6, 15e6, 3e6];
        let of = |rat: Vec<f64>| Probe { sp_c: sp_c.clone(), sp_d: vec![1e9; n], rat, millis: 1.0 };
        let mut c = Ctrl::new(Mode::Auto, ladder.clone(), 4, 9e6);
        c.set_probe(of(vec![1.0; n]));
        assert_eq!(c.pick(), Codec::Lz4, "재기로는 다 같아 보임");
        let mib = 1 << 20;
        for _ in 0..40 {
            c.observe(Codec::Lz4, Codec::Raw, mib, mib, mib, 0.001, 0.0, 0.1, || None);
        }
        assert!(!c.take_missed() && !c.bonus_seen.iter().any(|b| *b), "안 줄어든 청크로는 배우지 않음");
        c.observe(Codec::Lz4, Codec::Lz4, mib, mib / 3, mib / 3, 0.001, 0.0, 0.1, || None);
        assert!(c.take_missed());
        assert!(!c.take_missed(), "한 번만");
        c.reprobe(of(vec![3.0, 4.5, 5.0, 5.6, 6.0, 6.2, 6.6]));
        assert!(matches!(c.pick(), Codec::ZstdStream(l) if l >= 3), "{:?}", c.pick());
        c.observe(c.pick(), c.pick(), mib, mib / 6, mib / 6, 0.01, 0.0, 0.1, || None);
        assert!(!c.take_missed(), "제대로 잰 뒤에는 다시 안 잼");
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
        assert_eq!(s.len(), SCOUT_SPOTS);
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
        let mut e = StreamEnc::new(Codec::ZstdStream(9)).unwrap();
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
        let mut e = StreamEnc::new(Codec::ZstdStream(3)).unwrap();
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
        let mut e = StreamEnc::new(Codec::ZstdStream(19)).unwrap();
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
        let mut e = StreamEnc::new(Codec::ZstdStream(19)).unwrap();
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
        let mut e = StreamEnc::new(Codec::ZstdStream(6)).unwrap();
        let mut pieces: Vec<Vec<u8>> = t.chunks(150_000).map(|c| e.pack(c).unwrap()).collect();
        let mid = pieces[1].len() / 2;
        pieces[1][mid] ^= 0xFF;
        let mut d = StreamDec::new().unwrap();
        assert!(d.unpack(&pieces[0], 150_000).is_some());
        let second = d.unpack(&pieces[1], 150_000);
        assert!(second.as_deref() != Some(&t[150_000..300_000]), "깨진 조각은 원본이 안 나옴");
        // 새 문맥(레벨 변경과 같음)으로 다시 시작하면 다시 된다
        let mut e2 = StreamEnc::new(Codec::ZstdStream(9)).unwrap();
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
    fn context_bonus_is_learned_per_level() {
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
        assert!((c.bonus_for(j9) - 1.3).abs() < 0.02, "{}", c.bonus_for(j9));
        assert!((c.ratio_est(j9) / r9 - 1.3).abs() < 0.02);
        // (v0.6.1) 안 써 본 19는 9의 보너스 × 1.0095^10 (레벨이 높을수록 문맥을 더 잘 씀)
        let want19 = 1.3 * BONUS_PER_LEVEL.powi(10);
        assert!((c.ratio_est(j19) / r19 - want19).abs() < 0.02, "{} vs {want19}", c.ratio_est(j19) / r19);
        let st = c.stats();
        assert!(st.stream && st.stream_bonus.is_some());
        assert!(st.describe(None, true).contains("스트림 문맥"), "{}", st.describe(None, true));
    }

    /// (v0.6.1, A) 중계 세트 1(12/14 Windows 실측): 중계로 zstd 스트림 19에서 시작했는데 초반 "압축 계산" 구간이 오면
    /// v0.6.0은 회선 추정을 1.5 → 3 → 6 → 12 Mbps로 올려 스트림 13으로 내려갔다. 이제 압축 여유가 있으면 처음 1 MiB 동안은
    /// 올리지 않는다(그 뒤는 v0.6.0과 같음).
    #[test]
    fn relay_compute_windows_do_not_inflate_the_link() {
        let v06 = vec![CAP_LZ4.to_string(), CAP_ZSTD.to_string(), CAP_ZSTD_STREAM.to_string()];
        let mut c = Ctrl::new(Mode::Auto, ladder_for(Mode::Auto, &v06), 4, 1.5e6 / 8.0);
        c.par = 4.0;
        c.set_relay(true);
        c.set_probe(fake_probe());
        assert_eq!(c.pick(), Codec::ZstdStream(19));
        let relay_win = |c: &mut Ctrl, wait: f64| {
            std::thread::sleep(std::time::Duration::from_millis(60));
            feed(c, 8, 131_072, 17_000, 0.004, wait);
        };
        for _ in 0..3 {
            // 8청크 동안 거의 안 기다림(중계 서버가 버스트로 받아 줌) — 압축은 충분히 빠름. 구간당 회선 136 KB
            relay_win(&mut c, 0.0);
        }
        assert_eq!(c.pick(), Codec::ZstdStream(19), "중계에서는 그대로 19");
        assert!(c.link() < 2e6 / 8.0, "회선 추정을 올리지 않음: {}", c.link() * 8.0 / 1e6);
        let st = c.stats();
        assert!(st.win_compute == 3 && st.win_compute_relay == st.win_compute);
        assert!(st.describe(None, true).contains("중계 판단"), "{}", st.describe(None, true));
        // 중계 대기열이 버스트로 받아 준 "회선" 구간(8청크 × 17 KB를 60 ms에 ≈ 18 Mbps)도 한 번에 2배까지만
        let before = c.link();
        relay_win(&mut c, 0.05);
        assert!(c.link() <= before * 2.0 + 1.0, "{} → {}", before * 8.0 / 1e6, c.link() * 8.0 / 1e6);
        assert_eq!(c.pick(), Codec::ZstdStream(19));
        // 처음 1 MiB를 넘게 보낸 뒤의 "압축 계산"은 진짜(빠른 중계) → v0.6.0처럼 max(추정, 잰 속도) × 2
        while c.wire_total <= RELAY_ILLUSION_BYTES {
            relay_win(&mut c, 0.05);
        }
        let before = c.link();
        relay_win(&mut c, 0.0);
        assert!(c.link() >= before * 2.0 - 1.0, "{} → {}", before * 8.0 / 1e6, c.link() * 8.0 / 1e6);
        // 받는 쪽이 실제로 1 Mbps만 받고 있으면(PROGRESS) "압축 계산"이 아무리 이어져도 회선 추정은 2 Mbps에서 멈춘다
        let mut r = Ctrl::new(Mode::Auto, ladder_for(Mode::Auto, &v06), 4, 1.5e6 / 8.0);
        r.par = 4.0;
        r.set_relay(true);
        r.set_probe(fake_probe());
        r.note_peer_rate(Some(1e6 / 8.0));
        for _ in 0..12 {
            relay_win(&mut r, 0.0);
        }
        assert!((r.link() - 2e6 / 8.0).abs() < 1.0, "{}", r.link() * 8.0 / 1e6);
        assert_eq!(r.pick(), Codec::ZstdStream(19));
        // 받는 쪽 속도가 오르면(정말 압축이 병목인 빠른 중계) 그 2배를 따라 올라간다
        r.note_peer_rate(Some(20e6 / 8.0));
        relay_win(&mut r, 0.0);
        assert!((r.link() - 40e6 / 8.0).abs() < 1.0, "{}", r.link() * 8.0 / 1e6);
        // 같은 구간이 직통이면 지금처럼 회선 추정을 올린다 (LAN·직통에서 빠른 회선을 찾는 길)
        let mut d = Ctrl::new(Mode::Auto, ladder_for(Mode::Auto, &v06), 4, 1.5e6 / 8.0);
        d.par = 4.0;
        d.set_probe(fake_probe());
        for _ in 0..3 {
            std::thread::sleep(std::time::Duration::from_millis(60));
            feed(&mut d, 8, 131_072, 17_000, 0.004, 0.0);
        }
        assert!(d.link() > 10e6 / 8.0, "{}", d.link() * 8.0 / 1e6);
    }

    /// (v0.6.1, B) 회선이 병목이고 압축 여유가 있으면, 가벼운 레벨에서 더 센 레벨로 2%·한 번이면 돌아간다.
    #[test]
    fn heavier_stream_level_returns_when_the_link_is_the_limit() {
        let v06 = vec![CAP_LZ4.to_string(), CAP_ZSTD.to_string(), CAP_ZSTD_STREAM.to_string()];
        let mut c = Ctrl::new(Mode::Auto, ladder_for(Mode::Auto, &v06), 4, 1.5e6 / 8.0);
        c.par = 4.0;
        // 세트 1 실측 비슷하게: 청크마다 13 = 5.256, 19 = 5.523 (+5.1%), 압축은 충분히 빠름
        let mut p = fake_probe();
        p.rat = vec![2.5, 3.6, 4.6, 5.07, 5.21, 5.256, 5.523];
        p.sp_c = vec![640e6, 400e6, 200e6, 90e6, 50e6, 20e6, 6e6];
        c.set_probe(p);
        let j13 = c.ladder.iter().position(|x| *x == Codec::ZstdStream(13)).unwrap();
        let j19 = c.ladder.iter().position(|x| *x == Codec::ZstdStream(19)).unwrap();
        // v0.6.0처럼 13에 와 있고, 13의 문맥 보너스 1.28을 배움
        c.lv = j13;
        for _ in 0..20 {
            let comp = (131_072.0 / (5.256 * 1.282)) as usize;
            c.observe(Codec::ZstdStream(13), Codec::ZstdStream(13), 131_072, comp, comp, 0.002, 0.0, 0.0, || None);
        }
        c.link = 1e6 / 8.0;
        let cand = c.best(c.link);
        assert_eq!(cand, j19, "회선 1 Mbps면 19가 최선");
        assert_eq!(c.settle(cand), j19, "압축 여유가 있으니 한 번에 돌아감");
        // 반대로 회선이 100 Mbps가 되어 19의 압축이 회선을 못 채우면(압축이 병목) 가벼운 쪽으로 바로
        c.lv = j19;
        c.link = 100e6 / 8.0;
        let cand = c.best(c.link);
        assert!(cand < j19);
        assert_eq!(c.settle(cand), cand, "압축이 병목이면 내려가는 것도 한 번에");
    }

    /// 스트림 레벨끼리는 5% 넘게 낫고 두 판단 연달아일 때만 바꾼다. lz4 ↔ 스트림은 바로.
    #[test]
    fn stream_level_changes_are_rare() {
        let v06 = vec![CAP_LZ4.to_string(), CAP_ZSTD.to_string(), CAP_ZSTD_STREAM.to_string()];
        let mut c = Ctrl::new(Mode::Auto, ladder_for(Mode::Auto, &v06), 4, 1.5e6 / 8.0);
        c.par = 4.0;
        c.set_probe(fake_probe());
        assert_eq!(c.pick(), Codec::ZstdStream(19), "중계(1.5 Mbps)로 시작하면 처음부터 가장 센 칸");
        // 회선이 100 Mbps로 바뀜 → 19는 압축이 병목이라 가벼운 쪽으로 바로 (v0.6.1)
        c.link = 100e6 / 8.0;
        let cand = c.best(c.link);
        assert_ne!(c.ladder[cand], Codec::ZstdStream(19));
        assert_eq!(c.settle(cand), cand, "압축이 병목이면 바로");
        // 더 센 쪽인데 그 칸의 압축 여유가 2배가 안 되면 5%·두 번 (19: 3.7 MB/s × 4 ÷ 7 ≈ 2.1 MB/s < 2 × 1.25 MB/s)
        let mut p = fake_probe();
        p.rat = vec![3.5, 5.0, 5.3, 5.8, 6.0, 6.5, 7.0];
        c.set_probe(p);
        c.link = 10e6 / 8.0;
        c.lv = 4;
        c.pending = None;
        assert_eq!(c.settle(6), 4, "한 번은 기다림");
        assert_eq!(c.settle(6), 6, "두 번 연달아면 바꿈");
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
        c.rebase_link(1e9 / 8.0, false);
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

    // ───────── (v0.6.1) xz 스트림 · C10 ─────────

    #[test]
    fn xz_stream_roundtrip_context_and_limits() {
        let t = text(600_000);
        let mut e = StreamEnc::new(Codec::XzStream(6)).unwrap();
        assert_eq!(e.codec(), Codec::XzStream(6));
        let pieces: Vec<Vec<u8>> = t.chunks(150_000).map(|c| e.pack(c).unwrap()).collect();
        let mut d = StreamDec::for_id(ID_XZ_STREAM).unwrap();
        assert_eq!(d.id(), ID_XZ_STREAM);
        for (i, z) in pieces.iter().enumerate() {
            assert_eq!(d.unpack(z, 150_000).as_deref(), Some(&t[i * 150_000..(i + 1) * 150_000]), "조각 {i}");
        }
        // 문맥이 도움이 된다: 두 번째부터는 따로 압축한 것보다 작다
        let alone = Codec::XzStream(6).compress(&t[150_000..300_000]).len();
        assert!(pieces[1].len() < alone, "{} vs {alone}", pieces[1].len());
        // 원본 길이 ±1, 문맥 없이 뒤 조각만 → 실패
        assert_eq!(StreamDec::for_id(ID_XZ_STREAM).unwrap().unpack(&pieces[0], 150_001), None);
        assert_eq!(StreamDec::for_id(ID_XZ_STREAM).unwrap().unpack(&pieces[0], 149_999), None);
        assert_eq!(StreamDec::for_id(ID_XZ_STREAM).unwrap().unpack(&pieces[1], 150_000), None);
        // zstd 풀기 문맥으로는 못 푼다, 일반 decompress도 못 푼다
        assert_eq!(StreamDec::new().unwrap().unpack(&pieces[0], 150_000), None);
        assert_eq!(decompress(ID_XZ_STREAM, &pieces[0], 150_000), None);
        // 폭탄: 64 MiB 0 → 128 KiB만 원하면 실패
        let mut e = StreamEnc::new(Codec::XzStream(1)).unwrap();
        let bomb = e.pack(&vec![0u8; 64 << 20]).unwrap();
        assert!(bomb.len() < 100_000, "{}", bomb.len());
        assert_eq!(StreamDec::for_id(ID_XZ_STREAM).unwrap().unpack(&bomb, 128 * 1024), None);
        // 안 줄어드는 데이터: 그래도 길이 상한(원본 + 0.1% + 256) 안
        let mut x = 0x1234_5678u64;
        let noise: Vec<u8> = (0..131_072)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect();
        let mut e = StreamEnc::new(Codec::XzStream(6)).unwrap();
        let z = e.pack(&noise).unwrap();
        assert!(stream_len_ok(noise.len() as u64, z.len() as u64), "{}", z.len());
        assert_eq!(StreamDec::for_id(ID_XZ_STREAM).unwrap().unpack(&z, noise.len()).as_deref(), Some(&noise[..]));
        // 스트림 코덱이 아니면 만들지 않는다
        assert!(StreamEnc::new(Codec::Zstd(3)).is_err());
        assert!(StreamEnc::new(Codec::XzStream(10)).is_err());
        assert!(StreamDec::for_id(ID_ZSTD).is_none());
    }

    /// (v0.6.2) xz는 첫 조각 하나로만 재지만, 같은 조각의 zstd 19와 비교한 비율로 세 군데 값에 맞춘다
    /// (첫 조각이 잘 안 줄어드는 데이터 — 실행 파일 헤더 — 여도 xz를 낮게 치지 않음).
    #[test]
    fn xz_probe_ratio_is_calibrated_to_all_spots() {
        let mut x = 0x9e37_79b9u64;
        let mut hard: Vec<u8> = (0..65_536)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                (x % 16) as u8
            })
            .collect();
        hard.extend(text(65_536));
        let samples = vec![hard, text(131_072), text(131_072)];
        let p = probe(&samples, &PROBE_LADDER);
        let (k19, kx6) = (6, 8);
        assert_eq!((PROBE_LADDER[k19], PROBE_LADDER[kx6]), (Codec::Zstd(19), Codec::XzStream(6)));
        let only_first = samples[0].len() as f64 / Codec::XzStream(6).compress(&samples[0]).len() as f64;
        assert!(p.rat[kx6] > only_first * 1.3, "{} vs 첫 조각만 {only_first}", p.rat[kx6]);
        assert!(p.rat[kx6] > p.rat[k19] * 0.85, "xz 6 {} · zstd 19 {}", p.rat[kx6], p.rat[k19]);
    }

    #[test]
    fn xz_names_modes_and_ladders() {
        assert_eq!(Mode::parse("xz-stream:1"), Some(Mode::Fixed(Codec::XzStream(1))));
        assert_eq!(Mode::parse("xz-stream-6"), Some(Mode::Fixed(Codec::XzStream(6))));
        assert_eq!(Mode::parse("xz-stream"), Some(Mode::Fixed(Codec::XzStream(6))));
        assert_eq!(Mode::parse("xz-stream:10"), None);
        assert_eq!((Codec::XzStream(6).id(), Codec::XzStream(6).label()), (ID_XZ_STREAM, "xz 스트림 6".to_string()));
        assert!(Codec::XzStream(1).is_stream() && Codec::XzStream(1).is_xz() && !Codec::ZstdStream(19).is_xz());
        assert_eq!(Codec::XzStream(1).probe_twin(), Codec::XzStream(1));
        assert!(local_caps().contains(&CAP_XZ_STREAM.to_string()));
        let v061: Vec<String> = [CAP_LZ4, CAP_ZSTD, CAP_ZSTD_STREAM, CAP_XZ_STREAM].iter().map(|s| s.to_string()).collect();
        let v060: Vec<String> = [CAP_LZ4, CAP_ZSTD, CAP_ZSTD_STREAM].iter().map(|s| s.to_string()).collect();
        let dec: BTreeMap<String, u32> = [("xz".to_string(), 120u32), ("zstd".to_string(), 900)].into();
        let none = BTreeMap::new();
        assert_eq!(ladder_with_xz(Mode::Auto, &v061, &dec).len(), 9);
        assert_eq!(ladder_with_xz(Mode::Auto, &v061, &dec)[7..], XZ_LADDER);
        assert_eq!(ladder_with_xz(Mode::Auto, &v061, &none).len(), 7, "풀기 속도를 모르면 xz 없음");
        assert_eq!(ladder_with_xz(Mode::Auto, &v060, &dec).len(), 7, "v0.6.0 상대는 xz 없음");
        assert_eq!(ladder_for(Mode::Fixed(Codec::XzStream(6)), &v061), vec![Codec::XzStream(6)]);
        assert_eq!(ladder_for(Mode::Fixed(Codec::XzStream(6)), &v060), vec![], "xz를 못 푸는 상대에게 xz 고정은 원본");
        // 속도 재기 목록에서 xz 칸도 골라낸다
        let p = Probe {
            sp_c: (0..9).map(|i| i as f64).collect(),
            sp_d: vec![1.0; 9],
            rat: (0..9).map(|i| 10.0 + i as f64).collect(),
            millis: 1.0,
        };
        let sub = p.subset(&PROBE_LADDER, &ladder_with_xz(Mode::Auto, &v061, &dec));
        assert_eq!(sub.rat, vec![10.0, 11.0, 12.0, 13.0, 14.0, 15.0, 16.0, 17.0, 18.0]);
        let sub = p.subset(&PROBE_LADDER, &ladder_for(Mode::Fixed(Codec::XzStream(1)), &v061));
        assert_eq!(sub.rat, vec![17.0]);
    }

    #[test]
    fn dec_speeds_are_measured_once() {
        let d = dec_speeds();
        for k in ["lz4", "zstd", "xz"] {
            assert!(d.get(k).is_some_and(|v| *v > 0), "{k}: {d:?}");
        }
        assert!(d["zstd"] > d["xz"], "{d:?}");
        // lz4는 순수 Rust라 디버그 빌드에서는 xz(C)와 비슷하게 느려서 비교하지 않는다.
        assert!(cfg!(debug_assertions) || d["lz4"] > d["xz"], "{d:?}");
        assert_eq!(dec_speeds(), d, "한 번 재고 기억");
        assert!((1..=DEC_CORES_MAX).contains(&dec_cores()));
    }

    fn xz_probe() -> Probe {
        // 사다리: lz4, zstd 스트림 1·3·6·9·13·19, xz 스트림 1·6
        Probe {
            sp_c: vec![640e6, 600e6, 430e6, 200e6, 92e6, 30e6, 3.7e6, 20e6, 3.0e6],
            sp_d: vec![2800e6, 1900e6, 2000e6, 2000e6, 2000e6, 2000e6, 1900e6, 120e6, 130e6],
            rat: vec![3.5, 5.0, 5.3, 5.8, 6.4, 6.5, 6.6, 6.3, 7.4],
            millis: 1.0,
        }
    }

    /// (v0.6.1) xz 칸: 받는 쪽 풀기 속도를 알고 회선이 느리면 들어가고(5%·두 번), 받는 쪽이 느리면 안 들어간다.
    #[test]
    fn xz_needs_peer_dec_and_a_slow_link() {
        let v061: Vec<String> = [CAP_LZ4, CAP_ZSTD, CAP_ZSTD_STREAM, CAP_XZ_STREAM].iter().map(|s| s.to_string()).collect();
        let dec: BTreeMap<String, u32> = [("xz".to_string(), 120u32), ("zstd".to_string(), 1500), ("lz4".to_string(), 3000)].into();
        let ladder = ladder_with_xz(Mode::Auto, &v061, &dec);
        let jx6 = ladder.iter().position(|c| *c == Codec::XzStream(6)).unwrap();
        // 1) 풀기 속도를 모르면(set_peer_dec 없음) xz는 안 고른다
        let mut c = Ctrl::new(Mode::Auto, ladder.clone(), 4, 1.5e6 / 8.0);
        c.par = 4.0;
        assert_eq!(c.pick(), Codec::ZstdStream(19), "중계로 시작하면 zstd 스트림 19 (xz가 아니라)");
        c.set_probe(xz_probe());
        assert!(!c.ladder[c.best(c.link)].is_xz());
        // 2) 받는 쪽이 xz 120 MB/s × 4코어 → 1.5 Mbps면 xz 6이 최선, 5%·두 번 뒤에 바뀐다
        c.set_peer_dec(dec.clone(), 4);
        assert_eq!(c.best(c.link), jx6);
        c.lv = c.ladder.iter().position(|x| *x == Codec::ZstdStream(19)).unwrap();
        let cur = c.lv;
        assert_eq!(c.settle(jx6), cur, "한 번은 기다림 (빠른 길 없음)");
        assert_eq!(c.settle(jx6), jx6);
        assert!(c.stats().describe(None, true).contains("받는 쪽 xz 풀기 120 MB/s × 4코어"), "{}", c.stats().describe(None, true));
        // 안 써 본 xz 1은 사전이 작아(1 MiB) zstd 19 보너스를 1/8만 빌린다
        let (j19, jx1) = (cur, c.ladder.iter().position(|x| *x == Codec::XzStream(1)).unwrap());
        c.bonus[j19] = 1.4;
        c.bonus_seen[j19] = true;
        assert!((c.bonus_for(jx6) - 1.4).abs() < 1e-9 && (c.bonus_for(jx1) - 1.05).abs() < 1e-9);
        // xz 6으로 왔는데 실제로는 탐색(7.4배)보다 덜 줄면(× 0.8) → 다음 판단에서 바로 zstd 19로 (두 번 안 기다림)
        c.lv = jx6;
        for _ in 0..20 {
            let comp = (131_072.0 / (7.4 * 0.8)) as usize;
            c.observe(Codec::XzStream(6), Codec::XzStream(6), 131_072, comp, comp, 0.04, 0.0, 0.0, || None);
        }
        let cand = c.best(c.link);
        assert_eq!(cand, j19, "실제로 덜 줄면 zstd 19가 최선");
        assert_eq!(c.settle(cand), j19, "xz에서 나가는 건 바로");
        // 3) 받는 쪽 풀기가 느리면(xz 1 MB/s × 1코어 → 회선 바이트로 약 0.14 MB/s < 2 × 회선) xz 안 들어감
        let slow: BTreeMap<String, u32> = [("xz".to_string(), 1u32)].into();
        let mut d = Ctrl::new(Mode::Auto, ladder.clone(), 4, 1.5e6 / 8.0);
        d.par = 4.0;
        d.set_peer_dec(slow, 1);
        d.set_probe(xz_probe());
        assert!(!d.ladder[d.best(d.link)].is_xz());
        // 4) 빠른 회선(100 Mbps)이면 xz는 압축이 못 따라가서 안 고른다
        let mut f = Ctrl::new(Mode::Auto, ladder, 4, 100e6 / 8.0);
        f.par = 4.0;
        f.set_peer_dec(dec, 4);
        f.set_probe(xz_probe());
        assert!(!f.ladder[f.best(f.link)].is_xz());
    }

    /// 12/14 데스크톱 bench 값(세트 2 · 실행 파일)과 노트북 풀기 속도(37 MB/s × 12코어)로 만든 조절기.
    fn desktop(rat: [f64; 9], sp_mb: [f64; 9], mbps: f64, relay: bool) -> Ctrl {
        let caps: Vec<String> = [CAP_LZ4, CAP_ZSTD, CAP_ZSTD_STREAM, CAP_XZ_STREAM].iter().map(|s| s.to_string()).collect();
        let dec: BTreeMap<String, u32> = [("xz".to_string(), 37u32), ("zstd".to_string(), 700), ("lz4".to_string(), 1500)].into();
        let mut c = Ctrl::new(Mode::Auto, ladder_with_xz(Mode::Auto, &caps, &dec), 4, mbps * 1e6 / 8.0);
        c.par = 4.0;
        c.set_relay(relay);
        c.set_peer_dec(dec, 12);
        c.set_probe(Probe { sp_c: sp_mb.iter().map(|v| v * 1e6).collect(), sp_d: vec![1500e6; 9], rat: rat.to_vec(), millis: 1.0 });
        c
    }
    const TEXT: ([f64; 9], [f64; 9]) =
        ([3.59, 5.2, 5.65, 6.45, 6.68, 6.8, 7.52, 6.54, 7.78], [780.0, 480.0, 388.0, 110.0, 60.0, 16.0, 3.1, 37.0, 5.95]);
    const EXE: ([f64; 9], [f64; 9]) =
        ([1.75, 2.0, 2.1, 2.2, 2.25, 2.27, 2.39, 2.45, 2.55], [800.0, 450.0, 330.0, 95.0, 56.0, 19.0, 5.7, 17.5, 5.6]);

    /// (v0.6.3, ③) 12코어 PC의 LAN에서는 회선 추정이 잠깐 45~60으로 내려가도 xz로 안 들어가고, 중계·느린 직통에서는 들어간다.
    #[test]
    fn xz_stays_out_of_fast_links() {
        for (rat, sp) in [TEXT, EXE] {
            for bonus in [0.58, 0.8, 1.0, 1.3, 2.46] {
                let mut c = desktop(rat, sp, 95.0, false);
                let j9 = c.ladder.iter().position(|x| *x == Codec::ZstdStream(9)).unwrap();
                (c.bonus[j9], c.bonus_seen[j9]) = (bonus, true);
                c.trusted = [95.0, 92.0, 45.0, 90.0, 51.0].iter().map(|m| m * 1e6 / 8.0).collect();
                for now in [20.0, 45.0, 60.0, 75.0, 95.0, 110.0] {
                    let b = c.best(now * 1e6 / 8.0);
                    assert!(!c.ladder[b].is_xz(), "LAN(지금 추정 {now} Mbps, 보너스 {bonus})에서 {}", c.ladder[b].label());
                }
            }
            for (mbps, relay) in [(1.0, true), (0.4, true), (10.0, true), (10.0, false)] {
                let c = desktop(rat, sp, mbps, relay);
                assert_eq!(c.ladder[c.best(c.link)], Codec::XzStream(6), "{mbps} Mbps · 중계 {relay}");
            }
        }
    }

    /// (v0.6.3, ③) 덜 줄어드는 데이터(보너스 < 1)는 안 써 본 xz도 똑같이 깎고, 문맥 이득(> 1)은 사전 크기만큼만 빌린다.
    #[test]
    fn unseen_xz_shares_the_data_penalty() {
        let mut c = desktop(TEXT.0, TEXT.1, 10.0, false);
        let at = |c: &Ctrl, k: Codec| c.ladder.iter().position(|x| *x == k).unwrap();
        let (j19, x1, x6) = (at(&c, Codec::ZstdStream(19)), at(&c, Codec::XzStream(1)), at(&c, Codec::XzStream(6)));
        (c.bonus[j19], c.bonus_seen[j19]) = (0.6, true);
        assert!((c.bonus_for(x1) - 0.6).abs() < 1e-9 && (c.bonus_for(x6) - 0.6).abs() < 1e-9);
        c.bonus[j19] = 1.4;
        assert!((c.bonus_for(x1) - 1.05).abs() < 1e-9);
        // 덜 줄어드는 실행 파일을 중계로: lz4로 내려가지 않는다
        let mut e = desktop(EXE.0, EXE.1, 1.0, true);
        (e.bonus[j19], e.bonus_seen[j19]) = (0.58, true);
        assert_eq!(e.ladder[e.best(e.link)], Codec::XzStream(6));
    }

    /// (v0.6.3, ③) LAN에서는 스트림 레벨을 바꾼 뒤 세 구간은 그대로. 압축이 회선을 못 채우면 바로 내려간다. 중계는 예전 그대로.
    #[test]
    fn stream_level_holds_after_a_change() {
        let at = |c: &Ctrl, k: Codec| c.ladder.iter().position(|x| *x == k).unwrap();
        let mut c = desktop(TEXT.0, TEXT.1, 95.0, false);
        let (j3, j9, j19) = (at(&c, Codec::ZstdStream(3)), at(&c, Codec::ZstdStream(9)), at(&c, Codec::ZstdStream(19)));
        c.lv = j3;
        c.hold = HOLD_WINDOWS;
        assert_eq!(c.settle(j9), j3, "막 바꿨으면 그대로");
        c.hold = 0;
        assert_eq!(c.settle(j9), j9);
        c.lv = j19;
        c.hold = HOLD_WINDOWS;
        assert_eq!(c.settle(j9), j9, "zstd 19가 95 Mbps를 못 채움 → 바로");
        let mut r = desktop(TEXT.0, TEXT.1, 95.0, true);
        r.lv = j3;
        r.hold = HOLD_WINDOWS;
        assert_eq!(r.settle(j9), j9, "중계에는 적용하지 않음");
    }

    /// (v0.6.3, ⑤) 로그에 재기 결과와 바꾼 이유가 남고, 기록(JSON)에는 안 들어간다.
    #[test]
    fn codec_switches_are_logged() {
        let c = desktop(TEXT.0, TEXT.1, 1.0, true);
        let st = c.stats();
        assert!(st.log[0].contains("코덱 재기") && st.log[0].contains("xz 스트림 6 6 MB/s 7.78배"), "{:?}", st.log);
        assert!(st.log.iter().any(|l| l.contains("코덱 바꿈") && l.contains("→ xz 스트림 6 (재기 끝) · 회선 추정 1.0 Mbps")), "{:?}", st.log);
        assert!(!serde_json::to_string(&st).unwrap().contains("코덱 재기"));
    }
}
