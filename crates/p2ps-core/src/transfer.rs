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
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use iroh::endpoint::Connection;
use tokio::task::JoinSet;

use crate::chunk::{self, chunk_count, chunk_hash, chunk_len, root_hash};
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
}

impl Report {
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
    Hello { minor: crate::PROTOCOL_MINOR, caps: vec![], app: format!("{app} {}", crate::VERSION), name }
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

    let mut report = Report { peer_name: sanitize::sanitize_display_name(&peer.name), peer_app: peer.app, ..Default::default() };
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
    let mut workers = JoinSet::new();
    for _ in 0..offer.data_streams {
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
                let (data, hash) = tokio::task::spawn_blocking(move || -> Result<(Vec<u8>, [u8; 32])> {
                    let mut f = File::open(&path).with_context(|| format!("파일을 열 수 없어요: {}", path.display()))?;
                    f.seek(SeekFrom::Start(offset))?;
                    let mut buf = vec![0u8; len as usize];
                    f.read_exact(&mut buf).context("파일을 읽는 중에 끝에 닿았어요(보내는 중에 파일이 바뀌었을 수 있어요)")?;
                    let h = chunk_hash(&buf);
                    Ok((buf, h))
                })
                .await??;
                hashes[&fi].lock().expect("lock")[ci as usize] = hash;
                let header = ChunkHeader { file_id: lf.entry.file_id, chunk_index: ci, offset, len: len as u32, blake3: hash };
                pacer.wait(len).await;
                proto::write_chunk(&mut stream, &header, &data).await?;
                progress.done.fetch_add(len, Ordering::Relaxed);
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
    progress.set_phase(Phase::Done);
    let _ = ctl_tx.finish();
    Ok(report)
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

    // 임시 파일 준비
    let mut state: HashMap<u32, Arc<RecvFile>> = HashMap::new();
    let mut cleanup = PartCleanup(Vec::new());
    for (f, target) in offer.files.iter().zip(&targets) {
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).with_context(|| format!("폴더를 만들 수 없어요: {}", parent.display()))?;
        }
        let part = sanitize::part_path(target);
        cleanup.0.push(part.clone());
        let file = File::create(&part).with_context(|| format!("임시 파일을 만들 수 없어요: {}", part.display()))?;
        file.set_len(f.size).context("저장 공간이 부족하거나 파일 크기를 정할 수 없어요")?;
        let n = chunk_count(f.size, f.chunk_size) as usize;
        state.insert(
            f.file_id,
            Arc::new(RecvFile {
                entry: f.clone(),
                target: target.clone(),
                part,
                hashes: Mutex::new(vec![None; n]),
                bad: Mutex::new(vec![]),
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
    let mut tasks = JoinSet::new();
    for _ in 0..offer.data_streams {
        let mut stream = conn.accept_uni().await.map_err(|e| anyhow::anyhow!(explain_close(&e)))?;
        let state = state.clone();
        let progress = progress.clone();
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
                ensure!(h.len as u64 == want && data.len() as u64 == want, "청크 길이가 이상해요");
                let data = data.to_vec();
                let rf2 = rf.clone();
                tokio::task::spawn_blocking(move || -> Result<()> {
                    let got = chunk_hash(&data);
                    if got != h.blake3 {
                        rf2.bad.lock().expect("lock").push(h.chunk_index);
                        return Ok(());
                    }
                    let mut f = OpenOptions::new().write(true).open(&rf2.part)?;
                    f.seek(SeekFrom::Start(h.offset))?;
                    f.write_all(&data)?;
                    rf2.hashes.lock().expect("lock")[h.chunk_index as usize] = Some(got);
                    Ok(())
                })
                .await??;
                progress.done.fetch_add(want, Ordering::Relaxed);
            }
            anyhow::Ok(())
        });
    }
    while let Some(r) = tasks.join_next().await {
        r.context("받기 작업이 중단됐어요")??;
    }
    report.data_elapsed = start.elapsed();
    progress.set_phase(Phase::Finishing);

    // DONE → 루트 해시 검사 → VERIFIED
    for _ in &accepted_ids {
        let d: Done = proto::expect(&mut ctl_rx, FrameType::Done).await?;
        let rf = state.get(&d.file_id).with_context(|| format!("모르는 파일 번호: {}", d.file_id))?;
        let hs = rf.hashes.lock().expect("lock").clone();
        let mut failed: Vec<u64> = rf.bad.lock().expect("lock").clone();
        failed.extend(hs.iter().enumerate().filter(|(_, h)| h.is_none()).map(|(i, _)| i as u64));
        failed.sort_unstable();
        failed.dedup();
        let mine: Vec<[u8; 32]> = hs.iter().map(|h| h.unwrap_or([0; 32])).collect();
        let root = root_hash(rf.entry.chunk_size, rf.entry.size, &mine);
        let ok = failed.is_empty() && root == d.root_hash;
        proto::write_msg(&mut ctl_tx, FrameType::Verified, &Verified { file_id: d.file_id, ok, failed_chunks: failed.clone() })
            .await?;

        let mut saved_as = None;
        if ok {
            if let Ok(f) = File::open(&rf.part) {
                let _ = f.sync_all();
            }
            let final_path = if rf.target.exists() { sanitize::unique_path(&rf.target, &[]) } else { rf.target.clone() };
            std::fs::rename(&rf.part, &final_path).with_context(|| format!("파일 이름을 바꾸지 못했어요: {}", final_path.display()))?;
            sanitize::mark_of_the_web(&final_path);
            saved_as = Some(final_path);
        } else {
            let _ = std::fs::remove_file(&rf.part);
        }
        report.files.push(FileResult {
            rel_path: rf.entry.rel_path.clone(),
            size: rf.entry.size,
            root_hash: root,
            ok,
            saved_as,
            failed_chunks: failed,
        });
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
