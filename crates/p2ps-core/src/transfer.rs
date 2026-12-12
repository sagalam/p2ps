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
//!  │ DONE(루트 해시) →                  │
//!  │                        ← VERIFIED  │
//! ```
//!
//! 부스 빌드 범위: 이어받기·NACK 재요청·진행률 메시지는 아직 없다. 해시가 틀린 청크가 있으면
//! VERIFIED(failed)로 알리고 임시 파일을 지운다. 받기가 오류·취소로 끝나도 임시 파일(`.p2ps-part`)을
//! 지운다(이어받기가 없으니 남겨 봐야 디스크만 차지한다).

use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use iroh::endpoint::Connection;
use tokio::sync::watch;
use tokio::task::JoinSet;

use crate::chunk::{self, chunk_count, chunk_hash, chunk_len, root_hash};
use crate::compress::{self, Codec, Ctrl, Mode};
use crate::net::explain_close;
pub use crate::progress::{Phase, Progress};
use crate::proto::{
    self, Accept, ChunkHeader, Done, ERR_FILE_CHANGED, ErrorMsg, FileEntry, FrameType, Hello, Offer, Verified,
};
use crate::sanitize;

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
}

/// 받는 쪽 단계별 시간 (v0.5.2). "합계"는 여러 파일을 겹쳐서 처리한 시간을 더한 값이라 벽시계 시간보다 클 수 있다.
#[derive(Debug, Clone, Default)]
pub struct RecvSteps {
    pub files: usize,
    /// 임시 파일 준비 전체 (ACCEPT 뒤 백그라운드, 데이터 받기와 겹침).
    pub prep_wall: Duration,
    /// 임시 파일 만들기 합계 / 크기 정하기(`set_len`) 합계.
    pub prep_create: Duration,
    pub prep_size: Duration,
    /// 받는 중에 미리 마무리한 파일 수와 단계별 합계: 저장 확정(fsync)·출처 표시(MOTW)·닫기.
    pub early_files: usize,
    pub early_sync: Duration,
    pub early_motw: Duration,
    pub early_close: Duration,
    /// 데이터가 끝난 뒤 미리 마무리가 다 끝나기를 기다린 시간 (마지막 파일까지, 벽시계).
    pub fin_wait: Duration,
    /// 이름 바꾸기 합계.
    pub fin_rename: Duration,
    /// 미리 못 해서 끝에서 한 파일 수와 단계별 합계.
    pub late_files: usize,
    pub late_sync: Duration,
    pub late_close: Duration,
    pub late_motw: Duration,
}

impl RecvSteps {
    /// `단계별 시간: 임시 파일 준비 289개 0.24초(…) · 받는 중 미리 마무리 289개: … · 끝에서 기다림 0.30초 · 이름 바꾸기 0.05초(합계)`
    pub fn text(&self) -> String {
        let s = |d: Duration| format!("{:.2}", d.as_secs_f64());
        let mut parts = vec![format!(
            "임시 파일 준비 {}개 {}초(만들기 {} · 크기 정하기 {}, 받으면서)",
            self.files,
            s(self.prep_wall),
            s(self.prep_create),
            s(self.prep_size)
        )];
        if self.early_files > 0 {
            parts.push(format!(
                "받는 중 미리 마무리 {}개: 저장 확정 {} · 출처 표시 {} · 닫기 {}초(합계, 닫기 파일당 {:.1} ms)",
                self.early_files,
                s(self.early_sync),
                s(self.early_motw),
                s(self.early_close),
                self.early_close.as_secs_f64() * 1000.0 / self.early_files as f64
            ));
        }
        parts.push(format!("끝에서 기다림 {}초", s(self.fin_wait)));
        parts.push(format!("이름 바꾸기 {}초(합계)", s(self.fin_rename)));
        if self.late_files > 0 || !self.late_motw.is_zero() {
            parts.push(format!(
                "끝에서 마무리 {}개: 저장 확정 {} · 닫기 {} · 출처 표시 {}초(합계)",
                self.late_files,
                s(self.late_sync),
                s(self.late_close),
                s(self.late_motw)
            ));
        }
        format!("단계별 시간: {}", parts.join(" · "))
    }
}

impl Report {
    /// `마무리(저장 확정·이름 바꾸기): 파일 289개 · 0.42초` (받는 쪽만).
    pub fn finish_text(&self) -> Option<String> {
        let t = self.finish_elapsed?;
        Some(format!("마무리(저장 확정·이름 바꾸기): 파일 {}개 · {:.2}초", self.files.len(), t.as_secs_f64()))
    }

    /// 받는 쪽 단계별 시간 한 줄 (v0.5.2).
    pub fn steps_text(&self) -> Option<String> {
        self.steps.as_ref().map(RecvSteps::text)
    }

    pub fn all_ok(&self) -> bool {
        !self.declined && self.files.iter().all(|f| f.ok)
    }
    /// MB/s (10^6 바이트 기준).
    pub fn mb_per_s(&self) -> f64 {
        let s = self.data_elapsed.as_secs_f64();
        if s <= 0.0 { 0.0 } else { self.bytes as f64 / s / 1e6 }
    }
    /// 속도 숫자를 보여 줄 만한 크기·시간인지.
    pub fn speed_meaningful(&self) -> bool {
        crate::progress::speed_is_meaningful(self.bytes, self.data_elapsed)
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

fn hello() -> Hello {
    let (app, name) = LOCAL_IDENTITY.read().expect("identity lock").clone();
    let app = if app.is_empty() { "p2ps-cli".to_string() } else { app };
    Hello { minor: crate::PROTOCOL_MINOR, caps: compress::local_caps(), app: format!("{app} {}", crate::VERSION), name }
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
        let meta = std::fs::metadata(p).with_context(|| format!("파일을 찾을 수 없어요: {}", p.display()))?;
        if meta.is_dir() {
            bail!("폴더는 아직 보낼 수 없어요(부스 빌드). 압축해서 보내 주세요: {}", p.display());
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

    let (mut ctl_tx, mut ctl_rx) = conn.open_bi().await.map_err(|e| anyhow::anyhow!(explain_close(&e)))?;
    proto::write_msg(&mut ctl_tx, FrameType::Hello, &hello()).await?;
    let peer: Hello = proto::expect(&mut ctl_rx, FrameType::Hello).await?;
    // 상대가 HELLO caps로 알린 코덱만 쓴다 (옛 버전·압축을 끈 PC에는 원본으로).
    let ladder = compress::ladder_for(mode, &peer.caps);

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

    let offer = Offer {
        transfer_id: random_id(),
        files: files.iter().map(|f| f.entry.clone()).collect(),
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
    progress.set_phase(Phase::Transferring);
    report.bytes = total;

    // 작업 목록: (파일 번호, 청크 번호)
    let mut queue = VecDeque::new();
    let mut hashes: HashMap<usize, Arc<Mutex<Vec<[u8; 32]>>>> = HashMap::new();
    for &i in &accepted {
        let e = &files[i].entry;
        let n = chunk_count(e.size, e.chunk_size);
        hashes.insert(i, Arc::new(Mutex::new(vec![[0u8; 32]; n as usize])));
        for c in 0..n {
            queue.push_back((i, c));
        }
    }
    let queue = Arc::new(Mutex::new(queue));
    let hashes = Arc::new(hashes);

    let start = Instant::now();
    let pacer = Arc::new(Pacer::default());
    let link0 = link_start(conn);
    let ctrl = Arc::new(Mutex::new(Ctrl::new(mode, ladder.clone(), offer.data_streams, link0.bytes_per_sec)));
    ctrl.lock().expect("ctrl").note_link_start(link0.remembered);
    if let Some(n) = crate::net::net_sample(conn) {
        // 데이터를 보내기 전 RTT = 회선에 아무것도 쌓이지 않았을 때 (병목 판단 기준, v0.5.1)
        ctrl.lock().expect("ctrl").set_base_rtt(n.rtt);
    }
    *progress.live.lock().expect("live") = ctrl.lock().expect("ctrl").live();
    if let Some(p) = cached
        && !ladder.is_empty()
    {
        ctrl.lock().expect("ctrl").set_probe(p.subset(&compress::LADDER, &ladder));
    } else if let Some(task) = probe_task
        && mode == Mode::Auto
        && !ladder.is_empty()
    {
        let ctrl = ctrl.clone();
        tokio::spawn(async move {
            if let Ok(Some(p)) = task.await {
                let sub = p.subset(&compress::LADDER, &ladder);
                ctrl.lock().expect("ctrl").set_probe(sub);
            }
        });
    }
    // 파일마다: 압축해도 연달아 안 줄면(사진·영상·ZIP) 그 파일은 원본으로 보낸다.
    let skip: Arc<Vec<AtomicU8>> = Arc::new((0..files.len()).map(|_| AtomicU8::new(0)).collect());
    let mut workers = JoinSet::new();
    for _ in 0..offer.data_streams {
        let ctrl = ctrl.clone();
        let skip = skip.clone();
        let pacer = pacer.clone();
        let conn = conn.clone();
        let queue = queue.clone();
        let files = files.clone();
        let hashes = hashes.clone();
        let progress = progress.clone();
        workers.spawn(async move {
            let mut stream = conn.open_uni().await.map_err(|e| anyhow::anyhow!(explain_close(&e)))?;
            loop {
                let job = queue.lock().expect("lock").pop_front();
                let Some((fi, ci)) = job else { break };
                let lf = &files[fi];
                let cs = lf.entry.chunk_size;
                let len = chunk_len(lf.entry.size, cs, ci);
                let offset = ci * cs as u64;
                let path = lf.path.clone();
                let tried = if skip[fi].load(Ordering::Relaxed) >= 2 { Codec::Raw } else { ctrl.lock().expect("ctrl").pick() };
                let job = tokio::task::spawn_blocking(move || -> Result<Prepared> {
                    let mut f = File::open(&path).with_context(|| format!("파일을 열 수 없어요: {}", path.display()))?;
                    f.seek(SeekFrom::Start(offset))?;
                    let mut buf = vec![0u8; len as usize];
                    f.read_exact(&mut buf).context("파일을 읽는 중에 끝에 닿았어요(보내는 중에 파일이 바뀌었을 수 있어요)")?;
                    // 해시는 원본으로 (루트 해시·검증은 압축과 무관).
                    let hash = chunk_hash(&buf);
                    if tried == Codec::Raw {
                        return Ok(Prepared { data: buf, hash, sent: Codec::Raw, compressed: 0, comp_secs: 0.0 });
                    }
                    let t = Instant::now();
                    let z = tried.compress(&buf);
                    let comp_secs = t.elapsed().as_secs_f64();
                    let compressed = z.len();
                    Ok(if compress::worth_it(buf.len(), compressed) {
                        Prepared { data: z, hash, sent: tried, compressed, comp_secs }
                    } else {
                        Prepared { data: buf, hash, sent: Codec::Raw, compressed, comp_secs }
                    })
                })
                .await??;
                if tried != Codec::Raw {
                    if job.sent == Codec::Raw {
                        let _ = skip[fi].fetch_update(Ordering::Relaxed, Ordering::Relaxed, |v| Some(v.saturating_add(1)));
                    } else {
                        skip[fi].store(0, Ordering::Relaxed);
                    }
                }
                hashes[&fi].lock().expect("lock")[ci as usize] = job.hash;
                let header = ChunkHeader {
                    file_id: lf.entry.file_id,
                    chunk_index: ci,
                    offset,
                    len: len as u32,
                    blake3: job.hash,
                    codec: job.sent.id(),
                };
                let mut job = job;
                if job.sent != Codec::Raw && ci == 1 && test_corrupt_compressed() {
                    // 시험 전용: 압축 청크 하나를 일부러 깨뜨려 받는 쪽이 "실패"로 처리하는지 본다.
                    let mid = job.data.len() / 2;
                    job.data[mid] ^= 0xFF;
                }
                let wire = job.data.len();
                // 속도 상한은 실제로 회선에 나가는 바이트 기준.
                pacer.wait(wire as u64).await;
                let t = Instant::now();
                proto::write_chunk(&mut stream, &header, &job.data).await?;
                let wait = t.elapsed().as_secs_f64();
                {
                    let mut c = ctrl.lock().expect("ctrl");
                    c.observe(tried, job.sent, len as usize, job.compressed, wire, job.comp_secs, wait, || crate::net::net_sample(&conn));
                    if c.enabled() {
                        *progress.live.lock().expect("live") = c.live();
                    }
                }
                progress.done.fetch_add(len, Ordering::Relaxed);
                progress.wire.fetch_add(wire as u64, Ordering::Relaxed);
            }
            stream.finish().context("데이터 스트림을 닫지 못했어요")?;
            anyhow::Ok(())
        });
    }
    while let Some(r) = workers.join_next().await {
        r.context("보내기 작업이 중단됐어요")??;
    }
    // 여기까지는 QUIC에 넘긴 것뿐이다. 받는 쪽이 다 받았는지는 VERIFIED로 안다.
    progress.set_phase(Phase::Finishing);

    // 원본 변경 감지 (§9.9) + DONE
    for &i in &accepted {
        let lf = &files[i];
        let meta = std::fs::metadata(&lf.path)?;
        if meta.len() != lf.entry.size || mtime_ns(&meta) != lf.entry.mtime_ns {
            let msg = ErrorMsg { code: ERR_FILE_CHANGED.into(), reason: format!("보내는 중에 원본이 바뀌었어요: {}", lf.entry.rel_path) };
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

    // VERIFIED
    for _ in &accepted {
        let v: Verified = proto::expect(&mut ctl_rx, FrameType::Verified).await?;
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
            remember_link(&link0, c.trusted_link());
        }
        if mode != Mode::Off {
            let mut st = c.stats();
            st.wide_files = wide_files;
            report.compress = Some(st);
        }
    }
    progress.set_phase(Phase::Done);
    let _ = ctl_tx.finish();
    Ok(report)
}

/// 시험 전용 스위치 `P2PS_TEST_CORRUPT_COMPRESSED=1`: 파일마다 두 번째 청크가 압축됐으면 한 바이트를 뒤집어 보낸다.
fn test_corrupt_compressed() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("P2PS_TEST_CORRUPT_COMPRESSED").is_ok_and(|v| v == "1"))
}

/// 보내기 작업자가 읽고 해시하고(필요하면) 압축한 청크.
struct Prepared {
    data: Vec<u8>,
    hash: [u8; 32],
    sent: Codec,
    compressed: usize,
    comp_secs: f64,
}

/// 최근에 잰 코덱 속도 (파일 목록 → 결과). 같은 파일을 여러 기기에 보낼 때도 다시 재지 않는다.
static PROBE_CACHE: Mutex<Option<(u64, compress::Probe)>> = Mutex::new(None);

/// 파일 목록(경로·크기·수정 시각)으로 만든 열쇠.
fn probe_key(files: &[LocalFile]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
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
    let p = compress::probe(&samples, &compress::LADDER);
    *PROBE_CACHE.lock().expect("probe cache") = Some((key, p.clone()));
    Some(p)
}

/// 보낼 파일을 고른 직후에 부른다: 상대가 연결·수락하기를 기다리는 동안 코덱 속도를 미리 잰다 (문서 C1).
/// 압축이 자동이 아니거나 작은 전송이면 아무것도 하지 않는다. 결과는 `send`가 꺼내 쓴다.
pub fn prewarm_probe(files: Arc<Vec<LocalFile>>) {
    if compress::mode() != Mode::Auto || !needs_probe(&files) {
        return;
    }
    let key = probe_key(&files);
    if cached_probe(key).is_some() || probe_pending(key) {
        return;
    }
    *PROBE_PENDING.lock().expect("probe pending") = Some(key);
    std::thread::spawn(move || {
        let _ = run_probe(&files, key);
        let mut p = PROBE_PENDING.lock().expect("probe pending");
        if *p == Some(key) {
            *p = None;
        }
    });
}

/// 코덱 속도 재기용 조각 (파일 처음·1/3·2/3, 각 128 KiB). 못 읽으면 `None` (재지 않고 zstd 3으로 시작).
fn read_probe_spots(paths: &[PathBuf], sizes: &[u64]) -> Option<Vec<Vec<u8>>> {
    let mut out = Vec::new();
    for (fi, start, len) in compress::probe_spots(sizes) {
        let mut f = File::open(&paths[fi]).ok()?;
        f.seek(SeekFrom::Start(start)).ok()?;
        let mut buf = vec![0u8; len];
        f.read_exact(&mut buf).ok()?;
        out.push(buf);
    }
    (!out.is_empty()).then_some(out)
}

/// 회선을 재기 전의 가정: RTT가 아주 짧으면(같은 LAN) 1 Gbps, 아니면 100 Mbps (바이트/초).
/// 회선 추정 기억의 열쇠: (상대 기기 ID, LAN처럼 가까운지).
type LinkKey = ([u8; 32], bool);

/// 처음 회선 추정과 그 출처 (v0.5.2).
struct LinkStart {
    bytes_per_sec: f64,
    remembered: bool,
    key: LinkKey,
}

/// 같은 기기와의 지난 전송에서 잰 회선 추정 (v0.5.2). 열쇠 = (상대 기기 ID, LAN처럼 가까운지(RTT < 3 ms)).
/// 앱이 켜져 있는 동안만 기억한다 — CLI는 한 번 보내고 끝나므로 효과가 없다.
static LINK_MEMORY: LazyLock<Mutex<HashMap<LinkKey, (f64, Instant)>>> = LazyLock::new(Default::default);
/// 기억한 회선 추정을 믿는 시간 (네트워크를 옮겼을 수 있으니 오래 믿지 않는다).
const LINK_MEMORY_TTL: Duration = Duration::from_secs(30 * 60);

/// 처음 회선 추정: 같은 기기·같은 거리(LAN/먼 경로)로 30분 안에 보낸 적이 있으면 그때 잰 값,
/// 아니면 RTT로 가정(3 ms 미만 1 Gbps, 그 밖 100 Mbps). 첫 판단 구간(8청크)부터는 실제로 잰 값으로 바뀐다.
fn link_start(conn: &Connection) -> LinkStart {
    let lan = matches!(crate::net::quic_sample(conn), Some(q) if q.rtt_ms > 0.0 && q.rtt_ms < 3.0);
    let key = (*conn.remote_id().as_bytes(), lan);
    match recall_link(&key) {
        Some(v) => LinkStart { bytes_per_sec: v, remembered: true, key },
        None => LinkStart { bytes_per_sec: if lan { 1e9 / 8.0 } else { 100e6 / 8.0 }, remembered: false, key },
    }
}

fn recall_link(key: &LinkKey) -> Option<f64> {
    LINK_MEMORY.lock().expect("link memory").get(key).filter(|(_, at)| at.elapsed() < LINK_MEMORY_TTL).map(|(v, _)| *v)
}

/// 전송이 성공하고 회선을 믿을 만큼 쟀으면 기억한다.
fn remember_link(start: &LinkStart, trusted: Option<f64>) {
    if let Some(v) = trusted.filter(|v| v.is_finite() && *v > 0.0) {
        let mut m = LINK_MEMORY.lock().expect("link memory");
        if m.len() > 64 {
            m.retain(|_, (_, at)| at.elapsed() < LINK_MEMORY_TTL);
        }
        m.insert(start.key, (v, Instant::now()));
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
            let Ok(mut f) = File::open(&lf.path) else { return false };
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
        n => format!("알 수 없음({n})"),
    }
}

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
    /// 받는 동안 열어 두는 임시 파일 (v0.5.1: 청크마다 다시 열지 않는다 — Windows에서 열고 닫을 때마다
    /// 백신 검사가 끼어든다). v0.5.2: ACCEPT 뒤 백그라운드에서 만들어 넣고, 파일을 다 받으면 미리 마무리가 꺼내 닫는다.
    file: Mutex<Option<Arc<File>>>,
    /// 아직 안 온 청크 수. 0이 되면 미리 마무리(저장 확정·출처 표시·닫기)를 바로 백그라운드로 시작한다.
    left: AtomicU64,
    /// 미리 마무리 작업 (v0.5.2, v0.5.1은 저장 확정만).
    early: Mutex<Option<tokio::task::JoinHandle<Early>>>,
}

/// 미리 마무리 결과 (v0.5.2).
#[derive(Debug, Clone, Copy, Default)]
struct Early {
    synced: bool,
    marked: bool,
    closed: bool,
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
    early_sync: AtomicU64,
    early_motw: AtomicU64,
    early_close: AtomicU64,
    early_files: AtomicUsize,
    fin_wait: AtomicU64,
    fin_rename: AtomicU64,
    late_sync: AtomicU64,
    late_close: AtomicU64,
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
    fn steps(&self, files: usize) -> RecvSteps {
        RecvSteps {
            files,
            prep_wall: Self::get(&self.prep_wall),
            prep_create: Self::get(&self.prep_create),
            prep_size: Self::get(&self.prep_size),
            early_files: self.early_files.load(Ordering::Relaxed),
            early_sync: Self::get(&self.early_sync),
            early_motw: Self::get(&self.early_motw),
            early_close: Self::get(&self.early_close),
            fin_wait: Self::get(&self.fin_wait),
            fin_rename: Self::get(&self.fin_rename),
            late_files: self.late_files.load(Ordering::Relaxed),
            late_sync: Self::get(&self.late_sync),
            late_close: Self::get(&self.late_close),
            late_motw: Self::get(&self.late_motw),
        }
    }
}

/// 받은 파일을 동시에 몇 개까지 마무리(이름 바꾸기 등)할지 (v0.5.1).
const FINISH_PARALLEL: usize = 8;
/// 다 받은 파일의 미리 마무리를 받는 중에 동시에 몇 개까지 할지 (v0.5.1: 저장 확정만, v0.5.2: + 출처 표시·닫기).
const SYNC_PARALLEL: usize = 4;

/// 임시 파일을 OFFER 순서대로 만든다 (v0.5.2, ACCEPT 뒤 백그라운드). 하나 만들 때마다 `tx`로 알린다.
/// 취소되면(`cancelled`) 멈추고, 방금 만든 파일은 지운다.
fn prepare_parts(order: Vec<Arc<RecvFile>>, tx: watch::Sender<PrepState>, cancelled: Arc<AtomicBool>, clock: Arc<StepClock>) -> Result<()> {
    let t0 = Instant::now();
    for (i, rf) in order.iter().enumerate() {
        if cancelled.load(Ordering::SeqCst) {
            break;
        }
        let made = (|| -> Result<File> {
            if let Some(parent) = rf.target.parent() {
                std::fs::create_dir_all(parent).with_context(|| format!("폴더를 만들 수 없어요: {}", parent.display()))?;
            }
            let t = Instant::now();
            let file = File::create(&rf.part).with_context(|| format!("임시 파일을 만들 수 없어요: {}", rf.part.display()))?;
            StepClock::add(&clock.prep_create, t.elapsed());
            let t = Instant::now();
            file.set_len(rf.entry.size).context("저장 공간이 부족하거나 파일 크기를 정할 수 없어요")?;
            StepClock::add(&clock.prep_size, t.elapsed());
            Ok(file)
        })();
        match made {
            Ok(file) => {
                if cancelled.load(Ordering::SeqCst) {
                    drop(file);
                    let _ = std::fs::remove_file(&rf.part);
                    break;
                }
                *rf.file.lock().expect("lock") = Some(Arc::new(file));
                tx.send_modify(|st| st.created = i + 1);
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

/// 파일을 다 받았을 때 백그라운드에서: 저장 확정(fsync) → 출처 표시(MOTW, 임시 파일에) → 닫기 (v0.5.2).
/// Windows 백신은 파일을 닫을 때 검사하는데 한 줄로 서서 처리한다(실측: 파일당 약 5 ms, 동시 8개여도 같음).
/// 끝에서 한꺼번에 닫으면 그 시간이 고스란히 늘어나므로, 받는 동안 하나씩 닫아 검사를 데이터 받기와 겹치게 한다.
fn early_finish(file: Arc<File>, part: &Path, cancelled: &AtomicBool, clock: &StepClock) -> Early {
    let mut out = Early::default();
    let t = Instant::now();
    out.synced = file.sync_all().is_ok();
    StepClock::add(&clock.early_sync, t.elapsed());
    // 다른 스트림이 잠깐 들고 있던 핸들 복제본이 놓일 때까지 (보통 바로). 2초가 지나면 그냥 놓는다.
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
    let t = Instant::now();
    // 지워진 뒤에 대체 데이터 스트림을 쓰면 빈 파일이 새로 생기므로 확인하고 쓴다.
    if !cancelled.load(Ordering::SeqCst) && part.exists() {
        out.marked = sanitize::mark_of_the_web(part);
    }
    StepClock::add(&clock.early_motw, t.elapsed());
    if let Some(f) = owned {
        let t = Instant::now();
        drop(f);
        StepClock::add(&clock.early_close, t.elapsed());
        out.closed = true;
    }
    clock.early_files.fetch_add(1, Ordering::Relaxed);
    if cancelled.load(Ordering::SeqCst) {
        let _ = std::fs::remove_file(part);
    }
    out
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

/// RP: 연결된 SP로부터 파일을 받는다. `decide`가 false를 돌려주면 받지 않는다.
pub async fn receive<F, Fut>(conn: &Connection, out_dir: &Path, decide: F, progress: Arc<Progress>) -> Result<Report>
where
    F: FnOnce(OfferView<'_>) -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    match receive_inner(conn, out_dir, decide, progress).await {
        Ok(r) => Ok(r),
        Err(e) => Err(explain_failure(conn, e).await),
    }
}

async fn receive_inner<F, Fut>(conn: &Connection, out_dir: &Path, decide: F, progress: Arc<Progress>) -> Result<Report>
where
    F: FnOnce(OfferView<'_>) -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    // SP가 승인해야 제어 스트림을 연다. 거절하면 연결이 닫힌다.
    let (mut ctl_tx, mut ctl_rx) = conn.accept_bi().await.map_err(|e| anyhow::anyhow!(explain_close(&e)))?;
    let peer: Hello = proto::expect(&mut ctl_rx, FrameType::Hello).await?;
    proto::write_msg(&mut ctl_tx, FrameType::Hello, &hello()).await?;
    let offer: Offer = proto::expect(&mut ctl_rx, FrameType::Offer).await?;
    ensure!(
        (1..=MAX_DATA_STREAMS).contains(&offer.data_streams),
        "데이터 스트림 개수가 이상해요: {}",
        offer.data_streams
    );

    // 파일 이름 안전 규칙 (D17)
    let mut targets: Vec<PathBuf> = Vec::new();
    for f in &offer.files {
        ensure!(
            f.chunk_size.is_power_of_two() && (chunk::MIN_CHUNK..=chunk::MAX_CHUNK).contains(&(f.chunk_size as u64)),
            "청크 크기가 규칙에 맞지 않아요: {}",
            f.chunk_size
        );
        let rel = sanitize::sanitize_rel_path(&f.rel_path)?;
        let t = sanitize::unique_path(&out_dir.join(rel), &targets);
        targets.push(t);
    }

    let peer_name = sanitize::sanitize_display_name(&peer.name);
    let mut report = Report { peer_app: peer.app.clone(), peer_name: peer_name.clone(), ..Default::default() };
    let yes = decide(OfferView { offer: &offer, targets: &targets, peer_app: &peer.app, peer_name: &peer_name }).await;
    if !yes {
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
                left: AtomicU64::new(n),
                early: Mutex::new(None),
            }),
        );
        ensure!(prev.is_none(), "같은 파일 번호가 두 번 왔어요: {}", f.file_id);
    }
    let state = Arc::new(state);
    let (prep_tx, prep_rx) = watch::channel(PrepState::default());
    let prep_job = {
        let order: Vec<Arc<RecvFile>> = offer.files.iter().map(|f| state[&f.file_id].clone()).collect();
        let (cancelled, clock) = (cancelled.clone(), clock.clone());
        tokio::task::spawn_blocking(move || prepare_parts(order, prep_tx, cancelled, clock))
    };
    let total: u64 = offer.files.iter().map(|f| f.size).sum();
    progress.total.store(total, Ordering::Relaxed);
    progress.set_phase(Phase::Transferring);
    report.bytes = total;
    let accepted_ids: Vec<u32> = offer.files.iter().map(|f| f.file_id).collect();
    proto::write_msg(&mut ctl_tx, FrameType::Accept, &Accept { accepted_ids: accepted_ids.clone(), have_ranges: Default::default() })
        .await?;

    let start = Instant::now();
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
                if h.codec == compress::ID_RAW {
                    ensure!(data.len() as u64 == want, "청크 길이가 이상해요");
                } else {
                    // 압축본은 원본보다 작을 때만 보낸다 (95% 규칙). 같거나 크면 규칙 위반.
                    ensure!((data.len() as u64) < want, "압축된 청크가 원본보다 커요");
                }
                let wire = data.len() as u64;
                let codec = h.codec;
                let data = data.to_vec();
                let rf2 = rf.clone();
                wait_part(&mut prep_rx, rf.idx).await?;
                let file = rf.file.lock().expect("lock").clone().context("이미 마무리한 파일에 청크가 왔어요")?;
                let complete = tokio::task::spawn_blocking(move || -> Result<bool> {
                    let i = h.chunk_index as usize;
                    let fresh = rf2.hashes.lock().expect("lock")[i].is_none() && !rf2.bad.lock().expect("lock").contains(&h.chunk_index);
                    // 원본 길이까지만 푼다 (압축 폭탄 방지). 못 풀면 해시가 틀린 청크와 같이 실패로 처리.
                    let data = if codec == compress::ID_RAW { Some(data) } else { compress::decompress(codec, &data, want as usize) };
                    match data.map(|d| (chunk_hash(&d), d)) {
                        Some((got, d)) if got == h.blake3 => {
                            write_all_at(&file, &d, h.offset)?;
                            rf2.hashes.lock().expect("lock")[i] = Some(got);
                        }
                        _ => rf2.bad.lock().expect("lock").push(h.chunk_index),
                    }
                    drop(file);
                    if !fresh {
                        return Ok(false);
                    }
                    // 처음 온 청크만 센다 (같은 청크가 두 번 와도 0 아래로 내려가지 않게).
                    let prev = rf2.left.fetch_update(Ordering::AcqRel, Ordering::Acquire, |v| v.checked_sub(1));
                    Ok(prev == Ok(1) && rf2.bad.lock().expect("lock").is_empty())
                })
                .await??;
                if complete {
                    // 파일의 마지막 청크까지 썼다 → 미리 마무리 시작: 저장 확정·출처 표시·닫기 (받기는 계속, 동시에 최대 4개).
                    // 끝에는 루트 해시 확인과 이름 바꾸기만 남는다 (v0.5.2).
                    let rf3 = rf.clone();
                    let sem = sync_sem.clone();
                    let (cancelled, clock) = (cancelled.clone(), clock.clone());
                    let job = tokio::spawn(async move {
                        let Ok(_permit) = sem.acquire_owned().await else { return Early::default() };
                        let Some(file) = rf3.file.lock().expect("lock").take() else { return Early::default() };
                        let part = rf3.part.clone();
                        tokio::task::spawn_blocking(move || early_finish(file, &part, &cancelled, &clock)).await.unwrap_or_default()
                    });
                    *rf.early.lock().expect("lock") = Some(job);
                }
                progress.done.fetch_add(want, Ordering::Relaxed);
                progress.wire.fetch_add(wire, Ordering::Relaxed);
                rstats.lock().expect("stats").add(codec_name(codec), want, wire);
            }
            anyhow::Ok(())
        });
    }
    while let Some(r) = tasks.join_next().await {
        r.context("받기 작업이 중단됐어요")??;
    }
    report.data_elapsed = start.elapsed();
    {
        let st = rstats.lock().expect("stats").clone();
        if st.chunks.keys().any(|k| k != "원본") {
            report.compress = Some(st);
        }
    }
    progress.set_phase(Phase::Finishing);

    // DONE → 루트 해시 검사 → (미리 마무리 기다림) → 이름 바꾸기 → VERIFIED
    // v0.5.1: 파일 하나씩 순서대로 하던 마무리를 동시에 최대 8개씩 한다 (실측: 작은 파일 289개에 1.5~2초).
    // v0.5.2: 저장 확정·출처 표시·닫기는 받는 중에 미리 했으므로(early_finish) 여기서는 이름만 바꾼다.
    //         청크가 하나라도 틀렸거나 0바이트라 미리 마무리를 못 한 파일만 여기서 전부 한다.
    // VERIFIED는 실제로 저장한 뒤에 보낸다. 순서는 상관없다 — 보내는 쪽은 file_id로 찾는다.
    // 보내는 쪽은 DONE을 모두 보낸 다음에 VERIFIED를 기다리므로, DONE을 먼저 다 읽어도 막히지 않는다.
    let fin_start = Instant::now();
    // 청크가 없는 0바이트 파일은 데이터 구간에서 준비를 안 기다리므로 여기서 확인한다 (보통 이미 끝남).
    prep_job.await.context("임시 파일 준비가 중단됐어요")??;
    let mut dones: Vec<Done> = Vec::with_capacity(accepted_ids.len());
    for _ in &accepted_ids {
        dones.push(proto::expect(&mut ctl_rx, FrameType::Done).await?);
    }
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
            let _permit = sem.acquire_owned().await.ok();
            let job = rf.early.lock().expect("lock").take();
            let early = match job {
                Some(job) => job.await.unwrap_or_default(),
                None => Early::default(),
            };
            StepClock::max(&clock.fin_wait, fin_start.elapsed());
            let file = rf.file.lock().expect("lock").take();
            let rf2 = rf.clone();
            let saved = tokio::task::spawn_blocking(move || -> Result<Option<PathBuf>> {
                if !ok {
                    drop(file);
                    let _ = std::fs::remove_file(&rf2.part);
                    return Ok(None);
                }
                if !early.closed {
                    // 미리 마무리를 못 한 파일: 여기서 저장 확정·닫기 (이름을 바꾸기 전에 닫는다)
                    if let Some(f) = file {
                        if !early.synced {
                            let t = Instant::now();
                            let _ = f.sync_all();
                            StepClock::add(&clock.late_sync, t.elapsed());
                        }
                        let t = Instant::now();
                        drop(f);
                        StepClock::add(&clock.late_close, t.elapsed());
                    }
                    clock.late_files.fetch_add(1, Ordering::Relaxed);
                }
                let final_path = if rf2.target.exists() { sanitize::unique_path(&rf2.target, &[]) } else { rf2.target.clone() };
                let t = Instant::now();
                std::fs::rename(&rf2.part, &final_path).with_context(|| format!("파일 이름을 바꾸지 못했어요: {}", final_path.display()))?;
                StepClock::add(&clock.fin_rename, t.elapsed());
                if !early.marked {
                    let t = Instant::now();
                    sanitize::mark_of_the_web(&final_path);
                    StepClock::add(&clock.late_motw, t.elapsed());
                }
                Ok(Some(final_path))
            })
            .await
            .map_err(|e| anyhow::anyhow!("파일 마무리 작업이 중단됐어요: {e}"))
            .and_then(|r| r);
            (idx, d.file_id, root, failed, rf, saved)
        });
    }
    let mut first_err: Option<anyhow::Error> = None;
    while let Some(j) = fin.join_next().await {
        let (idx, file_id, root, failed, rf, saved) = j.context("파일 마무리 작업이 중단됐어요")?;
        let (ok, saved_as) = match saved {
            Ok(Some(p)) => (true, Some(p)),
            Ok(None) => (false, None),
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
    report.files = results.into_iter().flatten().collect();
    report.finish_elapsed = Some(fin_start.elapsed());
    report.steps = Some(clock.steps(accepted_ids.len()));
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

    fn recv_file(dir: &Path, idx: usize, name: &str, size: u64) -> Arc<RecvFile> {
        let target = dir.join("sub").join(name);
        let cs = chunk::chunk_size(size);
        let n = chunk_count(size, cs);
        Arc::new(RecvFile {
            idx,
            entry: FileEntry { file_id: idx as u32, rel_path: name.into(), size, mtime_ns: 0, chunk_size: cs },
            part: sanitize::part_path(&target),
            target,
            hashes: Mutex::new(vec![None; n as usize]),
            bad: Mutex::new(vec![]),
            file: Mutex::new(None),
            left: AtomicU64::new(n),
            early: Mutex::new(None),
        })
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
            tokio::task::spawn_blocking(move || prepare_parts(order, tx, cancelled, clock))
        };
        wait_part(&mut rx, 4).await.unwrap();
        job.await.unwrap().unwrap();
        for rf in &order {
            assert!(rf.file.lock().unwrap().is_some());
            assert_eq!(std::fs::metadata(&rf.part).unwrap().len(), rf.entry.size);
        }
        assert_eq!(rx.borrow().created, 5);
        let st = clock.steps(5);
        assert!(st.prep_wall >= st.prep_create);
        assert!(st.text().starts_with("단계별 시간: 임시 파일 준비 5개"));
    }

    /// 만들 수 없으면(폴더 자리에 파일) 기다리던 쪽이 그 이유로 실패한다.
    #[tokio::test]
    async fn part_failure_reaches_the_writers() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("sub"), b"not a folder").unwrap();
        let order = vec![recv_file(dir.path(), 0, "a.txt", 10)];
        let (tx, mut rx) = watch::channel(PrepState::default());
        let job = tokio::task::spawn_blocking(move || {
            prepare_parts(order, tx, Arc::new(AtomicBool::new(false)), Arc::new(StepClock::default()))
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
        prepare_parts(order.clone(), tx, cancelled, Arc::new(StepClock::default())).unwrap();
        assert!(order.iter().all(|rf| !rf.part.exists()));
    }

    /// v0.5.2: 다 받은 파일은 받는 중에 저장 확정·출처 표시·닫기까지 하고, 끝에는 이름만 바꾼다.
    #[test]
    fn early_finish_closes_the_part_file() {
        let dir = tempfile::tempdir().unwrap();
        let part = dir.path().join("y.txt.p2ps-part");
        let f = Arc::new(File::create(&part).unwrap());
        write_all_at(&f, b"hello", 0).unwrap();
        let other = f.clone();
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            drop(other); // 다른 스트림이 잠깐 들고 있던 복제본
        });
        let clock = StepClock::default();
        let e = early_finish(f, &part, &AtomicBool::new(false), &clock);
        t.join().unwrap();
        assert!(e.synced && e.marked && e.closed, "{e:?}");
        assert_eq!(clock.early_files.load(Ordering::Relaxed), 1);
        std::fs::rename(&part, dir.path().join("y.txt")).unwrap();
        assert_eq!(std::fs::read(dir.path().join("y.txt")).unwrap(), b"hello");
        // 취소된 뒤면 임시 파일을 지운다
        let part2 = dir.path().join("z.txt.p2ps-part");
        let f2 = Arc::new(File::create(&part2).unwrap());
        let e2 = early_finish(f2, &part2, &AtomicBool::new(true), &clock);
        assert!(!e2.marked && !part2.exists());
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
    fn link_memory_is_per_peer_and_distance() {
        let a = LinkStart { bytes_per_sec: 0.0, remembered: false, key: ([7; 32], true) };
        remember_link(&a, None);
        assert_eq!(recall_link(&a.key), None, "믿을 만큼 못 쟀으면 기억하지 않음");
        remember_link(&a, Some(87e6 / 8.0));
        assert_eq!(recall_link(&a.key), Some(87e6 / 8.0));
        assert_eq!(recall_link(&([7; 32], false)), None, "먼 경로는 따로");
        assert_eq!(recall_link(&([8; 32], true)), None, "다른 기기는 따로");
    }
}
