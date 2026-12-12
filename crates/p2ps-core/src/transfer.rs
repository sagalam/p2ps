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
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use iroh::endpoint::Connection;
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
}

impl Report {
    /// `마무리(저장 확정·이름 바꾸기): 파일 289개 · 0.42초` (받는 쪽만).
    pub fn finish_text(&self) -> Option<String> {
        let t = self.finish_elapsed?;
        Some(format!("마무리(저장 확정·이름 바꾸기): 파일 {}개 · {:.2}초", self.files.len(), t.as_secs_f64()))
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

    let (mut ctl_tx, mut ctl_rx) = conn.open_bi().await.map_err(|e| anyhow::anyhow!(explain_close(&e)))?;
    proto::write_msg(&mut ctl_tx, FrameType::Hello, &hello()).await?;
    let peer: Hello = proto::expect(&mut ctl_rx, FrameType::Hello).await?;

    let offer = Offer {
        transfer_id: random_id(),
        files: files.iter().map(|f| f.entry.clone()).collect(),
        data_streams: DEFAULT_DATA_STREAMS,
    };
    proto::write_msg(&mut ctl_tx, FrameType::Offer, &offer).await?;
    let acc: Accept = proto::expect(&mut ctl_rx, FrameType::Accept).await?;

    let mut report = Report { peer_name: sanitize::sanitize_display_name(&peer.name), peer_app: peer.app.clone(), ..Default::default() };
    // 상대가 HELLO caps로 알린 코덱만 쓴다 (옛 버전·압축을 끈 PC에는 원본으로).
    let ladder = compress::ladder_for(mode, &peer.caps);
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
    let ctrl = Arc::new(Mutex::new(Ctrl::new(mode, ladder.clone(), offer.data_streams, link_guess(conn))));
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
    if mode != Mode::Off {
        report.compress = Some(ctrl.lock().expect("ctrl").stats());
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
fn link_guess(conn: &Connection) -> f64 {
    match crate::net::quic_sample(conn) {
        Some(q) if q.rtt_ms > 0.0 && q.rtt_ms < 3.0 => 1e9 / 8.0,
        _ => 100e6 / 8.0,
    }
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
struct PartCleanup(Vec<PathBuf>);

impl Drop for PartCleanup {
    fn drop(&mut self) {
        for p in &self.0 {
            if p.exists() {
                let _ = std::fs::remove_file(p);
            }
        }
    }
}

/// RP가 받는 중인 파일 하나의 상태.
struct RecvFile {
    entry: FileEntry,
    target: PathBuf,
    part: PathBuf,
    hashes: Mutex<Vec<Option<[u8; 32]>>>,
    bad: Mutex<Vec<u64>>,
    /// 받는 동안 열어 두는 임시 파일 (v0.5.1: 청크마다 다시 열지 않는다 — Windows에서 열고 닫을 때마다
    /// 백신 검사가 끼어든다). 마무리할 때 꺼내서 닫는다.
    file: Mutex<Option<Arc<File>>>,
    /// 아직 안 온 청크 수. 0이 되면 디스크 저장 확정(fsync)을 바로 백그라운드로 시작한다.
    left: AtomicU64,
    /// 미리 시작한 저장 확정 작업 (성공하면 true).
    synced: Mutex<Option<tokio::task::JoinHandle<bool>>>,
}

/// 받은 파일을 동시에 몇 개까지 마무리(저장 확정·이름 바꾸기)할지 (v0.5.1).
const FINISH_PARALLEL: usize = 8;
/// 다 받은 파일의 저장 확정(fsync)을 받는 중에 동시에 몇 개까지 할지 (v0.5.1).
const SYNC_PARALLEL: usize = 4;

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

    // 임시 파일 준비 (v0.5.1: 백그라운드 스레드에서 한꺼번에 만들고, 핸들은 받는 동안 계속 연다).
    // 정리 목록을 state보다 먼저 만든다 — 오류로 빠져나가면 핸들(state)이 먼저 닫히고 나서 임시 파일을 지운다.
    let parts: Vec<PathBuf> = targets.iter().map(|t| sanitize::part_path(t)).collect();
    let cleanup = PartCleanup(parts.clone());
    let plan: Vec<(PathBuf, PathBuf, u64)> =
        targets.iter().zip(&parts).zip(&offer.files).map(|((t, p), f)| (t.clone(), p.clone(), f.size)).collect();
    let handles: Vec<File> = tokio::task::spawn_blocking(move || -> Result<Vec<File>> {
        let mut out = Vec::with_capacity(plan.len());
        for (target, part, size) in plan {
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent).with_context(|| format!("폴더를 만들 수 없어요: {}", parent.display()))?;
            }
            let file = File::create(&part).with_context(|| format!("임시 파일을 만들 수 없어요: {}", part.display()))?;
            file.set_len(size).context("저장 공간이 부족하거나 파일 크기를 정할 수 없어요")?;
            out.push(file);
        }
        Ok(out)
    })
    .await
    .context("임시 파일을 준비하다 중단됐어요")??;
    let mut state: HashMap<u32, Arc<RecvFile>> = HashMap::new();
    for ((f, target), (part, file)) in offer.files.iter().zip(&targets).zip(parts.into_iter().zip(handles)) {
        let n = chunk_count(f.size, f.chunk_size);
        state.insert(
            f.file_id,
            Arc::new(RecvFile {
                entry: f.clone(),
                target: target.clone(),
                part,
                hashes: Mutex::new(vec![None; n as usize]),
                bad: Mutex::new(vec![]),
                file: Mutex::new(Some(Arc::new(file))),
                left: AtomicU64::new(n),
                synced: Mutex::new(None),
            }),
        );
    }
    let total: u64 = offer.files.iter().map(|f| f.size).sum();
    progress.total.store(total, Ordering::Relaxed);
    progress.set_phase(Phase::Transferring);
    report.bytes = total;
    let accepted_ids: Vec<u32> = offer.files.iter().map(|f| f.file_id).collect();
    proto::write_msg(&mut ctl_tx, FrameType::Accept, &Accept { accepted_ids: accepted_ids.clone(), have_ranges: Default::default() })
        .await?;

    let state = Arc::new(state);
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
                    // 파일의 마지막 청크까지 썼다 → 저장 확정(fsync)을 미리 시작 (받기는 계속, 동시에 최대 4개).
                    let rf3 = rf.clone();
                    let sem = sync_sem.clone();
                    let job = tokio::spawn(async move {
                        let Ok(_permit) = sem.acquire_owned().await else { return false };
                        let Some(file) = rf3.file.lock().expect("lock").clone() else { return false };
                        tokio::task::spawn_blocking(move || file.sync_all().is_ok()).await.unwrap_or(false)
                    });
                    *rf.synced.lock().expect("lock") = Some(job);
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

    // DONE → 루트 해시 검사 → 저장 확정·이름 바꾸기 → VERIFIED
    // v0.5.1: 파일 하나씩 순서대로 하던 마무리를 동시에 최대 8개씩 한다 (실측: 작은 파일 289개에 1.5~2초).
    // VERIFIED는 실제로 저장한 뒤에 보낸다. 순서는 상관없다 — 보내는 쪽은 file_id로 찾는다.
    // 보내는 쪽은 DONE을 모두 보낸 다음에 VERIFIED를 기다리므로, DONE을 먼저 다 읽어도 막히지 않는다.
    let fin_start = Instant::now();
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
        fin.spawn(async move {
            let _permit = sem.acquire_owned().await.ok();
            let early = rf.synced.lock().expect("lock").take();
            let synced = match early {
                Some(job) => job.await.unwrap_or(false),
                None => false,
            };
            let file = rf.file.lock().expect("lock").take();
            let rf2 = rf.clone();
            let saved = tokio::task::spawn_blocking(move || -> Result<Option<PathBuf>> {
                if !ok {
                    drop(file);
                    let _ = std::fs::remove_file(&rf2.part);
                    return Ok(None);
                }
                if let Some(f) = file {
                    if !synced {
                        let _ = f.sync_all();
                    }
                    drop(f); // 이름을 바꾸기 전에 닫는다
                }
                let final_path = if rf2.target.exists() { sanitize::unique_path(&rf2.target, &[]) } else { rf2.target.clone() };
                std::fs::rename(&rf2.part, &final_path).with_context(|| format!("파일 이름을 바꾸지 못했어요: {}", final_path.display()))?;
                sanitize::mark_of_the_web(&final_path);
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
}
