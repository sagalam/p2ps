//! `p2ps` — P2PS 터미널 송수신 도구.
//!
//! ```text
//! p2ps send 파일.zip            보내는 PC(SP): 티켓을 출력하고 승인을 기다린다
//! p2ps receive <티켓>           받는 PC(RP): 확인 코드를 보여 주고 파일을 받는다
//! p2ps id                       이 PC의 기기 ID
//! ```

mod log;
mod ui;

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use clap::{Args, Parser, Subcommand};
use iroh::{Endpoint, SecretKey};
use p2ps_core::net::{self, NetMode, PathChange, PathKind};
use p2ps_core::relays::{self, RelayChoice};
use p2ps_core::transfer::{self, OfferView, Progress, Report};
use p2ps_core::{ALPN, chunk, confirm, device_key};
use tokio::sync::mpsc;

use crate::log::Log;
use crate::ui::{ask_yes_no, human_bytes};

#[derive(Parser)]
#[command(name = "p2ps", version, about = "P2PS — PC끼리 파일을 바로 주고받는 도구 (부스 테스트 빌드)")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// 파일을 보낸다 (보내는 PC = SP). 티켓을 출력하고 받는 PC의 연결을 기다린다.
    Send {
        /// 보낼 파일 (여러 개 가능, 폴더는 아직 안 됨)
        #[arg(required = true)]
        files: Vec<PathBuf>,
        #[command(flatten)]
        common: Common,
    },
    /// 파일을 받는다 (받는 PC = RP).
    Receive {
        /// 보내는 PC에 나온 티켓 문자열
        ticket: String,
        /// 저장할 폴더 (기본: 지금 폴더)
        #[arg(short, long, default_value = ".")]
        out: PathBuf,
        /// 받을지 묻지 않고 바로 받기
        #[arg(short, long)]
        yes: bool,
        #[command(flatten)]
        common: Common,
    },
    /// 이 PC의 기기 ID와 키 파일 위치를 보여 준다.
    Id {
        #[command(flatten)]
        common: Common,
    },
}

#[derive(Args, Clone)]
struct Common {
    /// 이 PC의 직통 경로를 끄고 중계 서버로만 주고받기 (시연·테스트용)
    #[arg(long, conflicts_with = "local_only")]
    force_relay: bool,
    /// 중계 서버·주소 조회 없이 같은 네트워크에서만 (인터넷 없는 LAN·개발용)
    #[arg(long)]
    local_only: bool,
    /// 저장된 기기 키 대신 임시 키 사용 (한 PC에서 창 두 개로 테스트할 때 한쪽에 붙이기)
    #[arg(long)]
    temp_key: bool,
    /// 로그 파일을 저장할 폴더 (기본: 지금 폴더)
    #[arg(long, default_value = ".")]
    log_dir: PathBuf,
    /// 로그 파일을 만들지 않기
    #[arg(long)]
    no_log: bool,
}

impl Common {
    fn mode(&self) -> NetMode {
        if self.local_only {
            NetMode::LocalOnly
        } else if self.force_relay {
            NetMode::ForceRelay
        } else {
            NetMode::Normal
        }
    }
}

fn main() {
    // 탐색기에서 더블클릭하면 창이 바로 닫히지 않게 사용법을 보여 주고 기다린다.
    if std::env::args().len() == 1 {
        ui::print_double_click_help();
        return;
    }
    let cli = Cli::parse();
    let filter = std::env::var("P2PS_LOG").unwrap_or_else(|_| "error".into());
    let _ = tracing_subscriber::fmt().with_env_filter(filter).with_writer(std::io::stderr).try_init();

    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    let code = match rt.block_on(run(cli)) {
        Ok(true) => 0,
        Ok(false) => 2,
        Err(e) => {
            eprintln!("\n오류: {e:#}");
            1
        }
    };
    rt.shutdown_timeout(Duration::from_secs(2));
    std::process::exit(code);
}

async fn run(cli: Cli) -> Result<bool> {
    match cli.cmd {
        Cmd::Send { files, common } => cmd_send(files, common).await,
        Cmd::Receive { ticket, out, yes, common } => cmd_receive(ticket, out, yes, common).await,
        Cmd::Id { common } => {
            let (key, path) = load_key(&common)?;
            println!("기기 ID : {}", key.public());
            match path {
                Some(p) => println!("키 파일 : {}", p.display()),
                None => println!("키 파일 : (임시 키)"),
            }
            Ok(true)
        }
    }
}

fn banner() {
    println!("P2PS {} · iroh 1.6.0", p2ps_core::VERSION);
    println!("※ 부스 테스트 빌드예요. 서명이 없고, 이후 버전과 호환되지 않아요.");
    // D29: iroh가 소켓을 열기 전에 방화벽 창을 먼저 설명한다.
    #[cfg(windows)]
    println!(
        "※ 곧 Windows 방화벽 창이 뜰 수 있어요. 관리자 권한이 있으면 [액세스 허용]을 눌러 주세요.\n   \
         권한이 없으면 [취소]해도 중계 서버로 전송은 돼요. (허용해야 같은 공유기 안 직통이 열려요)"
    );
    println!();
}

fn warn_if_vpn(ep: &Endpoint, log: &Log) {
    if net::looks_like_vpn(ep) {
        log.say(
            "※ VPN(Tailscale, Cloudflare WARP 등)이 켜져 있는 것 같아요. 연결이 VPN을 탈 수 있어서,\n   \
             속도를 재거나 경로를 시연할 땐 VPN을 꺼 주세요.",
        );
    }
}

fn load_key(c: &Common) -> Result<(SecretKey, Option<PathBuf>)> {
    if c.temp_key {
        return Ok((SecretKey::generate(), None));
    }
    let path = device_key::default_key_path()?;
    let (key, created) = device_key::load_or_create(&path)?;
    if created {
        println!("이 PC의 기기 키를 처음 만들었어요: {}", path.display());
    }
    Ok((key, Some(path)))
}

async fn choose_relays(c: &Common) -> RelayChoice {
    if c.local_only {
        RelayChoice::Builtin { why: "--local-only: 릴레이 사용 안 함".into() }
    } else {
        relays::fetch(Duration::from_secs(3)).await
    }
}

fn mode_label(m: NetMode) -> &'static str {
    match m {
        NetMode::Normal => "기본 (직통 우선, 안 되면 중계)",
        NetMode::ForceRelay => "중계 서버 경유만 (--force-relay)",
        NetMode::LocalOnly => "같은 네트워크만 (--local-only)",
    }
}

/// 공통 준비: 키, 릴레이, 엔드포인트, 로그.
async fn setup(role: &str, c: &Common, listen: bool) -> Result<(Endpoint, Log)> {
    banner();
    let (key, key_path) = load_key(c)?;
    let log = Log::open(role, &c.log_dir, !c.no_log)?;
    log.header(&format!("P2PS {} / iroh 1.6.0 / {} / {}", p2ps_core::VERSION, std::env::consts::OS, std::env::consts::ARCH));
    log.header(&format!("역할: {role}"));
    log.header(&format!("기기 ID: {}", key.public()));
    log.header(&format!("키 파일: {}", key_path.map(|p| p.display().to_string()).unwrap_or_else(|| "(임시 키)".into())));
    let mode = c.mode();
    let relays = choose_relays(c).await;
    log.say(&format!("연결 방식: {}", mode_label(mode)));
    log.header(&format!("릴레이 목록: {}", relays.describe()));
    let ep = net::bind(key, mode, &relays, listen).await?;
    Ok((ep, log))
}

/// 경로 변화 기록 + 현재 경로 공유.
struct PathTracker {
    current: Arc<Mutex<Option<PathKind>>>,
    history: Arc<Mutex<Vec<PathChange>>>,
}

fn track_paths(conn: &iroh::endpoint::Connection, start: Instant, log: &Log) -> PathTracker {
    let (tx, mut rx) = mpsc::unbounded_channel();
    net::spawn_path_monitor(conn.clone(), start, tx);
    let current = Arc::new(Mutex::new(None));
    let history = Arc::new(Mutex::new(Vec::new()));
    let (cur2, hist2, log2) = (current.clone(), history.clone(), log.clone());
    tokio::spawn(async move {
        while let Some(ch) = rx.recv().await {
            log2.say_clear(&format!("[{:>6.2}초] 경로: {} ({})", ch.elapsed.as_secs_f64(), ch.kind.label(), ch.addr));
            *cur2.lock().expect("lock") = Some(ch.kind);
            hist2.lock().expect("lock").push(ch);
        }
    });
    PathTracker { current, history }
}

/// 0.5초마다 진행률 한 줄.
fn spawn_progress(progress: Arc<Progress>, current: Arc<Mutex<Option<PathKind>>>, log: Log) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut last = (Instant::now(), 0u64);
        loop {
            tokio::time::sleep(Duration::from_millis(500)).await;
            let total = progress.total.load(Ordering::Relaxed);
            if total == 0 {
                continue;
            }
            let done = progress.done.load(Ordering::Relaxed);
            let now = Instant::now();
            let rate = (done - last.1) as f64 / (now - last.0).as_secs_f64().max(1e-3) / 1e6;
            last = (now, done);
            let path = current.lock().expect("lock").map(|k| k.label()).unwrap_or("확인 중");
            log.progress(&format!(
                "  {:>5.1}%  {} / {}  {:>7.1} MB/s  [{}]",
                done as f64 * 100.0 / total as f64,
                human_bytes(done),
                human_bytes(total),
                rate,
                path
            ));
        }
    })
}

fn summarize(log: &Log, report: &Report, tracker: &PathTracker) -> bool {
    log.end_progress();
    if report.declined {
        log.say("받는 쪽에서 받지 않기로 했어요.");
        return false;
    }
    log.say("\n── 결과 ──────────────────────────────");
    for f in &report.files {
        let mark = if f.ok { "성공" } else { "실패" };
        log.say(&format!("[{mark}] {} ({})", f.rel_path, human_bytes(f.size)));
        log.say(&format!("       루트 해시: {}", chunk::hex(&f.root_hash)));
        if let Some(p) = &f.saved_as {
            log.say(&format!("       저장 위치: {}", p.display()));
        }
        if !f.failed_chunks.is_empty() {
            log.say(&format!("       해시가 맞지 않은 청크: {:?}", f.failed_chunks));
        }
    }
    let secs = report.data_elapsed.as_secs_f64();
    log.say(&format!(
        "전송량 {} · {:.2}초 · {:.1} MB/s ({:.0} Mbps)",
        human_bytes(report.bytes),
        secs,
        report.mb_per_s(),
        report.mb_per_s() * 8.0
    ));
    let hist = tracker.history.lock().expect("lock");
    if let Some(last) = hist.last() {
        let used: Vec<&str> = {
            let mut v: Vec<&str> = hist.iter().map(|h| h.kind.label()).collect();
            v.dedup();
            v
        };
        log.say(&format!("경로: {} (마지막: {})", used.join(" → "), last.kind.label()));
    }
    if !report.peer_app.is_empty() {
        log.header(&format!("상대 앱: {}", report.peer_app));
    }
    let ok = report.all_ok();
    log.say(if ok { "모든 파일이 해시까지 일치해요." } else { "일부 파일이 실패했어요." });
    ok
}

async fn finish(ep: &Endpoint, log: &Log) {
    if let Some(r) = net::net_report_text(ep, Duration::from_secs(2)).await {
        log.header("── iroh 진단 리포트 ──");
        log.header(&r);
    }
    ep.close().await;
    if let Some(p) = log.path() {
        println!("\n로그 파일: {}", p.display());
        println!("(IP 주소가 들어 있어요. 저장소에 올리지 말고 채팅으로만 보내 주세요.)");
    }
}

async fn cmd_send(paths: Vec<PathBuf>, c: Common) -> Result<bool> {
    let files = Arc::new(transfer::prepare_files(&paths)?);
    let (ep, log) = setup("send", &c, true).await?;
    log.say("보낼 파일:");
    for f in files.iter() {
        log.say(&format!("  - {} ({})", f.entry.rel_path, human_bytes(f.entry.size)));
    }
    log.say("\n주소를 준비하는 중...");
    net::wait_ready(&ep, c.mode()).await;
    warn_if_vpn(&ep, &log);
    let ticket = net::make_ticket(&ep);
    log.header(&format!("티켓: {ticket}"));
    println!("\n받는 PC에서 아래 명령을 실행하세요 ─────────────────────");
    println!("p2ps receive {ticket}");
    println!("──────────────────────────────────────────────────────────\n");
    println!("연결을 기다리는 중... (그만두려면 Ctrl+C)");

    let ok = loop {
        let Some(incoming) = ep.accept().await else { anyhow::bail!("엔드포인트가 닫혔어요") };
        let conn = match incoming.await {
            Ok(c) => c,
            Err(e) => {
                log.say(&format!("연결 시도가 실패했어요: {e}"));
                continue;
            }
        };
        let start = Instant::now();
        let rp = conn.remote_id();
        let code = confirm::format_code(confirm::confirm_code(ep.id().as_bytes(), rp.as_bytes()));
        log.say("\n새 기기가 연결을 요청했어요");
        log.say(&format!("  기기 ID  : {}", rp.fmt_short()));
        log.say(&format!("  확인 코드: {code}"));
        let yes = ask_yes_no("받는 PC 화면의 확인 코드와 같으면 y. 허용할까요? [y/N]: ", false).await;
        if !yes {
            conn.close(net::CLOSE_REJECTED, b"rejected");
            log.say("거절했어요. 다른 연결을 기다려요.\n");
            continue;
        }
        log.say("허용했어요. 받는 PC에서 \"받을까요?\"에 답하면 보내기 시작해요.\n");
        let tracker = track_paths(&conn, start, &log);
        let progress = Arc::new(Progress::default());
        let ticker = spawn_progress(progress.clone(), tracker.current.clone(), log.clone());
        let result = transfer::send(&conn, files.clone(), progress).await;
        ticker.abort();
        match result {
            Ok(report) => {
                let ok = summarize(&log, &report, &tracker);
                conn.close(net::CLOSE_OK, b"done");
                break ok;
            }
            Err(e) => {
                log.end_progress();
                log.say(&format!("보내기 실패: {e:#}"));
                conn.close(net::CLOSE_ERROR, b"error");
                break false;
            }
        }
    };
    finish(&ep, &log).await;
    Ok(ok)
}

async fn cmd_receive(ticket: String, out: PathBuf, yes: bool, c: Common) -> Result<bool> {
    let addr = net::parse_ticket(&ticket)?;
    std::fs::create_dir_all(&out).with_context(|| format!("저장 폴더를 만들 수 없어요: {}", out.display()))?;
    let (ep, log) = setup("receive", &c, false).await?;
    log.header(&format!("상대 기기 ID: {}", addr.id));
    log.header(&format!("티켓 주소: {:?}", addr.addrs));
    log.say("보내는 PC에 연결하는 중...");
    let start = Instant::now();
    let conn = tokio::time::timeout(Duration::from_secs(30), ep.connect(addr.clone(), ALPN))
        .await
        .context("30초 동안 연결하지 못했어요. 보내는 PC가 켜져 있는지, 티켓이 맞는지 확인해 주세요")?
        .context("연결하지 못했어요")?;
    log.say(&format!("연결됐어요 ({:.2}초)", start.elapsed().as_secs_f64()));
    warn_if_vpn(&ep, &log);
    let code = confirm::format_code(confirm::confirm_code(addr.id.as_bytes(), ep.id().as_bytes()));
    log.say(&format!("\n  확인 코드: {code}"));
    log.say("  보내는 PC 화면의 확인 코드와 같은지 확인하세요. 보내는 PC에서 승인을 기다리는 중...\n");
    let tracker = track_paths(&conn, start, &log);

    let progress = Arc::new(Progress::default());
    let ticker = spawn_progress(progress.clone(), tracker.current.clone(), log.clone());
    let log2 = log.clone();
    let decide = move |v: OfferView<'_>| {
        log2.end_progress();
        log2.say("승인됐어요. 보내는 PC가 보낸 목록:");
        let total: u64 = v.offer.files.iter().map(|f| f.size).sum();
        for (f, t) in v.offer.files.iter().zip(v.targets) {
            log2.say(&format!("  - {} ({}) → {}", f.rel_path, human_bytes(f.size), t.display()));
        }
        log2.say(&format!("  합계 {}", human_bytes(total)));
        let log3 = log2.clone();
        async move {
            if yes {
                return true;
            }
            // 질문이 묻히지 않게, 답할 때까지 경로 알림은 모아 뒀다가 찍는다.
            log3.hold();
            let answer = ask_yes_no("받을까요? 엔터 = 받기, n = 안 받기 [Y/n]: ", true).await;
            log3.release();
            if answer {
                log3.say("받기 시작!\n");
            }
            answer
        }
    };
    let result = transfer::receive(&conn, &out, decide, progress).await;
    ticker.abort();
    let ok = match result {
        Ok(report) => summarize(&log, &report, &tracker),
        Err(e) => {
            log.end_progress();
            log.say(&format!("받기 실패: {e:#}"));
            false
        }
    };
    finish(&ep, &log).await;
    Ok(ok)
}
