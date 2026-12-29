//! 보내기(SP)·받기(RP) 흐름 (§9).
//!
//! ```text
//! SP                                   RP
//!  │ ── 제어 스트림(양방향, SP가 연다) ── │
//!  │ HELLO →                  ← HELLO   │
//!  │ OFFER →                            │
//!  │                          ← ACCEPT  │
//!  │ ══ 데이터 스트림 N개(단방향) ══     │
//!  │ CHUNK … (청크마다 BLAKE3)          │
//!  │                ← PROGRESS (250 ms) │  (v0.6.0, 보내는 쪽 caps `rx-progress`가 있을 때만)
//!  │ DONE(루트 해시) →                  │
//!  │                        ← VERIFIED  │
//! ```
//!
//! v0.6.0: 청크는 이어진 "묶음"으로 스트림에 나누고, 상대가 `zstd-stream`을 풀 수 있으면 스트림마다 zstd 문맥을 이어
//! 쓴다(설계 `claude/P2PS-stage2-design-v1.md` §3). 중계 경로에서는 처음 회선 추정을 낮게 잡고(C28) 날아가는 양을
//! 묶는다(C29). 보내는 쪽 진행률은 받는 쪽 PROGRESS 기준(C30).
//!
//! 부스 빌드 범위: 이어받기·NACK 재요청은 아직 없다. 해시가 틀린 청크가 있으면
//! VERIFIED(failed)로 알리고 임시 파일을 지운다. 받기가 오류·취소로 끝나도 임시 파일(`.p2ps-part`)을
//! 지운다(이어받기가 없으니 남겨 봐야 디스크만 차지한다).

use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use iroh::endpoint::Connection;
use tokio::sync::watch;
use tokio::task::JoinSet;

use crate::bcj;
use crate::chunk::{self, chunk_count, chunk_hash, chunk_len, root_hash};
use crate::compress::{self, Codec, Ctrl, Mode};
use crate::net::explain_close;
use crate::progress::{self, PlanItem};
pub use crate::progress::{Phase, Progress};
use crate::proto::{
    self, Accept, ChunkHeader, Done, ERR_FILE_CHANGED, ErrorMsg, FileEntry, FrameType, Hello, Offer, Verified,
};
use crate::{sanitize, testsw};

/// 데이터 스트림 개수 [제안]. 2단계 벤치로 다시 정한다 (§9.2).
pub const DEFAULT_DATA_STREAMS: u32 = 4;
const MAX_DATA_STREAMS: u32 = 16;

/// 보낼 파일 하나.
#[derive(Debug, Clone)]
pub struct LocalFile {
    pub path: PathBuf,
    pub entry: FileEntry,
}

/// 파일 하나의 결과.
#[derive(Debug, Clone)]
pub struct FileResult {
    pub rel_path: String,
    pub size: u64,
    pub root_hash: [u8; 32],
    pub ok: bool,
    /// RP: 저장된 위치.
    pub saved_as: Option<PathBuf>,
    pub failed_chunks: Vec<u64>,
}

/// 전송 결과.
#[derive(Debug, Clone, Default)]
pub struct Report {
    pub files: Vec<FileResult>,
    /// 데이터를 주고받은 바이트 수 (수락된 파일 합계).
    pub bytes: u64,
    /// 데이터 시간.
    /// - SP: ACCEPT를 받은 때부터 받는 쪽 VERIFIED를 모두 받을 때까지 (**실제로 도착·확인된 시간**, v0.1.2~).
    ///   v0.1.1까지는 마지막 청크를 스트림에 넘긴 때까지라 느린 경로에서 과대였다(실측 L8).
    /// - RP: ACCEPT를 보낸 때부터 마지막 청크를 받아 쓴 때까지.
    pub data_elapsed: Duration,
    pub peer_app: String,
    /// 상대가 HELLO로 알려 준 별명 (정리한 뒤, 없으면 빈 문자열).
    pub peer_name: String,
    pub declined: bool,
    /// 압축 요약 (v0.5.0~). 보내는 쪽: 압축 설정이 켜져 있으면 항상(상대가 지원 안 하면 `negotiated = false`).
    /// 받는 쪽: 압축된 청크를 하나라도 받았을 때만.
    pub compress: Option<compress::Stats>,
    /// RP: 데이터를 다 받은 뒤 파일을 마무리(디스크 저장 확정·이름 바꾸기)하는 데 걸린 시간 (v0.5.1).
    pub finish_elapsed: Option<Duration>,
    /// RP: 임시 파일 준비·마무리의 단계별 시간 (v0.5.2).
    pub steps: Option<RecvSteps>,
    /// SP: ACCEPT를 받은 때부터 마지막 청크를 QUIC에 넘길 때까지 (v0.5.3). 나머지는 받는 쪽 저장을 기다린 시간.
    pub send_phase: Option<Duration>,
    /// SP: 보내는 쪽 단계별 시간 (v0.5.3).
    pub send_steps: Option<SendSteps>,
    /// RP: "완료" 뒤로 미룬 2단계 닫기 (v0.5.5, "끝에서 한꺼번에"만). 결과를 보여 준 다음 `start()`로 시작하고,
    /// `wait()`가 끝났을 때 로그 한 줄을 돌려준다. 아무도 시작하지 않고 버려지면 그 자리에서 닫는다.
    pub closing: Closing,
}

/// 받은 파일 마무리 방식 (v0.5.3). 앱 "전송 방식" 탭·CLI `--finish`에서 고른다.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FinishMode {
    /// 끝에서 한꺼번에 (v0.5.3 기본): 받는 동안 임시 파일을 닫지 않고(Windows 백신 내용 검사는 닫을 때 걸린다),
    /// DONE·루트 해시 확인 뒤 **열어 둔 핸들로 이름을 바꾼 다음** 닫는다. 내용 검사는 "완료" 뒤 백그라운드에서 돈다.
    /// v0.5.4: 두 단계 — ① 모든 파일의 이름을 먼저 바꾸고(VERIFIED) ② 그다음 핸들을 한꺼번에 닫는다.
    /// v0.5.3은 파일마다 [이름 바꾸기 → 닫기]를 섞어 해서, 먼저 닫힌 파일의 검사가 남은 이름 바꾸기와 CPU를 다퉜다.
    /// 파일이 `END_MODE_MAX_FILES`(2,000개)보다 많으면 그 전송은 "받는 즉시"로 바꾼다.
    #[default]
    End,
    /// 받는 즉시 (v0.5.2): 파일을 다 받으면 바로 닫고(내용 검사가 받는 동안 돎), 끝에서 이름만 바꾼다.
    Early,
}

impl FinishMode {
    pub fn label(self) -> &'static str {
        match self {
            FinishMode::End => "끝에서 한꺼번에",
            FinishMode::Early => "받는 즉시",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "end" => Some(FinishMode::End),
            "early" => Some(FinishMode::Early),
            _ => None,
        }
    }
}

/// 출처 표시(Mark-of-the-Web)를 언제 붙일지 (v0.5.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MotwWhen {
    /// 임시 파일을 만들 때 (v0.5.3 기본): 파일이 처음부터 표시를 달고 있다. 데이터와 겹쳐 작업자 2개가 붙인다.
    #[default]
    Create,
    /// 파일을 다 받았을 때 (v0.5.2).
    Done,
}

impl MotwWhen {
    pub fn label(self) -> &'static str {
        match self {
            MotwWhen::Create => "만들 때",
            MotwWhen::Done => "다 받았을 때",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "create" => Some(MotwWhen::Create),
            "done" => Some(MotwWhen::Done),
            _ => None,
        }
    }
}

static FINISH_MODE: AtomicU8 = AtomicU8::new(0);
static MOTW_WHEN: AtomicU8 = AtomicU8::new(0);

/// 받은 파일 마무리 방식을 정한다 (다음 받기부터).
pub fn set_finish_mode(m: FinishMode) {
    FINISH_MODE.store(if m == FinishMode::Early { 1 } else { 0 }, Ordering::Relaxed);
}

pub fn finish_mode() -> FinishMode {
    if FINISH_MODE.load(Ordering::Relaxed) == 1 { FinishMode::Early } else { FinishMode::End }
}

/// 출처 표시 시점을 정한다 (다음 받기부터).
pub fn set_motw_when(m: MotwWhen) {
    MOTW_WHEN.store(if m == MotwWhen::Done { 1 } else { 0 }, Ordering::Relaxed);
}

pub fn motw_when() -> MotwWhen {
    if MOTW_WHEN.load(Ordering::Relaxed) == 1 { MotwWhen::Done } else { MotwWhen::Create }
}

/// 받는 쪽 단계별 시간 (v0.5.2~). "합계"는 여러 파일을 겹쳐서 처리한 시간을 더한 값이라 벽시계 시간보다 클 수 있다.
#[derive(Debug, Clone, Default)]
pub struct RecvSteps {
    pub files: usize,
    /// 이번 받기의 마무리 방식·출처 표시 시점 (v0.5.3).
    pub finish: FinishMode,
    pub motw_when: MotwWhen,
    /// "끝에서 한꺼번에"로 설정했지만 파일이 너무 많아 이번만 "받는 즉시"로 바꿨는지 (v0.5.4).
    pub auto_early: bool,
    /// 임시 파일 준비 전체 (ACCEPT 뒤 백그라운드, 데이터 받기와 겹침).
    pub prep_wall: Duration,
    /// 임시 파일 만들기 합계 / 크기 정하기(`set_len`) 합계.
    pub prep_create: Duration,
    pub prep_size: Duration,
    /// 이름 바꾸기용 핸들 열기 합계 (v0.5.3, Windows "받는 즉시" 방식만).
    pub prep_renamer: Duration,
    /// 만들 때 출처 표시를 붙인 파일 수와 합계 (v0.5.3).
    pub create_motw_files: usize,
    pub create_motw: Duration,
    /// 받는 중에 미리 마무리한 파일 수와 단계별 합계: 저장 확정(fsync)·출처 표시(MOTW)·닫기.
    /// "끝에서 한꺼번에"는 닫지 않으므로 닫기가 0이다.
    pub early_files: usize,
    pub early_sync: Duration,
    pub early_motw: Duration,
    pub early_close: Duration,
    /// 끝에서 기다림 (v0.5.4에서 둘로 나눔 — v0.5.3의 "끝에서 기다림"은 둘이 섞여 마무리 전체와 거의 같은 값이었다):
    /// - `fin_early_last`: 데이터가 끝난 뒤 받는 중 작업(저장 확정 등)이 마지막 파일까지 끝난 시각 (벽시계).
    /// - `fin_early_wait`: 파일마다 자리를 얻은 뒤 받는 중 작업을 기다린 시간 합계.
    /// - `fin_seat`: 동시 마무리 자리(8개)를 기다린 시간 — v0.5.5부터 **가장 오래 기다린 파일**의 값(합계는 289개를 다 더해 39초처럼 커 보였다).
    pub fin_early_last: Duration,
    pub fin_early_wait: Duration,
    pub fin_seat: Duration,
    /// 이름 바꾸기 합계.
    pub fin_rename: Duration,
    /// 이름 바꾸기 단계 전체 (마무리 시작 → 마지막 VERIFIED, 벽시계, v0.5.4).
    pub fin_rename_wall: Duration,
    /// 끝에서 닫은 파일 수와 합계. "끝에서 한꺼번에"는 v0.5.4부터 이름을 **모두** 바꾼 뒤 한꺼번에 닫는다.
    pub fin_close_files: usize,
    pub fin_close: Duration,
    /// 한꺼번에 닫기 단계 전체 (벽시계, v0.5.4 "끝에서 한꺼번에"만).
    pub fin_close_wall: Duration,
    /// 2단계 닫기를 "완료" 뒤로 미뤘는지 (v0.5.5). 그러면 이 결과에는 닫기 시간이 없고,
    /// 닫기가 끝난 뒤 `Closing::wait`가 따로 한 줄을 돌려준다.
    pub close_deferred: usize,
    /// 미리 못 해서 끝에서 한 파일 수와 단계별 합계.
    pub late_files: usize,
    pub late_sync: Duration,
    pub late_motw: Duration,
}

impl RecvSteps {
    /// `단계별 시간(끝에서 한꺼번에 · 출처 표시 만들 때): 임시 파일 준비 289개 0.24초(…) · 출처 표시 289개 … · 받는 중 저장 확정 289개 … · 끝에서 기다림 … · 이름 바꾸기 …(합계) · 닫기 …`
    pub fn text(&self) -> String {
        let s = |d: Duration| format!("{:.2}", d.as_secs_f64());
        let per_ms = |d: Duration, n: usize| if n == 0 { 0.0 } else { d.as_secs_f64() * 1000.0 / n as f64 };
        let renamer = if self.prep_renamer.is_zero() { String::new() } else { format!(" · 이름 바꾸기용 핸들 {}", s(self.prep_renamer)) };
        let mut parts = vec![format!(
            "임시 파일 준비 {}개 {}초(만들기 {} · 크기 정하기 {}{renamer}, 받으면서)",
            self.files,
            s(self.prep_wall),
            s(self.prep_create),
            s(self.prep_size)
        )];
        if self.create_motw_files > 0 {
            parts.push(format!("출처 표시 {}개 {}초(합계, 만들 때)", self.create_motw_files, s(self.create_motw)));
        }
        if self.early_files > 0 {
            match self.finish {
                FinishMode::Early => parts.push(format!(
                    "받는 중 미리 마무리 {}개: 저장 확정 {} · 출처 표시 {} · 닫기 {}초(합계, 닫기 파일당 {:.1} ms)",
                    self.early_files,
                    s(self.early_sync),
                    s(self.early_motw),
                    s(self.early_close),
                    per_ms(self.early_close, self.early_files)
                )),
                FinishMode::End => {
                    let motw = if self.early_motw.is_zero() { String::new() } else { format!(" · 출처 표시 {}", s(self.early_motw)) };
                    parts.push(format!("받는 중 저장 확정 {}개 {}초{motw}(합계)", self.early_files, s(self.early_sync)));
                }
            }
        }
        parts.push(format!(
            "끝에서 기다림: 받는 중 작업 {}초(마지막 파일까지) · 자리 최대 {}초",
            s(self.fin_early_last),
            s(self.fin_seat)
        ));
        if self.late_files > 0 || !self.late_motw.is_zero() {
            parts.push(format!(
                "끝에서 마무리 {}개: 저장 확정 {} · 출처 표시 {}초(합계)",
                self.late_files,
                s(self.late_sync),
                s(self.late_motw)
            ));
        }
        match self.finish {
            // v0.5.4 두 단계: ① 이름 바꾸기(아무것도 안 닫음) → ② 한꺼번에 닫기
            FinishMode::End => {
                parts.push(format!("1단계 이름 바꾸기 {}초(이름 바꾸기 합계 {}초)", s(self.fin_rename_wall), s(self.fin_rename)));
                if self.close_deferred > 0 {
                    parts.push(format!("2단계 한꺼번에 닫기 {}개: \"완료\" 뒤에", self.close_deferred));
                } else if self.fin_close_files > 0 {
                    parts.push(format!(
                        "2단계 한꺼번에 닫기 {}개 {}초(합계 {}초, 파일당 {:.1} ms)",
                        self.fin_close_files,
                        s(self.fin_close_wall),
                        s(self.fin_close),
                        per_ms(self.fin_close, self.fin_close_files)
                    ));
                }
            }
            FinishMode::Early => {
                parts.push(format!("이름 바꾸기 {}초(합계)", s(self.fin_rename)));
                if self.fin_close_files > 0 {
                    parts.push(format!(
                        "닫기 {}개 {}초(합계, 이름 바꾼 뒤, 파일당 {:.1} ms)",
                        self.fin_close_files,
                        s(self.fin_close),
                        per_ms(self.fin_close, self.fin_close_files)
                    ));
                }
            }
        }
        let mode = if self.auto_early {
            format!("{} — 파일이 {}개 넘어 자동", self.finish.label(), END_MODE_MAX_FILES)
        } else {
            self.finish.label().to_string()
        };
        format!("단계별 시간({mode} · 출처 표시 {}): {}", self.motw_when.label(), parts.join(" · "))
    }
}

/// 보내는 쪽 단계별 시간 (v0.5.3). 작업자(데이터 스트림)들이 겹쳐서 쓴 시간의 합계.
#[derive(Debug, Clone, Default)]
pub struct SendSteps {
    pub workers: u32,
    pub chunks: u64,
    /// 파일 열기·읽기 합계.
    pub read: Duration,
    pub hash: Duration,
    pub compress: Duration,
    /// QUIC에 넘기며 기다린 시간 합계 (속도 상한 대기 포함).
    pub wait: Duration,
}

impl SendSteps {
    /// `보내는 쪽 단계별 시간: 파일 읽기 0.80초 · 해시 0.05 · 압축 1.20 · 보내기 대기 3.10초(합계, 작업자 4개 · 청크 289개)`
    pub fn text(&self) -> String {
        let s = |d: Duration| format!("{:.2}", d.as_secs_f64());
        format!(
            "보내는 쪽 단계별 시간: 파일 읽기 {}초 · 해시 {} · 압축 {} · 보내기 대기 {}초(합계, 작업자 {}개 · 청크 {}개)",
            s(self.read),
            s(self.hash),
            s(self.compress),
            s(self.wait),
            self.workers,
            self.chunks
        )
    }
}

#[derive(Default)]
struct SendClock {
    read: AtomicU64,
    hash: AtomicU64,
    compress: AtomicU64,
    wait: AtomicU64,
    chunks: AtomicU64,
}

impl SendClock {
    fn steps(&self, workers: u32) -> SendSteps {
        SendSteps {
            workers,
            chunks: self.chunks.load(Ordering::Relaxed),
            read: StepClock::get(&self.read),
            hash: StepClock::get(&self.hash),
            compress: StepClock::get(&self.compress),
            wait: StepClock::get(&self.wait),
        }
    }
}

impl Report {
    /// `마무리(저장 확정·이름 바꾸기): 파일 289개 · 0.42초` (받는 쪽만).
    pub fn finish_text(&self) -> Option<String> {
        let t = self.finish_elapsed?;
        Some(format!("마무리(저장 확정·이름 바꾸기): 파일 {}개 · {:.2}초", self.files.len(), t.as_secs_f64()))
    }

    /// 단계별 시간 한 줄: 받는 쪽(v0.5.2) 또는 보내는 쪽(v0.5.3).
    pub fn steps_text(&self) -> Option<String> {
        self.steps.as_ref().map(RecvSteps::text).or_else(|| self.send_steps.as_ref().map(SendSteps::text))
    }

    pub fn all_ok(&self) -> bool {
        !self.declined && self.files.iter().all(|f| f.ok)
    }

    /// 화면·기록·로그에 보여 줄 걸린 시간 (v0.5.3): 두 PC 모두 **파일이 저장되고 확인될 때까지**.
    /// - SP: ACCEPT를 받은 때부터 받는 쪽 VERIFIED를 모두 받을 때까지 (= `data_elapsed`).
    /// - RP: ACCEPT를 보낸 때부터 마무리(저장 확정·이름 바꾸기·VERIFIED)까지 (= 데이터 + 마무리).
    ///   v0.5.2까지 받는 쪽 화면은 데이터만 쟀다(완료 화면은 마무리 뒤에 떴는데 숫자에는 빠짐).
    ///
    /// Windows 백신의 내용 검사는 "끝에서 한꺼번에"면 이 시간 뒤에 돈다(파일은 이미 저장돼 있고, 열면 그 파일 검사만 기다린다).
    pub fn elapsed(&self) -> Duration {
        self.data_elapsed + self.finish_elapsed.unwrap_or_default()
    }

    /// 걸린 시간을 둘로 나눈 것 (v0.5.3): 받는 쪽 (데이터 받기, 저장), 보내는 쪽 (데이터 보내기, 나머지).
    /// 보내는 쪽의 "데이터 보내기"는 마지막 청크를 QUIC에 **넘긴** 때까지라, 나머지에는 아직 날아가는 중이거나
    /// 다시 보내는 데이터가 도착하는 시간과 받는 쪽 저장이 섞여 있다(12/13 실측: 받는 쪽 실제 저장보다 크게 나옴).
    /// 그래서 v0.5.4부터 이름을 "도착·받는 쪽 저장"으로 바꿨다.
    pub fn breakdown(&self) -> Option<(Duration, Duration)> {
        if let Some(f) = self.finish_elapsed {
            return Some((self.data_elapsed, f));
        }
        let s = self.send_phase?;
        Some((s.min(self.data_elapsed), self.data_elapsed.saturating_sub(s)))
    }

    /// `데이터 받기 1.10초 · 저장 0.12초` / `데이터 보내기 1.05초 · 도착·받는 쪽 저장 0.20초`
    pub fn breakdown_text(&self) -> Option<String> {
        let (a, b) = self.breakdown()?;
        Some(if self.finish_elapsed.is_some() {
            format!("데이터 받기 {:.2}초 · 저장 {:.2}초", a.as_secs_f64(), b.as_secs_f64())
        } else {
            format!("데이터 보내기 {:.2}초 · 도착·받는 쪽 저장 {:.2}초", a.as_secs_f64(), b.as_secs_f64())
        })
    }

    /// MB/s (10^6 바이트 기준), 걸린 시간(`elapsed`) 기준.
    pub fn mb_per_s(&self) -> f64 {
        let s = self.elapsed().as_secs_f64();
        if s <= 0.0 { 0.0 } else { self.bytes as f64 / s / 1e6 }
    }
    /// 속도 숫자를 보여 줄 만한 크기·시간인지.
    pub fn speed_meaningful(&self) -> bool {
        crate::progress::speed_is_meaningful(self.bytes, self.elapsed())
    }
}

/// 이 프로그램이 HELLO로 알리는 앱 이름과 별명. 데스크톱 앱이 시작할 때·별명을 바꿀 때 정한다.
/// 보내는 속도 상한(바이트/초). 0이면 제한 없음. 전송 중에 바꿔도 다음 청크부터 바로 적용된다.
static RATE_LIMIT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// 보내는 속도 상한 (양보 모드). 혼잡 제어는 건드리지 않고, 앱이 QUIC에 넘기는 속도만 늦춘다 (D4).
pub fn set_rate_limit(bytes_per_sec: u64) {
    RATE_LIMIT.store(bytes_per_sec, Ordering::Relaxed);
}

pub fn rate_limit() -> u64 {
    RATE_LIMIT.load(Ordering::Relaxed)
}

/// 데이터 스트림 여러 개가 같이 쓰는 속도 조절기. 다음에 보내도 되는 시각을 하나 두고 차례로 미룬다.
#[derive(Default)]
pub struct Pacer {
    next: Mutex<Option<Instant>>,
}

impl Pacer {
    /// `len` 바이트를 보내기 전에 부른다. 상한이 없으면 바로 돌아온다.
    pub async fn wait(&self, len: u64) {
        let limit = rate_limit();
        if limit == 0 {
            *self.next.lock().expect("pacer") = None;
            return;
        }
        let cost = Duration::from_secs_f64(len as f64 / limit as f64);
        let start = {
            let mut next = self.next.lock().expect("pacer");
            let now = Instant::now();
            // 오래 쉬었으면 그동안 쌓인 몫은 버린다(한꺼번에 몰아 보내지 않게).
            let start = match *next {
                Some(n) if n > now => n,
                _ => now,
            };
            *next = Some(start + cost);
            start
        };
        let now = Instant::now();
        if start > now {
            tokio::time::sleep(start - now).await;
        }
    }
}

static LOCAL_IDENTITY: std::sync::RwLock<(String, String)> = std::sync::RwLock::new((String::new(), String::new()));

/// HELLO에 넣을 앱 이름(`p2ps-desktop` 등)과 별명을 정한다. 정하지 않으면 `p2ps-cli`, 별명 없음.
pub fn set_local_identity(app: &str, name: &str) {
    *LOCAL_IDENTITY.write().expect("identity lock") = (app.to_string(), sanitize::sanitize_display_name(name));
}

static LOCAL_LOOK: std::sync::RwLock<String> = std::sync::RwLock::new(String::new());

/// (v0.7.1) HELLO에 넣을 그림·색. 정하지 않으면(CLI) 보내지 않는다.
pub fn set_local_look(look: &str) {
    *LOCAL_LOOK.write().expect("look lock") = look.to_string();
}

type PeerLook = Box<dyn Fn(iroh::EndpointId, &str) + Send + Sync>;
static ON_PEER_LOOK: std::sync::OnceLock<PeerLook> = std::sync::OnceLock::new();

/// (v0.7.1) 상대의 HELLO에 그림·색이 있으면 부를 함수. 한 번만 정한다. 상대가 보낸 글자 그대로이므로 받는 쪽이 정리한다.
pub fn on_peer_look(f: impl Fn(iroh::EndpointId, &str) + Send + Sync + 'static) {
    let _ = ON_PEER_LOOK.set(Box::new(f));
}

fn tell_look(conn: &Connection, peer: &Hello) {
    // 길이는 여기서 자른다: 뜻을 모르는 긴 글을 앱까지 넘기지 않는다.
    if let Some(f) = ON_PEER_LOOK.get() && !peer.look.is_empty() && peer.look.len() <= 40 {
        f(conn.remote_id(), &peer.look);
    }
}

fn hello() -> Hello {
    let (app, name) = LOCAL_IDENTITY.read().expect("identity lock").clone();
    let app = if app.is_empty() { "p2ps-cli".to_string() } else { app };
    // rx-progress(v0.6.0)는 압축 설정과 상관없이 늘 넣는다 — 옛 버전은 모르는 caps를 무시한다.
    let mut caps = compress::local_caps();
    caps.push(proto::CAP_RX_PROGRESS.to_string());
    Hello { minor: crate::PROTOCOL_MINOR, caps, app: format!("{app} {}", crate::VERSION), name, look: LOCAL_LOOK.read().expect("look lock").clone(), ..Default::default() }
}

/// (v0.6.1, C10) 받는 쪽 HELLO: 압축을 받을 수 있으면 풀기 속도·코어 수를 같이 알린다 (보통 미리 재 둠 — [`prewarm_receive`]).
async fn hello_rx() -> Hello {
    let mut h = hello();
    if !h.caps.iter().any(|c| c == compress::CAP_XZ_STREAM) {
        return h;
    }
    if let Ok(dec) = tokio::task::spawn_blocking(compress::dec_speeds).await {
        h.dec = dec;
        h.cores = compress::dec_cores();
    }
    h
}

/// 받기를 기다리기 시작할 때 부른다: 풀기 속도(C10)를 뒤에서 미리 잰다.
pub fn prewarm_receive() {
    if compress::mode() != Mode::Off {
        compress::prewarm_dec();
    }
}

/// 상대 앱 종류: `"desktop"` / `"cli"` / `"unknown"`.
pub fn peer_kind(app: &str) -> &'static str {
    if app.starts_with("p2ps-desktop") {
        "desktop"
    } else if app.starts_with("p2ps-cli") {
        "cli"
    } else {
        "unknown"
    }
}

fn mtime_ns(meta: &std::fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

/// 보낼 파일 목록을 만든다. 폴더는 아직 지원하지 않는다(부스 빌드).
pub fn prepare_files(paths: &[PathBuf]) -> Result<Vec<LocalFile>> {
    ensure!(!paths.is_empty(), "보낼 파일을 하나 이상 지정해 주세요");
    let mut out = Vec::new();
    for (i, p) in paths.iter().enumerate() {
        let meta = std::fs::metadata(p).with_context(|| format!("파일이 없어요. 옮기거나 지웠는지 확인해 주세요: {}", p.display()))?;
        if meta.is_dir() {
            bail!("폴더는 보낼 수 없어요. 압축해서 보내 주세요: {}", p.display());
        }
        let name = p
            .file_name()
            .and_then(|n| n.to_str())
            .with_context(|| format!("파일 이름을 UTF-8로 읽을 수 없어요: {}", p.display()))?
            .to_string();
        let size = meta.len();
        out.push(LocalFile {
            path: p.clone(),
            entry: FileEntry {
                file_id: i as u32,
                rel_path: name,
                size,
                mtime_ns: mtime_ns(&meta),
                chunk_size: chunk::chunk_size(size),
                est: 0,
            },
        });
    }
    Ok(out)
}

fn random_id() -> [u8; 16] {
    let k = iroh::SecretKey::generate().to_bytes();
    k[..16].try_into().expect("16 bytes")
}

/// 전송 중 오류가 났을 때, 곧 도착할 **연결 종료 이유**(상대의 Ctrl+C·거절·오류)가 있으면 그걸로 설명한다.
///
/// 상대가 그만두면 스트림 오류(`sending stopped by peer: error 0` 등)가 종료 이유보다 먼저 도착하는 경우가 있어서,
/// 잠깐(0.7초) 기다려 본다. 연결과 무관한 오류(파일 읽기 등)는 그대로 돌려준다.
async fn explain_failure(conn: &Connection, err: anyhow::Error) -> anyhow::Error {
    let reason = match conn.close_reason() {
        Some(r) => Some(r),
        None => tokio::time::timeout(Duration::from_millis(700), conn.closed()).await.ok(),
    };
    match reason {
        Some(r) => anyhow::anyhow!(explain_close(&r)),
        None => err,
    }
}

/// SP: 승인된 연결로 파일을 보낸다.
pub async fn send(conn: &Connection, files: Arc<Vec<LocalFile>>, progress: Arc<Progress>) -> Result<Report> {
    match send_inner(conn, files, progress).await {
        Ok(r) => Ok(r),
        Err(e) => Err(explain_failure(conn, e).await),
    }
}

async fn send_inner(conn: &Connection, files: Arc<Vec<LocalFile>>, progress: Arc<Progress>) -> Result<Report> {
    // 압축 자동이면 코덱 속도를 잰다 (파일 세 군데 × 128 KiB, 보통 0.1~0.3초).
    // 파일을 고른 때 `prewarm_probe`로 미리 쟀으면 그 값을 쓰고, 아니면 연결·수락을 기다리는 동안 잰다.
    let mode = compress::mode();
    let key = probe_key(&files);
    let cached = if mode == Mode::Auto { cached_probe(key) } else { None };
    let probe_task = (mode == Mode::Auto && cached.is_none() && needs_probe(&files)).then(|| {
        let files = files.clone();
        let pending = probe_pending(key);
        tokio::task::spawn_blocking(move || {
            // 파일을 고를 때 시작한 재기가 아직 도는 중이면 새로 재지 않고 그 결과를 기다린다(CPU를 두 번 쓰지 않게).
            if pending {
                let t = Instant::now();
                while t.elapsed() < Duration::from_secs(3) {
                    if let Some(p) = cached_probe(key) {
                        return Some(p);
                    }
                    if !probe_pending(key) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                if let Some(p) = cached_probe(key) {
                    return Some(p);
                }
            }
            run_probe(&files, key)
        })
    });

    // v0.5.2: 8 MiB 이상 파일이 잘 줄어드는지 미리 떠본다 (파일마다 128 KiB × 2, 합계 0.3초 안). 연결하는 동안 같이 돈다.
    let widen_task = (mode != Mode::Off && files.iter().any(|f| wide_candidate(&f.entry))).then(|| {
        let files = files.clone();
        tokio::task::spawn_blocking(move || widen_plan(&files))
    });

    // (v0.6.3, ①) 남은 시간용 파일별 예상 비율. 보통은 파일을 고를 때(`prewarm_probe`) 이미 재 두었다.
    if mode != Mode::Off {
        start_estimates(files.clone(), key);
    }

    let (mut ctl_tx, mut ctl_rx) = conn.open_bi().await.map_err(|e| anyhow::anyhow!(explain_close(&e)))?;
    proto::write_msg(&mut ctl_tx, FrameType::Hello, &hello()).await?;
    let peer: Hello = proto::expect(&mut ctl_rx, FrameType::Hello).await?;
    tell_look(conn, &peer);
    // 상대가 HELLO caps로 알린 코덱만 쓴다 (옛 버전·압축을 끈 PC에는 원본으로).
    // (v0.6.1) 받는 쪽이 풀기 속도(C10)를 알려 왔으면 xz 스트림 칸도 후보에 넣는다.
    let ladder = compress::ladder_with_xz(mode, &peer.caps, &peer.dec);

    // 압축할 수 있을 때만 잘 줄어드는 큰 파일의 청크를 키운다 (받는 쪽은 옛 버전도 받음).
    let mut files = files;
    let mut wide_files = 0u32;
    if let Some(task) = widen_task
        && !ladder.is_empty()
        && let Ok(plan) = task.await
        && plan.iter().any(|w| *w)
    {
        let mut v = (*files).clone();
        for (lf, w) in v.iter_mut().zip(&plan) {
            if *w {
                lf.entry.chunk_size = chunk::wide_chunk_size(lf.entry.size);
                wide_files += 1;
            }
        }
        files = Arc::new(v);
    }

    // (v0.6.3, ①) 예상 비율은 화면의 남은 시간에만 쓴다. 덜 쟀어도 오래 기다리지 않는다(전송 시작이 늦어지지 않게).
    let est_note = if ladder.is_empty() {
        None
    } else {
        // 연결 직후에는 경로를 아직 모를 수 있다 → LAN일 수 있으니 짧게.
        let path = current_path(conn);
        let slow = matches!(path, Some(crate::net::PathKind::Relay | crate::net::PathKind::Direct));
        let note = wait_estimates(&files, key, if slow { EST_WAIT_SLOW } else { EST_WAIT }).await;
        Some(format!("{note} · 이때 경로 {}", path.map_or("모름", |k| k.label())))
    };
    let offer_est = estimates(&files, key, !ladder.is_empty());
    let offer = Offer {
        transfer_id: random_id(),
        files: files.iter().zip(&offer_est).map(|(f, &est)| FileEntry { est, ..f.entry.clone() }).collect(),
        data_streams: DEFAULT_DATA_STREAMS,
    };
    proto::write_msg(&mut ctl_tx, FrameType::Offer, &offer).await?;
    let acc: Accept = proto::expect(&mut ctl_rx, FrameType::Accept).await?;

    let mut report = Report { peer_name: sanitize::sanitize_display_name(&peer.name), peer_app: peer.app.clone(), ..Default::default() };
    let accepted: Vec<usize> = files
        .iter()
        .enumerate()
        .filter(|(_, f)| acc.accepted_ids.contains(&f.entry.file_id))
        .map(|(i, _)| i)
        .collect();
    if accepted.is_empty() {
        report.declined = true;
        progress.set_phase(Phase::Done);
        let _ = ctl_tx.finish();
        return Ok(report);
    }
    let total: u64 = accepted.iter().map(|&i| files[i].entry.size).sum();
    progress.total.store(total, Ordering::Relaxed);
    {
        // 받는 쪽이 답하는 동안 더 쟀을 수 있으니 다시 꺼낸다.
        let est = estimates(&files, key, !ladder.is_empty());
        progress.set_plan(accepted.iter().map(|&i| PlanItem { size: files[i].entry.size, est: est[i] }).collect());
    }
    // (v0.6.3-1) 그래도 덜 쟀으면 다 잰 뒤에 이 PC 화면만이라도 바로잡는다 (받는 쪽은 OFFER의 값 그대로).
    let _late_est = (!ladder.is_empty() && !estimates_done(key)).then(|| {
        let (files, accepted, progress) = (files.clone(), accepted.clone(), progress.clone());
        AbortOnDrop(tokio::spawn(async move {
            wait_estimates(&files, key, EST_BUDGET + Duration::from_secs(1)).await;
            let est = estimates(&files, key, true);
            progress.set_plan(accepted.iter().map(|&i| PlanItem { size: files[i].entry.size, est: est[i] }).collect());
        }))
    });
    progress.set_phase(Phase::Transferring);
    report.bytes = total;

    // 작업 목록 (v0.6.0): 이어진 청크 "묶음"을 하나씩 꺼낸다 (설계 §3.1). 묶음 안의 청크는 한 스트림으로 순서대로 가서
    // 스트림 문맥 압축이 이어진 데이터를 본다. 파일 경계는 넘어도 된다(작은 파일 여러 개가 한 묶음).
    let mut jobs: Vec<(usize, u64, u64)> = Vec::new();
    let mut hashes: HashMap<usize, Arc<Mutex<Vec<[u8; 32]>>>> = HashMap::new();
    for &i in &accepted {
        let e = &files[i].entry;
        let n = chunk_count(e.size, e.chunk_size);
        hashes.insert(i, Arc::new(Mutex::new(vec![[0u8; 32]; n as usize])));
        for c in 0..n {
            jobs.push((i, c, chunk_len(e.size, e.chunk_size, c)));
        }
    }
    let queue = Arc::new(Mutex::new(make_runs(&jobs, run_target(total, offer.data_streams))));
    let hashes = Arc::new(hashes);

    // (v0.6.0, C30·C29) 받는 쪽이 PROGRESS를 보낼 수 있으면(caps) 진행률을 받는 쪽 확인 기준으로, 중계에서는 날아가는 양에 상한.
    let peer_confirms = peer.caps.iter().any(|c| c == proto::CAP_RX_PROGRESS);
    let peer_prog = Arc::new(PeerProg::default());
    progress.confirmed.store(0, Ordering::Relaxed);
    progress.confirmed_wire.store(0, Ordering::Relaxed);
    progress.confirming.store(peer_confirms, Ordering::Relaxed);
    // 제어 스트림은 이제 작업 하나가 읽는다: PROGRESS는 반영하고, 나머지(VERIFIED·ERROR·CANCEL)는 넘겨준다.
    let (ctl_frames, mut ctl_in) = tokio::sync::mpsc::unbounded_channel::<Result<proto::Frame>>();
    let _ctl_reader = AbortOnDrop(tokio::spawn({
        let (peer_prog, progress) = (peer_prog.clone(), progress.clone());
        async move {
            loop {
                match proto::read_frame(&mut ctl_rx).await {
                    Ok(Some(f)) if f.ty == FrameType::Progress => {
                        if let Ok(m) = f.decode::<proto::ProgressMsg>() {
                            peer_prog.update(m);
                            progress.confirmed.store(m.written, Ordering::Relaxed);
                            progress.confirmed_wire.store(m.wire, Ordering::Relaxed);
                        }
                    }
                    Ok(Some(f)) => {
                        if ctl_frames.send(Ok(f)).is_err() {
                            break;
                        }
                    }
                    Ok(None) => break,
                    Err(e) => {
                        let _ = ctl_frames.send(Err(e));
                        break;
                    }
                }
            }
        }
    }));

    let compressing = !ladder.is_empty();
    let start = Instant::now();
    let pacer = Arc::new(Pacer::default());
    let link0 = link_start(conn);
    let path_now = Arc::new(AtomicU8::new(path_code(link0.kind)));
    let ctrl = Arc::new(Mutex::new(Ctrl::new(mode, ladder.clone(), offer.data_streams, link0.bytes_per_sec)));
    {
        let mut c = ctrl.lock().expect("ctrl");
        c.note_link_start(link0.remembered);
        c.note_path_start(link0.kind.map(path_short).unwrap_or("모름"));
        c.set_relay(link0.kind == Some(crate::net::PathKind::Relay));
        c.set_peer_dec(peer.dec.clone(), peer.cores);
    }
    if let Some(n) = crate::net::net_sample(conn) {
        // 데이터를 보내기 전 RTT = 회선에 아무것도 쌓이지 않았을 때 (병목 판단 기준, v0.5.1)
        ctrl.lock().expect("ctrl").set_base_rtt(n.rtt);
    }
    *progress.live.lock().expect("live") = ctrl.lock().expect("ctrl").live();
    if let Some(p) = cached
        && !ladder.is_empty()
    {
        ctrl.lock().expect("ctrl").set_probe(p.subset(&compress::PROBE_LADDER, &ladder));
    } else if let Some(task) = probe_task
        && mode == Mode::Auto
        && !ladder.is_empty()
    {
        let ctrl = ctrl.clone();
        tokio::spawn(async move {
            if let Ok(Some(p)) = task.await {
                let sub = p.subset(&compress::PROBE_LADDER, &ladder);
                ctrl.lock().expect("ctrl").set_probe(sub);
            }
        });
    }
    // (v0.6.0, C28) 경로 감시: 200 ms마다. 바뀌면(중계 → 직통 등) 회선 추정을 그 경로 기준으로 다시 시작한다.
    let _path_watch = AbortOnDrop(tokio::spawn({
        let (conn, ctrl, path_now, peer) = (conn.clone(), ctrl.clone(), path_now.clone(), conn.remote_id());
        async move {
            let mut last = path_now.load(Ordering::Relaxed);
            loop {
                tokio::time::sleep(Duration::from_millis(200)).await;
                let kind = current_path(&conn);
                let code = path_code(kind);
                if code == last || kind.is_none() {
                    continue;
                }
                path_now.store(code, Ordering::Relaxed);
                last = code;
                let rtt = crate::net::quic_sample(&conn).map(|q| q.rtt_ms);
                let key = (*peer.as_bytes(), code);
                let v = recall_link(&key).unwrap_or_else(|| default_link(kind, rtt));
                ctrl.lock().expect("ctrl").rebase_link(v, kind == Some(crate::net::PathKind::Relay));
            }
        }
    }));
    // (v0.6.2) 파일마다 x86 필터를 쓸지: 상대가 `bcj-x86`을 되돌릴 수 있고 압축하는 전송이면, PE(x86·x64) 파일만.
    // (v0.6.4, ③) 작업자가 그 파일을 처음 읽을 때 판정한다. 전에는 보내기 전에 모든 파일을 하나씩 열어 봐서, 파일 289개를
    // 처음 보내면 2초 넘게 아무것도 안 갔다(Windows 백신이 처음 여는 파일을 검사 — 12/26 실측 3.31초 vs 두 번째 1.26초).
    let bcj_on = compressing && peer.caps.iter().any(|c| c == bcj::CAP_BCJ_X86) && !bcj::test_disabled();
    let (pe, warmed) = take_warm(key, files.len());
    let warm_note = bcj_on.then(|| format!("미리 열어 둔 파일 {warmed}/{}개 (나머지는 보내면서 작업자가 나눠 엶)", files.len()));
    // 파일마다: 압축해도 연달아 안 줄면(사진·영상·ZIP) 원본으로 보내면서 가끔만 다시 떠본다.
    let skip: Arc<Vec<Skip>> = Arc::new((0..files.len()).map(|_| Skip::default()).collect());
    let sclock = Arc::new(SendClock::default());
    // (v0.6.0, C29) QUIC에 넘긴 회선 바이트(쓰기 직전에 더함)와 중계 상한 때문에 기다린 시간(µs).
    let queued = Arc::new(AtomicU64::new(0));
    let gate_us = Arc::new(AtomicU64::new(0));
    // 파일 번호 → 남은 시간 계산용 순서 (`set_plan`에 넣은 = 받는 쪽이 고른 파일만).
    let mut plan_idx = vec![usize::MAX; files.len()];
    accepted.iter().enumerate().for_each(|(k, &i)| plan_idx[i] = k);
    let plan_idx = Arc::new(plan_idx);
    let mut workers = JoinSet::new();
    for _ in 0..offer.data_streams {
        let plan_idx = plan_idx.clone();
        let ctrl = ctrl.clone();
        let skip = skip.clone();
        let pacer = pacer.clone();
        let conn = conn.clone();
        let queue = queue.clone();
        let files = files.clone();
        let hashes = hashes.clone();
        let progress = progress.clone();
        let sclock = sclock.clone();
        let (peer_prog, path_now, queued, gate_us) = (peer_prog.clone(), path_now.clone(), queued.clone(), gate_us.clone());
        let pe = pe.clone();
        workers.spawn(async move {
            let mut stream = conn.open_uni().await.map_err(|e| anyhow::anyhow!(explain_close(&e)))?;
            // 이 스트림의 스트림 문맥 (v0.6.0 zstd, v0.6.1 xz). 코덱·레벨을 바꿀 때만 새로 만든다(묶음 경계에서).
            let mut enc: Option<compress::StreamEnc> = None;
            loop {
                let run = queue.lock().expect("lock").pop_front();
                let Some(run) = run else { break };
                // 묶음 경계: 조절기가 고른 스트림 코덱·레벨이 지금 문맥과 다르면 새 문맥.
                let want = ctrl.lock().expect("ctrl").pick();
                if want.is_stream() && enc.as_ref().is_some_and(|e| e.codec() != want) {
                    enc = None;
                }
                for (fi, ci) in run {
                    let lf = &files[fi];
                    let cs = lf.entry.chunk_size;
                    let len = chunk_len(lf.entry.size, cs, ci);
                    let offset = ci * cs as u64;
                    let path = lf.path.clone();
                    let tried = if skip[fi].send_raw() {
                        Codec::Raw
                    } else {
                        match ctrl.lock().expect("ctrl").pick() {
                            // 묶음 안에서는 문맥 코덱·레벨 그대로 (바꾸면 문맥이 끊긴다).
                            c if c.is_stream() => enc.as_ref().map_or(c, |e| e.codec()),
                            c => c,
                        }
                    };
                    let enc_in = if tried.is_stream() { enc.take() } else { None };
                    let pe = (tried != Codec::Raw && bcj_on).then(|| pe.clone());
                    let (job, enc_back) = tokio::task::spawn_blocking(move || -> Result<(Prepared, Option<compress::StreamEnc>)> {
                        let t = Instant::now();
                        let mut f = testsw::open_source(&path).with_context(|| format!("파일을 열 수 없어요. 다른 프로그램에서 닫아 주세요: {}", path.display()))?;
                        f.seek(SeekFrom::Start(offset))?;
                        let mut buf = vec![0u8; len as usize];
                        f.read_exact(&mut buf).context("보내는 중에 파일이 바뀌었어요. 다시 보내 주세요.")?;
                        let filt = pe.is_some_and(|pe| {
                            *pe[fi].get_or_init(|| match offset {
                                0 => bcj::is_x86_pe(&buf[..buf.len().min(bcj::head_len())]),
                                _ => bcj::open_file_is_x86_pe(&f),
                            })
                        });
                        let read_secs = t.elapsed().as_secs_f64();
                        // 해시는 원본으로 (루트 해시·검증은 압축과 무관).
                        let t = Instant::now();
                        let hash = chunk_hash(&buf);
                        let hash_secs = t.elapsed().as_secs_f64();
                        // 원본으로 보낼 때는 필터를 벗긴 원래 바이트로 (원본 청크에는 필터를 쓰지 않는다).
                        let raw = |mut buf: Vec<u8>, compressed: usize, comp_secs: f64| {
                            if filt {
                                bcj::decode(&mut buf, offset);
                            }
                            Prepared {
                                data: buf,
                                hash,
                                sent: Codec::Raw,
                                fresh: false,
                                filter: bcj::FILTER_NONE,
                                shrunk: false,
                                compressed,
                                comp_secs,
                                read_secs,
                                hash_secs,
                            }
                        };
                        if tried == Codec::Raw {
                            return Ok((raw(buf, 0, 0.0), enc_in));
                        }
                        let t = Instant::now();
                        // (v0.6.2) PE 실행 파일: 원본 청크 → x86 필터 → 압축 (받는 쪽은 풀기 → 되돌리기 → 해시).
                        let filter = if filt {
                            bcj::encode(&mut buf, offset);
                            bcj::FILTER_X86
                        } else {
                            bcj::FILTER_NONE
                        };
                        if tried.is_stream() {
                            // 스트림 문맥: 한 번 넣은 청크는 결과가 커도 그대로 보낸다(받는 쪽 문맥과 맞추려고, 설계 §3.2).
                            let (mut e, fresh) = match enc_in {
                                Some(e) => (e, false),
                                None => match compress::StreamEnc::new(tried) {
                                    Ok(e) => (e, true),
                                    Err(_) => return Ok((raw(buf, 0, 0.0), None)),
                                },
                            };
                            return Ok(match e.pack(&buf) {
                                Ok(z) => {
                                    let comp_secs = t.elapsed().as_secs_f64();
                                    let compressed = z.len();
                                    let shrunk = compress::worth_it(buf.len(), compressed);
                                    let p =
                                        Prepared { data: z, hash, sent: tried, fresh, filter, shrunk, compressed, comp_secs, read_secs, hash_secs };
                                    (p, Some(e))
                                }
                                // 압축기가 고장 → 문맥을 버리고 원본으로. 다음 스트림 청크는 새 문맥(fresh).
                                Err(_) => (raw(buf, 0, t.elapsed().as_secs_f64()), None),
                            });
                        }
                        let z = tried.compress(&buf);
                        let comp_secs = t.elapsed().as_secs_f64();
                        let compressed = z.len();
                        Ok(if compress::worth_it(buf.len(), compressed) {
                            (
                                Prepared { data: z, hash, sent: tried, fresh: false, filter, shrunk: true, compressed, comp_secs, read_secs, hash_secs },
                                None,
                            )
                        } else {
                            (raw(buf, compressed, comp_secs), None)
                        })
                    })
                    .await??;
                    if tried.is_stream() {
                        enc = enc_back;
                    }
                    StepClock::add(&sclock.read, Duration::from_secs_f64(job.read_secs));
                    StepClock::add(&sclock.hash, Duration::from_secs_f64(job.hash_secs));
                    StepClock::add(&sclock.compress, Duration::from_secs_f64(job.comp_secs));
                    sclock.chunks.fetch_add(1, Ordering::Relaxed);
                    if tried != Codec::Raw {
                        skip[fi].note(job.shrunk);
                    }
                    if job.fresh {
                        ctrl.lock().expect("ctrl").note_fresh();
                    }
                    if job.filter != bcj::FILTER_NONE {
                        ctrl.lock().expect("ctrl").note_filter();
                    }
                    hashes[&fi].lock().expect("lock")[ci as usize] = job.hash;
                    let header = ChunkHeader {
                        file_id: lf.entry.file_id,
                        chunk_index: ci,
                        offset,
                        len: len as u32,
                        blake3: job.hash,
                        codec: job.sent.id(),
                        fresh: job.fresh,
                        filter: job.filter,
                    };
                    let mut job = job;
                    if job.sent != Codec::Raw && ci == 1 && test_corrupt_compressed() {
                        // 시험 전용: 압축 청크 하나를 일부러 깨뜨려 받는 쪽이 "실패"로 처리하는지 본다.
                        let mid = job.data.len() / 2;
                        job.data[mid] ^= 0xFF;
                    }
                    let wire = job.data.len();
                    // 속도 상한은 실제로 회선에 나가는 바이트 기준.
                    let tp = Instant::now();
                    let mut gate_wait = Duration::ZERO;
                    if peer_confirms {
                        gate_wait = relay_gate(&peer_prog, &path_now, &queued, start, || conn.close_reason().is_some()).await;
                        gate_us.fetch_add(gate_wait.as_micros() as u64, Ordering::Relaxed);
                    }
                    pacer.wait(wire as u64).await;
                    queued.fetch_add(wire as u64, Ordering::Relaxed);
                    let t = Instant::now();
                    proto::write_chunk(&mut stream, &header, &job.data).await?;
                    // 중계 상한으로 기다린 시간도 "회선이 바빠서 기다림"으로 센다. 안 세면 조절기가 "압축이 병목"으로
                    // 착각해 가벼운 코덱으로 내려간다(v0.6.0 중계 흉내 첫 실측: lz4 589청크, 169.9초).
                    let wait = t.elapsed().as_secs_f64() + gate_wait.as_secs_f64();
                    StepClock::add(&sclock.wait, tp.elapsed());
                    // (v0.6.1, A) 받는 쪽이 실제로 받은 회선 속도 (PROGRESS, 최근 약 2초). 3초 넘게 안 오면 모름.
                    let seen = match peer_prog.view() {
                        (Some(last), r) if last.elapsed() <= GATE_STALE => r,
                        _ => None,
                    };
                    {
                        let mut c = ctrl.lock().expect("ctrl");
                        c.note_peer_rate(seen);
                        c.observe(tried, job.sent, len as usize, job.compressed, wire, job.comp_secs, job.read_secs, wait, || {
                            crate::net::net_sample(&conn)
                        });
                        if c.enabled() {
                            *progress.live.lock().expect("live") = c.live();
                        }
                        if c.take_missed() {
                            reprobe(lf.path.clone(), offset, len, ctrl.clone());
                        }
                    }
                    progress.done.fetch_add(len, Ordering::Relaxed);
                    progress.wire.fetch_add(wire as u64, Ordering::Relaxed);
                    progress.note_file(plan_idx[fi], len, wire as u64);
                }
            }
            stream.finish().context("데이터 스트림을 닫지 못했어요")?;
            anyhow::Ok(())
        });
    }
    while let Some(r) = workers.join_next().await {
        r.context("보내기 작업이 중단됐어요")??;
    }
    // 여기까지는 QUIC에 넘긴 것뿐이다. 받는 쪽이 다 받았는지는 VERIFIED로 안다.
    report.send_phase = Some(start.elapsed());
    report.send_steps = Some(sclock.steps(offer.data_streams));
    progress.set_phase(Phase::Finishing);

    // 원본 변경 감지 (§9.9) + DONE
    for &i in &accepted {
        let lf = &files[i];
        let meta = std::fs::metadata(&lf.path)?;
        if meta.len() != lf.entry.size || mtime_ns(&meta) != lf.entry.mtime_ns {
            let msg = ErrorMsg { code: ERR_FILE_CHANGED.into(), reason: format!("보내는 중에 파일이 바뀌었어요. 다시 보내 주세요: {}", lf.entry.rel_path) };
            proto::write_msg(&mut ctl_tx, FrameType::Error, &msg).await?;
            bail!("{}", msg.reason);
        }
        let hs = hashes[&i].lock().expect("lock").clone();
        let root = root_hash(lf.entry.chunk_size, lf.entry.size, &hs);
        proto::write_msg(&mut ctl_tx, FrameType::Done, &Done { file_id: lf.entry.file_id, root_hash: root }).await?;
        report.files.push(FileResult {
            rel_path: lf.entry.rel_path.clone(),
            size: lf.entry.size,
            root_hash: root,
            ok: false,
            saved_as: None,
            failed_chunks: vec![],
        });
    }

    // VERIFIED (제어 스트림 읽기 작업이 넘겨준다 — PROGRESS는 거기서 이미 걸러짐)
    for _ in &accepted {
        let f = ctl_in.recv().await.context("Verified를 기다리는데 상대가 스트림을 닫았어요")??;
        let v: Verified = proto::expect_frame(f, FrameType::Verified)?;
        if let Some(lf) = files.iter().find(|f| f.entry.file_id == v.file_id)
            && let Some(r) = report.files.iter_mut().find(|r| r.rel_path == lf.entry.rel_path && !r.ok)
        {
            r.ok = v.ok;
            r.failed_chunks = v.failed_chunks;
        }
    }
    report.data_elapsed = start.elapsed();
    {
        let c = ctrl.lock().expect("ctrl");
        if report.files.iter().all(|f| f.ok) {
            let key = (link0.key.0, path_now.load(Ordering::Relaxed));
            remember_link(key, c.trusted_link());
        }
        if mode != Mode::Off {
            let mut st = c.stats();
            st.wide_files = wide_files;
            st.rx_progress = peer_confirms;
            st.gate_wait_secs = gate_us.load(Ordering::Relaxed) as f64 / 1e6;
            st.log.splice(0..0, est_note.into_iter().chain(warm_note));
            report.compress = Some(st);
        }
    }
    progress.set_phase(Phase::Done);
    let _ = ctl_tx.finish();
    Ok(report)
}

/// 작업이 버려지면(오류로 빠져나가면) 같이 멈춘다.
struct AbortOnDrop<T>(tokio::task::JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// (v0.6.0) 묶음 목표 크기: 전체 ÷ (스트림 수 × 8), 1~16 MiB (설계 §3.1).
fn run_target(total: u64, streams: u32) -> u64 {
    (total / (streams.max(1) as u64 * 8)).clamp(1 << 20, 16 << 20)
}

/// (v0.6.0) 작업 `(파일 번호, 청크 번호, 원본 길이)`을 순서대로 이어 붙여, 원본 합이 `target` 이상이 되면 끊는다.
fn make_runs(jobs: &[(usize, u64, u64)], target: u64) -> VecDeque<Vec<(usize, u64)>> {
    let mut runs = VecDeque::new();
    let mut cur = Vec::new();
    let mut acc = 0u64;
    for &(fi, ci, len) in jobs {
        cur.push((fi, ci));
        acc += len;
        if acc >= target {
            runs.push_back(std::mem::take(&mut cur));
            acc = 0;
        }
    }
    if !cur.is_empty() {
        runs.push_back(cur);
    }
    runs
}

/// (v0.6.0) 받는 쪽 PROGRESS로 아는 것.
#[derive(Default)]
struct PeerProg {
    wire: AtomicU64,
    /// 받는 쪽 시계로 데이터 시작부터 지난 시간 (ms). `wire`와 나누면 처음부터의 평균 속도 — 알림이 몰려 와도 안 튄다.
    ms: AtomicU64,
    /// (받은 시각, 받는 쪽 회선 바이트) 최근 약 2.5초.
    hist: Mutex<VecDeque<(Instant, u64)>>,
    notify: tokio::sync::Notify,
}

/// (v0.6.0, C29) 중계에서 날아가는 양 상한: 최소 512 KiB, 또는 받는 쪽 처리량 × 1초.
const GATE_MIN_BYTES: f64 = 512.0 * 1024.0;
const GATE_SECS: f64 = 1.0;
/// 받는 쪽 확인이 이만큼 안 오면 받는 쪽 속도를 모르는 것으로 본다. 상한을 푸는 때는 [`gate_patience`].
const GATE_STALE: Duration = Duration::from_secs(3);
/// 확인이 아무리 안 와도 이만큼 지나면 상한을 푼다(막혀서 영영 못 보내는 일이 없게).
const GATE_PATIENCE_MAX: Duration = Duration::from_secs(30);
/// 첫 확인이 오기 전에 기다리는 시간. 0.4 Mbps에서 512 KiB가 도착하는 데 약 11초.
const GATE_PATIENCE_FIRST: Duration = Duration::from_secs(15);
/// 받는 쪽 처리량을 재는 구간.
const GATE_RATE_WINDOW: Duration = Duration::from_secs(2);

impl PeerProg {
    fn update(&self, m: proto::ProgressMsg) {
        self.wire.store(m.wire, Ordering::Relaxed);
        self.ms.store(m.ms as u64, Ordering::Relaxed);
        let now = Instant::now();
        let mut h = self.hist.lock().expect("peer prog");
        h.push_back((now, m.wire));
        while h.len() > 2 && now.saturating_duration_since(h[1].0) >= GATE_RATE_WINDOW {
            h.pop_front();
        }
        drop(h);
        self.notify.notify_waiters();
    }

    /// (마지막으로 받은 시각, 최근 받는 쪽 처리량 바이트/초)
    fn view(&self) -> (Option<Instant>, Option<f64>) {
        let h = self.hist.lock().expect("peer prog");
        let last = h.back().map(|x| x.0);
        let rate = match (h.front(), h.back()) {
            (Some(&(t0, b0)), Some(&(t1, b1))) if t1.saturating_duration_since(t0) >= Duration::from_millis(500) => {
                Some(b1.saturating_sub(b0) as f64 / t1.duration_since(t0).as_secs_f64())
            }
            _ => None,
        };
        (last, rate)
    }

    /// 데이터 시작부터의 평균 받는 속도 (바이트/초, 받는 쪽 시계). 아직 모르면 `None`.
    fn average(&self) -> Option<f64> {
        let (wire, ms) = (self.wire.load(Ordering::Relaxed), self.ms.load(Ordering::Relaxed));
        (wire > 0 && ms >= 500).then(|| wire as f64 / (ms as f64 / 1000.0))
    }
}

/// (v0.6.3-1) 받는 쪽 확인을 얼마나 기다린 뒤 상한을 풀지: 날아가는 양이 도착할 시간의 두 배 (3~30초).
///
/// v0.6.3까지는 늘 3초였다. 0.4 Mbps 중계에서는 512 KiB가 도착하는 데만 11초라 확인이 3초 넘게 밀리는 게 정상인데, 그때마다
/// 상한이 풀려 데이터가 더 쌓이고 → 왕복 시간이 길어지고 → 확인이 더 밀렸다. 대기열이 깊은 390 kbit 흉내에서 보냄이 확인보다
/// 약 20 MB 앞서 나가고 보내는 쪽 화면이 1분 넘게 멈췄다.
fn gate_patience(in_flight: u64, average: Option<f64>) -> Duration {
    match average {
        Some(r) => Duration::from_secs_f64((in_flight as f64 / r.max(1.0) * 2.0).min(GATE_PATIENCE_MAX.as_secs_f64())).max(GATE_STALE),
        None => GATE_PATIENCE_FIRST,
    }
}

/// (v0.6.0, C29) 중계 경로일 때만: 보낸 회선 바이트 − 받는 쪽이 받은 회선 바이트가 상한 아래가 될 때까지 기다린다.
/// 중계 앞에 몇 MB가 줄을 서면(실측 RTT 7.6초, 100% 뒤 31~36초 기다림) 회선 추정·[그만두기]가 늦어지기 때문.
/// 직통·LAN이거나 연결이 닫혔으면(`closed` — 상대가 그만둠) 바로 돌아온다. 받는 쪽 확인이 [`gate_patience`]보다 오래 안 오면
/// 상한을 푼다. 기다린 시간을 돌려준다.
async fn relay_gate(pp: &PeerProg, path_now: &AtomicU8, queued: &AtomicU64, data_start: Instant, closed: impl Fn() -> bool) -> Duration {
    let t = Instant::now();
    loop {
        if path_now.load(Ordering::Relaxed) != PATH_RELAY || closed() {
            break;
        }
        let (last, rate) = pp.view();
        let cap = rate.map_or(GATE_MIN_BYTES, |r| (r * GATE_SECS).max(GATE_MIN_BYTES));
        let in_flight = queued.load(Ordering::Relaxed).saturating_sub(pp.wire.load(Ordering::Relaxed));
        if (in_flight as f64) <= cap || last.unwrap_or(data_start).elapsed() > gate_patience(in_flight, pp.average()) {
            break;
        }
        let _ = tokio::time::timeout(Duration::from_millis(100), pp.notify.notified()).await;
    }
    t.elapsed()
}

/// 파일 하나의 "안 줄어듦" 상태. 작업자들이 같이 본다.
///
/// 두 번 연달아 안 줄면 원본으로 보내되, (v0.7.3) [`Skip::EVERY`]청크마다 하나는 다시 압축해 보고 줄면 압축으로 돌아온다.
/// v0.7.2까지는 한 번 멈추면 파일 끝까지 원본이라, 안 줄어드는 구간이 하나 끼어 있는 큰 파일(게임 `.pak`, 가상 디스크)에서
/// 뒤의 줄어드는 데이터를 통째로 원본으로 보냈다 (12/29 실측: 1.32 GB 중 1.11 GB. ZIP으로는 2.6배 줄던 파일).
#[derive(Default)]
struct Skip {
    misses: AtomicU8,
    raws: AtomicU32,
}

impl Skip {
    const EVERY: u32 = 4;

    /// 이번 청크를 압축해 보지 않고 원본으로 보낼지.
    fn send_raw(&self) -> bool {
        self.misses.load(Ordering::Relaxed) >= 2 && self.raws.fetch_add(1, Ordering::Relaxed) % Self::EVERY != Self::EVERY - 1
    }

    /// 압축해 본 청크가 줄었는지 적는다.
    fn note(&self, shrunk: bool) {
        if shrunk {
            self.misses.store(0, Ordering::Relaxed);
            self.raws.store(0, Ordering::Relaxed);
        } else {
            let _ = self.misses.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |v| Some(v.saturating_add(1)));
        }
    }
}

/// (v0.7.3) 코덱 재기가 빗나갔을 때([`Ctrl::take_missed`]): 방금 줄어든 청크의 앞 128 KiB로 뒤에서 다시 잰다. 보내기는 안 멈춘다.
fn reprobe(path: PathBuf, offset: u64, len: u64, ctrl: Arc<Mutex<Ctrl>>) {
    tokio::task::spawn_blocking(move || {
        let mut buf = vec![0u8; len.min(compress::PROBE_BYTES as u64) as usize];
        let read = File::open(&path).and_then(|mut f| f.seek(SeekFrom::Start(offset)).and_then(|_| f.read_exact(&mut buf)));
        if read.is_err() {
            return;
        }
        let p = compress::probe(&[buf], &compress::PROBE_LADDER);
        let mut c = ctrl.lock().expect("ctrl");
        let sub = p.subset(&compress::PROBE_LADDER, c.ladder());
        c.reprobe(sub);
    });
}

/// 시험 전용 스위치 `P2PS_TEST_CORRUPT_COMPRESSED=1`: 파일마다 두 번째 청크가 압축됐으면 한 바이트를 뒤집어 보낸다.
fn test_corrupt_compressed() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| crate::testsw::on("CORRUPT_COMPRESSED"))
}

/// 시험 전용 스위치 `P2PS_TEST_PRETEND_RELAY=1` (v0.6.0): 보내는 쪽이 경로를 "중계"로 보고 C28(처음 1.5 Mbps)·
/// C29(날아가는 양 상한)를 켠다. 실제 중계 서버에 닿지 않는 시험 환경(루프백 + 속도 제한)에서 확인하려고.
fn test_pretend_relay() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| crate::testsw::on("PRETEND_RELAY"))
}

/// 보내는 쪽이 판단에 쓰는 지금 경로 종류 (시험 스위치 포함).
fn current_path(conn: &Connection) -> Option<crate::net::PathKind> {
    if test_pretend_relay() {
        return Some(crate::net::PathKind::Relay);
    }
    crate::net::selected_path(conn).map(|(k, _)| k)
}

/// 보내기 작업자가 읽고 해시하고(필요하면) 압축한 청크.
struct Prepared {
    data: Vec<u8>,
    hash: [u8; 32],
    sent: Codec,
    /// (v0.6.0) 새 스트림 문맥의 첫 청크.
    fresh: bool,
    /// (v0.6.2) 압축 전에 씌운 필터 (`bcj::FILTER_*`). 원본으로 보내면 늘 0.
    filter: u8,
    /// 원본의 95% 미만으로 줄었는지 (안 줄면 그 파일의 건너뛰기 수를 올린다).
    shrunk: bool,
    compressed: usize,
    comp_secs: f64,
    /// 파일 열기·읽기 / 해시에 걸린 시간 (v0.5.3, 단계별 시간·병목 판단용).
    read_secs: f64,
    hash_secs: f64,
}

/// 최근에 잰 코덱 속도 (파일 목록 → 결과). 같은 파일을 여러 기기에 보낼 때도 다시 재지 않는다.
static PROBE_CACHE: Mutex<Option<(u64, compress::Probe)>> = Mutex::new(None);

/// 파일 목록(경로·크기·수정 시각)으로 만든 열쇠.
fn probe_key(files: &[LocalFile]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    // x86 필터를 끄고 켜면 재기 결과가 다르다 (v0.6.3-1: 앱에서 켜고 끌 수 있음).
    bcj::test_disabled().hash(&mut h);
    for f in files {
        f.path.hash(&mut h);
        f.entry.size.hash(&mut h);
        f.entry.mtime_ns.hash(&mut h);
    }
    h.finish()
}

/// 파일을 고를 때 시작한(아직 끝나지 않은) 재기의 열쇠.
static PROBE_PENDING: Mutex<Option<u64>> = Mutex::new(None);

fn probe_pending(key: u64) -> bool {
    *PROBE_PENDING.lock().expect("probe pending") == Some(key)
}

fn cached_probe(key: u64) -> Option<compress::Probe> {
    PROBE_CACHE.lock().expect("probe cache").as_ref().filter(|(k, _)| *k == key).map(|(_, p)| p.clone())
}

fn needs_probe(files: &[LocalFile]) -> bool {
    files.iter().map(|f| f.entry.size).sum::<u64>() >= compress::PROBE_MIN_TOTAL
}

fn run_probe(files: &[LocalFile], key: u64) -> Option<compress::Probe> {
    let sizes: Vec<u64> = files.iter().map(|f| f.entry.size).collect();
    let paths: Vec<PathBuf> = files.iter().map(|f| f.path.clone()).collect();
    let samples = read_probe_spots(&paths, &sizes)?;
    let p = compress::probe(&samples, &compress::PROBE_LADDER);
    *PROBE_CACHE.lock().expect("probe cache") = Some((key, p.clone()));
    Some(p)
}

/// 보낼 파일을 고른 직후에 부른다: 상대가 연결·수락하기를 기다리는 동안 코덱 속도를 미리 잰다 (문서 C1).
/// 압축이 자동이 아니거나 작은 전송이면 아무것도 하지 않는다. 결과는 `send`가 꺼내 쓴다.
///
/// (v0.6.3, ①) 이어서 파일별 예상 비율도 잰다. 속도 재기가 흔들리지 않게 그다음에 — 압축이 켜져 있으면 고정 방식이어도.
pub fn prewarm_probe(files: Arc<Vec<LocalFile>>) {
    if compress::mode() == Mode::Off || !needs_probe(&files) {
        return;
    }
    let key = probe_key(&files);
    if compress::mode() != Mode::Auto || cached_probe(key).is_some() || probe_pending(key) {
        warm_files(files.clone(), key);
        start_estimates(files, key);
        return;
    }
    *PROBE_PENDING.lock().expect("probe pending") = Some(key);
    std::thread::spawn(move || {
        let _ = run_probe(&files, key);
        {
            let mut p = PROBE_PENDING.lock().expect("probe pending");
            if *p == Some(key) {
                *p = None;
            }
        }
        // 코덱 재기가 끝난 뒤에 (CPU를 나눠 쓰면 속도가 낮게 재진다).
        warm_files(files.clone(), key);
        start_estimates(files, key);
    });
}

// ───────────────────────── 미리 열어 두기 (v0.6.4, ③) ─────────────────────────

/// 파일별 "x86 실행 파일인지". 비어 있으면 아직 안 봄 → 처음 읽는 작업자가 채운다.
type PeMap = Arc<Vec<OnceLock<bool>>>;

/// 파일을 고른 뒤 백그라운드에서 한 번씩 열어 본 결과. 가장 최근에 고른 목록 하나만 둔다.
struct Warm {
    key: u64,
    at: Instant,
    pe: PeMap,
    stop: Arc<AtomicBool>,
}

static WARM: Mutex<Option<Warm>> = Mutex::new(None);
/// 같이 여는 개수와 시간 상한.
const WARM_THREADS: usize = 4;
const WARM_BUDGET: Duration = Duration::from_secs(10);
/// 같은 파일을 다시 골랐을 때, 이만큼 지났으면 다시 열어 본다 (백신이 검사 결과를 잊었을 수 있음).
const WARM_AGAIN: Duration = Duration::from_secs(60);

/// 고른 파일을 백그라운드에서 한 번씩 열어 앞부분을 읽는다. Windows에서는 처음 여는 파일마다 백신 검사로 몇 ms씩 걸려서,
/// 받는 기기를 고르는 동안 미리 치러 둔다. 겸사겸사 실행 파일인지도 본다. 파일 내용은 바꾸지 않는다.
fn warm_files(files: Arc<Vec<LocalFile>>, key: u64) {
    let (pe, stop) = {
        let mut g = WARM.lock().expect("warm");
        let pe: PeMap = match g.as_ref() {
            Some(w) if w.key == key && w.at.elapsed() < WARM_AGAIN => return,
            Some(w) if w.key == key => w.pe.clone(),
            _ => Arc::new((0..files.len()).map(|_| OnceLock::new()).collect()),
        };
        if let Some(old) = g.as_ref() {
            old.stop.store(true, Ordering::Relaxed);
        }
        let stop = Arc::new(AtomicBool::new(false));
        *g = Some(Warm { key, at: Instant::now(), pe: pe.clone(), stop: stop.clone() });
        (pe, stop)
    };
    let next = Arc::new(AtomicU64::new(0));
    let t = Instant::now();
    for _ in 0..WARM_THREADS.min(files.len()) {
        let (files, pe, stop, next) = (files.clone(), pe.clone(), stop.clone(), next.clone());
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) && t.elapsed() < WARM_BUDGET {
                let i = next.fetch_add(1, Ordering::Relaxed) as usize;
                let Some(f) = files.get(i) else { break };
                // 못 열면 비워 둔다: 보낼 때 작업자가 제대로 된 오류를 낸다.
                if let Ok(f) = testsw::open_source(&f.path) {
                    let v = bcj::open_file_is_x86_pe(f);
                    let _ = pe[i].set(v);
                }
            }
        });
    }
}

/// 보내기 시작: 미리 열기를 멈추고(남은 파일은 작업자 4개가 나눠 연다) 지금까지 본 것과 그 개수를 넘겨받는다.
fn take_warm(key: u64, n: usize) -> (PeMap, usize) {
    if let Some(w) = WARM.lock().expect("warm").as_ref().filter(|w| w.key == key && w.pe.len() == n) {
        w.stop.store(true, Ordering::Relaxed);
        return (w.pe.clone(), w.pe.iter().filter(|p| p.get().is_some()).count());
    }
    (Arc::new((0..n).map(|_| OnceLock::new()).collect()), 0)
}

// ───────────────────────── 예상 회선 비율 (v0.6.3, ①) ─────────────────────────

/// 파일별 예상 회선 비율(천분율, 0 = 아직 모름). 가장 최근에 고른 파일 목록 하나만 둔다.
struct Estimates {
    key: u64,
    est: Vec<u16>,
    done: bool,
}

static ESTIMATES: Mutex<Option<Estimates>> = Mutex::new(None);
/// 재는 시간 상한 (파일이 아주 많을 때). 못 잰 파일은 비슷한 파일들의 평균으로 채운다.
const EST_BUDGET: Duration = Duration::from_secs(2);
/// OFFER를 보내기 전에 기다리는 상한 (LAN이거나 경로를 아직 모를 때). 파일을 고를 때 미리 쟀으면 0.
const EST_WAIT: Duration = Duration::from_millis(100);
/// 중계·인터넷 직통일 때의 상한 (v0.6.3-1). 오래 걸리는 전송이라 시작이 조금 늦어도 되고, 덜 잰 채로 보내면 남은 시간이 크게 틀린다:
/// 코어 2개 샌드박스에서 코덱 재기와 겹쳐 0.1초 안에 못 잰 적이 있었고, 안 줄어드는 setup.exe를 앞 exe만큼 줄어든다고 어림해
/// 실제의 1/3로 나왔다.
const EST_WAIT_SLOW: Duration = Duration::from_millis(1500);
/// 이보다 덜 줄면 안 줄어드는 파일로 본다 (보낼 때도 95% 규칙으로 원본이 나간다).
const EST_MIN_GAIN: f64 = 1.05;

/// 백그라운드에서 재기 시작한다. 같은 목록을 이미 쟀거나 재는 중이면 아무것도 하지 않는다.
fn start_estimates(files: Arc<Vec<LocalFile>>, key: u64) {
    if !needs_probe(&files) {
        return;
    }
    {
        let mut g = ESTIMATES.lock().expect("estimates");
        if g.as_ref().is_some_and(|e| e.key == key) {
            return;
        }
        *g = Some(Estimates { key, est: vec![0; files.len()], done: false });
    }
    std::thread::spawn(move || {
        let t = Instant::now();
        // 큰 파일부터: 시간이 모자라도 바이트로는 대부분을 잰다.
        let mut order: Vec<usize> = (0..files.len()).filter(|&i| files[i].entry.size > 0).collect();
        order.sort_by_key(|&i| std::cmp::Reverse(files[i].entry.size));
        for i in order {
            if t.elapsed() > EST_BUDGET {
                break;
            }
            let v = estimate_file(&files[i]).unwrap_or(0);
            let mut g = ESTIMATES.lock().expect("estimates");
            match g.as_mut() {
                Some(e) if e.key == key => e.est[i] = v,
                _ => return, // 다른 파일을 골랐다
            }
        }
        if let Some(e) = ESTIMATES.lock().expect("estimates").as_mut().filter(|e| e.key == key) {
            e.done = true;
        }
    });
}

/// 파일 하나: 고르게 세 곳(16 MiB부터는 열두 곳, v0.7.3)에서 128 KiB씩 zstd 3으로 줄여 본다.
fn estimate_file(lf: &LocalFile) -> Option<u16> {
    let (size, spot) = (lf.entry.size, compress::PROBE_BYTES as u64);
    let spots = if size >= 16 << 20 { compress::SCOUT_SPOTS } else { compress::PROBE_SPOTS } as u64;
    let mut f = testsw::open_source(&lf.path).ok()?;
    let (mut orig, mut packed) = (0usize, 0usize);
    for k in 0..spots {
        let off = (size * k / spots).min(size.saturating_sub(spot));
        let mut buf = vec![0u8; spot.min(size - off) as usize];
        f.seek(SeekFrom::Start(off)).ok()?;
        f.read_exact(&mut buf).ok()?;
        orig += buf.len();
        packed += Codec::Zstd(3).compress(&buf).len();
        if size <= spot {
            break;
        }
    }
    if packed == 0 || (orig as f64) < packed as f64 * EST_MIN_GAIN {
        return Some(progress::EST_RAW);
    }
    Some(((packed * progress::EST_RAW as usize) / orig).clamp(1, progress::EST_RAW as usize - 1) as u16)
}

/// 다 쟀는지 (다른 파일을 골랐거나 재지 않는 전송이면 기다릴 것이 없으므로 `true`).
fn estimates_done(key: u64) -> bool {
    ESTIMATES.lock().expect("estimates").as_ref().is_none_or(|e| e.key != key || e.done)
}

/// 다 쟀으면 바로, 아니면 `limit`까지만 기다린다. 로그에 남길 한 줄을 돌려준다.
async fn wait_estimates(files: &[LocalFile], key: u64, limit: Duration) -> String {
    let t = Instant::now();
    while !estimates_done(key) && t.elapsed() < limit {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let all = files.iter().filter(|f| f.entry.size > 0).count();
    let seen = ESTIMATES.lock().expect("estimates").as_ref().filter(|e| e.key == key).map_or(0, |e| e.est.iter().filter(|v| **v > 0).count());
    format!("남은 시간용 예상 비율: 파일 {seen}/{all}개 잼 · 기다린 시간 {} ms", t.elapsed().as_millis())
}

/// 지금까지 잰 예상 비율. 못 잰 파일은 확장자가 같은 파일들의 평균, 그것도 없으면 전체 평균으로 채운다.
/// 하나도 못 쟀으면 모두 0(모름). 압축하지 않는 전송이면 모두 [`progress::EST_RAW`].
fn estimates(files: &[LocalFile], key: u64, compressing: bool) -> Vec<u16> {
    if !compressing {
        return vec![progress::EST_RAW; files.len()];
    }
    let est = match ESTIMATES.lock().expect("estimates").as_ref() {
        Some(e) if e.key == key && e.est.len() == files.len() => e.est.clone(),
        _ => vec![0; files.len()],
    };
    fill_estimates(files, est)
}

fn fill_estimates(files: &[LocalFile], mut est: Vec<u16>) -> Vec<u16> {
    let ext = |f: &LocalFile| f.path.extension().map(|e| e.to_ascii_lowercase());
    // 확장자 → (예상 회선 바이트 합, 원본 바이트 합). `None` 열쇠는 전체.
    let mut sums: HashMap<Option<std::ffi::OsString>, (f64, f64)> = HashMap::new();
    let mut all = (0f64, 0f64);
    for (f, &v) in files.iter().zip(&est).filter(|(_, v)| **v > 0) {
        let (w, s) = (v as f64 * f.entry.size as f64, f.entry.size as f64);
        let e = sums.entry(ext(f)).or_default();
        *e = (e.0 + w, e.1 + s);
        all = (all.0 + w, all.1 + s);
    }
    if all.1 <= 0.0 {
        return est;
    }
    for (f, v) in files.iter().zip(est.iter_mut()).filter(|(_, v)| **v == 0) {
        let (w, s) = sums.get(&ext(f)).copied().unwrap_or(all);
        *v = (w / s).round().clamp(1.0, progress::EST_RAW as f64) as u16;
    }
    est
}

/// 코덱 속도 재기용 조각 (전체에서 고르게 [`compress::SCOUT_SPOTS`]곳을 떠보고 줄어드는 것 3개, 각 128 KiB).
/// 못 읽으면 `None` (재지 않고 zstd 3으로 시작).
///
/// (v0.6.2) PE 실행 파일의 조각은 x86 필터를 씌운 뒤 잰다 — 보낼 때도 필터를 거치므로 xz·zstd 비교가 실제와 맞게.
/// (상대가 `bcj-x86`을 모르면 필터 없이 보내서 압축률을 약 5% 높게 보지만, 받는 쪽 압축률로 곧 고쳐진다.)
fn read_probe_spots(paths: &[PathBuf], sizes: &[u64]) -> Option<Vec<Vec<u8>>> {
    let mut out = Vec::new();
    let mut pe: HashMap<usize, bool> = HashMap::new();
    for (fi, start, len) in compress::probe_spots(sizes) {
        let mut f = testsw::open_source(&paths[fi]).ok()?;
        f.seek(SeekFrom::Start(start)).ok()?;
        let mut buf = vec![0u8; len];
        f.read_exact(&mut buf).ok()?;
        if !bcj::test_disabled() && *pe.entry(fi).or_insert_with(|| bcj::file_is_x86_pe(&paths[fi])) {
            bcj::encode(&mut buf, start);
        }
        out.push(buf);
    }
    (!out.is_empty()).then(|| compress::pick_samples(out))
}

/// 회선 추정 기억의 열쇠: (상대 기기 ID, 경로 종류 [`path_code`]) — v0.6.0. v0.5.x는 (ID, RTT < 3 ms)였다.
type LinkKey = ([u8; 32], u8);

/// 경로 종류 번호 (원자 변수·기억 열쇠용).
const PATH_UNKNOWN: u8 = 0;
const PATH_LAN: u8 = 1;
const PATH_DIRECT: u8 = 2;
const PATH_RELAY: u8 = 3;
const PATH_OTHER: u8 = 4;

fn path_code(kind: Option<crate::net::PathKind>) -> u8 {
    use crate::net::PathKind;
    match kind {
        None => PATH_UNKNOWN,
        Some(PathKind::Lan) => PATH_LAN,
        Some(PathKind::Direct) => PATH_DIRECT,
        Some(PathKind::Relay) => PATH_RELAY,
        Some(PathKind::Other) => PATH_OTHER,
    }
}

/// 기록용 짧은 경로 이름.
fn path_short(kind: crate::net::PathKind) -> &'static str {
    use crate::net::PathKind;
    match kind {
        PathKind::Lan => "LAN",
        PathKind::Direct => "직통",
        PathKind::Relay => "중계",
        PathKind::Other => "기타",
    }
}

/// (v0.6.0, C28) 중계로 시작할 때 처음 회선 추정 1.5 Mbps (n0 공용 중계 실측 약 1 Mbps, 12/25에는 약 0.39 Mbps).
/// v0.5.x는 중계에서도 100 Mbps로 시작해서 처음 몇 MB를 가벼운 코덱으로 보냈다(세트 1 zstd 19가 657청크 중 88개).
pub const RELAY_START_BPS: f64 = 1.5e6 / 8.0;

/// 기억 값이 없을 때의 가정 (바이트/초): 중계면 1.5 Mbps, RTT가 아주 짧으면(같은 LAN) 1 Gbps, 그 밖 100 Mbps.
fn default_link(kind: Option<crate::net::PathKind>, rtt_ms: Option<f64>) -> f64 {
    if kind == Some(crate::net::PathKind::Relay) {
        return RELAY_START_BPS;
    }
    if rtt_ms.is_some_and(|r| r > 0.0 && r < 3.0) { 1e9 / 8.0 } else { 100e6 / 8.0 }
}

/// 처음 회선 추정과 그 출처 (v0.5.2).
struct LinkStart {
    bytes_per_sec: f64,
    remembered: bool,
    key: LinkKey,
    kind: Option<crate::net::PathKind>,
}

/// 같은 기기와의 지난 전송에서 잰 회선 추정 (v0.5.2). 열쇠 = (상대 기기 ID, 경로 종류).
/// 앱이 켜져 있는 동안만 기억한다 — CLI는 한 번 보내고 끝나므로 효과가 없다.
static LINK_MEMORY: LazyLock<Mutex<HashMap<LinkKey, (f64, Instant)>>> = LazyLock::new(Default::default);
/// 기억한 회선 추정을 믿는 시간 (네트워크를 옮겼을 수 있으니 오래 믿지 않는다).
const LINK_MEMORY_TTL: Duration = Duration::from_secs(30 * 60);

/// 처음 회선 추정: 같은 기기·같은 경로 종류로 30분 안에 보낸 적이 있으면 그때 잰 값, 아니면 [`default_link`].
/// 첫 판단 구간(8청크)부터는 실제로 잰 값으로 바뀐다.
fn link_start(conn: &Connection) -> LinkStart {
    let kind = current_path(conn);
    let rtt = crate::net::quic_sample(conn).map(|q| q.rtt_ms);
    let key = (*conn.remote_id().as_bytes(), path_code(kind));
    match recall_link(&key) {
        Some(v) => LinkStart { bytes_per_sec: v, remembered: true, key, kind },
        None => LinkStart { bytes_per_sec: default_link(kind, rtt), remembered: false, key, kind },
    }
}

fn recall_link(key: &LinkKey) -> Option<f64> {
    LINK_MEMORY.lock().expect("link memory").get(key).filter(|(_, at)| at.elapsed() < LINK_MEMORY_TTL).map(|(v, _)| *v)
}

/// 전송이 성공하고 회선을 믿을 만큼 쟀으면 기억한다 (끝날 때의 경로 종류로).
fn remember_link(key: LinkKey, trusted: Option<f64>) {
    if let Some(v) = trusted.filter(|v| v.is_finite() && *v > 0.0) {
        let mut m = LINK_MEMORY.lock().expect("link memory");
        if m.len() > 64 {
            m.retain(|_, (_, at)| at.elapsed() < LINK_MEMORY_TTL);
        }
        m.insert(key, (v, Instant::now()));
    }
}

/// 청크를 키울지 따져 볼 파일인지: 8 MiB 이상이고 기본 청크가 1 MiB보다 작다.
fn wide_candidate(e: &FileEntry) -> bool {
    e.size >= chunk::WIDE_MIN_FILE && (e.chunk_size as u64) < chunk::WIDE_CHUNK
}

/// 파일마다 1/3·2/3 위치에서 128 KiB씩 읽어 zstd 1로 줄여 보고, 1.5배 이상 줄면 `true` (v0.5.2).
/// 파일이 많아도 합계 0.3초를 넘기지 않는다(넘으면 나머지는 기본 청크 그대로).
fn widen_plan(files: &[LocalFile]) -> Vec<bool> {
    const SAMPLE: u64 = 128 * 1024;
    let t = Instant::now();
    files
        .iter()
        .map(|lf| {
            if !wide_candidate(&lf.entry) || t.elapsed() > Duration::from_millis(300) {
                return false;
            }
            let Ok(mut f) = testsw::open_source(&lf.path) else { return false };
            let (mut orig, mut packed) = (0usize, 0usize);
            for k in 1..=2u64 {
                let off = lf.entry.size * k / 3;
                let mut buf = vec![0u8; SAMPLE.min(lf.entry.size - off) as usize];
                if f.seek(SeekFrom::Start(off)).is_err() || f.read_exact(&mut buf).is_err() {
                    return false;
                }
                orig += buf.len();
                packed += Codec::Zstd(1).compress(&buf).len();
            }
            packed > 0 && orig as f64 / packed as f64 >= 1.5
        })
        .collect()
}

/// 받은 청크 형식 이름 (받는 쪽은 레벨을 모른다).
fn codec_name(id: u8) -> String {
    match id {
        compress::ID_RAW => "원본".into(),
        compress::ID_LZ4 => "lz4".into(),
        compress::ID_ZSTD => "zstd".into(),
        compress::ID_ZSTD_STREAM => "zstd 스트림".into(),
        // (v0.6.2) v0.6.1은 받는 쪽 기록에서 xz 스트림을 "알 수 없음(4)"로 적었다.
        compress::ID_XZ_STREAM => "xz 스트림".into(),
        n => format!("알 수 없음({n})"),
    }
}

/// (v0.6.0, C30) 받는 쪽이 PROGRESS를 보내는 간격.
const PROGRESS_EVERY_MS: u64 = 250;

/// 받기가 끝나기 전에 오류·취소(퓨처가 버려짐)로 빠져나가면 임시 파일을 지운다.
/// 성공한 파일은 이미 이름이 바뀌어 `.p2ps-part`가 없으므로 지울 것이 없다.
/// Windows에서 다른 작업이 아직 파일을 열고 있으면 못 지울 수 있다(최선 노력).
/// v0.5.2: 임시 파일 준비·미리 마무리가 백그라운드에서 도므로, `cancelled`를 먼저 세워 그 작업들이
/// 지운 뒤에 파일을 다시 만들지 않게 한다(만들었으면 스스로 지운다).
struct PartCleanup {
    parts: Vec<PathBuf>,
    cancelled: Arc<AtomicBool>,
}

impl Drop for PartCleanup {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::SeqCst);
        for p in &self.parts {
            if p.exists() {
                let _ = std::fs::remove_file(p);
            }
        }
    }
}

/// RP가 받는 중인 파일 하나의 상태.
struct RecvFile {
    /// OFFER 안 순서 (임시 파일을 이 순서대로 만든다).
    idx: usize,
    entry: FileEntry,
    target: PathBuf,
    part: PathBuf,
    hashes: Mutex<Vec<Option<[u8; 32]>>>,
    bad: Mutex<Vec<u64>>,
    /// 받는 동안 열어 두는 임시 파일 (v0.5.1: 청크마다 다시 열지 않는다). v0.5.2: ACCEPT 뒤 백그라운드에서 만들어 넣는다.
    /// v0.5.3: Windows에서는 `DELETE` 권한도 같이 받아 연다 — "끝에서 한꺼번에"는 이 핸들로 이름을 바꾼 뒤 닫는다.
    /// "받는 즉시"는 파일을 다 받으면 미리 마무리가 꺼내 닫는다.
    file: Mutex<Option<Arc<File>>>,
    /// 이름 바꾸기 전용 핸들 (v0.5.3, Windows "받는 즉시"만, `DELETE` 권한만): 쓰기 핸들을 일찍 닫아도
    /// 끝에서 파일을 경로로 다시 열지 않고 이름을 바꾼다.
    renamer: Mutex<Option<File>>,
    /// 임시 파일에 출처 표시를 붙였는지 (v0.5.3: 만들 때 / 다 받았을 때 / 끝에서).
    marked: AtomicBool,
    /// 아직 안 온 청크 수. 0이 되면 미리 마무리(저장 확정 등)를 바로 백그라운드로 시작한다.
    left: AtomicU64,
    /// 미리 마무리 작업 (v0.5.2, v0.5.1은 저장 확정만).
    early: Mutex<Option<tokio::task::JoinHandle<Early>>>,
}

/// 미리 마무리 결과 (v0.5.2).
#[derive(Debug, Clone, Copy, Default)]
struct Early {
    synced: bool,
    closed: bool,
    /// 끝난 시각 (v0.5.4, 단계별 시간 "받는 중 작업 … (마지막 파일까지)"용).
    done_at: Option<Instant>,
}

/// 임시 파일 준비 상황 (v0.5.2): 앞에서부터 몇 개를 만들었는지, 실패했으면 이유.
#[derive(Debug, Clone, Default)]
struct PrepState {
    created: usize,
    failed: Option<String>,
}

/// 단계별 시간 모으기 (나노초, 여러 작업이 같이 더함).
#[derive(Default)]
struct StepClock {
    prep_wall: AtomicU64,
    prep_create: AtomicU64,
    prep_size: AtomicU64,
    prep_renamer: AtomicU64,
    create_motw: AtomicU64,
    create_motw_files: AtomicUsize,
    early_sync: AtomicU64,
    early_motw: AtomicU64,
    early_close: AtomicU64,
    early_files: AtomicUsize,
    fin_early_last: AtomicU64,
    fin_early_wait: AtomicU64,
    fin_seat: AtomicU64,
    fin_rename: AtomicU64,
    fin_rename_wall: AtomicU64,
    fin_close: AtomicU64,
    fin_close_files: AtomicUsize,
    fin_close_wall: AtomicU64,
    late_sync: AtomicU64,
    late_motw: AtomicU64,
    late_files: AtomicUsize,
}

impl StepClock {
    fn add(c: &AtomicU64, d: Duration) {
        c.fetch_add(d.as_nanos().min(u64::MAX as u128) as u64, Ordering::Relaxed);
    }
    fn max(c: &AtomicU64, d: Duration) {
        c.fetch_max(d.as_nanos().min(u64::MAX as u128) as u64, Ordering::Relaxed);
    }
    fn get(c: &AtomicU64) -> Duration {
        Duration::from_nanos(c.load(Ordering::Relaxed))
    }
    fn steps(&self, files: usize, finish: FinishMode, motw_when: MotwWhen) -> RecvSteps {
        RecvSteps {
            files,
            finish,
            motw_when,
            auto_early: false,
            prep_wall: Self::get(&self.prep_wall),
            prep_create: Self::get(&self.prep_create),
            prep_size: Self::get(&self.prep_size),
            prep_renamer: Self::get(&self.prep_renamer),
            create_motw_files: self.create_motw_files.load(Ordering::Relaxed),
            create_motw: Self::get(&self.create_motw),
            early_files: self.early_files.load(Ordering::Relaxed),
            early_sync: Self::get(&self.early_sync),
            early_motw: Self::get(&self.early_motw),
            early_close: Self::get(&self.early_close),
            fin_early_last: Self::get(&self.fin_early_last),
            fin_early_wait: Self::get(&self.fin_early_wait),
            fin_seat: Self::get(&self.fin_seat),
            fin_rename: Self::get(&self.fin_rename),
            fin_rename_wall: Self::get(&self.fin_rename_wall),
            fin_close_files: self.fin_close_files.load(Ordering::Relaxed),
            fin_close: Self::get(&self.fin_close),
            fin_close_wall: Self::get(&self.fin_close_wall),
            close_deferred: 0,
            late_files: self.late_files.load(Ordering::Relaxed),
            late_sync: Self::get(&self.late_sync),
            late_motw: Self::get(&self.late_motw),
        }
    }
}

/// 받은 파일을 동시에 몇 개까지 마무리(이름 바꾸기 등)할지 (v0.5.1).
const FINISH_PARALLEL: usize = 8;
/// 다 받은 파일의 미리 마무리를 받는 중에 동시에 몇 개까지 할지 (v0.5.1: 저장 확정만, v0.5.2: + 출처 표시·닫기).
const SYNC_PARALLEL: usize = 4;
/// 만들 때 출처 표시를 붙이는 작업자 수 (v0.5.3). 임시 파일 준비(한 줄)를 늦추지 않게 따로 돈다.
const MOTW_PARALLEL: usize = 2;
/// "끝에서 한꺼번에"로 받을 수 있는 파일 수 (v0.5.4) [제안]. 넘으면 그 전송은 "받는 즉시"로 받는다:
/// 끝까지 열어 두는 핸들 수에 상한을 두고, "완료" 뒤에 백신 검사가 한꺼번에 너무 많이 몰리지 않게
/// (12/13 실측: 작은 파일 하나당 내용 검사 약 30 ms → 2,000개면 약 60초어치 CPU).
pub const END_MODE_MAX_FILES: usize = 2000;
/// 두 단계 마무리의 "한꺼번에 닫기"에 쓰는 스레드 수 (v0.5.4). 닫기는 검사를 기다리지 않고 파일당 약 1 ms.
const CLOSE_PARALLEL: usize = 8;

/// 이번 전송의 마무리 방식 (v0.5.4): 설정이 "끝에서 한꺼번에"여도 파일이 많으면 "받는 즉시". 두 번째 값 = 자동으로 바꿨는지.
fn effective_finish(wanted: FinishMode, files: usize) -> (FinishMode, bool) {
    if wanted == FinishMode::End && files > END_MODE_MAX_FILES { (FinishMode::Early, true) } else { (wanted, false) }
}

/// 임시 파일(쓰기 핸들)을 만든다. Windows는 `DELETE` 권한도 같이 받아 둔다 — 나중에 경로로 다시 열지 않고
/// 이 핸들로 이름을 바꾸려고 (v0.5.3). 공유 모드는 Rust 기본(읽기·쓰기·삭제 모두 허용).
fn create_part(path: &Path) -> std::io::Result<File> {
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create(true).truncate(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{DELETE, FILE_GENERIC_WRITE};
        o.access_mode(FILE_GENERIC_WRITE | DELETE);
    }
    o.open(path)
}

/// 이름 바꾸기 전용 핸들 (`DELETE` 권한만, Windows). 다른 OS는 필요 없다(경로로 바꾼다).
#[cfg(windows)]
fn open_renamer(path: &Path) -> std::io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::DELETE;
    std::fs::OpenOptions::new().access_mode(DELETE).open(path)
}

/// 임시 파일 준비 옵션 (v0.5.3).
struct PrepOpts {
    /// 이름 바꾸기 전용 핸들도 연다 (Windows "받는 즉시").
    renamer: bool,
    /// 만든 파일을 출처 표시 작업자에게 넘긴다 ("만들 때").
    motw: Option<std::sync::mpsc::Sender<Arc<RecvFile>>>,
}

/// 임시 파일을 OFFER 순서대로 만든다 (v0.5.2, ACCEPT 뒤 백그라운드). 하나 만들 때마다 `tx`로 알린다.
/// 취소되면(`cancelled`) 멈추고, 방금 만든 파일은 지운다.
fn prepare_parts(
    order: Vec<Arc<RecvFile>>,
    tx: watch::Sender<PrepState>,
    cancelled: Arc<AtomicBool>,
    clock: Arc<StepClock>,
    opts: PrepOpts,
) -> Result<()> {
    let t0 = Instant::now();
    for (i, rf) in order.iter().enumerate() {
        if cancelled.load(Ordering::SeqCst) {
            break;
        }
        let made = (|| -> Result<(File, Option<File>)> {
            if let Some(parent) = rf.target.parent() {
                std::fs::create_dir_all(parent).with_context(|| format!("폴더를 만들 수 없어요: {}", parent.display()))?;
            }
            let t = Instant::now();
            let file = create_part(&rf.part).with_context(|| format!("임시 파일을 만들 수 없어요: {}", rf.part.display()))?;
            StepClock::add(&clock.prep_create, t.elapsed());
            let t = Instant::now();
            file.set_len(rf.entry.size).context("저장 공간이 모자라요")?;
            StepClock::add(&clock.prep_size, t.elapsed());
            #[cfg(windows)]
            let renamer = if opts.renamer {
                let t = Instant::now();
                let r = open_renamer(&rf.part).ok();
                StepClock::add(&clock.prep_renamer, t.elapsed());
                r
            } else {
                None
            };
            #[cfg(not(windows))]
            let renamer = {
                let _ = opts.renamer;
                None
            };
            Ok((file, renamer))
        })();
        match made {
            Ok((file, renamer)) => {
                if cancelled.load(Ordering::SeqCst) {
                    drop(file);
                    drop(renamer);
                    let _ = std::fs::remove_file(&rf.part);
                    break;
                }
                *rf.file.lock().expect("lock") = Some(Arc::new(file));
                *rf.renamer.lock().expect("lock") = renamer;
                tx.send_modify(|st| st.created = i + 1);
                if let Some(m) = &opts.motw {
                    let _ = m.send(rf.clone());
                }
            }
            Err(e) => {
                let msg = format!("{e:#}");
                tx.send_modify(|st| st.failed = Some(msg));
                StepClock::add(&clock.prep_wall, t0.elapsed());
                return Err(e);
            }
        }
    }
    StepClock::add(&clock.prep_wall, t0.elapsed());
    Ok(())
}

/// 만들 때 출처 표시 (v0.5.3): 쓰기 핸들이 아직 열려 있을 때만 붙인다(핸들을 쥔 채로 — 취소로 지워지는 중이면
/// Windows가 스트림 열기를 거절하므로 빈 파일이 다시 생기지 않는다). 이미 닫혔으면 끝에서 붙인다.
fn mark_part(rf: &RecvFile, cancelled: &AtomicBool, clock: &StepClock) {
    if cancelled.load(Ordering::SeqCst) || rf.marked.load(Ordering::SeqCst) {
        return;
    }
    let Some(hold) = rf.file.lock().expect("lock").clone() else { return };
    let t = Instant::now();
    if sanitize::mark_of_the_web(&rf.part) {
        rf.marked.store(true, Ordering::SeqCst);
        clock.create_motw_files.fetch_add(1, Ordering::Relaxed);
    }
    StepClock::add(&clock.create_motw, t.elapsed());
    drop(hold);
}

/// `idx`번째 임시 파일이 만들어질 때까지 기다린다 (보통 이미 있음).
async fn wait_part(rx: &mut watch::Receiver<PrepState>, idx: usize) -> Result<()> {
    loop {
        {
            let st = rx.borrow_and_update();
            if st.created > idx {
                return Ok(());
            }
            if let Some(e) = &st.failed {
                bail!("{e}");
            }
        }
        if rx.changed().await.is_err() {
            if rx.borrow().created > idx {
                return Ok(());
            }
            bail!("임시 파일 준비가 중단됐어요");
        }
    }
}

/// 파일을 다 받았을 때 백그라운드에서: 저장 확정(fsync) → (다 받았을 때 방식이면) 출처 표시 → (받는 즉시 방식이면) 닫기.
/// Windows 백신은 쓴 파일을 **닫을 때** 내용을 검사한다(v0.5.2 실측: Defender 성능 분석기에서 받은 파일 검사가 전부
/// OnClose, 파일당 약 30 ms, 여러 파일을 동시에 검사). 닫기 자체는 검사를 기다리지 않고 바로 돌아온다(파일당 0.2 ms).
/// - "받는 즉시"(v0.5.2): 여기서 닫아 검사를 데이터 받기와 겹친다 → 받는 PC CPU를 나눠 써서 데이터 구간이 늘었다.
/// - "끝에서 한꺼번에"(v0.5.3): 닫지 않는다. 끝에서 이 핸들로 이름을 바꾼 뒤 닫는다 → 검사는 "완료" 뒤에 돈다.
///   (v0.5.4: 모든 파일 이름을 바꾼 다음 한꺼번에 닫는다 — `finish_file`·`close_all`.)
fn early_finish(rf: &RecvFile, close: bool, mark: bool, cancelled: &AtomicBool, clock: &StepClock) -> Early {
    let mut out = Early::default();
    let file = if close { rf.file.lock().expect("lock").take() } else { rf.file.lock().expect("lock").clone() };
    let Some(file) = file else { return out };
    let t = Instant::now();
    out.synced = file.sync_all().is_ok();
    StepClock::add(&clock.early_sync, t.elapsed());
    if mark && !rf.marked.load(Ordering::SeqCst) {
        let t = Instant::now();
        // 지워진 뒤에 대체 데이터 스트림을 쓰면 빈 파일이 새로 생기므로 확인하고 쓴다 (핸들을 쥔 채로).
        if !cancelled.load(Ordering::SeqCst) && rf.part.exists() && sanitize::mark_of_the_web(&rf.part) {
            rf.marked.store(true, Ordering::SeqCst);
        }
        StepClock::add(&clock.early_motw, t.elapsed());
    }
    if close {
        // 다른 스트림·출처 표시 작업자가 잠깐 들고 있던 핸들 복제본이 놓일 때까지 (보통 바로). 2초가 지나면 그냥 놓는다.
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut file = file;
        let owned = loop {
            match Arc::try_unwrap(file) {
                Ok(f) => break Some(f),
                Err(a) if Instant::now() < deadline => {
                    file = a;
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(_) => break None,
            }
        };
        if let Some(f) = owned {
            let t = Instant::now();
            drop(f);
            StepClock::add(&clock.early_close, t.elapsed());
            out.closed = true;
        }
    }
    clock.early_files.fetch_add(1, Ordering::Relaxed);
    if cancelled.load(Ordering::SeqCst) && close {
        let _ = std::fs::remove_file(&rf.part);
    }
    out.done_at = Some(Instant::now());
    out
}

/// 이름 바꾸기 한 번. Windows는 열어 둔 핸들(`DELETE` 권한)로 바꾼다 — 경로로 파일을 다시 열지 않으므로
/// 막 시작된 백신 검사를 기다리지 않는다. 같은 이름이 있으면 덮어쓰지 않고 `AlreadyExists`.
/// 핸들로 못 바꾸면(오래된 파일 시스템·긴 경로 등) 경로로 바꾼다(먼저 같은 이름이 있는지 본다 — 아주 짧은 틈은 남음).
fn rename_once(handle: Option<&File>, part: &Path, to: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        if let Some(f) = handle {
            match rename_by_handle(f, to) {
                Ok(()) => return Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return Err(e),
                Err(_) => {}
            }
        }
    }
    #[cfg(not(windows))]
    let _ = handle;
    if to.exists() {
        return Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists));
    }
    std::fs::rename(part, to)
}

/// `SetFileInformationByHandle(FileRenameInfo)`로 이름을 바꾼다 (`ReplaceIfExists = FALSE`: 덮어쓰지 않음).
/// 구조체 크기 계산은 Rust 표준 라이브러리 `fs::rename`의 대안 경로와 같다.
#[cfg(windows)]
fn rename_by_handle(f: &File, to: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{FILE_RENAME_INFO, FileRenameInfo, SetFileInformationByHandle};
    // 전체 경로로 넘긴다 (CLI `-o .`처럼 상대 경로일 수 있음).
    let to = std::path::absolute(to)?;
    let name: Vec<u16> = to.as_os_str().encode_wide().collect();
    let name_bytes = name.len() * 2;
    let offset = std::mem::offset_of!(FILE_RENAME_INFO, FileName);
    let size = offset + name_bytes + 2;
    // u64 단위로 잡아 정렬을 맞춘다 (HANDLE 정렬 8).
    let mut buf = vec![0u64; size.div_ceil(8)];
    let info = buf.as_mut_ptr().cast::<FILE_RENAME_INFO>();
    // SAFETY: buf는 size 바이트 이상이고 8바이트 정렬이다. 이름은 FileName 자리부터 name_bytes만큼 복사한다(끝 0은 이미 0).
    unsafe {
        (*info).Anonymous.Flags = 0;
        (*info).RootDirectory = std::ptr::null_mut();
        (*info).FileNameLength = name_bytes as u32;
        std::ptr::copy_nonoverlapping(name.as_ptr(), (&raw mut (*info).FileName).cast::<u16>(), name.len());
    }
    // SAFETY: 핸들은 살아 있는 File의 것이고, 버퍼 크기를 정확히 넘긴다.
    let ok = unsafe { SetFileInformationByHandle(f.as_raw_handle(), FileRenameInfo, info.cast(), size as u32) };
    if ok == 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) }
}

/// 임시 파일을 최종 이름으로 바꾼다 (v0.5.3). 같은 이름 파일이 이미 있거나 그사이 생기면 덮어쓰지 않고 `이름 (n)`으로.
fn rename_part(handle: Option<&File>, part: &Path, target: &Path) -> Result<PathBuf> {
    let mut want = if target.exists() { sanitize::unique_path(target, &[]) } else { target.to_path_buf() };
    for _ in 0..8 {
        match rename_once(handle, part, &want) {
            Ok(()) => return Ok(want),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => want = sanitize::unique_path(target, &[]),
            Err(e) => return Err(e).with_context(|| format!("파일 이름을 바꾸지 못했어요: {}", want.display())),
        }
    }
    bail!("같은 이름 파일이 계속 생겨서 이름을 바꾸지 못했어요: {}", target.display())
}

/// 두 단계 마무리에서 2단계(한꺼번에 닫기)까지 잡아 두는 핸들 (v0.5.4).
struct Held {
    file: Option<Arc<File>>,
    renamer: Option<File>,
}

impl Held {
    fn is_empty(&self) -> bool {
        self.file.is_none() && self.renamer.is_none()
    }
}

/// 핸들을 닫고 시간을 잰다. Windows 백신의 내용 검사는 이때 시작되고, 닫기는 검사를 기다리지 않는다(파일당 약 1 ms).
fn close_now(h: Held, clock: &StepClock) {
    if h.is_empty() {
        return;
    }
    let t = Instant::now();
    drop(h);
    StepClock::add(&clock.fin_close, t.elapsed());
    clock.fin_close_files.fetch_add(1, Ordering::Relaxed);
}

/// 파일 하나 마무리 (v0.5.4에서 함수로 뺌, `spawn_blocking` 안에서 돈다):
/// (해시가 틀렸으면 닫고 지움) → (미리 못 했으면) 저장 확정 → (아직이면) 임시 파일에 출처 표시 → 이름 바꾸기.
/// - `keep_open`("끝에서 한꺼번에", v0.5.4 두 단계): 이름을 바꾼 뒤 **닫지 않고** 핸들을 돌려준다.
///   모든 파일의 이름을 다 바꾸고 VERIFIED를 보낸 다음 `close_all`이 한꺼번에 닫는다 → 이름을 바꾸는 동안에는
///   아무 파일도 닫히지 않았으니 백신 내용 검사가 돌지 않고, 검사는 "완료" 뒤에 몰아서 돈다.
///   (v0.5.3은 파일마다 [이름 바꾸기 → 닫기]라, 먼저 닫힌 파일의 검사 약 11개가 남은 이름 바꾸기와 CPU를 다퉈
///   이름 바꾸기가 파일당 16~23 ms로 느려졌다 — 12/13 Defender 녹화.)
/// - 아니면("받는 즉시"): 이름을 바꾸고 바로 닫는다(전용 핸들, v0.5.3과 같음).
///
/// 돌려주는 값: (저장된 경로 — 해시가 틀렸으면 None, 2단계까지 잡아 둘 핸들).
fn finish_file(
    rf: &RecvFile,
    ok: bool,
    early: Option<Early>,
    file: Option<Arc<File>>,
    renamer: Option<File>,
    keep_open: bool,
    clock: &StepClock,
) -> Result<(Option<PathBuf>, Option<Held>)> {
    if !ok {
        drop(file);
        drop(renamer);
        let _ = std::fs::remove_file(&rf.part);
        return Ok((None, None));
    }
    if early.is_none() {
        clock.late_files.fetch_add(1, Ordering::Relaxed);
    }
    // 저장 확정 (미리 못 한 파일)
    if !early.is_some_and(|e| e.synced)
        && let Some(f) = &file
    {
        let t = Instant::now();
        let _ = f.sync_all();
        StepClock::add(&clock.late_sync, t.elapsed());
    }
    // 출처 표시 (아직이면) — 이름을 바꾸기 전에 임시 파일에. 진짜 이름이 표시 없이 드러나는 순간이 없게.
    if !rf.marked.load(Ordering::SeqCst) {
        let t = Instant::now();
        if sanitize::mark_of_the_web(&rf.part) {
            rf.marked.store(true, Ordering::SeqCst);
        }
        StepClock::add(&clock.late_motw, t.elapsed());
    }
    // 이름 바꾸기: 전용 핸들(받는 즉시) → 쓰기 핸들(끝에서 한꺼번에) → 경로
    let t = Instant::now();
    let handle = renamer.as_ref().or(file.as_deref());
    let final_path = rename_part(handle, &rf.part, &rf.target)?;
    StepClock::add(&clock.fin_rename, t.elapsed());
    let held = Held { file, renamer };
    let held = if keep_open {
        Some(held)
    } else {
        close_now(held, clock);
        None
    };
    // FAT32 등 임시 파일에 못 붙였으면 최종 경로에 한 번 더 (보통 똑같이 실패하고 조용히 넘어감)
    if !rf.marked.load(Ordering::SeqCst) {
        let t = Instant::now();
        sanitize::mark_of_the_web(&final_path);
        StepClock::add(&clock.late_motw, t.elapsed());
    }
    Ok((Some(final_path), held.filter(|h| !h.is_empty())))
}

/// "완료" 뒤로 미룬 닫기 (v0.5.5).
///
/// v0.5.4 실측(12/13 16:09, Defender CSV): 2단계에서 닫자마자 내용 검사 약 230개가 한꺼번에 시작해 CPU를 차지했고,
/// 남은 닫기(파일당 3.9~18.6 ms)와 결과 로그 쓰기가 밀려 받는 쪽 완료 화면만 0.2~0.9초 늦었다(보내는 쪽은 이미 완료).
/// 이제 받는 쪽도 1단계(이름 바꾸기·VERIFIED)까지를 "완료"로 보고, 닫기는 결과를 보여 준 뒤 시작한다.
/// 바뀌지 않는 것: 파일 내용·저장 확정·이름·출처 표시(만들 때 이미 붙음)·검사 횟수와 대상.
/// 닫기가 끝나기 전에 앱이 그 파일을 열려고 하면 `wait_background_closes`로 먼저 기다린다(검사가 시작된 뒤에 열리게).
#[derive(Clone, Default)]
pub struct Closing(Option<Arc<ClosingInner>>);

struct ClosingInner {
    files: usize,
    held: Mutex<Option<Vec<Held>>>,
    clock: Arc<StepClock>,
    result: Mutex<Option<String>>,
    cv: std::sync::Condvar,
}

/// 아직 안 끝난 "완료 뒤 닫기" 수 (앱의 [열기]·[보기]·폴더 열기가 기다린다).
static PENDING_CLOSES: Mutex<usize> = Mutex::new(0);
static PENDING_CV: std::sync::Condvar = std::sync::Condvar::new();

impl std::fmt::Debug for Closing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.0 {
            None => f.write_str("Closing(None)"),
            Some(c) => write!(f, "Closing({} files, done={})", c.files, c.result.lock().map(|r| r.is_some()).unwrap_or(false)),
        }
    }
}

impl Closing {
    fn new(held: Vec<Held>, clock: Arc<StepClock>) -> Self {
        if held.is_empty() {
            return Self(None);
        }
        *PENDING_CLOSES.lock().expect("pending") += 1;
        Self(Some(Arc::new(ClosingInner {
            files: held.len(),
            held: Mutex::new(Some(held)),
            clock,
            result: Mutex::new(None),
            cv: std::sync::Condvar::new(),
        })))
    }

    /// 닫을 파일 수 (없으면 0).
    pub fn files(&self) -> usize {
        self.0.as_ref().map_or(0, |c| c.files)
    }

    /// 뒤에서 닫기 시작 (여러 번 불러도 한 번만).
    pub fn start(&self) {
        let Some(c) = &self.0 else { return };
        let Some(held) = c.held.lock().expect("held").take() else { return };
        let c = c.clone();
        let spawned = std::thread::Builder::new().name("p2ps-close".into()).spawn({
            let c = c.clone();
            move || c.finish(held)
        });
        if let Err(e) = spawned {
            // 스레드를 못 만들면 여기서 닫는다 (핸들은 위 클로저와 함께 이미 놓였다).
            tracing::warn!("닫기 스레드를 못 만들었어요: {e}");
            c.done("완료 뒤 한꺼번에 닫기: 스레드를 못 만들어 바로 닫음".into());
        }
    }

    /// 닫기가 끝날 때까지 기다린다(필요하면 시작). 끝나면 로그 한 줄, 시간 안에 안 끝나면 None.
    pub fn wait(&self, timeout: Duration) -> Option<String> {
        let c = self.0.as_ref()?;
        self.start();
        let g = c.result.lock().expect("result");
        let (g, _) = c.cv.wait_timeout_while(g, timeout, |r| r.is_none()).expect("cv");
        g.clone()
    }
}

impl ClosingInner {
    fn finish(&self, held: Vec<Held>) {
        let n = held.len();
        close_all(held, &self.clock);
        let per = Duration::from_nanos(self.clock.fin_close.load(Ordering::Relaxed)).as_secs_f64() * 1000.0 / n.max(1) as f64;
        self.done(format!(
            "완료 뒤 한꺼번에 닫기 {n}개 {:.2}초(합계 {:.2}초, 파일당 {per:.1} ms) — 백신 내용 검사는 이때부터",
            Duration::from_nanos(self.clock.fin_close_wall.load(Ordering::Relaxed)).as_secs_f64(),
            Duration::from_nanos(self.clock.fin_close.load(Ordering::Relaxed)).as_secs_f64(),
        ));
    }

    fn done(&self, text: String) {
        let mut r = self.result.lock().expect("result");
        if r.is_some() {
            return;
        }
        *r = Some(text);
        self.cv.notify_all();
        drop(r);
        let mut p = PENDING_CLOSES.lock().expect("pending");
        *p = p.saturating_sub(1);
        PENDING_CV.notify_all();
    }
}

impl Drop for ClosingInner {
    fn drop(&mut self) {
        // 아무도 시작하지 않고 버려졌으면(오류 경로 등) 여기서 닫고 셈을 맞춘다.
        if let Some(held) = self.held.lock().ok().and_then(|mut h| h.take()) {
            self.finish(held);
        }
    }
}

/// 아직 안 끝난 "완료 뒤 닫기"가 모두 끝날 때까지 기다린다 (v0.5.5). 다 끝났으면 true.
/// 앱에서 방금 받은 파일을 열기 전에 부른다 — 닫기(= 백신 내용 검사 시작)보다 먼저 열리지 않게.
pub fn wait_background_closes(timeout: Duration) -> bool {
    let g = PENDING_CLOSES.lock().expect("pending");
    let (g, _) = PENDING_CV.wait_timeout_while(g, timeout, |n| *n > 0).expect("cv");
    *g == 0
}

/// 두 단계 마무리의 2단계 (v0.5.4): 잡아 둔 핸들을 한꺼번에 닫는다(스레드 `CLOSE_PARALLEL`개).
fn close_all(mut held: Vec<Held>, clock: &StepClock) {
    if held.is_empty() {
        return;
    }
    let t = Instant::now();
    let per = held.len().div_ceil(CLOSE_PARALLEL);
    std::thread::scope(|s| {
        while !held.is_empty() {
            let part = held.split_off(held.len().saturating_sub(per));
            s.spawn(move || {
                for h in part {
                    close_now(h, clock);
                }
            });
        }
    });
    StepClock::add(&clock.fin_close_wall, t.elapsed());
}

/// 파일의 `off` 위치에 `buf`를 끝까지 쓴다. 파일 위치(커서)를 쓰지 않아 여러 스트림이 같은 핸들로 써도 된다.
#[cfg(unix)]
fn write_all_at(f: &File, buf: &[u8], off: u64) -> std::io::Result<()> {
    std::os::unix::fs::FileExt::write_all_at(f, buf, off)
}

#[cfg(windows)]
fn write_all_at(f: &File, mut buf: &[u8], mut off: u64) -> std::io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        match f.seek_write(buf, off) {
            Ok(0) => return Err(std::io::Error::new(std::io::ErrorKind::WriteZero, "파일에 쓰지 못했어요")),
            Ok(n) => {
                buf = &buf[n..];
                off += n as u64;
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// RP: 받을지 물어볼 때 UI에 넘기는 정보.
pub struct OfferView<'a> {
    pub offer: &'a Offer,
    /// 파일별 저장 예정 위치 (안전 규칙 적용 후).
    pub targets: &'a [PathBuf],
    pub peer_app: &'a str,
    /// 상대 별명 (정리한 뒤, 없으면 빈 문자열).
    pub peer_name: &'a str,
}

/// "받을까요?"의 답. `bool`에서 바로 바꿀 수 있다 (참 = 물어본 폴더에 받기).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    No,
    Yes,
    /// 받되, 물어본 폴더 말고 여기에 (v0.7.0 "저장 위치 바꾸기").
    YesIn(PathBuf),
}

impl From<bool> for Answer {
    fn from(yes: bool) -> Self {
        if yes { Answer::Yes } else { Answer::No }
    }
}

/// 받은 파일 목록을 `out_dir` 안의 안전한 경로로 바꾼다 (D17). 이미 있는 이름이면 뒤에 번호를 붙인다.
pub fn targets_in<'a>(out_dir: &Path, rel_paths: impl Iterator<Item = &'a str>) -> Result<Vec<PathBuf>> {
    let mut targets: Vec<PathBuf> = Vec::new();
    for rel in rel_paths {
        let rel = sanitize::sanitize_rel_path(rel)?;
        let t = sanitize::unique_path(&out_dir.join(rel), &targets);
        targets.push(t);
    }
    Ok(targets)
}

/// RP: 연결된 SP로부터 파일을 받는다. `decide`가 false를 돌려주면 받지 않는다.
pub async fn receive<F, Fut>(conn: &Connection, out_dir: &Path, decide: F, progress: Arc<Progress>) -> Result<Report>
where
    F: FnOnce(OfferView<'_>) -> Fut,
    Fut: std::future::Future,
    Fut::Output: Into<Answer>,
{
    match receive_inner(conn, out_dir, decide, progress).await {
        Ok(r) => Ok(r),
        Err(e) => Err(explain_failure(conn, e).await),
    }
}

async fn receive_inner<F, Fut>(conn: &Connection, out_dir: &Path, decide: F, progress: Arc<Progress>) -> Result<Report>
where
    F: FnOnce(OfferView<'_>) -> Fut,
    Fut: std::future::Future,
    Fut::Output: Into<Answer>,
{
    prewarm_receive();
    // SP가 승인해야 제어 스트림을 연다. 거절하면 연결이 닫힌다.
    let (mut ctl_tx, mut ctl_rx) = conn.accept_bi().await.map_err(|e| anyhow::anyhow!(explain_close(&e)))?;
    let peer: Hello = proto::expect(&mut ctl_rx, FrameType::Hello).await?;
    tell_look(conn, &peer);
    proto::write_msg(&mut ctl_tx, FrameType::Hello, &hello_rx().await).await?;
    let offer: Offer = proto::expect(&mut ctl_rx, FrameType::Offer).await?;
    ensure!(
        (1..=MAX_DATA_STREAMS).contains(&offer.data_streams),
        "데이터 스트림 개수가 이상해요: {}",
        offer.data_streams
    );

    for f in &offer.files {
        ensure!(
            f.chunk_size.is_power_of_two() && (chunk::MIN_CHUNK..=chunk::MAX_CHUNK).contains(&(f.chunk_size as u64)),
            "청크 크기가 규칙에 맞지 않아요: {}",
            f.chunk_size
        );
    }
    // 파일 이름 안전 규칙 (D17)
    let mut targets = targets_in(out_dir, offer.files.iter().map(|f| f.rel_path.as_str()))?;

    let peer_name = sanitize::sanitize_display_name(&peer.name);
    let mut report = Report { peer_app: peer.app.clone(), peer_name: peer_name.clone(), ..Default::default() };
    let answer: Answer = decide(OfferView { offer: &offer, targets: &targets, peer_app: &peer.app, peer_name: &peer_name }).await.into();
    if let Answer::YesIn(dir) = &answer {
        targets = targets_in(dir, offer.files.iter().map(|f| f.rel_path.as_str()))?;
    }
    if answer == Answer::No {
        report.declined = true;
        progress.set_phase(Phase::Done);
        proto::write_msg(&mut ctl_tx, FrameType::Accept, &Accept { accepted_ids: vec![], have_ranges: Default::default() }).await?;
        let _ = ctl_tx.finish();
        let _ = tokio::time::timeout(Duration::from_secs(3), conn.closed()).await;
        return Ok(report);
    }

    // 임시 파일 준비 (v0.5.2: ACCEPT를 먼저 보내고 백그라운드에서 OFFER 순서대로 만든다 — 파일 289개 만들기에
    // 0.24초가 걸리는 동안 보내는 쪽이 기다리지 않게. 청크는 자기 파일이 만들어질 때까지 기다린다).
    // 남은 공간은 앱·CLI가 받을지 묻기 전에 이미 확인한다. 정리 목록을 state보다 먼저 만든다.
    let parts: Vec<PathBuf> = targets.iter().map(|t| sanitize::part_path(t)).collect();
    let cancelled = Arc::new(AtomicBool::new(false));
    let cleanup = PartCleanup { parts: parts.clone(), cancelled: cancelled.clone() };
    let clock = Arc::new(StepClock::default());
    // 이번 받기의 마무리 방식 (v0.5.3). 도중에 설정을 바꿔도 이 전송에는 그대로.
    // v0.5.4: 파일이 2,000개보다 많으면 "끝에서 한꺼번에" 대신 "받는 즉시"로 (핸들 수·완료 뒤 검사 몰림에 상한).
    let (fmode, auto_early) = effective_finish(finish_mode(), offer.files.len());
    let mwhen = motw_when();
    let mut state: HashMap<u32, Arc<RecvFile>> = HashMap::new();
    for (idx, ((f, target), part)) in offer.files.iter().zip(&targets).zip(parts).enumerate() {
        let n = chunk_count(f.size, f.chunk_size);
        let prev = state.insert(
            f.file_id,
            Arc::new(RecvFile {
                idx,
                entry: f.clone(),
                target: target.clone(),
                part,
                hashes: Mutex::new(vec![None; n as usize]),
                bad: Mutex::new(vec![]),
                file: Mutex::new(None),
                renamer: Mutex::new(None),
                marked: AtomicBool::new(false),
                left: AtomicU64::new(n),
                early: Mutex::new(None),
            }),
        );
        ensure!(prev.is_none(), "같은 파일 번호가 두 번 왔어요: {}", f.file_id);
    }
    let state = Arc::new(state);
    // 만들 때 출처 표시 (v0.5.3): 준비 작업이 만든 파일을 작업자 2개가 받아 붙인다 (준비는 한 줄이라 늦추지 않게).
    let (motw_tx, motw_jobs) = if mwhen == MotwWhen::Create {
        let (tx, rx) = std::sync::mpsc::channel::<Arc<RecvFile>>();
        let rx = Arc::new(Mutex::new(rx));
        let jobs: Vec<_> = (0..MOTW_PARALLEL)
            .map(|_| {
                let (rx, cancelled, clock) = (rx.clone(), cancelled.clone(), clock.clone());
                tokio::task::spawn_blocking(move || {
                    loop {
                        let next = rx.lock().expect("motw rx").recv();
                        match next {
                            Ok(rf) => mark_part(&rf, &cancelled, &clock),
                            Err(_) => break,
                        }
                    }
                })
            })
            .collect();
        (Some(tx), jobs)
    } else {
        (None, Vec::new())
    };
    let (prep_tx, prep_rx) = watch::channel(PrepState::default());
    let prep_job = {
        let order: Vec<Arc<RecvFile>> = offer.files.iter().map(|f| state[&f.file_id].clone()).collect();
        let (cancelled, clock) = (cancelled.clone(), clock.clone());
        // 이름 바꾸기 전용 핸들도 끝까지 열려 있으므로, 파일이 아주 많으면(자동으로 받는 즉시가 된 경우) 열지 않고 경로로 바꾼다.
        let opts = PrepOpts { renamer: fmode == FinishMode::Early && !auto_early, motw: motw_tx };
        tokio::task::spawn_blocking(move || prepare_parts(order, prep_tx, cancelled, clock, opts))
    };
    let total: u64 = offer.files.iter().map(|f| f.size).sum();
    progress.total.store(total, Ordering::Relaxed);
    progress.set_plan(offer.files.iter().map(|f| PlanItem { size: f.size, est: f.est }).collect());
    progress.set_phase(Phase::Transferring);
    report.bytes = total;
    let accepted_ids: Vec<u32> = offer.files.iter().map(|f| f.file_id).collect();
    proto::write_msg(&mut ctl_tx, FrameType::Accept, &Accept { accepted_ids: accepted_ids.clone(), have_ranges: Default::default() })
        .await?;

    let start = Instant::now();
    // (v0.6.0, C30) 보내는 쪽이 받을 수 있으면(caps) 250 ms마다 "여기까지 받아 썼어요"를 알린다. 제어 스트림 쓰기는
    // 데이터 구간 동안 이 작업이 맡고, 데이터가 끝나면 마지막 값을 한 번 보내고 돌려준다(VERIFIED는 그 뒤).
    let send_progress = peer.caps.iter().any(|c| c == proto::CAP_RX_PROGRESS);
    let (prog_stop, prog_job) = if send_progress {
        let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel::<()>();
        let progress = progress.clone();
        let mut tx = ctl_tx;
        let job = tokio::spawn(async move {
            let msg = |p: &Progress| proto::ProgressMsg {
                written: p.done.load(Ordering::Relaxed),
                wire: p.wire.load(Ordering::Relaxed),
                ms: start.elapsed().as_millis().min(u32::MAX as u128) as u32,
            };
            let mut iv = tokio::time::interval(Duration::from_millis(PROGRESS_EVERY_MS));
            iv.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut ok = true;
            loop {
                tokio::select! {
                    _ = &mut stop_rx => break,
                    _ = iv.tick() => {
                        if ok {
                            ok = proto::write_msg(&mut tx, FrameType::Progress, &msg(&progress)).await.is_ok();
                        }
                    }
                }
            }
            if ok {
                let _ = proto::write_msg(&mut tx, FrameType::Progress, &msg(&progress)).await;
            }
            tx
        });
        (Some(stop_tx), Ok(job))
    } else {
        (None, Err(ctl_tx))
    };
    let rstats = Arc::new(Mutex::new(compress::Stats { mode: "상대가 압축함".into(), negotiated: true, ..Default::default() }));
    let sync_sem = Arc::new(tokio::sync::Semaphore::new(SYNC_PARALLEL));
    let mut tasks = JoinSet::new();
    for _ in 0..offer.data_streams {
        let mut stream = conn.accept_uni().await.map_err(|e| anyhow::anyhow!(explain_close(&e)))?;
        let state = state.clone();
        let progress = progress.clone();
        let rstats = rstats.clone();
        let sync_sem = sync_sem.clone();
        let mut prep_rx = prep_rx.clone();
        let (cancelled, clock) = (cancelled.clone(), clock.clone());
        tasks.spawn(async move {
            // (v0.6.0) 이 스트림의 zstd 풀기 문맥. `fresh` 청크에서 새로 만들고, 한 번이라도 못 풀거나 해시가 틀리면
            // 다음 `fresh`까지 이 스트림의 스트림 코덱 청크는 모두 실패로 둔다(문맥을 믿을 수 없음 — 설계 §3.3).
            let mut dec: Option<compress::StreamDec> = None;
            let mut broken = false;
            while let Some(frame) = proto::read_frame(&mut stream).await? {
                ensure!(frame.ty == FrameType::Chunk, "데이터 스트림에 CHUNK가 아닌 {:?}가 왔어요", frame.ty);
                let (h, data) = proto::split_chunk(&frame.payload)?;
                let rf = state.get(&h.file_id).with_context(|| format!("모르는 파일 번호: {}", h.file_id))?.clone();
                let e = &rf.entry;
                let n = chunk_count(e.size, e.chunk_size);
                ensure!(h.chunk_index < n, "청크 번호가 범위를 벗어났어요");
                ensure!(h.offset == h.chunk_index * e.chunk_size as u64, "청크 위치가 이상해요");
                let want = chunk_len(e.size, e.chunk_size, h.chunk_index);
                ensure!(h.len as u64 == want, "청크 길이가 이상해요");
                let use_stream = h.codec == compress::ID_ZSTD_STREAM || h.codec == compress::ID_XZ_STREAM;
                if h.codec == compress::ID_RAW {
                    ensure!(data.len() as u64 == want, "청크 길이가 이상해요");
                } else if use_stream {
                    // 스트림 문맥은 안 줄어도 그대로 온다 (문맥을 맞추려고). 그래도 원본 + 0.1% + 256바이트까지만.
                    ensure!(compress::stream_len_ok(want, data.len() as u64), "스트림 압축 청크가 너무 커요");
                } else {
                    // 압축본은 원본보다 작을 때만 보낸다 (95% 규칙). 같거나 크면 규칙 위반.
                    ensure!((data.len() as u64) < want, "압축된 청크가 원본보다 커요");
                }
                if use_stream && h.fresh {
                    // 새 문맥은 그 청크의 코덱으로 (v0.6.1: zstd ↔ xz를 오갈 수 있음).
                    dec = compress::StreamDec::for_id(h.codec);
                    broken = dec.is_none();
                } else if use_stream && dec.as_ref().is_some_and(|d| d.id() != h.codec) {
                    // `fresh` 없이 다른 스트림 코덱이 옴 → 문맥이 어긋남
                    dec = None;
                    broken = true;
                }
                let dec_in = if use_stream && !broken { dec.take() } else { None };
                let wire = data.len() as u64;
                let codec = h.codec;
                // (v0.6.2) 모르는 필터 번호는 되돌릴 수 없으니 그 청크는 실패로 (해시 틀림과 같은 처리).
                let filter = h.filter;
                let data = data.to_vec();
                let rf2 = rf.clone();
                wait_part(&mut prep_rx, rf.idx).await?;
                let file = rf.file.lock().expect("lock").clone().context("이미 마무리한 파일에 청크가 왔어요")?;
                let (complete, dec_back, good) = tokio::task::spawn_blocking(move || -> Result<(bool, Option<compress::StreamDec>, bool)> {
                    let mut dec_in = dec_in;
                    let i = h.chunk_index as usize;
                    let first = rf2.hashes.lock().expect("lock")[i].is_none() && !rf2.bad.lock().expect("lock").contains(&h.chunk_index);
                    // 원본 길이까지만 푼다 (압축 폭탄 방지). 못 풀면 해시가 틀린 청크와 같이 실패로 처리.
                    let data = if codec == compress::ID_RAW {
                        Some(data)
                    } else if use_stream {
                        dec_in.as_mut().and_then(|d| d.unpack(&data, want as usize))
                    } else {
                        compress::decompress(codec, &data, want as usize)
                    };
                    // (v0.6.2) 풀고 나서 x86 필터 되돌리기 → 해시 (길이는 그대로, 원본 청크에는 필터가 오지 않음).
                    let data = match filter {
                        bcj::FILTER_NONE => data,
                        bcj::FILTER_X86 if codec != compress::ID_RAW => data.map(|mut d| {
                            bcj::decode(&mut d, h.offset);
                            d
                        }),
                        _ => None,
                    };
                    let good = match data.map(|d| (chunk_hash(&d), d)) {
                        Some((got, d)) if got == h.blake3 => {
                            write_all_at(&file, &d, h.offset)?;
                            rf2.hashes.lock().expect("lock")[i] = Some(got);
                            true
                        }
                        _ => {
                            rf2.bad.lock().expect("lock").push(h.chunk_index);
                            false
                        }
                    };
                    drop(file);
                    if !first {
                        return Ok((false, dec_in, good));
                    }
                    // 처음 온 청크만 센다 (같은 청크가 두 번 와도 0 아래로 내려가지 않게).
                    let prev = rf2.left.fetch_update(Ordering::AcqRel, Ordering::Acquire, |v| v.checked_sub(1));
                    Ok((prev == Ok(1) && rf2.bad.lock().expect("lock").is_empty(), dec_in, good))
                })
                .await??;
                if use_stream {
                    if good && dec_back.is_some() {
                        dec = dec_back;
                    } else {
                        dec = None;
                        broken = true;
                    }
                }
                if complete {
                    // 파일의 마지막 청크까지 썼다 → 미리 마무리 (받기는 계속, 동시에 최대 4개):
                    // 저장 확정 · (다 받았을 때 방식이면) 출처 표시 · (받는 즉시 방식이면) 닫기.
                    let rf3 = rf.clone();
                    let sem = sync_sem.clone();
                    let (cancelled, clock) = (cancelled.clone(), clock.clone());
                    let job = tokio::spawn(async move {
                        let Ok(_permit) = sem.acquire_owned().await else { return Early::default() };
                        tokio::task::spawn_blocking(move || {
                            early_finish(&rf3, fmode == FinishMode::Early, mwhen == MotwWhen::Done, &cancelled, &clock)
                        })
                        .await
                        .unwrap_or_default()
                    });
                    *rf.early.lock().expect("lock") = Some(job);
                }
                progress.done.fetch_add(want, Ordering::Relaxed);
                progress.wire.fetch_add(wire, Ordering::Relaxed);
                progress.note_file(rf.idx, want, wire);
                {
                    let mut st = rstats.lock().expect("stats");
                    st.add(codec_name(codec), want, wire);
                    if filter != bcj::FILTER_NONE {
                        st.filter_chunks += 1;
                    }
                }
            }
            anyhow::Ok(())
        });
    }
    while let Some(r) = tasks.join_next().await {
        r.context("받기 작업이 중단됐어요")??;
    }
    report.data_elapsed = start.elapsed();
    // PROGRESS 작업을 멈추고(마지막 값 한 번) 제어 스트림 쓰기를 돌려받는다.
    drop(prog_stop);
    let mut ctl_tx = match prog_job {
        Ok(job) => job.await.context("진행 알림 작업이 중단됐어요")?,
        Err(tx) => tx,
    };
    {
        let st = rstats.lock().expect("stats").clone();
        if st.chunks.keys().any(|k| k != "원본") {
            report.compress = Some(st);
        }
    }
    progress.set_phase(Phase::Finishing);

    // DONE → 루트 해시 검사 → (미리 마무리 기다림) → 이름 바꾸기 → VERIFIED → (닫기)
    // v0.5.1: 파일 하나씩 순서대로 하던 마무리를 동시에 최대 8개씩 한다 (실측: 작은 파일 289개에 1.5~2초).
    // v0.5.2: 저장 확정·출처 표시·닫기는 받는 중에 미리 했으므로(early_finish) 여기서는 이름만 바꾼다.
    // v0.5.3 "끝에서 한꺼번에": 받는 동안 닫지 않은 핸들로 이름을 바꾼다 — 경로로 다시 열지 않으니 검사를 기다리지 않는다.
    // v0.5.4 "끝에서 한꺼번에" = 두 단계:
    //   1단계: 모든 파일의 이름을 열린 핸들로 바꾸고(동시 8개) 바꾼 파일부터 VERIFIED. 아직 아무것도 닫지 않았으니
    //          Windows 백신 내용 검사가 돌지 않아 이름 바꾸기와 CPU를 다투지 않는다.
    //   2단계: VERIFIED를 다 보낸 뒤 핸들을 한꺼번에 닫는다(파일당 약 1 ms). 내용 검사는 여기서 시작해 "완료" 뒤에 돈다.
    //   검사 횟수·대상(파일당 내용 1번 + 출처 표시 1번)은 그대로다. 출처 표시는 이름을 바꾸기 전에 이미 붙어 있다.
    // "받는 즉시"는 v0.5.3과 같다(이름을 바꾸고 전용 핸들을 바로 닫음).
    // 청크가 하나라도 틀렸거나 0바이트라 미리 마무리를 못 한 파일은 여기서 저장 확정·출처 표시까지 한다.
    // VERIFIED는 실제로 저장(이름 바꾸기)한 뒤에 보낸다. 순서는 상관없다 — 보내는 쪽은 file_id로 찾는다.
    // 보내는 쪽은 DONE을 모두 보낸 다음에 VERIFIED를 기다리므로, DONE을 먼저 다 읽어도 막히지 않는다.
    let fin_start = Instant::now();
    // 청크가 없는 0바이트 파일은 데이터 구간에서 준비를 안 기다리므로 여기서 확인한다 (보통 이미 끝남).
    prep_job.await.context("임시 파일 준비가 중단됐어요")??;
    // 만들 때 출처 표시 작업자도 끝까지 (준비가 끝나면 통로가 닫혀 스스로 끝난다, 보통 이미 끝남).
    for j in motw_jobs {
        let _ = j.await;
    }
    let mut dones: Vec<Done> = Vec::with_capacity(accepted_ids.len());
    for _ in &accepted_ids {
        dones.push(proto::expect(&mut ctl_rx, FrameType::Done).await?);
    }
    let keep_open = fmode == FinishMode::End;
    let mut results: Vec<Option<FileResult>> = vec![None; dones.len()];
    let fin_sem = Arc::new(tokio::sync::Semaphore::new(FINISH_PARALLEL));
    let mut fin = JoinSet::new();
    for (idx, d) in dones.into_iter().enumerate() {
        let rf = state.get(&d.file_id).with_context(|| format!("모르는 파일 번호: {}", d.file_id))?.clone();
        let hs = rf.hashes.lock().expect("lock").clone();
        let mut failed: Vec<u64> = rf.bad.lock().expect("lock").clone();
        failed.extend(hs.iter().enumerate().filter(|(_, h)| h.is_none()).map(|(i, _)| i as u64));
        failed.sort_unstable();
        failed.dedup();
        let mine: Vec<[u8; 32]> = hs.iter().map(|h| h.unwrap_or([0; 32])).collect();
        let root = root_hash(rf.entry.chunk_size, rf.entry.size, &mine);
        let ok = failed.is_empty() && root == d.root_hash;
        let sem = fin_sem.clone();
        let clock = clock.clone();
        fin.spawn(async move {
            // 자리 기다림 (동시 8개)
            let t = Instant::now();
            let _permit = sem.acquire_owned().await.ok();
            StepClock::max(&clock.fin_seat, t.elapsed());
            // 받는 중 작업(저장 확정 등) 기다림
            let job = rf.early.lock().expect("lock").take();
            let early = match job {
                Some(job) => {
                    let t = Instant::now();
                    let e = job.await.unwrap_or_default();
                    StepClock::add(&clock.fin_early_wait, t.elapsed());
                    if let Some(at) = e.done_at {
                        StepClock::max(&clock.fin_early_last, at.saturating_duration_since(fin_start));
                    }
                    Some(e)
                }
                None => None,
            };
            let file = rf.file.lock().expect("lock").take();
            let renamer = rf.renamer.lock().expect("lock").take();
            let rf2 = rf.clone();
            let saved = tokio::task::spawn_blocking(move || finish_file(&rf2, ok, early, file, renamer, keep_open, &clock))
                .await
                .map_err(|e| anyhow::anyhow!("파일 마무리 작업이 중단됐어요: {e}"))
                .and_then(|r| r);
            (idx, d.file_id, root, failed, rf, saved)
        });
    }
    // 1단계: 이름을 바꾼 파일부터 VERIFIED. 닫을 핸들은 모아 둔다(오류로 빠져나가면 여기서 놓여 닫힌다).
    let mut held: Vec<Held> = Vec::new();
    let mut first_err: Option<anyhow::Error> = None;
    while let Some(j) = fin.join_next().await {
        let (idx, file_id, root, failed, rf, saved) = j.context("파일 마무리 작업이 중단됐어요")?;
        let (ok, saved_as) = match saved {
            Ok((Some(p), h)) => {
                held.extend(h);
                (true, Some(p))
            }
            Ok((None, _)) => (false, None),
            Err(e) => {
                first_err.get_or_insert(e);
                (false, None)
            }
        };
        proto::write_msg(&mut ctl_tx, FrameType::Verified, &Verified { file_id, ok, failed_chunks: failed.clone() }).await?;
        results[idx] = Some(FileResult {
            rel_path: rf.entry.rel_path.clone(),
            size: rf.entry.size,
            root_hash: root,
            ok,
            saved_as,
            failed_chunks: failed,
        });
    }
    StepClock::add(&clock.fin_rename_wall, fin_start.elapsed());
    // 2단계: 한꺼번에 닫기 ("끝에서 한꺼번에"만). v0.5.5부터 "완료" 뒤로 미룬다 — 결과를 받은 쪽(앱·CLI)이
    // 완료 화면을 띄운 다음 `report.closing.start()`. 백신 내용 검사는 여기서부터 돈다.
    report.files = results.into_iter().flatten().collect();
    report.finish_elapsed = Some(fin_start.elapsed());
    let mut steps = clock.steps(accepted_ids.len(), fmode, mwhen);
    steps.auto_early = auto_early;
    steps.close_deferred = held.len();
    report.steps = Some(steps);
    report.closing = Closing::new(held, clock.clone());
    if let Some(e) = first_err {
        return Err(e);
    }
    progress.set_phase(Phase::Done);
    drop(cleanup);
    let _ = ctl_tx.finish();
    let _ = tokio::time::timeout(Duration::from_secs(5), conn.closed()).await;
    Ok(report)
}

#[cfg(test)]
mod pace_tests {
    use super::*;

    #[tokio::test]
    async fn pacer_holds_the_rate() {
        // 상한 4 MB/s, 1 MB씩 6번 → 첫 번째는 바로, 나머지 5번은 0.25초씩 → 약 1.25초
        set_rate_limit(4_000_000);
        let p = Pacer::default();
        let t = Instant::now();
        for _ in 0..6 {
            p.wait(1_000_000).await;
        }
        let secs = t.elapsed().as_secs_f64();
        set_rate_limit(0);
        assert!((1.15..1.6).contains(&secs), "{secs}");
        // 상한이 없으면 기다리지 않는다
        let t = Instant::now();
        for _ in 0..100 {
            p.wait(10_000_000).await;
        }
        assert!(t.elapsed() < Duration::from_millis(50));
    }
}

#[cfg(test)]
mod write_tests {
    use super::*;
    use std::io::Read;

    /// v0.5.1: 받는 쪽은 핸들 하나를 여러 스트림이 같이 쓰며 위치 지정 쓰기를 한다 (Windows는 seek_write).
    /// 순서가 뒤섞여도, 동시에 써도 내용이 맞는지.
    #[test]
    fn positional_writes_from_many_threads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.p2ps-part");
        let chunk = 64 * 1024;
        let n = 48usize;
        let f = File::create(&path).unwrap();
        f.set_len((chunk * n) as u64).unwrap();
        let f = Arc::new(f);
        let mut order: Vec<usize> = (0..n).rev().collect();
        order.swap(3, 40);
        std::thread::scope(|s| {
            for part in order.chunks(12) {
                let f = f.clone();
                s.spawn(move || {
                    for &i in part {
                        let buf = vec![(i % 251) as u8; chunk];
                        write_all_at(&f, &buf, (i * chunk) as u64).unwrap();
                    }
                });
            }
        });
        f.sync_all().unwrap();
        drop(f);
        let mut all = Vec::new();
        File::open(&path).unwrap().read_to_end(&mut all).unwrap();
        assert_eq!(all.len(), chunk * n);
        for i in 0..n {
            assert!(all[i * chunk..(i + 1) * chunk].iter().all(|&b| b == (i % 251) as u8), "청크 {i}");
        }
        // 이름 바꾸기 전에 닫았으므로 바로 바꿀 수 있어야 한다 (Windows)
        std::fs::rename(&path, dir.path().join("x.bin")).unwrap();
    }

    /// (v0.6.4, ③) 고른 뒤 미리 열어 두면 실행 파일인지까지 알고, 보내기 시작하면 멈추고, 다른 파일이면 쓰지 않는다.
    #[test]
    fn warm_files_then_take() {
        let dir = std::env::temp_dir().join(format!("p2ps-warm-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut exe = vec![0u8; 0x200];
        exe[..2].copy_from_slice(b"MZ");
        exe[0x3C] = 0x80;
        exe[0x80..0x84].copy_from_slice(b"PE\0\0");
        exe[0x84..0x86].copy_from_slice(&0x8664u16.to_le_bytes());
        std::fs::write(dir.join("a.exe"), &exe).unwrap();
        for i in 0..20 {
            std::fs::write(dir.join(format!("t{i}.txt")), format!("text {i}")).unwrap();
        }
        let mut paths: Vec<PathBuf> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().path()).collect();
        paths.sort();
        let files = Arc::new(prepare_files(&paths).unwrap());
        let key = probe_key(&files);
        assert_eq!(take_warm(key, files.len()).1, 0, "아직 안 엶");
        warm_files(files.clone(), key);
        let t = Instant::now();
        while WARM.lock().unwrap().as_ref().unwrap().pe.iter().any(|p| p.get().is_none()) {
            assert!(t.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(5));
        }
        let (pe, n) = take_warm(key, files.len());
        assert_eq!(n, 21);
        for (f, p) in files.iter().zip(pe.iter()) {
            assert_eq!(*p.get().unwrap(), f.path.ends_with("a.exe"), "{:?}", f.path);
        }
        assert!(WARM.lock().unwrap().as_ref().unwrap().stop.load(Ordering::Relaxed), "보내기 시작하면 멈춤");
        assert_eq!(take_warm(key ^ 1, files.len()).1, 0, "다른 파일 목록");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// (v0.7.3) 줄어듦 → 안 줄어듦 → 줄어듦으로 섞인 파일: 뒤에서 다시 압축으로 돌아온다. 안 줄어드는 파일은 넷에 하나만 떠본다.
    #[test]
    fn skip_comes_back_when_data_shrinks_again() {
        let run = |shrinks: &dyn Fn(u32) -> bool, n: u32| {
            let s = Skip::default();
            (0..n)
                .filter(|&i| {
                    let tried = !s.send_raw();
                    if tried {
                        s.note(shrinks(i));
                    }
                    tried
                })
                .collect::<Vec<u32>>()
        };
        let mixed = run(&|i| !(200..300).contains(&i), 1200);
        let after = mixed.iter().filter(|i| **i >= 300).count();
        assert!(after >= 900 - Skip::EVERY as usize, "뒤 900청크 중 {after}개만 압축");
        assert!(mixed.iter().filter(|i| (200..300).contains(*i)).count() <= 2 + 100 / Skip::EVERY as usize);
        assert_eq!(run(&|_| false, 802).len(), 2 + 200, "사진·ZIP: 처음 둘과 넷에 하나");
        assert_eq!(run(&|_| true, 50).len(), 50);
    }

    /// (v0.6.3, ①) 파일별 예상 비율: 텍스트는 줄고 무작위는 안 줄어듦. 못 잰 파일은 확장자 평균 → 전체 평균.
    #[test]
    fn estimates_per_file() {
        use crate::progress::EST_RAW;
        let dir = tempfile::tempdir().unwrap();
        let text: Vec<u8> = (0..60_000).flat_map(|i| format!("줄 {} 값 {}\n", i % 977, i % 13).into_bytes()).collect();
        let mut x = 1u64;
        let noise: Vec<u8> = (0..400_000)
            .map(|_| {
                x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                (x >> 56) as u8
            })
            .collect();
        for (n, d) in [("a.txt", &text), ("b.zip", &noise), ("c.txt", &text), ("d.bin", &noise)] {
            std::fs::write(dir.path().join(n), d).unwrap();
        }
        std::fs::write(dir.path().join("e.txt"), b"").unwrap();
        let paths: Vec<PathBuf> = ["a.txt", "b.zip", "c.txt", "d.bin", "e.txt"].iter().map(|n| dir.path().join(n)).collect();
        let files = prepare_files(&paths).unwrap();
        let (a, b) = (estimate_file(&files[0]).unwrap(), estimate_file(&files[1]).unwrap());
        assert!(a > 0 && a < 500, "{a}");
        assert_eq!(b, EST_RAW);
        let v = fill_estimates(&files, vec![a, b, 0, 0, 0]);
        assert_eq!((v[0], v[1], v[2]), (a, b, a), "c.txt는 확장자가 같은 a.txt 값");
        assert!(v[3] > a && v[3] < EST_RAW, "d.bin은 전체 평균: {}", v[3]);
        assert_eq!(fill_estimates(&files, vec![0; 5]), vec![0; 5], "하나도 못 쟀으면 모름");
        assert_eq!(estimates(&files, 0, false), vec![EST_RAW; 5], "압축 안 하는 전송");
    }

    fn recv_file(dir: &Path, idx: usize, name: &str, size: u64) -> Arc<RecvFile> {
        let target = dir.join("sub").join(name);
        let cs = chunk::chunk_size(size);
        let n = chunk_count(size, cs);
        Arc::new(RecvFile {
            idx,
            entry: FileEntry { file_id: idx as u32, rel_path: name.into(), size, mtime_ns: 0, chunk_size: cs, est: 0 },
            part: sanitize::part_path(&target),
            target,
            hashes: Mutex::new(vec![None; n as usize]),
            bad: Mutex::new(vec![]),
            file: Mutex::new(None),
            renamer: Mutex::new(None),
            marked: AtomicBool::new(false),
            left: AtomicU64::new(n),
            early: Mutex::new(None),
        })
    }

    fn no_opts() -> PrepOpts {
        PrepOpts { renamer: false, motw: None }
    }

    /// v0.5.2: 임시 파일을 백그라운드에서 순서대로 만들고, 기다리던 쪽은 자기 차례가 되면 풀린다.
    #[tokio::test]
    async fn parts_are_prepared_in_order_after_accept() {
        let dir = tempfile::tempdir().unwrap();
        let order: Vec<Arc<RecvFile>> = (0..5).map(|i| recv_file(dir.path(), i, &format!("f{i}.txt"), 1000 * i as u64)).collect();
        let (tx, mut rx) = watch::channel(PrepState::default());
        let clock = Arc::new(StepClock::default());
        let cancelled = Arc::new(AtomicBool::new(false));
        let job = {
            let (order, cancelled, clock) = (order.clone(), cancelled.clone(), clock.clone());
            tokio::task::spawn_blocking(move || prepare_parts(order, tx, cancelled, clock, no_opts()))
        };
        wait_part(&mut rx, 4).await.unwrap();
        job.await.unwrap().unwrap();
        for rf in &order {
            assert!(rf.file.lock().unwrap().is_some());
            assert_eq!(std::fs::metadata(&rf.part).unwrap().len(), rf.entry.size);
        }
        assert_eq!(rx.borrow().created, 5);
        let st = clock.steps(5, FinishMode::End, MotwWhen::Create);
        assert!(st.prep_wall >= st.prep_create);
        assert!(st.text().starts_with("단계별 시간(끝에서 한꺼번에 · 출처 표시 만들 때): 임시 파일 준비 5개"), "{}", st.text());
    }

    /// 만들 수 없으면(폴더 자리에 파일) 기다리던 쪽이 그 이유로 실패한다.
    #[tokio::test]
    async fn part_failure_reaches_the_writers() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("sub"), b"not a folder").unwrap();
        let order = vec![recv_file(dir.path(), 0, "a.txt", 10)];
        let (tx, mut rx) = watch::channel(PrepState::default());
        let job = tokio::task::spawn_blocking(move || {
            prepare_parts(order, tx, Arc::new(AtomicBool::new(false)), Arc::new(StepClock::default()), no_opts())
        });
        let err = wait_part(&mut rx, 0).await.unwrap_err();
        assert!(format!("{err:#}").contains("폴더를 만들 수 없어요"), "{err:#}");
        assert!(job.await.unwrap().is_err());
    }

    /// 취소된 뒤에는 새로 만들지 않는다 (지운 뒤에 다시 생기지 않게).
    #[test]
    fn cancelled_preparation_leaves_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let order: Vec<Arc<RecvFile>> = (0..3).map(|i| recv_file(dir.path(), i, &format!("c{i}.txt"), 10)).collect();
        let (tx, _rx) = watch::channel(PrepState::default());
        let cancelled = Arc::new(AtomicBool::new(true));
        prepare_parts(order.clone(), tx, cancelled, Arc::new(StepClock::default()), no_opts()).unwrap();
        assert!(order.iter().all(|rf| !rf.part.exists()));
    }

    /// v0.5.2 "받는 즉시": 다 받은 파일은 받는 중에 저장 확정·출처 표시·닫기까지 하고, 끝에는 이름만 바꾼다.
    #[test]
    fn early_finish_closes_the_part_file() {
        let dir = tempfile::tempdir().unwrap();
        let rf = recv_file(dir.path(), 0, "y.txt", 5);
        std::fs::create_dir_all(rf.part.parent().unwrap()).unwrap();
        let f = Arc::new(create_part(&rf.part).unwrap());
        write_all_at(&f, b"hello", 0).unwrap();
        *rf.file.lock().unwrap() = Some(f.clone());
        let other = f;
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            drop(other); // 다른 스트림이 잠깐 들고 있던 복제본
        });
        let clock = StepClock::default();
        let e = early_finish(&rf, true, true, &AtomicBool::new(false), &clock);
        t.join().unwrap();
        assert!(e.synced && e.closed && rf.marked.load(Ordering::SeqCst), "{e:?}");
        assert!(rf.file.lock().unwrap().is_none());
        assert_eq!(clock.early_files.load(Ordering::Relaxed), 1);
        let saved = rename_part(None, &rf.part, &rf.target).unwrap();
        assert_eq!(std::fs::read(saved).unwrap(), b"hello");
        // 취소된 뒤면 임시 파일을 지운다
        let rf2 = recv_file(dir.path(), 1, "z.txt", 1);
        let f2 = Arc::new(create_part(&rf2.part).unwrap());
        *rf2.file.lock().unwrap() = Some(f2);
        let e2 = early_finish(&rf2, true, true, &AtomicBool::new(true), &clock);
        assert!(!rf2.marked.load(Ordering::SeqCst) && !rf2.part.exists(), "{e2:?}");
    }

    /// v0.5.3 "끝에서 한꺼번에": 받는 중에는 저장 확정만 하고 **닫지 않는다**. 끝에서 열어 둔 핸들로
    /// 이름을 바꾼 뒤 닫는다. 같은 이름 파일이 그사이 생겼으면 덮어쓰지 않고 "이름 (1)"로 (v0.5.2는 덮어썼다).
    #[test]
    fn end_mode_renames_with_the_open_handle_and_never_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        let rf = recv_file(dir.path(), 0, "doc.txt", 5);
        std::fs::create_dir_all(rf.part.parent().unwrap()).unwrap();
        let f = Arc::new(create_part(&rf.part).unwrap());
        write_all_at(&f, b"fresh", 0).unwrap();
        *rf.file.lock().unwrap() = Some(f);
        let clock = StepClock::default();
        let e = early_finish(&rf, false, false, &AtomicBool::new(false), &clock);
        assert!(e.synced && !e.closed, "{e:?}");
        assert!(rf.file.lock().unwrap().is_some(), "끝에서 한꺼번에: 핸들을 닫지 않는다");
        // 출처 표시는 이름을 바꾸기 전에 임시 파일에 (핸들이 열려 있어도 된다)
        assert!(sanitize::mark_of_the_web(&rf.part));
        // 그사이 사용자가 같은 이름 파일을 만들었다
        std::fs::write(&rf.target, b"mine").unwrap();
        let file = rf.file.lock().unwrap().take().unwrap();
        let saved = rename_part(Some(&file), &rf.part, &rf.target).unwrap();
        drop(file);
        assert_eq!(saved, rf.target.with_file_name("doc (1).txt"));
        assert_eq!(std::fs::read(&rf.target).unwrap(), b"mine", "원래 파일은 그대로");
        assert_eq!(std::fs::read(&saved).unwrap(), b"fresh");
        assert!(!rf.part.exists());
        #[cfg(windows)]
        {
            // 열어 둔 핸들로 이름을 바꿔도 출처 표시(대체 데이터 스트림)는 따라간다
            let mut ads = saved.as_os_str().to_os_string();
            ads.push(":Zone.Identifier");
            let z = std::fs::read_to_string(std::path::PathBuf::from(ads)).unwrap();
            assert!(z.contains("ZoneId=3"), "{z}");
        }
    }

    /// v0.5.3 "받는 즉시" + Windows: 쓰기 핸들은 일찍 닫고, 준비 때 열어 둔 전용 핸들로 이름을 바꾼다.
    #[test]
    fn early_mode_renamer_handle_works_after_close() {
        let dir = tempfile::tempdir().unwrap();
        let order = vec![recv_file(dir.path(), 0, "r.bin", 3)];
        let (tx, _rx) = watch::channel(PrepState::default());
        let clock = Arc::new(StepClock::default());
        prepare_parts(order.clone(), tx, Arc::new(AtomicBool::new(false)), clock.clone(), PrepOpts { renamer: true, motw: None })
            .unwrap();
        let rf = &order[0];
        #[cfg(windows)]
        assert!(rf.renamer.lock().unwrap().is_some(), "Windows는 전용 핸들을 연다");
        write_all_at(rf.file.lock().unwrap().as_ref().unwrap(), b"abc", 0).unwrap();
        let e = early_finish(rf, true, false, &AtomicBool::new(false), &clock);
        assert!(e.closed);
        let r = rf.renamer.lock().unwrap().take();
        let saved = rename_part(r.as_ref(), &rf.part, &rf.target).unwrap();
        drop(r);
        assert_eq!(std::fs::read(saved).unwrap(), b"abc");
    }

    /// v0.5.3 "출처 표시 만들 때": 준비가 만든 파일을 작업자가 받아 표시를 붙인다. 쓰기 핸들이 이미 닫혔으면 건너뛴다.
    #[test]
    fn motw_workers_mark_parts_while_the_handle_is_open() {
        let dir = tempfile::tempdir().unwrap();
        let order: Vec<Arc<RecvFile>> = (0..4).map(|i| recv_file(dir.path(), i, &format!("m{i}.txt"), 10)).collect();
        let (tx, _rx) = watch::channel(PrepState::default());
        let clock = Arc::new(StepClock::default());
        let cancelled = Arc::new(AtomicBool::new(false));
        let (mtx, mrx) = std::sync::mpsc::channel::<Arc<RecvFile>>();
        prepare_parts(order.clone(), tx, cancelled.clone(), clock.clone(), PrepOpts { renamer: false, motw: Some(mtx) }).unwrap();
        // 하나는 이미 닫힌 상태로 (받는 즉시 방식에서 출처 표시 작업자가 늦은 경우)
        order[3].file.lock().unwrap().take();
        while let Ok(rf) = mrx.recv() {
            mark_part(&rf, &cancelled, &clock);
        }
        assert!(order[..3].iter().all(|rf| rf.marked.load(Ordering::SeqCst)));
        assert!(!order[3].marked.load(Ordering::SeqCst), "닫힌 파일은 끝에서 붙인다");
        assert_eq!(clock.create_motw_files.load(Ordering::Relaxed), 3);
        let st = clock.steps(4, FinishMode::End, MotwWhen::Create);
        assert!(st.text().contains("출처 표시 3개"), "{}", st.text());
    }

    /// 열린 핸들이 OS에서 정말 열려 있는지 (v0.5.4 시험용).
    /// Windows: 공유를 하나도 허용하지 않는(`share_mode(0)`) 열기는 다른 핸들이 열려 있으면 공유 위반으로 실패한다.
    /// 다른 OS: 이런 잠금이 없으므로 확인하지 않는다(None).
    fn opened_elsewhere(path: &Path) -> Option<bool> {
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            let r = std::fs::OpenOptions::new().read(true).share_mode(0).open(path);
            Some(r.is_err())
        }
        #[cfg(not(windows))]
        {
            let _ = path;
            None
        }
    }

    /// v0.5.4 두 단계 마무리: "끝에서 한꺼번에"는 **모든 파일의 이름을 다 바꿀 때까지 아무 핸들도 닫지 않고**,
    /// 그다음 `close_all`이 한꺼번에 닫는다. 이름 바꾸기·출처 표시·덮어쓰지 않기는 v0.5.3과 같다.
    #[test]
    fn two_stage_finish_renames_everything_before_closing_anything() {
        let dir = tempfile::tempdir().unwrap();
        let n = 12usize;
        let order: Vec<Arc<RecvFile>> = (0..n).map(|i| recv_file(dir.path(), i, &format!("t{i}.txt"), 4)).collect();
        let (tx, _rx) = watch::channel(PrepState::default());
        let clock = Arc::new(StepClock::default());
        prepare_parts(order.clone(), tx, Arc::new(AtomicBool::new(false)), clock.clone(), no_opts()).unwrap();
        // 같은 이름 파일이 이미 있음 → 덮어쓰지 않고 "(1)"
        std::fs::write(&order[5].target, b"mine").unwrap();
        let mut held = Vec::new();
        let mut saved = Vec::new();
        for (i, rf) in order.iter().enumerate() {
            let f = rf.file.lock().unwrap().clone().unwrap();
            write_all_at(&f, format!("d{i:02}.").as_bytes(), 0).unwrap();
            drop(f);
            let e = early_finish(rf, false, true, &AtomicBool::new(false), &clock);
            assert!(e.synced && !e.closed && e.done_at.is_some(), "{e:?}");
            let file = rf.file.lock().unwrap().take();
            let (p, h) = finish_file(rf, true, Some(e), file, None, true, &clock).unwrap();
            let p = p.unwrap();
            assert!(!rf.part.exists() && p.exists(), "이름은 바로 바뀐다");
            saved.push(p);
            held.push(h.expect("끝에서 한꺼번에: 핸들을 돌려준다"));
            // 1단계 동안에는 하나도 닫히지 않는다
            assert_eq!(clock.fin_close_files.load(Ordering::Relaxed), 0, "{i}번째 이름을 바꿨는데 닫힌 파일이 있음");
        }
        assert_eq!(saved[5], order[5].target.with_file_name("t5 (1).txt"));
        assert_eq!(std::fs::read(&order[5].target).unwrap(), b"mine", "원래 파일은 그대로");
        if let Some(open) = opened_elsewhere(&saved[0]) {
            assert!(open, "Windows: 이름을 다 바꾼 뒤에도 아직 열려 있어야 한다");
        }
        assert!(held.iter().all(|h| h.file.is_some()));
        // 2단계: 한꺼번에 닫기
        close_all(held, &clock);
        assert_eq!(clock.fin_close_files.load(Ordering::Relaxed), n);
        if let Some(open) = opened_elsewhere(&saved[0]) {
            assert!(!open, "Windows: 닫은 뒤에는 아무도 안 열고 있어야 한다");
        }
        for (i, p) in saved.iter().enumerate() {
            assert_eq!(std::fs::read(p).unwrap(), format!("d{i:02}.").as_bytes());
            #[cfg(windows)]
            {
                // 출처 표시는 이름을 바꾸기 전에 붙었고, 이름을 바꿔도 따라간다
                let mut ads = p.as_os_str().to_os_string();
                ads.push(":Zone.Identifier");
                let z = std::fs::read_to_string(std::path::PathBuf::from(ads)).unwrap();
                assert!(z.contains("ZoneId=3"), "{z}");
            }
        }
        let mut st = clock.steps(n, FinishMode::End, MotwWhen::Done);
        st.fin_rename_wall = Duration::from_millis(50);
        let text = st.text();
        assert!(text.contains("1단계 이름 바꾸기 0.05초"), "{text}");
        assert!(text.contains(&format!("2단계 한꺼번에 닫기 {n}개")), "{text}");
        assert!(text.contains("끝에서 기다림: 받는 중 작업"), "{text}");
    }

    /// v0.5.5: 2단계 닫기를 "완료" 뒤로 미룬다. `start()` 전에는 아무것도 안 닫히고(Windows: 아직 열려 있음),
    /// `wait()`가 끝나면 다 닫혀 있다. `wait_background_closes`는 남은 닫기가 없을 때 true.
    /// 시작하지 않고 버려지면 그 자리에서 닫는다(셈도 맞춘다). 이 시험만 전역 셈(PENDING_CLOSES)을 쓴다.
    #[test]
    fn deferred_close_runs_after_start_and_counts_pending() {
        let dir = tempfile::tempdir().unwrap();
        let make = |tag: &str, n: usize, clock: &Arc<StepClock>| -> (Vec<Held>, Vec<PathBuf>) {
            let order: Vec<Arc<RecvFile>> = (0..n).map(|i| recv_file(dir.path(), i, &format!("{tag}{i}.txt"), 3)).collect();
            let (tx, _rx) = watch::channel(PrepState::default());
            prepare_parts(order.clone(), tx, Arc::new(AtomicBool::new(false)), clock.clone(), no_opts()).unwrap();
            let mut held = Vec::new();
            let mut saved = Vec::new();
            for rf in &order {
                let f = rf.file.lock().unwrap().take();
                let (p, h) = finish_file(rf, true, None, f, None, true, clock).unwrap();
                saved.push(p.unwrap());
                held.push(h.unwrap());
            }
            (held, saved)
        };
        // 1) 시작 → 기다림
        let clock = Arc::new(StepClock::default());
        let (held, saved) = make("a", 6, &clock);
        let c = Closing::new(held, clock.clone());
        assert_eq!(c.files(), 6);
        assert!(!wait_background_closes(Duration::from_millis(10)), "아직 남은 닫기가 있다");
        assert_eq!(clock.fin_close_files.load(Ordering::Relaxed), 0, "start 전에는 안 닫힘");
        if let Some(open) = opened_elsewhere(&saved[0]) {
            assert!(open, "Windows: start 전에는 아직 열려 있다");
        }
        c.start();
        c.start(); // 두 번 불러도 한 번만
        let text = c.wait(Duration::from_secs(10)).expect("닫기 끝남");
        assert!(text.starts_with("완료 뒤 한꺼번에 닫기 6개 "), "{text}");
        assert_eq!(clock.fin_close_files.load(Ordering::Relaxed), 6);
        assert!(wait_background_closes(Duration::from_secs(5)));
        if let Some(open) = opened_elsewhere(&saved[0]) {
            assert!(!open, "Windows: 닫은 뒤에는 아무도 안 열고 있다");
        }
        // 2) 시작하지 않고 버림 → 그 자리에서 닫고 셈을 맞춘다
        let clock2 = Arc::new(StepClock::default());
        let (held2, _) = make("b", 3, &clock2);
        let c2 = Closing::new(held2, clock2.clone());
        let c2b = c2.clone();
        drop(c2);
        assert_eq!(clock2.fin_close_files.load(Ordering::Relaxed), 0, "복제본이 남아 있으면 아직");
        drop(c2b);
        assert_eq!(clock2.fin_close_files.load(Ordering::Relaxed), 3);
        assert!(wait_background_closes(Duration::from_secs(5)));
        // 3) 닫을 게 없으면 None
        let none = Closing::new(Vec::new(), Arc::new(StepClock::default()));
        assert_eq!(none.files(), 0);
        assert!(none.wait(Duration::from_millis(1)).is_none());
        // 단계별 시간 글: 미뤘으면 시간 대신 "완료 뒤에", 자리는 최댓값
        let st = RecvSteps { files: 6, finish: FinishMode::End, close_deferred: 6, ..Default::default() };
        let t = st.text();
        assert!(t.contains("2단계 한꺼번에 닫기 6개: \"완료\" 뒤에") && t.contains("자리 최대"), "{t}");
    }

    /// v0.5.4: 해시가 틀린 파일은 핸들을 잡아 두지 않고 바로 닫고 지운다. "받는 즉시"는 이름을 바꾸고 바로 닫는다.
    #[test]
    fn failed_and_early_files_are_not_held() {
        let dir = tempfile::tempdir().unwrap();
        let bad = recv_file(dir.path(), 0, "bad.txt", 3);
        let fine = recv_file(dir.path(), 1, "fine.txt", 3);
        std::fs::create_dir_all(bad.part.parent().unwrap()).unwrap();
        let clock = StepClock::default();
        let fb = Arc::new(create_part(&bad.part).unwrap());
        let (p, h) = finish_file(&bad, false, None, Some(fb), None, true, &clock).unwrap();
        assert!(p.is_none() && h.is_none() && !bad.part.exists());
        let ff = Arc::new(create_part(&fine.part).unwrap());
        write_all_at(&ff, b"abc", 0).unwrap();
        let (p, h) = finish_file(&fine, true, None, Some(ff), None, false, &clock).unwrap();
        assert!(h.is_none(), "받는 즉시: 바로 닫는다");
        assert_eq!(std::fs::read(p.unwrap()).unwrap(), b"abc");
        assert_eq!(clock.fin_close_files.load(Ordering::Relaxed), 1);
        assert_eq!(clock.late_files.load(Ordering::Relaxed), 1, "미리 마무리 없이 끝에서 저장 확정");
    }

    /// v0.5.4: 파일이 2,000개를 넘으면 그 전송만 "받는 즉시"로. 설정이 처음부터 "받는 즉시"면 그대로.
    #[test]
    fn many_files_switch_to_early_finish() {
        assert_eq!(effective_finish(FinishMode::End, 289), (FinishMode::End, false));
        assert_eq!(effective_finish(FinishMode::End, END_MODE_MAX_FILES), (FinishMode::End, false));
        assert_eq!(effective_finish(FinishMode::End, END_MODE_MAX_FILES + 1), (FinishMode::Early, true));
        assert_eq!(effective_finish(FinishMode::Early, 5000), (FinishMode::Early, false));
        let st = RecvSteps { files: 2001, finish: FinishMode::Early, auto_early: true, ..Default::default() };
        assert!(st.text().starts_with("단계별 시간(받는 즉시 — 파일이 2000개 넘어 자동 · 출처 표시 만들 때)"), "{}", st.text());
    }

    /// v0.5.3: 두 PC 모두 "저장되고 확인될 때까지"로 시간을 보여 준다.
    #[test]
    fn shown_time_includes_saving_on_both_sides() {
        let recv = Report {
            bytes: 100_000_000,
            data_elapsed: Duration::from_millis(1100),
            finish_elapsed: Some(Duration::from_millis(150)),
            ..Default::default()
        };
        assert_eq!(recv.elapsed(), Duration::from_millis(1250));
        assert_eq!(recv.breakdown_text().unwrap(), "데이터 받기 1.10초 · 저장 0.15초");
        assert!((recv.mb_per_s() - 80.0).abs() < 1e-9);
        let send = Report {
            bytes: 100_000_000,
            data_elapsed: Duration::from_millis(1300),
            send_phase: Some(Duration::from_millis(1050)),
            ..Default::default()
        };
        assert_eq!(send.elapsed(), Duration::from_millis(1300));
        assert_eq!(send.breakdown_text().unwrap(), "데이터 보내기 1.05초 · 도착·받는 쪽 저장 0.25초");
        let st = SendSteps { workers: 4, chunks: 289, read: Duration::from_millis(800), ..Default::default() };
        assert!(st.text().starts_with("보내는 쪽 단계별 시간: 파일 읽기 0.80초"));
        assert_eq!(FinishMode::parse("early"), Some(FinishMode::Early));
        assert_eq!(MotwWhen::parse("DONE"), Some(MotwWhen::Done));
        assert_eq!(FinishMode::parse("x"), None);
    }

    /// v0.5.2: 잘 줄어드는 8 MiB 이상 파일만 청크를 키운다.
    #[test]
    fn only_big_compressible_files_get_wide_chunks() {
        let dir = tempfile::tempdir().unwrap();
        let mut text = Vec::new();
        let mut i = 0u64;
        while text.len() < 9 * 1024 * 1024 {
            text.extend_from_slice(format!("line {i}: let x = transfer(chunk, {});\n", i % 97).as_bytes());
            i += 1;
        }
        let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
        let noise: Vec<u8> = (0..9 * 1024 * 1024)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                (x >> 24) as u8
            })
            .collect();
        std::fs::write(dir.path().join("big.txt"), &text).unwrap();
        std::fs::write(dir.path().join("noise.bin"), &noise).unwrap();
        std::fs::write(dir.path().join("small.txt"), &text[..2 * 1024 * 1024]).unwrap();
        let files = prepare_files(&[dir.path().join("big.txt"), dir.path().join("noise.bin"), dir.path().join("small.txt")]).unwrap();
        assert_eq!(widen_plan(&files), vec![true, false, false]);
    }

    #[test]
    fn link_memory_is_per_peer_and_path() {
        let key = ([7; 32], PATH_LAN);
        remember_link(key, None);
        assert_eq!(recall_link(&key), None, "믿을 만큼 못 쟀으면 기억하지 않음");
        remember_link(key, Some(87e6 / 8.0));
        assert_eq!(recall_link(&key), Some(87e6 / 8.0));
        assert_eq!(recall_link(&([7; 32], PATH_RELAY)), None, "중계는 따로 (v0.6.0)");
        assert_eq!(recall_link(&([7; 32], PATH_DIRECT)), None, "먼 직통도 따로");
        assert_eq!(recall_link(&([8; 32], PATH_LAN)), None, "다른 기기는 따로");
    }

    /// (v0.6.0, C28) 중계로 시작하면 1.5 Mbps, LAN(RTT < 3 ms)은 1 Gbps, 그 밖 100 Mbps.
    #[test]
    fn default_link_by_path() {
        use crate::net::PathKind;
        assert_eq!(default_link(Some(PathKind::Relay), Some(0.5)), RELAY_START_BPS, "중계는 RTT와 상관없이");
        assert!((RELAY_START_BPS * 8.0 / 1e6 - 1.5).abs() < 1e-9);
        assert_eq!(default_link(Some(PathKind::Lan), Some(0.8)), 1e9 / 8.0);
        assert_eq!(default_link(Some(PathKind::Direct), Some(25.0)), 100e6 / 8.0);
        assert_eq!(default_link(None, None), 100e6 / 8.0);
    }

    /// (v0.6.0, 설계 §3.1) 묶음: 이어진 청크를 원본 합이 목표 이상이 될 때까지, 파일 경계는 넘어도 된다.
    #[test]
    fn runs_cover_every_chunk_in_order() {
        const K: u64 = 128 * 1024;
        // 작은 파일 10개(각 청크 2개) + 큰 파일 하나(청크 20개)
        let mut jobs = Vec::new();
        for f in 0..10 {
            jobs.push((f, 0, K));
            jobs.push((f, 1, K / 2));
        }
        for c in 0..20 {
            jobs.push((10, c, K));
        }
        let runs = make_runs(&jobs, 1 << 20);
        let flat: Vec<(usize, u64)> = runs.iter().flatten().copied().collect();
        assert_eq!(flat, jobs.iter().map(|&(f, c, _)| (f, c)).collect::<Vec<_>>(), "빠짐·순서 바뀜 없음");
        assert!(runs.iter().any(|r| r.iter().map(|x| x.0).collect::<std::collections::BTreeSet<_>>().len() > 1), "파일 경계를 넘는 묶음");
        for r in runs.iter().take(runs.len() - 1) {
            let bytes: u64 = r.iter().map(|&(f, c)| jobs.iter().find(|j| j.0 == f && j.1 == c).unwrap().2).sum();
            assert!(((1 << 20)..(1 << 20) + K).contains(&bytes), "{bytes}");
        }
        // 목표: 전체 ÷ (스트림 × 8), 1~16 MiB
        assert_eq!(run_target(63_300_993, 4), 63_300_993 / 32);
        assert_eq!(run_target(1000, 4), 1 << 20);
        assert_eq!(run_target(10 << 30, 4), 16 << 20);
        assert!(make_runs(&[], 1 << 20).is_empty());
    }

    /// (v0.6.0, C29) 받는 쪽 처리량은 최근 2초로 잰다.
    #[test]
    fn peer_rate_from_progress() {
        let pp = PeerProg::default();
        assert_eq!(pp.view(), (None, None));
        pp.update(proto::ProgressMsg { written: 0, wire: 0, ms: 0 });
        std::thread::sleep(Duration::from_millis(600));
        pp.update(proto::ProgressMsg { written: 500_000, wire: 75_000, ms: 600 });
        let (last, rate) = pp.view();
        assert!(last.is_some());
        let r = rate.unwrap();
        assert!(r > 100_000.0 && r < 130_000.0, "약 125 KB/s(1 Mbps): {r}");
        assert_eq!(pp.wire.load(Ordering::Relaxed), 75_000);
    }

    #[tokio::test]
    async fn gate_only_holds_on_relay() {
        let pp = PeerProg::default();
        let queued = AtomicU64::new(10 << 20);
        let path = AtomicU8::new(PATH_DIRECT);
        let t0 = Instant::now();
        // 직통이면 10 MB가 날아가는 중이어도 바로
        assert!(relay_gate(&pp, &path, &queued, t0, || false).await < Duration::from_millis(50));
        // 중계 + 512 KiB 아래면 바로
        path.store(PATH_RELAY, Ordering::Relaxed);
        queued.store(400 << 10, Ordering::Relaxed);
        assert!(relay_gate(&pp, &path, &queued, Instant::now(), || false).await < Duration::from_millis(50));
        // 중계 + 많이 날아가는 중 → 받는 쪽이 따라잡을 때까지 기다림
        queued.store(4 << 20, Ordering::Relaxed);
        let pp = Arc::new(pp);
        let pp2 = pp.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            pp2.update(proto::ProgressMsg { written: 0, wire: 4 << 20, ms: 300 });
        });
        let w = relay_gate(&pp, &path, &queued, Instant::now(), || false).await;
        assert!(w >= Duration::from_millis(250) && w < Duration::from_secs(1), "{w:?}");
        // 첫 확인이 한참 안 오면 상한을 푼다(막힘 방지)
        queued.store(40 << 20, Ordering::Relaxed);
        let old = Instant::now() - GATE_PATIENCE_FIRST - Duration::from_secs(1);
        let fresh_pp = PeerProg::default();
        assert!(relay_gate(&fresh_pp, &path, &queued, old, || false).await < Duration::from_millis(50));
        // 기다리는 중에 상대가 그만두면(연결이 닫힘) 바로 돌아온다
        let t = Instant::now();
        relay_gate(&fresh_pp, &path, &queued, t, || t.elapsed() > Duration::from_millis(200)).await;
        assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
    }

    /// (v0.6.3-1) 느린 중계에서는 확인이 3초 넘게 밀려도 상한을 풀지 않는다. 빠르면 예전처럼 3초, 아무리 느려도 30초.
    #[test]
    fn gate_patience_follows_the_link() {
        let kbps = |k: f64| Some(k * 1000.0 / 8.0);
        assert_eq!(gate_patience(512 << 10, None), GATE_PATIENCE_FIRST);
        assert_eq!(gate_patience(512 << 10, kbps(20_000.0)), GATE_STALE);
        let slow = gate_patience(512 << 10, kbps(390.0));
        assert!(slow > Duration::from_secs(20) && slow < Duration::from_secs(23), "{slow:?}");
        assert_eq!(gate_patience(20 << 20, kbps(390.0)), GATE_PATIENCE_MAX);
        let pp = PeerProg::default();
        assert_eq!(pp.average(), None);
        pp.update(proto::ProgressMsg { written: 0, wire: 487_500, ms: 10_000 });
        assert_eq!(pp.average(), Some(48_750.0));
    }
}
