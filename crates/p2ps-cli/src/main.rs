//! `p2ps` — P2PS 터미널 송수신 도구.
//!
//! ```text
//! p2ps send 파일.zip            보내는 PC(SP): 티켓을 출력하고 승인을 기다린다
//! p2ps receive <티켓>           받는 PC(RP): 확인 코드를 보여 주고 파일을 받는다
//! p2ps id                       이 PC의 기기 ID
//! p2ps bench <폴더>             이 PC의 압축·풀기 속도 재기 (v0.5.6, 네트워크 안 씀)
//! ```
//!
//! 압축(v0.5.0~): 기본 `--compress auto`(회선·CPU를 재서 lz4·zstd 중 자동). `off`면 보내지도 받지도 않는다.
//! 상대가 옛 버전이거나 압축을 껐으면 자동으로 원본을 보낸다. v0.6.0: 상대도 v0.6 이상이면 zstd를 **스트림 문맥**으로
//! (데이터 스트림마다 이어지는 문맥) 보내고, 받는 쪽이 알려 주는 "받아 쓴 양"으로 진행률을 보여 준다.
//!
//! 받은 파일 마무리(v0.5.3~, 받을 때만): 기본 `--finish end`(받는 동안 임시 파일을 닫지 않고, 끝에서 열어 둔 핸들로
//! 모든 파일 이름을 먼저 바꾼 다음 한꺼번에 닫음(v0.5.4 두 단계) — Windows 백신 검사는 "완료" 뒤에)
//! · `early`(v0.5.2: 다 받은 파일을 바로 닫음). 파일이 2,000개보다 많으면 end여도 그 전송은 early.
//! 출처 표시 시점: 기본 `--motw create`(임시 파일을 만들 때) · `done`(v0.5.2: 다 받았을 때).
//!
//! 종료 코드: 0 성공 · 1 오류 · 2 일부 실패·거절·받지 않음 · 130 Ctrl+C

mod bench;
mod log;
mod ui;

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};
use iroh::endpoint::{Connection, ConnectionError};
use iroh::{Endpoint, EndpointAddr, SecretKey};
use p2ps_core::net::{self, NetMode, PathChange, PathKind};
use p2ps_core::progress::{Eta, EtaMeter, Phase, Progress, SpeedMeter, human_bytes, human_duration};
use p2ps_core::relays::{self, RelayChoice};
use p2ps_core::transfer::{self, FinishMode, LocalFile, MotwWhen, OfferView, Report};
use p2ps_core::compress::{self, Mode as CompressMode};
use p2ps_core::{ALPN, chunk, confirm, device_key};
use tokio::sync::mpsc;

use crate::log::Log;
use crate::ui::{ask_yes_no, exe_cmd};

/// 받는 PC가 보내는 PC에 연결을 시도하는 최대 시간 (v0.1.1은 30초 → T4-2에서 부족, L9).
const CONNECT_TIMEOUT: Duration = Duration::from_secs(60);
/// 연결 중 안내 간격.
const CONNECT_NOTICE_EVERY: Duration = Duration::from_secs(10);
/// 진행률 속도 이동 평균 폭.
const SPEED_WINDOW: Duration = Duration::from_secs(3);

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
    /// 이 PC가 압축하고 푸는 속도를 잰다 (네트워크를 쓰지 않음). 시험 세트 폴더를 주면 하위 폴더마다 잰다.
    Bench {
        /// 잴 폴더나 파일 (예: 시험 세트 폴더 p2ps_test)
        #[arg(required = true)]
        paths: Vec<PathBuf>,
        /// 작업자 수 (기본: min(4, 논리 코어 수) — 전송과 같음)
        #[arg(long)]
        threads: Option<usize>,
        /// 빠르게: 파일 4개 중 1개만
        #[arg(long)]
        quick: bool,
        /// 결과 파일을 저장할 폴더 (기본: 지금 폴더)
        #[arg(long, default_value = ".")]
        log_dir: PathBuf,
        /// 결과 파일을 만들지 않기
        #[arg(long)]
        no_log: bool,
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
    /// 압축: auto(기본 — 회선·CPU를 재서 자동. 상대가 v0.6 이상이면 zstd 스트림 문맥) · off(보내지도 받지도 않음) ·
    /// 시험용 고정: lz4 · zstd:1~19(청크마다 따로) · zstd-stream:1~19(스트림 문맥, v0.6.0) · xz-stream:0~9(xz 스트림, v0.6.1)
    #[arg(long, default_value = "auto", value_parser = parse_compress, value_name = "auto|off|lz4|zstd:N|zstd-stream:N|xz-stream:N")]
    compress: CompressMode,
    /// 받은 파일 마무리 (받을 때만): end(기본 — 끝에서 한꺼번에: 이름을 다 바꾼 뒤 한꺼번에 닫음, 백신 검사는 완료 뒤,
    /// 파일 2,000개 넘으면 그 전송은 early) · early(받는 즉시, v0.5.2)
    #[arg(long, default_value = "end", value_parser = parse_finish, value_name = "end|early")]
    finish: FinishMode,
    /// 출처 표시(Mark-of-the-Web) 시점 (받을 때만): create(기본 — 임시 파일을 만들 때) · done(다 받았을 때, v0.5.2)
    #[arg(long, default_value = "create", value_parser = parse_motw, value_name = "create|done")]
    motw: MotwWhen,
}

fn parse_compress(s: &str) -> Result<CompressMode, String> {
    CompressMode::parse(s).ok_or_else(|| format!("'{s}'은(는) 모르는 압축 설정이에요. auto · off · lz4 · zstd:1~19 · zstd-stream:1~19 · xz-stream:0~9 중 하나"))
}

fn parse_finish(s: &str) -> Result<FinishMode, String> {
    FinishMode::parse(s).ok_or_else(|| format!("'{s}'은(는) 모르는 마무리 방식이에요. end · early 중 하나"))
}

fn parse_motw(s: &str) -> Result<MotwWhen, String> {
    MotwWhen::parse(s).ok_or_else(|| format!("'{s}'은(는) 모르는 출처 표시 시점이에요. create · done 중 하나"))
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
    let args: Vec<String> = std::env::args().collect();
    // 탐색기에서 더블클릭하면 창이 바로 닫히지 않게 사용법을 보여 주고 기다린다.
    if args.len() == 1 {
        ui::print_double_click_help();
        return;
    }
    // 자주 하는 입력 실수(receive 빠뜨림 등)는 clap 오류 대신 고친 명령을 보여 준다 (L12).
    if let Some((why, fixed)) = ui::command_fix_hint(&args) {
        eprintln!("{why} 이렇게 입력해 보세요:\n");
        eprintln!("  {fixed}\n");
        eprintln!("(보내는 PC 화면에 나온 \"{} receive …\" 한 줄을 통째로 복사해 붙여 넣으면 돼요.)", exe_cmd());
        std::process::exit(2);
    }
    let cli = Cli::parse();
    // bench는 네트워크·tokio 없이 바로 돈다.
    if let Cmd::Bench { paths, threads, quick, log_dir, no_log } = cli.cmd {
        let code = match bench::run(bench::Opts { paths, threads, quick, log_dir, no_log }) {
            Ok(code) => code,
            Err(e) => {
                eprintln!("\n오류: {e:#}");
                1
            }
        };
        std::process::exit(code);
    }
    let filter = std::env::var("P2PS_LOG").unwrap_or_else(|_| "error".into());
    let _ = tracing_subscriber::fmt().with_env_filter(filter).with_writer(std::io::stderr).try_init();

    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    let code = match rt.block_on(run(cli)) {
        Ok(code) => code,
        Err(e) => {
            // 엔드포인트를 열기 전의 오류 (파일 없음, 티켓 형식 등)
            eprintln!("\n오류: {e:#}");
            1
        }
    };
    rt.shutdown_timeout(Duration::from_secs(2));
    std::process::exit(code);
}

async fn run(cli: Cli) -> Result<i32> {
    match cli.cmd {
        Cmd::Send { files, common } => cmd_send(files, common).await,
        Cmd::Receive { ticket, out, yes, common } => cmd_receive(ticket, out, yes, common).await,
        Cmd::Bench { .. } => unreachable!("main에서 먼저 처리"),
        Cmd::Id { common } => {
            let (key, path) = load_key(&common)?;
            println!("기기 ID : {}", key.public());
            match path {
                Some(p) => println!("키 파일 : {}", p.display()),
                None => println!("키 파일 : (임시 키)"),
            }
            Ok(0)
        }
    }
}

fn banner() {
    println!("P2PS {} · iroh 1.6.0", p2ps_core::VERSION);
    println!("※ 부스 테스트 빌드예요. 서명이 없고, 이후 버전과 호환되지 않아요.");
    // D29: iroh가 소켓을 열기 전에 방화벽 창을 먼저 설명한다.
    #[cfg(windows)]
    println!(
        "※ 곧 Windows 방화벽 창이 뜰 수 있어요(안 뜰 수도 있어요). 관리자 권한이 있으면 [액세스 허용]을 눌러 주세요.\n   \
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
    compress::set_mode(c.compress);
    transfer::set_finish_mode(c.finish);
    transfer::set_motw_when(c.motw);
    log.say(&format!("연결 방식: {}", mode_label(mode)));
    log.header(&format!("압축 설정: {}", c.compress.label()));
    if role == "receive" {
        log.header(&format!("받은 파일 마무리: {} · 출처 표시: {}", c.finish.label(), c.motw.label()));
    }
    log.header(&format!("릴레이 목록: {}", relays.describe()));
    let ep = net::bind(key, mode, &relays, listen).await?;
    Ok((ep, log))
}

/// 지금 열려 있는 연결. Ctrl+C·오류 때 상대에게 이유를 알리며 닫으려고 들고 있다.
type ActiveConn = Arc<Mutex<Option<Connection>>>;

fn set_active(active: &ActiveConn, conn: Option<Connection>) {
    *active.lock().expect("lock") = conn;
}

/// 엔드포인트를 연 뒤의 본문을 돌리고, 끝나는 방식(정상·실패·오류·Ctrl+C)과 상관없이
/// 상대에게 종료를 알리고 엔드포인트를 닫는다.
/// v0.1.1은 오류로 빠져나갈 때 닫지 않아 `Endpoint dropped without calling Endpoint::close` 빨간 줄이 떴다(L9).
async fn run_session(ep: &Endpoint, log: &Log, active: &ActiveConn, body: impl Future<Output = Result<bool>>) -> i32 {
    let outcome = tokio::select! {
        biased;
        _ = tokio::signal::ctrl_c() => None,
        r = body => Some(r),
    };
    let code = match outcome {
        None => {
            log.end_progress();
            log.say("\nCtrl+C — 그만둘게요. 상대에게 알리고 닫는 중...");
            if let Some(c) = active.lock().expect("lock").take() {
                c.close(net::CLOSE_CANCELED, b"canceled");
            }
            130
        }
        Some(Err(e)) => {
            log.end_progress();
            log.say(&format!("\n오류: {e:#}"));
            if let Some(c) = active.lock().expect("lock").take() {
                c.close(net::CLOSE_ERROR, b"error");
            }
            1
        }
        Some(Ok(true)) => 0,
        Some(Ok(false)) => 2,
    };
    finish(ep, log, code != 130).await;
    code
}

/// 경로 변화 기록 + 현재 경로 공유.
struct PathTracker {
    current: Arc<Mutex<Option<PathKind>>>,
    history: Arc<Mutex<Vec<PathChange>>>,
}

fn track_paths(conn: &Connection, start: Instant, log: &Log) -> PathTracker {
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

/// 0.5초마다 진행률 한 줄. 속도는 최근 3초 이동 평균, 남은 시간은 10초 평균 + 처음 "계산 중" + 변화 폭 제한
/// ([`EtaMeter`], v0.6.2 ④).
fn spawn_progress(
    progress: Arc<Progress>,
    current: Arc<Mutex<Option<PathKind>>>,
    ep: Endpoint,
    sending: bool,
    log: Log,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut meter = SpeedMeter::new(SPEED_WINDOW);
        let mut wire_meter = SpeedMeter::new(SPEED_WINDOW);
        let mut eta_meter = EtaMeter::new();
        let mut rate_limit_seen = net::relay_rate_limited(&ep);
        let mut tick: u64 = 0;
        loop {
            tokio::time::sleep(Duration::from_millis(500)).await;
            tick += 1;
            let path = *current.lock().expect("lock");

            // (v0.6.1, C) 2초마다 압축 상태를 로그 파일에만 남긴다 (화면은 그대로). 앱 로그와 같은 형식이라
            // 중계 세트처럼 레벨이 언제 바뀌었는지 CLI 로그로도 볼 수 있다.
            if sending && tick.is_multiple_of(4) && progress.phase() == Phase::Transferring {
                let live = progress.live();
                let (done, wire) = (progress.done.load(std::sync::atomic::Ordering::Relaxed), progress.wire());
                if live.active && wire > 0 {
                    log.header(&format!(
                        "압축: 지금 {} · 회선 추정 {} · 지금까지 {:.2}배{} [{}]",
                        live.codec,
                        live.link_mbps.map(|m| format!("{m:.1} Mbps")).unwrap_or_else(|| "재는 중".into()),
                        done as f64 / wire as f64,
                        live.bottleneck.map(|b| format!(" · 병목 {b}")).unwrap_or_default(),
                        path.map(|k| k.label()).unwrap_or("확인 중")
                    ));
                }
            }

            // 중계 서버가 "속도 제한 중"을 알려 오면 한 번 설명한다 (n0 공용 릴레이, L4).
            let rl = net::relay_rate_limited(&ep);
            if rl > rate_limit_seen {
                rate_limit_seen = rl;
                if path == Some(PathKind::Relay) {
                    log.say_clear(
                        "※ 중계 서버가 '속도 제한 중'이라고 알려 왔어요. 공용 중계 서버는 느려요(실측 약 1 Mbps).\n   \
                         직통이 열리면 빨라져요.",
                    );
                } else {
                    log.header("중계 서버 속도 제한 알림을 받음 (지금 경로는 중계가 아니라 전송 속도에는 영향 없음)");
                }
            }

            let (done, total, phase) = progress.snapshot();
            if total == 0 || phase == Phase::Waiting {
                continue;
            }
            let pre_confirm = progress.wire_before_confirm();
            let tail = match phase {
                Phase::Finishing if sending => "받는 쪽 확인 기다리는 중...".to_string(),
                Phase::Finishing => "해시 확인·저장 중...".to_string(),
                _ if total < 1_000_000 => String::new(),
                // (v0.6.2, ④) 받는 쪽 첫 확인 전: 0%로 멈춰 보이지 않게 보낸 회선 바이트를 보여 준다.
                _ if pre_confirm.is_some() => format!("보내는 중 · 회선 {}", human_bytes(pre_confirm.unwrap_or(0))),
                _ => {
                    let now = Instant::now();
                    let wire = wire_meter.sample(now, progress.wire());
                    let left = eta_meter.update(now, done, total);
                    match meter.sample(now, done) {
                        Some(r) => {
                            let mut eta = match left {
                                Eta::Left(d) => format!(" · 남은 약 {}", human_duration(d)),
                                Eta::Calculating => " · 남은 시간 계산 중".to_string(),
                                Eta::Unknown => String::new(),
                            };
                            // (v0.6.0) 받는 쪽 확인 기준일 때, 보낸 양이 1초어치 넘게 앞서 있으면 같이 보여 준다.
                            if let Some((sent, ok)) = progress.sent_and_confirmed()
                                && sent.saturating_sub(ok) as f64 > r.max(1.0)
                            {
                                eta.push_str(&format!(" · 보냄 {}", human_bytes(sent)));
                            }
                            // 압축으로 회선보다 빨라 보이면 둘 다 보여 준다 (체감 = 원본 기준, 회선 = 실제로 오간 바이트).
                            match wire {
                                Some(w) if w > 0.0 && r > w * 1.05 => {
                                    format!("체감 {:>6.1} MB/s · 회선 {:.1} MB/s{eta}", r / 1e6, w / 1e6)
                                }
                                _ => format!("{:>6.1} MB/s{eta}", r / 1e6),
                            }
                        }
                        None => "속도 재는 중...".to_string(),
                    }
                }
            };
            let path = path.map(|k| k.label()).unwrap_or("확인 중");
            log.progress(&format!(
                "  {:>5.1}%  {} / {}  {}  [{}]",
                done as f64 * 100.0 / total as f64,
                human_bytes(done),
                human_bytes(total),
                tail,
                path
            ));
        }
    })
}

fn summarize(log: &Log, report: &Report, tracker: &PathTracker, sending: bool) -> bool {
    log.end_progress();
    if report.declined {
        log.say(if sending { "받는 쪽에서 받지 않기로 했어요." } else { "받지 않았어요." });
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
    // v0.5.3: 두 PC 모두 "저장되고 확인될 때까지" (보내는 쪽은 v0.1.2부터 받는 쪽 VERIFIED까지, 받는 쪽은 이제 저장까지).
    let secs = report.elapsed().as_secs_f64();
    let note = if sending { "(받는 쪽 확인까지)" } else { "(저장까지)" };
    if report.speed_meaningful() {
        log.say(&format!(
            "전송량 {} · {:.2}초{note} · {:.1} MB/s ({:.0} Mbps)",
            human_bytes(report.bytes),
            secs,
            report.mb_per_s(),
            report.mb_per_s() * 8.0
        ));
    } else {
        log.say(&format!("전송량 {} · {:.2}초{note} (작은 파일이라 속도는 생략)", human_bytes(report.bytes), secs));
    }
    if let Some(t) = report.breakdown_text() {
        log.say(&format!("나눠 보면: {t}"));
    }
    if let Some(t) = report.finish_text() {
        log.say(&t);
    }
    if let Some(t) = report.steps_text() {
        log.say(&t);
    }
    if let Some(cs) = &report.compress {
        let eff = report.speed_meaningful().then(|| report.mb_per_s() * 8.0);
        log.say(&cs.describe(eff, sending));
    }
    let hist = tracker.history.lock().expect("lock");
    if let Some(last) = hist.last() {
        let mut used: Vec<&str> = hist.iter().map(|h| h.kind.label()).collect();
        used.dedup();
        log.say(&format!("경로: {} (마지막: {})", used.join(" → "), last.kind.label()));
    }
    if !report.peer_app.is_empty() {
        log.header(&format!("상대 앱: {}", report.peer_app));
    }
    let ok = report.all_ok();
    log.say(if ok { "모든 파일이 해시까지 일치해요." } else { "일부 파일이 실패했어요." });
    // v0.5.5: 받는 쪽 "끝에서 한꺼번에"는 결과를 보여 준 다음에 파일 핸들을 한꺼번에 닫는다(백신 검사는 그때부터).
    // CLI는 끝나기 전에 닫기를 기다려 그 시간을 남긴다.
    if report.closing.files() > 0 {
        match report.closing.wait(Duration::from_secs(120)) {
            Some(t) => log.say(&t),
            None => log.say("완료 뒤 한꺼번에 닫기가 2분 안에 안 끝났어요 (프로그램이 끝나면 닫혀요)."),
        }
    }
    ok
}

async fn finish(ep: &Endpoint, log: &Log, with_report: bool) {
    let rl = net::relay_rate_limited(ep);
    if rl > 0 {
        log.header(&format!("중계 서버 속도 제한 알림: 릴레이 연결 {rl}개에서 받음"));
    }
    if with_report && let Some(r) = net::net_report_text(ep, Duration::from_secs(2)).await {
        log.header("── iroh 진단 리포트 ──");
        log.header(&r);
    }
    ep.close().await;
    if let Some(p) = log.path() {
        println!("\n로그 파일: {}", p.display());
        println!("(IP 주소가 들어 있어요. 저장소에 올리지 말고 채팅으로만 보내 주세요.)");
    }
}

// ───────────────────────── 보내기 (SP) ─────────────────────────

async fn cmd_send(paths: Vec<PathBuf>, c: Common) -> Result<i32> {
    let files = Arc::new(transfer::prepare_files(&paths)?);
    let (ep, log) = setup("send", &c, true).await?;
    // 받는 PC를 기다리는 동안 코덱 속도를 미리 잰다 (압축 자동일 때만).
    transfer::prewarm_probe(files.clone());
    let active = ActiveConn::default();
    let body = send_body(&ep, &log, &c, files, &active);
    Ok(run_session(&ep, &log, &active, body).await)
}

async fn send_body(ep: &Endpoint, log: &Log, c: &Common, files: Arc<Vec<LocalFile>>, active: &ActiveConn) -> Result<bool> {
    log.say("보낼 파일:");
    for f in files.iter() {
        log.say(&format!("  - {} ({})", f.entry.rel_path, human_bytes(f.entry.size)));
    }
    log.say("\n주소를 준비하는 중...");
    net::wait_ready(ep, c.mode()).await;
    warn_if_vpn(ep, log);
    let ticket = net::make_ticket(ep);
    log.header(&format!("티켓: {ticket}"));
    println!("\n받는 PC에서 아래 한 줄을 통째로 복사해 붙여 넣으세요 ─────────────");
    println!("{} receive {ticket}", exe_cmd());
    println!("──────────────────────────────────────────────────────────────");
    println!("(받는 PC도 p2ps.exe가 있는 폴더에서 실행해요. 저장 폴더를 바꾸려면 끝에 -o 폴더이름)\n");
    println!("연결을 기다리는 중... (그만두려면 Ctrl+C)");

    loop {
        let Some(incoming) = ep.accept().await else { bail!("엔드포인트가 닫혔어요") };
        let conn = match incoming.await {
            Ok(c) => c,
            Err(e) => {
                log.say(&format!("연결 시도가 실패했어요: {e}"));
                continue;
            }
        };
        let start = Instant::now();
        set_active(active, Some(conn.clone()));
        let rp = conn.remote_id();
        let code = confirm::format_code(confirm::confirm_code(ep.id().as_bytes(), rp.as_bytes()));
        log.say("\n새 기기가 연결을 요청했어요");
        log.say(&format!("  기기 ID  : {}", rp.fmt_short()));
        log.say(&format!("  확인 코드: {code}"));
        // 승인 전부터 경로를 본다: 승인 대기 중의 중계 → 직통 전환도 로그에 남긴다 (L15).
        let tracker = track_paths(&conn, start, log);

        // 답을 기다리는 동안 받는 PC가 포기·종료하면 바로 알아챈다 (L9).
        log.hold();
        let answer = tokio::select! {
            yes = ask_yes_no("받는 PC 화면의 확인 코드와 같으면 y. 허용할까요? [y/N]: ", false) => Ok(yes),
            err = conn.closed() => Err(err),
        };
        match answer {
            Err(err) => {
                println!();
                log.release();
                log.say(&format!("받는 PC와 연결이 끊겼어요: {}. 다른 연결을 기다려요.\n", net::explain_close(&err)));
                set_active(active, None);
                continue;
            }
            Ok(false) => {
                log.release();
                conn.close(net::CLOSE_REJECTED, b"rejected");
                set_active(active, None);
                log.say("거절했어요. 다른 연결을 기다려요.\n");
                continue;
            }
            Ok(true) => log.release(),
        }
        log.say("허용했어요. 받는 PC에서 \"받을까요?\"에 답하면 보내기 시작해요.\n");
        let progress = Arc::new(Progress::default());
        let ticker = spawn_progress(progress.clone(), tracker.current.clone(), ep.clone(), true, log.clone());
        let result = transfer::send(&conn, files.clone(), progress).await;
        ticker.abort();
        set_active(active, None);
        return match result {
            Ok(report) => {
                let ok = summarize(log, &report, &tracker, true);
                conn.close(net::CLOSE_OK, b"done");
                Ok(ok)
            }
            Err(e) => {
                log.end_progress();
                log.say(&format!("보내기 실패: {e:#}"));
                conn.close(net::CLOSE_ERROR, b"error");
                Ok(false)
            }
        };
    }
}

// ───────────────────────── 받기 (RP) ─────────────────────────

async fn cmd_receive(ticket: String, out: PathBuf, yes: bool, c: Common) -> Result<i32> {
    let addr = net::parse_ticket(&ticket)?;
    std::fs::create_dir_all(&out).with_context(|| format!("저장 폴더를 만들 수 없어요: {}", out.display()))?;
    let (ep, log) = setup("receive", &c, false).await?;
    let active = ActiveConn::default();
    let body = receive_body(&ep, &log, addr, &out, yes, &active);
    Ok(run_session(&ep, &log, &active, body).await)
}

/// 오류 사슬 안에 QUIC "시간 초과"가 있는지.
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

fn gave_up() -> anyhow::Error {
    anyhow::anyhow!(
        "{}초 동안 연결하지 못했어요. 확인해 주세요:\n  \
         - 보내는 PC의 p2ps 창이 아직 켜져 있는지 (티켓은 그 창이 켜져 있을 때만 쓸 수 있어요)\n  \
         - 티켓을 끝까지 통째로 복사했는지\n  \
         - 이 PC나 보내는 PC에 VPN이 켜져 있다면 끄고 다시",
        CONNECT_TIMEOUT.as_secs()
    )
}

/// 연결이 될 때까지 10초마다 안내하고, 60초가 지나면 포기한다.
///
/// iroh(QUIC) 연결 시도 하나는 응답이 없으면 약 30초 뒤 스스로 시간 초과로 끝나서, 60초를 채우려면
/// 한 번 더 시도한다. 시간 초과가 아닌 오류(프로토콜 불일치 등)는 바로 알린다.
async fn connect_with_notice(ep: &Endpoint, addr: EndpointAddr, start: Instant, log: &Log) -> Result<Connection> {
    let mut fut = Box::pin(ep.connect(addr.clone(), ALPN));
    let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + CONNECT_NOTICE_EVERY, CONNECT_NOTICE_EVERY);
    loop {
        tokio::select! {
            r = &mut fut => match r {
                Ok(c) => return Ok(c),
                Err(e) if is_timeout(&e) && start.elapsed() + Duration::from_secs(5) < CONNECT_TIMEOUT => {
                    log.header(&format!("연결 시도 시간 초과 ({:.1}초) → 다시 시도", start.elapsed().as_secs_f64()));
                    log.say("  응답이 없어서 한 번 더 시도해요...");
                    fut = Box::pin(ep.connect(addr.clone(), ALPN));
                }
                Err(e) if is_timeout(&e) => return Err(gave_up()),
                Err(e) => return Err(anyhow::Error::new(e).context("연결하지 못했어요")),
            },
            _ = tick.tick() => {
                let waited = start.elapsed();
                if waited >= CONNECT_TIMEOUT {
                    return Err(gave_up());
                }
                log.say(&format!("  아직 연결하는 중... ({}초) 보내는 PC의 p2ps 창이 켜져 있는지 확인해 주세요", waited.as_secs()));
            }
        }
    }
}

async fn receive_body(ep: &Endpoint, log: &Log, addr: EndpointAddr, out: &Path, yes: bool, active: &ActiveConn) -> Result<bool> {
    // (v0.6.1, C10) 연결하는 동안 풀기 속도를 미리 잰다 (HELLO로 보내는 쪽에 알림).
    transfer::prewarm_receive();
    log.header(&format!("상대 기기 ID: {}", addr.id));
    log.header(&format!("티켓 주소: {:?}", addr.addrs));
    log.say("보내는 PC에 연결하는 중...");
    let start = Instant::now();
    let conn = connect_with_notice(ep, addr.clone(), start, log).await?;
    set_active(active, Some(conn.clone()));
    log.say(&format!("연결됐어요 ({:.2}초)", start.elapsed().as_secs_f64()));
    warn_if_vpn(ep, log);
    let code = confirm::format_code(confirm::confirm_code(addr.id.as_bytes(), ep.id().as_bytes()));
    log.say(&format!("\n  확인 코드: {code}"));
    log.say("  보내는 PC 화면의 확인 코드와 같은지 확인하세요. 보내는 PC에서 승인을 기다리는 중...\n");
    let tracker = track_paths(&conn, start, log);

    let progress = Arc::new(Progress::default());
    let ticker = spawn_progress(progress.clone(), tracker.current.clone(), ep.clone(), false, log.clone());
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
    let result = transfer::receive(&conn, out, decide, progress.clone()).await;
    ticker.abort();
    set_active(active, None);
    match result {
        Ok(report) => Ok(summarize(log, &report, &tracker, false)),
        Err(e) => {
            log.end_progress();
            log.say(&format!("받기 실패: {e:#}"));
            if progress.phase() != Phase::Waiting {
                log.say("받다 만 임시 파일(.p2ps-part)은 지웠어요.");
            }
            conn.close(net::CLOSE_ERROR, b"error");
            Ok(false)
        }
    }
}
