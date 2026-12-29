//! 보내기·받기 흐름. CLI(`p2ps-cli/src/main.rs`)와 같은 순서를 화면 이벤트로 바꾼 것이다.
//!
//! 화면으로 보내는 이벤트 (모두 `id` = 세션 번호를 담는다. 화면은 지난 세션 것을 무시한다)
//! - `send:ticket`, `send:request`, `send:request-gone`, `send:rejected`, `send:approved`
//! - `recv:connecting`, `recv:retry`, `recv:connected`, `recv:offer`
//! - `progress`, `path`, `notice`, `done`, `failed`, `canceled`

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use iroh::endpoint::{Connection, ConnectionError};
use iroh::{Endpoint, EndpointAddr};
use p2ps_core::net::{self, PathChange, PathKind};
use p2ps_core::progress::{self, Eta, EtaInput, EtaMeter, Phase, Progress, SPEED_WINDOW, SpeedMeter};
use p2ps_core::transfer::{self, Answer, OfferView, Report};
use p2ps_core::{ALPN, chunk, confirm};
use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager};
use tokio::sync::{mpsc, oneshot};

use crate::connect::{self, Fail};
use crate::prefs::Cc;
use crate::records::{self, PathStep, Peer, RecFile, Record};
use crate::slog::SessionLog;
use crate::state::{self, App, Role};
use crate::sys;

/// 받는 PC가 보내는 PC에 연결을 시도하는 최대 시간 (CLI와 같음, L9).
const CONNECT_TIMEOUT: Duration = Duration::from_secs(60);
const CONNECT_NOTICE_EVERY: Duration = Duration::from_secs(10);

fn emit<S: Serialize + Clone>(app: &AppHandle, event: &str, payload: S) {
    let _ = app.emit(event, payload);
}

pub fn kind_key(k: PathKind) -> &'static str {
    match k {
        PathKind::Lan => "lan",
        PathKind::Direct => "direct",
        PathKind::Relay => "relay",
        PathKind::Other => "other",
    }
}

fn phase_key(p: Phase) -> &'static str {
    match p {
        Phase::Waiting => "waiting",
        Phase::Transferring => "transferring",
        Phase::Finishing => "finishing",
        Phase::Done => "done",
    }
}

// ───────────────────────── 이벤트 내용 ─────────────────────────

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct IdOnly {
    id: u64,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FileItem {
    pub name: String,
    pub size: u64,
    pub path: String,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct TicketEv {
    id: u64,
    ticket: String,
    vpn: bool,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct RequestEv {
    id: u64,
    device: String,
    code: String,
    /// 지난 기록에 남은 이 기기의 별명 (있으면).
    known_name: Option<String>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ReasonEv {
    id: u64,
    reason: String,
    /// 화면이 그림을 고르는 데 쓰는 이유 (`Why`). 글은 `reason`.
    why: Why,
}

/// 왜 멈췄는지 (v0.7.0). 화면의 선 모양과 안내가 달라진다.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Why {
    /// 상대가 거절함 (확인 코드 단계, 또는 받지 않는 상태).
    Rejected,
    /// 상대가 그만둠.
    Canceled,
    /// 처음부터 연결하지 못함.
    NoAnswer,
    /// 주고받다가 끊김, 그 밖의 오류.
    Lost,
}

impl Why {
    fn of(conn: Option<&Connection>) -> Self {
        match conn.map(|c| c.close_reason()) {
            None => Why::NoAnswer,
            Some(Some(ConnectionError::ApplicationClosed(c))) if c.error_code == net::CLOSE_REJECTED => Why::Rejected,
            Some(Some(ConnectionError::ApplicationClosed(c))) if c.error_code == net::CLOSE_CANCELED => Why::Canceled,
            Some(_) => Why::Lost,
        }
    }
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ConnectingEv {
    id: u64,
    secs: u64,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ConnectedEv {
    id: u64,
    code: String,
    device: String,
    secs: f64,
    vpn: bool,
    known_name: Option<String>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct OfferFile {
    name: String,
    size: u64,
    target: String,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct OfferEv {
    id: u64,
    files: Vec<OfferFile>,
    total: u64,
    folder: String,
    free: Option<u64>,
    fs: Option<String>,
    /// FAT32 드라이브인데 4 GB가 넘는 파일이 있다.
    fat_problem: bool,
    has_big_file: bool,
    /// 보내는 기기 핸들 `별명@앞6글자`와 앱 종류(desktop/cli/unknown).
    peer_handle: String,
    peer_kind: &'static str,
    /// 신뢰하는 기기에서 "바로 받기"로 묻지 않고 받는 중.
    auto: bool,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ProgressEv {
    id: u64,
    role: Role,
    done: u64,
    total: u64,
    phase: &'static str,
    /// 최근 평균 (바이트/초, 원본 기준 = 체감). 아직 모르면 None.
    speed: Option<f64>,
    /// 최근 평균 회선 속도 (바이트/초, 실제로 오간 데이터, v0.5.0~). 압축하면 `speed`보다 작다.
    wire_speed: Option<f64>,
    eta: Option<f64>,
    elapsed: Option<f64>,
    path: Option<&'static str>,
    /// (v0.6.0) 보내는 쪽: 받는 쪽 확인(`done`)보다 보낸 양이 1초어치 넘게 앞설 때만, QUIC에 넘긴 원본 바이트.
    sent: Option<u64>,
    /// (v0.6.2, ④) 보내는 쪽: 받는 쪽 첫 확인 전이면 지금까지 보낸 회선 바이트 → 화면은 "보내는 중 · 회선 X".
    wire_sent: Option<u64>,
    /// (v0.6.2, ④) 남은 시간을 아직 고르게 잴 수 없음 → 화면은 "계산 중".
    eta_calc: bool,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct PathEv {
    id: u64,
    secs: f64,
    kind: &'static str,
    label: &'static str,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct NoticeEv {
    id: u64,
    message: String,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct DoneFile {
    name: String,
    size: u64,
    ok: bool,
    saved_as: Option<String>,
    /// 루트 해시 앞 16글자 (두 PC 화면에서 같은지 비교용).
    hash: String,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct DoneEv {
    id: u64,
    role: Role,
    declined: bool,
    all_ok: bool,
    bytes: u64,
    secs: f64,
    /// 속도를 말할 만큼 큰 전송일 때만.
    mb_per_s: Option<f64>,
    paths: Vec<&'static str>,
    direct_from: Option<f64>,
    folder: Option<String>,
    files: Vec<DoneFile>,
    /// 남긴 기록 번호 (없으면 기록 안 함).
    record_id: Option<u64>,
    /// 상대 핸들.
    peer_handle: Option<String>,
    /// 압축률 (원본 ÷ 회선, v0.5.0~). 압축하지 않았으면 None.
    compress_ratio: Option<f64>,
    /// 압축 요약 한 줄 (로그와 같은 글).
    compress_text: Option<String>,
    /// 걸린 시간을 둘로 나눈 것 (v0.5.3, 초): 받는 쪽 [데이터 받기, 저장], 보내는 쪽 [데이터 보내기, 도착·받는 쪽 저장(v0.5.4에서 이름 바꿈)].
    split: Option<[f64; 2]>,
    /// 받는 쪽: Windows 백신 내용 검사가 "완료" 뒤에 이어서 도는 방식이었는지 (v0.5.3 "끝에서 한꺼번에").
    scan_after: bool,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct FailedEv {
    id: u64,
    role: Role,
    message: String,
    /// 화면에 보일 한 줄 (`message`는 자세한 글).
    reason: String,
    why: Why,
    /// 이번 전송의 로그 파일 (화면의 "로그 보기"가 이 파일을 골라 둔 채 탐색기를 연다).
    log: Option<String>,
}

// ───────────────────────── 공통 ─────────────────────────

/// 핸들 `별명@앞6글자`에서 별명만 (알림용).
pub fn name_only(handle: &str) -> &str {
    handle.rsplit_once('@').map_or(handle, |(n, _)| n)
}

/// 세션 본문을 돌리고, 끝나는 방식(정상·오류·취소)과 상관없이 상대에게 알리고 정리한다.
pub fn spawn_session(
    app: AppHandle,
    id: u64,
    role: Role,
    cancel: oneshot::Receiver<()>,
    ep: Endpoint,
    log: SessionLog,
    body: impl Future<Output = Result<()>> + Send + 'static,
) {
    tauri::async_runtime::spawn(async move {
        let outcome = tokio::select! {
            biased;
            Ok(()) = cancel => None,
            r = body => Some(r),
        };
        let st = app.state::<App>();
        let conn = st.with(id, |s| s.conn.take()).flatten();
        match outcome {
            None => {
                log.line("그만둠 (이 PC에서 취소)");
                // 받는 중이었으면 받기가 버려지면서 임시 파일을 지웠다 (v0.5.3: 보내는 쪽이 그만둘 때와 같은 안내).
                if role == Role::Receive && st.with(id, |s| s.busy).unwrap_or(false) {
                    log.line("받다 만 임시 파일(.p2ps-part)은 지웠어요.");
                }
                if let Some(c) = conn {
                    c.close(net::CLOSE_CANCELED, b"canceled");
                }
                record_failure(&app, id, role, "그만뒀어요", None);
                emit(&app, "canceled", IdOnly { id });
            }
            Some(Err(e)) => {
                let message = format!("{e:#}");
                log.line(&format!("오류: {message}"));
                let why = Why::of(conn.as_ref());
                if let Some(r) = conn.as_ref().and_then(|c| c.close_reason()) {
                    log.line(&format!("연결이 닫힌 이유 원문: {r:?}"));
                }
                if let Some(c) = conn {
                    c.close(net::CLOSE_ERROR, b"error");
                }
                let short = records::plain_reason(&e);
                record_failure(&app, id, role, &short, Some(message.clone()));
                let log_path = log.path().map(|p| p.display().to_string());
                let title = if role == Role::Send { "보내지 못했어요" } else { "받지 못했어요" };
                crate::shell::notify(&app, crate::shell::Kind::Failed, title, &short);
                emit(&app, "failed", FailedEv { id, role, message, reason: short, why, log: log_path });
            }
            Some(Ok(())) => {}
        }
        st.end(id);
        let rl = net::relay_rate_limited(&ep);
        if rl > 0 {
            log.line(&format!("중계 서버 속도 제한 알림: 릴레이 연결 {rl}개에서 받음 (앱 켠 뒤 누적)"));
        }
        // 진단은 화면을 막지 않게 끝난 뒤에 남긴다.
        if let Some(r) = net::net_report_text(&ep, Duration::from_secs(2)).await {
            log.line("── iroh 진단 리포트 ──");
            log.line(&r);
        }
    });
}

pub fn log_header(app: &AppHandle, log: &SessionLog, role: Role) {
    let st = app.state::<App>();
    log.line(&format!("P2PS 앱 {} / iroh 1.6.0 / {} / {}", p2ps_core::VERSION, std::env::consts::OS, std::env::consts::ARCH));
    log.line(&format!("역할: {}", role.as_str()));
    if let Some(t) = p2ps_core::testsw::describe() {
        log.line(&t);
    }
    log.line(&format!("기기 ID: {}{}", st.key.public(), if st.temp_key { " (임시 키)" } else { "" }));
    log.line(&format!("릴레이 목록: {}", st.relays_desc.lock().expect("relays")));
}

/// 경로 변화 기록 + 지금 경로.
struct Tracker {
    current: Arc<Mutex<Option<PathKind>>>,
    history: Arc<Mutex<Vec<PathChange>>>,
}

fn track_paths(app: &AppHandle, id: u64, conn: &Connection, start: Instant, log: &SessionLog) -> Tracker {
    let (tx, mut rx) = mpsc::unbounded_channel();
    net::spawn_path_monitor(conn.clone(), start, tx);
    let current = Arc::new(Mutex::new(None));
    let history = Arc::new(Mutex::new(Vec::new()));
    let (cur2, hist2, log2, app2) = (current.clone(), history.clone(), log.clone(), app.clone());
    tokio::spawn(async move {
        while let Some(ch) = rx.recv().await {
            // 주소는 로그에만 남긴다. 화면(부스 모니터)에는 경로 종류만 보여 준다.
            log2.line(&format!("[{:>6.2}초] 경로: {} ({})", ch.elapsed.as_secs_f64(), ch.kind.label(), ch.addr));
            emit(&app2, "path", PathEv { id, secs: ch.elapsed.as_secs_f64(), kind: kind_key(ch.kind), label: ch.kind.label() });
            let step = PathStep { secs: ch.elapsed.as_secs_f64(), kind: kind_key(ch.kind).to_string() };
            app2.state::<App>().with(id, |s| s.draft.paths.push(step));
            *cur2.lock().expect("lock") = Some(ch.kind);
            hist2.lock().expect("lock").push(ch);
        }
    });
    Tracker { current, history }
}

/// 0.5초마다 진행률. 속도는 최근 평균([`SpeedMeter`], 보통 3초·느린 회선은 20초까지), 남은 시간은
/// 남은 회선 바이트 ÷ 회선 속도([`EtaMeter`], v0.6.3 ①) — CLI와 같은 계산.
fn spawn_ticker(
    app: AppHandle,
    id: u64,
    role: Role,
    progress: Arc<Progress>,
    current: Arc<Mutex<Option<PathKind>>>,
    ep: Endpoint,
    log: SessionLog,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut meter = SpeedMeter::new(SPEED_WINDOW);
        let mut wire_meter = SpeedMeter::new(SPEED_WINDOW);
        let mut eta_meter = EtaMeter::new();
        let mut rate_limit_seen = net::relay_rate_limited(&ep);
        let mut started: Option<Instant> = None;
        let mut tick: u32 = 0;
        loop {
            tokio::time::sleep(Duration::from_millis(500)).await;
            tick = tick.wrapping_add(1);
            let path = *current.lock().expect("lock");

            // 2초마다 QUIC 상태 (전송 방식 비교용). 설정에서 끄면 재지 않는다.
            if tick.is_multiple_of(4) && crate::prefs::xfer(&app).quic_log {
                let st = app.state::<App>();
                if let Some(conn) = st.with(id, |s| s.conn.clone()).flatten()
                    && let Some(q) = net::quic_sample(&conn)
                {
                    st.with(id, |s| s.draft.quic.add(q.rtt_ms, q.cwnd, q.sent_packets, q.lost_packets));
                    let loss = if q.sent_packets > 0 { q.lost_packets as f64 * 100.0 / q.sent_packets as f64 } else { 0.0 };
                    log.line(&format!(
                        "QUIC: RTT {:.1}ms, 혼잡 창 {}, 보낸 패킷 {}, 잃은 패킷 {} ({loss:.2}%)",
                        q.rtt_ms,
                        progress::human_bytes(q.cwnd),
                        q.sent_packets,
                        q.lost_packets
                    ));
                }
            }

            // 2초마다 압축 상태 (보내는 쪽: 고른 코덱·회선 추정, 지금까지의 압축률)
            if tick.is_multiple_of(4) && progress.phase() == Phase::Transferring {
                let live = progress.live();
                // (v0.6.3) 원본·회선 모두 "받는 쪽이 확인한 양" 기준 (v0.6.2까지는 보낸 원본 ÷ 확인된 회선이라 부풀었다).
                let (done, wire) = (progress.snapshot().0, progress.wire());
                if live.active && wire > 0 {
                    log.line(&format!(
                        "압축: 지금 {} · 회선 추정 {} · 지금까지 {:.2}배 · 회선 {}{}",
                        live.codec,
                        live.link_mbps.map(progress::human_mbps).unwrap_or_else(|| "재는 중".into()),
                        done as f64 / wire as f64,
                        progress::human_bytes(wire),
                        live.bottleneck.map(|b| format!(" · 병목 {b}")).unwrap_or_default()
                    ));
                }
            }

            let rl = net::relay_rate_limited(&ep);
            if rl > rate_limit_seen {
                rate_limit_seen = rl;
                if path == Some(PathKind::Relay) {
                    log.line("중계 서버가 '속도 제한 중'이라고 알려 옴");
                    emit(
                        &app,
                        "notice",
                        NoticeEv {
                            id,
                            message: "중계 서버가 '속도 제한 중'이라고 알려 왔어요. 공용 중계 서버는 느리고, 속도는 때에 따라 달라요. 직통이 열리면 빨라져요."
                                .into(),
                        },
                    );
                }
            }

            let (done, total, phase) = progress.snapshot();
            if total == 0 || phase == Phase::Waiting {
                continue;
            }
            let now = Instant::now();
            let since = *started.get_or_insert(now);
            let speed = match phase {
                Phase::Transferring if total >= 1_000_000 => meter.sample(now, done),
                _ => None,
            };
            let wire_speed = match phase {
                Phase::Transferring if total >= 1_000_000 => wire_meter.sample(now, progress.wire()),
                _ => None,
            };
            let (eta, eta_calc) = match phase {
                Phase::Transferring if total >= 1_000_000 => {
                    let relay = path.map(|k| k == PathKind::Relay);
                    let left = eta_meter.update(now, EtaInput { done, total, wire: progress.wire(), files: &progress.files(), in_flight: progress.in_flight(), relay });
                    // (v0.6.3, ⑤) 2초마다 진행 줄을 로그에도 남긴다 (CLI와 같은 모양). 앱 로그에는 진행률·남은 시간이
                    // 하나도 없어서 받는 쪽 화면의 남은 시간이 맞았는지 나중에 볼 수 없었다.
                    if tick.is_multiple_of(4) {
                        log.line(&format!(
                            "{:.1}%  {} / {}  {}",
                            done as f64 * 100.0 / total as f64,
                            progress::human_bytes(done),
                            progress::human_bytes(total),
                            progress::moving_text(speed, wire_speed, left, progress.wire_before_confirm(), progress.sent_and_confirmed())
                        ));
                    }
                    match left {
                        Eta::Left(d) => (Some(d.as_secs_f64()), false),
                        Eta::Calculating => (None, true),
                        Eta::Unknown => (None, false),
                    }
                }
                _ => (None, false),
            };
            let wire_sent = progress.wire_before_confirm();
            let sent = progress
                .sent_and_confirmed()
                .filter(|&(s, c)| phase == Phase::Transferring && s.saturating_sub(c) as f64 > speed.unwrap_or(0.0).max(1.0))
                .map(|(s, _)| s);
            emit(
                &app,
                "progress",
                ProgressEv {
                    id,
                    role,
                    done,
                    total,
                    phase: phase_key(phase),
                    speed,
                    wire_speed,
                    eta,
                    elapsed: Some(now.duration_since(since).as_secs_f64()),
                    path: path.map(kind_key),
                    sent,
                    wire_sent,
                    eta_calc,
                },
            );
        }
    })
}

fn finish_report(app: &AppHandle, id: u64, role: Role, report: &Report, tracker: &Tracker, folder: Option<&Path>, log: &SessionLog) {
    let hist = tracker.history.lock().expect("lock");
    let mut paths: Vec<&'static str> = hist.iter().map(|h| kind_key(h.kind)).collect();
    paths.dedup();
    let direct_from = match hist.first() {
        Some(first) if first.kind == PathKind::Relay => {
            hist.iter().find(|h| matches!(h.kind, PathKind::Lan | PathKind::Direct)).map(|h| h.elapsed.as_secs_f64())
        }
        _ => None,
    };
    let files: Vec<DoneFile> = report
        .files
        .iter()
        .map(|f| DoneFile {
            name: f.rel_path.clone(),
            size: f.size,
            ok: f.ok,
            saved_as: f.saved_as.as_ref().map(|p| p.display().to_string()),
            hash: chunk::hex(&f.root_hash)[..16].to_string(),
        })
        .collect();
    let mb_per_s = report.speed_meaningful().then(|| report.mb_per_s());
    // v0.5.3: 두 PC 모두 "파일이 저장되고 확인될 때까지" (받는 쪽은 v0.5.2까지 데이터만 쟀다).
    let secs = report.elapsed().as_secs_f64();
    let split = report.breakdown().map(|(a, b)| [a.as_secs_f64(), b.as_secs_f64()]);
    let scan_after = cfg!(windows)
        && role == Role::Receive
        && report.steps.as_ref().is_some_and(|s| s.finish == p2ps_core::transfer::FinishMode::End);

    // v0.5.5: 결과 로그는 모아 두었다가 완료 화면을 띄운 뒤에 한 번에 쓴다 (전에는 289줄을 다 쓴 다음에 완료 화면).
    let mut lines: Vec<String> = Vec::new();
    if report.declined {
        lines.push((if role == Role::Send { "받는 쪽에서 받지 않기로 함" } else { "받지 않음" }).to_string());
    } else {
        lines.push("── 결과 ──".to_string());
        for f in &report.files {
            lines.push(format!(
                "[{}] {} ({}) 루트 해시 {}{}",
                if f.ok { "성공" } else { "실패" },
                f.rel_path,
                progress::human_bytes(f.size),
                chunk::hex(&f.root_hash),
                f.saved_as.as_ref().map(|p| format!(" → {}", p.display())).unwrap_or_default()
            ));
        }
        lines.push(format!(
            "전송량 {} · {secs:.2}초{} · {}",
            progress::human_bytes(report.bytes),
            if role == Role::Send { "(받는 쪽 확인까지)" } else { "(저장까지)" },
            mb_per_s.map(|m| format!("{} ({})", progress::human_mbytes_per_s(m * 1e6), progress::human_mbps(m * 8.0))).unwrap_or_else(|| "작은 파일이라 속도 생략".into())
        ));
        if let Some(t) = report.breakdown_text() {
            lines.push(format!("나눠 보면: {t}"));
        }
        if let Some(t) = report.finish_text() {
            lines.push(t);
        }
        if let Some(t) = report.steps_text() {
            lines.push(t);
        }
        let labels: Vec<&str> = {
            let mut v: Vec<&str> = hist.iter().map(|h| h.kind.label()).collect();
            v.dedup();
            v
        };
        lines.push(format!("경로: {}", labels.join(" → ")));
        if !report.peer_app.is_empty() {
            lines.push(format!("상대 앱: {}", report.peer_app));
        }
        if !report.peer_name.is_empty() {
            lines.push(format!("상대 별명: {}", report.peer_name));
        }
    }
    let compress_text = report.compress.as_ref().filter(|_| !report.declined).map(|c| c.describe(mb_per_s.map(|m| m * 8.0), role == Role::Send));
    if let Some(t) = &compress_text {
        lines.push(t.clone());
        // (v0.6.3, ⑤) 코덱 재기 결과·바꾼 이유는 로그 파일에만.
        lines.extend(report.compress.iter().flat_map(|c| c.log.iter().cloned()));
    }
    let compress_ratio = report.compress.as_ref().filter(|c| c.negotiated && c.wire_bytes > 0).map(|c| c.ratio());

    let record_id = record_success(app, id, role, report, mb_per_s, secs);
    let peer_handle = app.state::<App>().with(id, |s| s.draft.peer.clone()).flatten().map(|p| state::handle(&p.name, &p.id));
    let names: Vec<String> = report.files.iter().map(|f| f.rel_path.clone()).collect();
    let what = format!("{} ({})", records::title_of(&names), progress::human_bytes(report.bytes));
    let who = peer_handle.as_deref().map(name_only).unwrap_or_default().to_string();

    emit(
        app,
        "done",
        DoneEv {
            id,
            role,
            declined: report.declined,
            all_ok: report.all_ok(),
            bytes: report.bytes,
            secs,
            mb_per_s,
            paths,
            direct_from,
            folder: folder.map(|p| p.display().to_string()),
            files,
            record_id,
            peer_handle,
            compress_ratio,
            compress_text,
            split,
            scan_after,
        },
    );

    // v0.5.5: 완료 화면을 띄운 다음에 2단계 닫기를 시작한다(받는 쪽 "끝에서 한꺼번에"). 백신 내용 검사는 이때부터 돈다.
    report.closing.start();

    // 시스템 알림 (창이 뒤에 있거나 트레이에 있을 때)
    {
        use crate::shell::{Kind, notify};
        if report.declined {
            if role == Role::Send {
                notify(app, Kind::Failed, "상대가 받지 않았어요", &format!("{what} · {who}"));
            }
        } else if report.all_ok() {
            let title = if role == Role::Send { "다 보냈어요" } else { "다 받았어요" };
            notify(app, Kind::Done, title, &format!("{what} · {who}"));
        } else {
            notify(app, Kind::Failed, if role == Role::Send { "일부 파일을 보내지 못했어요" } else { "일부 파일을 받지 못했어요" }, &format!("{what} · {who}"));
        }
    }

    log.lines(&lines);
    // 닫기가 끝나면 그 시간을 로그에 한 줄 더 남긴다.
    if report.closing.files() > 0 {
        let closing = report.closing.clone();
        let log = log.clone();
        std::thread::spawn(move || match closing.wait(Duration::from_secs(120)) {
            Some(t) => log.line(&t),
            None => log.line("완료 뒤 한꺼번에 닫기가 2분 안에 안 끝났어요."),
        });
    }
}

/// 끝난 전송(정상 종료)의 기록. 모두 해시가 맞으면 성공, 일부 실패·보낸 쪽에서 본 "안 받음"은 실패.
/// 받는 쪽이 스스로 [안 받기]를 누른 건 남기지 않는다.
fn record_success(app: &AppHandle, id: u64, role: Role, report: &Report, mb_per_s: Option<f64>, secs: f64) -> Option<u64> {
    let st = app.state::<App>();
    // 상대 정보는 HELLO 뒤에야 알 수 있으므로 여기서 채운다.
    st.with(id, |s| {
        if let Some(p) = s.draft.peer.as_mut() {
            if !report.peer_name.is_empty() {
                p.name = report.peer_name.clone();
            }
            p.app = report.peer_app.clone();
        }
    });
    let draft = st.with(id, |s| std::mem::take(&mut s.draft))?;
    if report.declined && role == Role::Receive {
        return None;
    }
    draft.started.as_ref()?;
    let ok = report.all_ok() && !report.declined;

    // 보낸 쪽: 원래 경로(draft) + 결과(report)를 순서대로 맞춘다.
    let files: Vec<RecFile> = if report.files.is_empty() {
        draft.files.clone()
    } else {
        report
            .files
            .iter()
            .enumerate()
            .map(|(i, f)| RecFile {
                name: f.rel_path.clone(),
                size: f.size,
                ok: f.ok,
                saved_as: f.saved_as.as_ref().map(|p| p.display().to_string()),
                src: draft.files.get(i).filter(|d| d.name == f.rel_path).and_then(|d| d.src.clone()),
            })
            .collect()
    };
    let names: Vec<String> = files.iter().map(|f| f.name.clone()).collect();
    let reason = if report.declined {
        Some("상대가 받지 않았어요".to_string())
    } else if !ok {
        Some("손상된 파일이 있어요".to_string())
    } else {
        None
    };
    let r = Record {
        id: 0,
        role,
        ok,
        reason,
        detail: None,
        title: records::title_of(&names),
        file_count: files.len() as u32,
        files: files.into_iter().take(records::FILES_MAX).collect(),
        bytes: draft.total,
        done_bytes: report.bytes,
        started: draft.started.clone().unwrap_or_default(),
        finished: records::now_full(),
        at: records::now_short(),
        secs: (!report.declined).then_some(secs),
        mbps: mb_per_s.map(|m| m * 8.0),
        path: draft.paths.last().map(|p| p.kind.clone()),
        paths: draft.paths.clone(),
        peer: draft.peer.clone(),
        folder: draft.folder.clone(),
        log: draft.log.clone(),
        legacy: false,
        method: draft.method.clone(),
        quic: draft.quic.summary(),
        compress: report.compress.clone().filter(|_| !report.declined),
        split: report.breakdown().filter(|_| !report.declined).map(|(a, b)| [a.as_secs_f64(), b.as_secs_f64()]),
        cc: draft.cc,
    };
    let rid = st.push_record(r);
    if ok && let Some(old) = draft.resend_of {
        st.remove_record(old);
    }
    // 신뢰하는 기기와 전송에 성공하면 그 기기의 기간만큼 다시 (U16, 무제한은 그대로).
    if ok && let Some(p) = &draft.peer && st.trust_renew(&p.id, &p.name) {
        let list = st.ui.lock().expect("ui").trusted.clone();
        let _ = app.emit("trust:changed", list);
    }
    // 핸들 표시용으로 상대 정보는 다시 돌려 둔다 (세션이 곧 끝난다).
    st.with(id, |s| s.draft.peer = draft.peer.clone());
    Some(rid)
}

/// 멈춘 전송(오류·취소)의 실패 기록. 상대와 주고받기를 시작하기 전(파일 목록이 정해지기 전)이면 남기지 않는다.
fn record_failure(app: &AppHandle, id: u64, role: Role, reason: &str, detail: Option<String>) {
    let st = app.state::<App>();
    let Some(draft) = st.with(id, |s| std::mem::take(&mut s.draft)) else { return };
    if draft.started.is_none() || draft.files.is_empty() {
        return;
    }
    let done = draft.progress.as_ref().map(|p| p.snapshot().0).unwrap_or(0);
    let names: Vec<String> = draft.files.iter().map(|f| f.name.clone()).collect();
    let r = Record {
        id: 0,
        role,
        ok: false,
        reason: Some(reason.to_string()),
        detail,
        title: records::title_of(&names),
        file_count: draft.files.len() as u32,
        files: draft.files.iter().take(records::FILES_MAX).map(|f| RecFile { ok: false, saved_as: None, ..f.clone() }).collect(),
        bytes: draft.total,
        done_bytes: done,
        started: draft.started.clone().unwrap_or_default(),
        finished: records::now_full(),
        at: records::now_short(),
        secs: None,
        mbps: None,
        path: draft.paths.last().map(|p| p.kind.clone()),
        paths: draft.paths,
        peer: draft.peer,
        folder: draft.folder,
        log: draft.log,
        legacy: false,
        method: draft.method,
        quic: draft.quic.summary(),
        compress: None,
        split: None,
        cc: draft.cc,
    };
    st.push_record(r);
}

// ───────────────────────── 보내기 (SP) ─────────────────────────

pub fn file_items(paths: &[PathBuf]) -> Result<Vec<FileItem>, String> {
    let files = transfer::prepare_files(paths).map_err(|e| records::plain_reason(&e))?;
    // 받는 기기를 고르고 기다리는 동안 코덱 속도를 미리 잰다 (압축 자동일 때만, 백그라운드).
    transfer::prewarm_probe(Arc::new(files.clone()));
    Ok(files
        .iter()
        .map(|f| FileItem { name: f.entry.rel_path.clone(), size: f.entry.size, path: f.path.display().to_string() })
        .collect())
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct PushingEv {
    id: u64,
    handle: String,
    code: String,
    trusted: bool,
}

/// 밀어 보내기: 받는 기기에 바로 연결한다 (주변 기기·신뢰하는 기기). 실패 이유는 화면에 그대로 보인다.
async fn push_connect(app: &AppHandle, id: u64, ep: &Endpoint, target_hex: &str, log: &SessionLog) -> Result<(Connection, Cc), String> {
    let st = app.state::<App>();
    let target: iroh::EndpointId = target_hex.parse().map_err(|_| "기기 ID가 올바르지 않아요.".to_string())?;
    let addrs = st.nearby.addrs_of(&target);
    let addr = EndpointAddr::new(target).with_addrs(addrs.iter().copied().map(iroh::TransportAddr::Ip));
    let trusted = st.trusted_valid(target_hex);
    let name = trusted
        .as_ref()
        .map(|t| t.name.clone())
        .filter(|n| !n.is_empty())
        .or_else(|| st.nearby.name_of(&target))
        .or_else(|| st.known_name(target_hex))
        .unwrap_or_default();
    let code = confirm::format_code(confirm::confirm_code(ep.id().as_bytes(), target.as_bytes()));
    log.line(&format!(
        "밀어 보내기: {target} ({}) / 확인 코드 {code} / 주변에서 본 주소 {addrs:?} / 탐색 어댑터 {}개",
        if trusted.is_some() { "신뢰하는 기기" } else { "주변 기기" },
        st.nearby.open_interfaces()
    ));
    emit(app, "send:pushing", PushingEv { id, handle: state::handle(&name, target_hex), code, trusted: trusted.is_some() });
    let mut x = crate::prefs::xfer(app);
    if x.cc == Cc::Auto {
        let (cc, why) = crate::autocc::choose(&st.ui.lock().expect("ui lock").records_ok, target_hex, chrono::Local::now().naive_local());
        log.line(&format!("혼잡 제어 자동 → {} ({why})", cc.label()));
        x.cc = cc;
    }
    match tokio::time::timeout(Duration::from_secs(25), crate::prefs::connect_with(ep, addr, p2ps_core::ALPN_PUSH, x)).await {
        Ok(Ok(c)) => Ok((c, x.cc)),
        Ok(Err(e)) => {
            log.line(&format!("연결 오류 원문: {e:#}"));
            Err(connect::message((&e).into(), st.mode, true))
        }
        Err(_) => Err(connect::message(Fail::Timeout, st.mode, true)),
    }
}

/// 끌어 받기(티켓) 연결의 승인. 허용하면 true, 거절·끊김이면 false (다음 연결을 기다린다).
async fn approve_pull(app: &AppHandle, id: u64, ep: &Endpoint, conn: &Connection, log: &SessionLog) -> bool {
    let st = app.state::<App>();
    let rp = conn.remote_id();
    let code = confirm::format_code(confirm::confirm_code(ep.id().as_bytes(), rp.as_bytes()));
    log.line(&format!("새 기기가 연결을 요청: {rp} / 확인 코드 {code}"));
    let (atx, arx) = oneshot::channel();
    st.with(id, |s| s.approve = Some(atx));
    let known_name = st.known_name(&rp.to_string());
    let who = state::handle(known_name.as_deref().unwrap_or(""), &rp.to_string());
    crate::shell::notify(app, crate::shell::Kind::Request, "연결 요청", &format!("{} · 코드 {code}", name_only(&who)));
    emit(app, "send:request", RequestEv { id, device: state::short_id(&rp.to_string()), code, known_name });
    // 답을 기다리는 동안 받는 PC가 포기·종료하면 바로 알아챈다 (L9).
    let answer: Result<bool, ConnectionError> = tokio::select! {
        a = arx => Ok(a.unwrap_or(false)),
        err = conn.closed() => Err(err),
    };
    st.with(id, |s| s.approve = None);
    match answer {
        Err(err) => {
            let reason = net::explain_close(&err);
            log.line(&format!("승인 전에 연결이 끊김: {reason}"));
            emit(app, "send:request-gone", ReasonEv { id, reason, why: Why::of(Some(conn)) });
            false
        }
        Ok(false) => {
            log.line("거절함");
            conn.close(net::CLOSE_REJECTED, b"rejected");
            emit(app, "send:rejected", IdOnly { id });
            false
        }
        Ok(true) => true,
    }
}

pub async fn send_body(
    app: AppHandle,
    id: u64,
    ep: Endpoint,
    mut rx: mpsc::Receiver<Connection>,
    mut push_rx: mpsc::Receiver<String>,
    log: SessionLog,
) -> Result<()> {
    let st = app.state::<App>();
    net::wait_ready(&ep, st.mode).await;
    let ticket = net::make_ticket(&ep);
    log.line(&format!("티켓: {ticket}"));
    emit(&app, "send:ticket", TicketEv { id, ticket, vpn: net::looks_like_vpn(&ep) });

    loop {
        // 티켓으로 들어오는 연결(끌어 받기) 또는 화면에서 고른 받는 기기(밀어 보내기)를 기다린다.
        let (conn, pushed, cc) = tokio::select! {
            c = rx.recv() => {
                let Some(c) = c else { bail!("연결을 기다리다 멈췄어요") };
                // 상대가 연결해 왔다: 설정이 자동이면 CUBIC으로 받았다 (Xfer::transport)
                (c, false, crate::prefs::xfer(&app).cc.or_cubic())
            }
            t = push_rx.recv() => {
                let Some(target) = t else { continue };
                st.with(id, |s| s.pushing = true);
                match push_connect(&app, id, &ep, &target, &log).await {
                    Ok((c, cc)) => (c, true, cc),
                    Err(reason) => {
                        log.line(&format!("밀어 보내기 실패: {reason}"));
                        st.with(id, |s| s.pushing = false);
                        emit(&app, "send:push-failed", ReasonEv { id, reason, why: Why::NoAnswer });
                        continue;
                    }
                }
            }
        };
        let start = Instant::now();
        st.with(id, |s| s.conn = Some(conn.clone()));
        let rp = conn.remote_id();
        // 승인 전부터 경로를 본다 (L15).
        let tracker = track_paths(&app, id, &conn, start, &log);

        if !pushed && !approve_pull(&app, id, &ep, &conn, &log).await {
            st.with(id, |s| {
                s.conn = None;
                s.draft.paths.clear();
            });
            continue;
        }

        // 이제 다른 연결은 받지 않는다. 밀어 보내기가 거절되면 되돌린다.
        let saved_inbox = st.inbox.lock().expect("inbox").take();
        let paths = st
            .with(id, |s| {
                s.busy = true;
                s.files.clone()
            })
            .unwrap_or_default();
        log.line(if pushed { "밀어 보내기 연결됨. 보낼 파일:" } else { "허용함. 보낼 파일:" });
        let files = Arc::new(transfer::prepare_files(&paths)?);
        for f in files.iter() {
            log.line(&format!("  - {} ({})", f.entry.rel_path, progress::human_bytes(f.entry.size)));
        }
        emit(&app, if pushed { "send:pushed" } else { "send:approved" }, IdOnly { id });

        let progress = Arc::new(Progress::default());
        let peer_hex = rp.to_string();
        let known = st.trusted_valid(&peer_hex).map(|t| t.name).filter(|n| !n.is_empty()).or_else(|| st.nearby.name_of(&rp)).or_else(|| st.known_name(&peer_hex));
        let peer = Peer { id: peer_hex, name: known.unwrap_or_default(), app: String::new() };
        let rec_files: Vec<RecFile> = files
            .iter()
            .map(|f| RecFile { name: f.entry.rel_path.clone(), size: f.entry.size, ok: false, saved_as: None, src: Some(f.path.display().to_string()) })
            .collect();
        let total: u64 = files.iter().map(|f| f.entry.size).sum();
        let method = crate::prefs::method(&app);
        log.line(&format!("전송 방식: {method}"));
        st.with(id, |s| {
            s.draft.started = Some(records::now_full());
            s.draft.method = Some(method);
            s.draft.cc = Some(cc);
            s.draft.peer = Some(peer);
            s.draft.files = rec_files;
            s.draft.total = total;
            s.draft.progress = Some(progress.clone());
        });
        let ticker = spawn_ticker(app.clone(), id, Role::Send, progress.clone(), tracker.current.clone(), ep.clone(), log.clone());
        let result = transfer::send(&conn, files, progress.clone()).await;
        ticker.abort();
        match result {
            Ok(report) => {
                conn.close(net::CLOSE_OK, b"done");
                st.with(id, |s| s.conn = None);
                finish_report(&app, id, Role::Send, &report, &tracker, None, &log);
                return Ok(());
            }
            Err(e) => {
                // 밀어 보내기를 받는 쪽이 문 앞에서 거절(받지 않는 상태·다른 전송 중)했으면 다른 기기를 고를 수 있게 되돌린다.
                let rejected_at_door = pushed
                    && progress.phase() == Phase::Waiting
                    && matches!(conn.close_reason(), Some(ConnectionError::ApplicationClosed(c)) if c.error_code == net::CLOSE_REJECTED);
                if rejected_at_door {
                    let reason = conn.close_reason().map(|r| net::explain_close(&r)).unwrap_or_default();
                    log.line(&format!("밀어 보내기 거절됨: {reason}"));
                    *st.inbox.lock().expect("inbox") = saved_inbox;
                    st.with(id, |s| {
                        s.conn = None;
                        s.busy = false;
                        s.pushing = false;
                        s.draft = records::Draft { log: s.draft.log.take(), resend_of: s.draft.resend_of, ..Default::default() };
                    });
                    emit(&app, "send:push-failed", ReasonEv { id, reason, why: Why::Rejected });
                    continue;
                }
                // 남아 있던 끌어 받기 연결은 정리한다.
                while let Ok(other) = rx.try_recv() {
                    other.close(net::CLOSE_REJECTED, net::REJECT_BUSY);
                }
                return Err(e.context("보내지 못했어요"));
            }
        }
    }
}

// ───────────────────────── 받기 (RP) ─────────────────────────

/// 붙여 넣은 글(티켓만, 또는 CLI 명령어 한 줄)에서 티켓을 찾는다.
pub fn extract_ticket(text: &str) -> Option<&str> {
    text.split_whitespace().find(|t| net::looks_like_ticket(t))
}

pub fn parse_ticket_text(text: &str, my_id: iroh::EndpointId) -> Result<EndpointAddr, String> {
    let token = extract_ticket(text).ok_or_else(|| {
        if text.trim().is_empty() {
            "티켓을 붙여 넣어 주세요".to_string()
        } else if p2ps_core::trust_ticket::find(text).is_some() {
            "신뢰 티켓이에요. 설정의 기기 추가에 넣으세요.".to_string()
        } else {
            "티켓이 잘렸거나 잘못됐어요. 다시 복사해 주세요.".to_string()
        }
    })?;
    let addr = net::parse_ticket(token).map_err(|_| "티켓이 잘렸거나 잘못됐어요. 다시 복사해 주세요.".to_string())?;
    if addr.id == my_id {
        return Err("이 PC에서 만든 티켓이에요. 받는 PC에 붙여 넣으세요.".into());
    }
    Ok(addr)
}

/// 오류 사슬 안에 QUIC "시간 초과"가 있는지 (CLI와 같음).
fn is_timeout(err: &(dyn std::error::Error + 'static)) -> bool {
    let mut cur = Some(err);
    while let Some(e) = cur {
        if matches!(e.downcast_ref::<ConnectionError>(), Some(ConnectionError::TimedOut)) {
            return true;
        }
        cur = e.source();
    }
    false
}

fn gave_up(ep: &Endpoint) -> anyhow::Error {
    let vpn = if net::looks_like_vpn(ep) { " VPN을 끄고 다시 해 보세요." } else { "" };
    anyhow!("보내는 PC에 연결하지 못했어요. 보내는 PC의 P2PS가 켜져 있는지 확인해 주세요.{vpn}")
}

async fn connect_with_notice(app: &AppHandle, id: u64, ep: &Endpoint, addr: EndpointAddr, start: Instant, log: &SessionLog) -> Result<Connection> {
    let mut fut = Box::pin(crate::prefs::connect(app, ep, addr.clone(), ALPN));
    let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + CONNECT_NOTICE_EVERY, CONNECT_NOTICE_EVERY);
    loop {
        tokio::select! {
            r = &mut fut => match r {
                Ok(c) => return Ok(c),
                Err(e) if is_timeout(&e) && start.elapsed() + Duration::from_secs(5) < CONNECT_TIMEOUT => {
                    log.line(&format!("연결 시도 시간 초과 ({:.1}초) → 다시 시도", start.elapsed().as_secs_f64()));
                    emit(app, "recv:retry", ConnectingEv { id, secs: start.elapsed().as_secs() });
                    fut = Box::pin(crate::prefs::connect(app, ep, addr.clone(), ALPN));
                }
                Err(e) if is_timeout(&e) => return Err(gave_up(ep)),
                Err(e) => return Err(anyhow::Error::new(e).context("보내는 PC에 연결하지 못했어요. 보내는 PC의 P2PS가 켜져 있는지 확인해 주세요.")),
            },
            _ = tick.tick() => {
                let waited = start.elapsed();
                if waited >= CONNECT_TIMEOUT {
                    return Err(gave_up(ep));
                }
                emit(app, "recv:connecting", ConnectingEv { id, secs: waited.as_secs() });
            }
        }
    }
}

pub async fn receive_body(app: AppHandle, id: u64, ep: Endpoint, addr: EndpointAddr, out: PathBuf, log: SessionLog) -> Result<()> {
    transfer::prewarm_receive(); // (v0.6.1, C10) 풀기 속도를 미리 잰다
    std::fs::create_dir_all(&out).with_context(|| format!("저장 위치를 쓸 수 없어요. 다른 폴더를 고르세요: {}", out.display()))?;
    log.line(&format!("상대 기기 ID: {}", addr.id));
    log.line(&format!("티켓 주소: {:?}", addr.addrs));
    log.line(&format!("저장 폴더: {}", out.display()));
    emit(&app, "recv:connecting", ConnectingEv { id, secs: 0 });

    let start = Instant::now();
    let conn = connect_with_notice(&app, id, &ep, addr.clone(), start, &log).await?;
    receive_on(app, id, ep, conn, start, out, log, None).await
}

/// 밀어 받기: 다른 기기가 이 PC로 바로 보내 왔다 (주변 기기·신뢰하는 기기).
pub async fn receive_push_body(app: AppHandle, id: u64, ep: Endpoint, conn: Connection, out: PathBuf, log: SessionLog) -> Result<()> {
    transfer::prewarm_receive(); // (v0.6.1, C10) 풀기 속도를 미리 잰다
    std::fs::create_dir_all(&out).with_context(|| format!("저장 위치를 쓸 수 없어요. 다른 폴더를 고르세요: {}", out.display()))?;
    let peer_hex = conn.remote_id().to_string();
    let trusted = app.state::<App>().trusted_valid(&peer_hex);
    log.line(&format!("밀어 받기: {peer_hex} ({})", match &trusted {
        Some(t) if t.auto_accept => "신뢰하는 기기, 바로 받기",
        Some(_) => "신뢰하는 기기, 수락 후 받기",
        None => "주변 기기",
    }));
    log.line(&format!("저장 폴더: {}", out.display()));
    receive_on(app, id, ep, conn, Instant::now(), out, log, Some(PushIn { trusted })).await
}

/// 밀어 받기 정보.
pub struct PushIn {
    pub trusted: Option<crate::trust::TrustEntry>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct IncomingEv {
    id: u64,
    code: String,
    device: String,
    known_name: Option<String>,
    trusted: bool,
    auto: bool,
}

#[allow(clippy::too_many_arguments)]
async fn receive_on(app: AppHandle, id: u64, ep: Endpoint, conn: Connection, start: Instant, out: PathBuf, log: SessionLog, push: Option<PushIn>) -> Result<()> {
    let st = app.state::<App>();
    st.with(id, |s| s.conn = Some(conn.clone()));
    let peer = conn.remote_id();
    let peer_id = peer.to_string();
    // 확인 코드는 언제나 (보내는 쪽, 받는 쪽) 순서.
    let code = confirm::format_code(confirm::confirm_code(peer.as_bytes(), ep.id().as_bytes()));
    log.line(&format!("연결됨 ({:.2}초) / 확인 코드 {code}", start.elapsed().as_secs_f64()));
    let trusted = push.as_ref().and_then(|p| p.trusted.clone());
    let known_name = trusted
        .as_ref()
        .map(|t| t.name.clone())
        .filter(|n| !n.is_empty())
        .or_else(|| st.nearby.name_of(&peer))
        .or_else(|| st.known_name(&peer_id));
    st.with(id, |s| {
        s.draft.peer = Some(Peer { id: peer_id.clone(), name: known_name.clone().unwrap_or_default(), app: String::new() });
        s.draft.folder = Some(out.display().to_string());
        s.pushed_in = push.is_some();
    });
    let auto = trusted.as_ref().is_some_and(|t| t.auto_accept);
    let pushed = push.is_some();
    if push.is_some() {
        emit(
            &app,
            "recv:incoming",
            IncomingEv { id, code, device: state::short_id(&peer_id), known_name, trusted: trusted.is_some(), auto },
        );
    } else {
        emit(
            &app,
            "recv:connected",
            ConnectedEv {
                id,
                code,
                device: state::short_id(&peer_id),
                secs: start.elapsed().as_secs_f64(),
                vpn: net::looks_like_vpn(&ep),
                known_name,
            },
        );
    }
    let tracker = track_paths(&app, id, &conn, start, &log);
    let progress = Arc::new(Progress::default());
    let ticker = spawn_ticker(app.clone(), id, Role::Receive, progress.clone(), tracker.current.clone(), ep.clone(), log.clone());

    let user_declined = Arc::new(AtomicBool::new(false));
    let decide = {
        let (app, conn, out, declined, log) = (app.clone(), conn.clone(), out.clone(), user_declined.clone(), log.clone());
        let progress_for_draft = progress.clone();
        move |v: OfferView<'_>| {
            let files: Vec<OfferFile> = v
                .offer
                .files
                .iter()
                .zip(v.targets)
                .map(|(f, t)| OfferFile { name: f.rel_path.clone(), size: f.size, target: t.display().to_string() })
                .collect();
            let total: u64 = files.iter().map(|f| f.size).sum();
            let (free, fs) = sys::disk_info(&out);
            let has_big_file = files.iter().any(|f| f.size > sys::FAT32_MAX_FILE);
            let fat_problem = has_big_file && sys::is_fat(fs.as_deref());
            log.line(&format!("승인됨. 받을 파일 {}개, 합계 {}", files.len(), progress::human_bytes(total)));
            for f in &files {
                log.line(&format!("  - {} ({}) → {}", f.name, progress::human_bytes(f.size), f.target));
            }
            log.line(&format!("남은 공간 {:?}, 파일 시스템 {:?}", free, fs));
            if !v.peer_name.is_empty() {
                log.line(&format!("보내는 기기 별명: {}", v.peer_name));
            }
            let (otx, orx) = oneshot::channel();
            let rec_files: Vec<RecFile> = files
                .iter()
                .map(|f| RecFile { name: f.name.clone(), size: f.size, ok: false, saved_as: Some(f.target.clone()), src: None })
                .collect();
            let peer_name = v.peer_name.to_string();
            let peer_app = v.peer_app.to_string();
            let mut peer_handle = String::new();
            app.state::<App>().with(id, |s| {
                s.offer = Some(otx);
                s.draft.files = rec_files;
                s.draft.total = total;
                s.draft.progress = Some(progress_for_draft.clone());
                if let Some(p) = s.draft.peer.as_mut() {
                    if !peer_name.is_empty() {
                        p.name = peer_name.clone();
                    }
                    p.app = peer_app.clone();
                    peer_handle = state::handle(&p.name, &p.id);
                }
            });
            // 신뢰하는 기기 + 바로 받기: 저장 공간·FAT32에 문제가 없으면 묻지 않고 받는다 (U17).
            let space_ok = free.is_none_or(|f| f >= total);
            let auto_now = auto && space_ok && !fat_problem;
            if pushed {
                let names: Vec<String> = files.iter().map(|f| f.name.clone()).collect();
                let what = format!("{} ({})", records::title_of(&names), progress::human_bytes(total));
                let title = if auto_now { "파일 받는 중" } else { "파일이 왔어요" };
                crate::shell::notify(&app, crate::shell::Kind::Incoming, title, &format!("{}: {what}", name_only(&peer_handle)));
            }
            emit(
                &app,
                "recv:offer",
                OfferEv {
                    id,
                    files,
                    total,
                    folder: out.display().to_string(),
                    free,
                    fs,
                    fat_problem,
                    has_big_file,
                    peer_handle,
                    peer_kind: transfer::peer_kind(&peer_app),
                    auto: auto_now,
                },
            );
            if auto_now {
                log.line("신뢰하는 기기라 바로 받음");
                if let Some(tx) = app.state::<App>().with(id, |s| s.offer.take()).flatten() {
                    let _ = tx.send(true);
                }
            } else if auto {
                log.line("바로 받기 설정이지만 저장 공간·FAT32 문제로 물어봄");
            }
            async move {
                // 답을 기다리는 동안 보내는 PC가 그만두면 "안 받기"로 끝내고, 아래에서 이유를 알린다.
                let answer = tokio::select! {
                    a = orx => Some(a.unwrap_or(false)),
                    _ = conn.closed() => None,
                };
                let st = app.state::<App>();
                st.with(id, |s| s.offer = None);
                match answer {
                    Some(true) => {
                        let method = crate::prefs::method(&app);
                        let moved = st
                            .with(id, |s| {
                                s.busy = true;
                                s.draft.started = Some(records::now_full());
                                s.draft.method = Some(method.clone());
                                s.moved_to.clone()
                            })
                            .flatten();
                        if let Some(d) = &moved {
                            log.line(&format!("저장 위치를 바꿈: {} (남은 공간, 파일 시스템 {:?})", d.display(), sys::disk_info(d)));
                        }
                        log.line("받기 시작");
                        log.line(&format!("전송 방식: {method}"));
                        moved.map_or(Answer::Yes, Answer::YesIn)
                    }
                    Some(false) => {
                        declined.store(true, Ordering::Relaxed);
                        Answer::No
                    }
                    None => Answer::No,
                }
            }
        }
    };
    let result = transfer::receive(&conn, &out, decide, progress.clone()).await;
    ticker.abort();
    // 받을지 묻는 동안 저장 위치를 바꿨으면 그 폴더.
    let out = st.with(id, |s| s.moved_to.clone()).flatten().unwrap_or(out);
    match result {
        Ok(report) if report.declined && !user_declined.load(Ordering::Relaxed) => {
            let why = conn.close_reason().map(|r| net::explain_close(&r)).unwrap_or_else(|| "보내는 PC와 연결이 끊겼어요".into());
            Err(anyhow!(why))
        }
        Ok(report) => {
            conn.close(net::CLOSE_OK, b"done");
            st.with(id, |s| s.conn = None);
            finish_report(&app, id, Role::Receive, &report, &tracker, Some(&out), &log);
            Ok(())
        }
        Err(e) => {
            if progress.phase() != Phase::Waiting {
                log.line("받다 만 임시 파일(.p2ps-part)은 지웠어요.");
                Err(e)
            } else {
                Err(e)
            }
        }
    }
}

/// 받을지 묻는 동안 고른 새 폴더의 상태 (v0.7.0, UI-17). 화면은 이 값으로 [받기]를 켜고 끈다.
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OfferPlace {
    folder: String,
    free: Option<u64>,
    fs: Option<String>,
    fat_problem: bool,
    /// 파일마다 저장될 경로 (OFFER 순서).
    targets: Vec<String>,
}

/// 확인 코드 화면에서 저장 위치 바꾸기. 만들고 써 본 다음 이 받기에 쓴다. 설정의 저장 위치를 바꾸는 것은 부르는 쪽(`pick_folder`).
pub fn move_offer(app: &AppHandle, id: u64, dir: &Path) -> Result<OfferPlace, String> {
    const NO_USE: &str = "이 폴더에는 저장할 수 없어요. 다른 폴더를 고르세요.";
    if crate::folder::is_app_dir(dir) {
        return Err(crate::folder::NOT_HERE.into());
    }
    let st = app.state::<App>();
    let files = st.with(id, |s| s.offer.is_some().then(|| s.draft.files.clone())).flatten().ok_or("이미 끝난 전송이에요.")?;
    let probe = dir.join(format!(".p2ps-{id}.p2ps-part"));
    std::fs::create_dir_all(dir).and_then(|()| std::fs::write(&probe, b"")).and_then(|()| std::fs::remove_file(&probe)).map_err(|_| NO_USE)?;
    let targets = transfer::targets_in(dir, files.iter().map(|f| f.name.as_str())).map_err(|e| format!("{e:#}"))?;
    let (free, fs) = sys::disk_info(dir);
    let fat_problem = sys::is_fat(fs.as_deref()) && files.iter().any(|f| f.size > sys::FAT32_MAX_FILE);
    st.with(id, |s| {
        s.moved_to = Some(dir.to_path_buf());
        s.draft.folder = Some(dir.display().to_string());
        for (f, t) in s.draft.files.iter_mut().zip(&targets) {
            f.saved_as = Some(t.display().to_string());
        }
    })
    .ok_or("이미 끝난 전송이에요.")?;
    Ok(OfferPlace { folder: dir.display().to_string(), free, fs, fat_problem, targets: targets.iter().map(|t| t.display().to_string()).collect() })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ticket_from_command_line() {
        let t = "endpointaalddi4gr5fcl32xp2dulfwhp55qpjzjefugicl7pjt6bohvwxda6ayaenuhi5dqom5c6l3bobztcljrfzzgk3dbpexg4mbon";
        assert_eq!(extract_ticket(t), Some(t));
        assert_eq!(extract_ticket(&format!(".\\p2ps.exe receive {t}")), Some(t));
        assert_eq!(extract_ticket(&format!("  {t}\r\n")), Some(t));
        assert_eq!(extract_ticket("p2ps receive"), None);
        assert_eq!(extract_ticket(""), None);
        let me = iroh::SecretKey::generate().public();
        let trust = p2ps_core::trust_ticket::TrustTicket::new(EndpointAddr::new(me), [1; 16], 0, String::new()).text();
        assert!(parse_ticket_text(&trust, me).unwrap_err().starts_with("신뢰 티켓이에요"), "받기 칸에 신뢰 티켓을 넣으면 어디에 넣을지 알려 준다");
    }
}
