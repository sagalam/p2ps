//! P2PS 데스크톱 앱 (Tauri 2).
//!
//! 화면(ui/)은 그림만 그리고, 연결·전송은 전부 p2ps-core로 한다. CLI와 같은 프로토콜이라
//! 앱 ↔ CLI끼리도 주고받을 수 있다.

// 배포 빌드에서는 검은 콘솔 창을 띄우지 않는다.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod autocc;
mod bench;
mod connect;
mod engine;
mod firewall;
mod folder;
mod hotkey;
mod mini;
mod nearby;
mod prefs;
mod profile;
mod records;
mod reset;
mod session;
mod slog;
mod startup;
mod state;
mod shell;
mod sys;
mod trust;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

use iroh::SecretKey;
use p2ps_core::device_key;
use serde::Serialize;
use tauri::image::Image;
use tauri::{AppHandle, DragDropEvent, Emitter, Manager, Theme, WindowEvent};
use tauri_plugin_dialog::DialogExt;
use tokio::sync::{mpsc, oneshot};

use crate::session::FileItem;
use crate::slog::SessionLog;
use crate::records::Record;
use crate::state::{App, NetStatus, Role};

// ───────────────────────── 창 아이콘 (테마별) ─────────────────────────

/// 밝은 테마 = E2(흰 타일), 어두운 테마 = E1(남색 타일). 2026-12-11 사용자 결정.
/// 설치 아이콘(exe·바로가기)은 하나뿐이라 K2 타일을 쓰고, 실행 중인 창 아이콘만 바꾼다.
fn theme_icon(theme: Theme) -> Option<Image<'static>> {
    let bytes: &[u8] = match theme {
        Theme::Dark => include_bytes!("../icons/window-dark.png"),
        _ => include_bytes!("../icons/window-light.png"),
    };
    Image::from_bytes(bytes).ok()
}

// ───────────────────────── 명령 (화면 → Rust) ─────────────────────────

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AppInfo {
    version: &'static str,
    /// 짧은 ID (공개키 앞 6글자) / 전체 ID / 핸들.
    device: String,
    /// 배터리가 있는 PC (그림을 고르지 않았을 때의 이 PC 그림).
    laptop: bool,
    /// 만난 기기의 그림·색 (v0.7.1).
    looks: std::collections::BTreeMap<String, profile::Look>,
    /// 작은 창 (v0.7.1).
    mini: mini::Mini,
    /// 단축키가 등록되어 있는지. 켜 뒀는데 false면 다른 프로그램이 쓰는 중.
    hotkey_ok: bool,
    /// 시작할 때 켜기를 작업 관리자에서 꺼 둠.
    startup_blocked: bool,
    device_full: String,
    nickname: String,
    handle: String,
    key_file: String,
    first_run: bool,
    tutorial_seen: bool,
    temp_key: bool,
    key_note: Option<String>,
    records_ok: Vec<Record>,
    records_fail: Vec<Record>,
    trusted: Vec<trust::TrustEntry>,
    discover: nearby::ModeInfo,
    nearby: Vec<nearby::NearbyDevice>,
    now: i64,
    prefs: prefs::Prefs,
    bench: Vec<bench::BenchResult>,
    out_dir: String,
    /// 저장 폴더가 앱 폴더로 되어 있어서 방금 `out_dir`로 바꿈 (v0.7.0). 화면이 한 번 알린다.
    out_dir_moved: bool,
    log_dir: String,
    net: NetStatus,
    /// 이번 실행에 적용된 연결 방식 (v0.6.3-1). 설정 값과 다르면 다시 시작해야 한다.
    net_mode: prefs::NetPref,
    /// `--local-only` 인자로 켜서 설정의 연결 방식을 쓰지 않음.
    net_forced: bool,
}

struct KeyNote(Option<String>);

/// "전송 중이에요, 닫을까요?"를 이미 물어봤는지.
static CLOSE_ASKED: AtomicBool = AtomicBool::new(false);

#[tauri::command]
fn app_info(app: AppHandle) -> AppInfo {
    let st = app.state::<App>();
    let (out_dir, out_dir_moved) = folder::current(&app);
    let ui = st.ui.lock().expect("ui").clone();
    let full = st.key.public().to_string();
    AppInfo {
        version: p2ps_core::VERSION,
        device: st.short_id(),
        laptop: sys::is_laptop(),
        looks: ui.looks,
        mini: ui.mini,
        hotkey_ok: hotkey::active(),
        startup_blocked: startup::blocked(),
        handle: state::handle(&ui.nickname, &full),
        device_full: full,
        nickname: ui.nickname.clone(),
        key_file: if st.temp_key { "(임시 키 — 저장 안 함)".into() } else { st.data_dir.join("desktop.key").display().to_string() },
        first_run: !ui.notice_ack,
        tutorial_seen: ui.tutorial_seen,
        temp_key: st.temp_key,
        key_note: app.state::<KeyNote>().0.clone(),
        records_ok: ui.records_ok,
        records_fail: ui.records_fail,
        trusted: ui.trusted,
        discover: st.nearby.mode_info(),
        nearby: nearby::list(&app),
        now: trust::now(),
        prefs: ui.prefs,
        bench: ui.bench,
        out_dir: out_dir.display().to_string(),
        out_dir_moved,
        log_dir: st.log_dir().display().to_string(),
        net: st.net.lock().expect("net").clone(),
        net_mode: prefs::NetPref::from_mode(st.mode),
        net_forced: st.test_local,
    }
}

/// 첫 실행 안내를 본 뒤(또는 두 번째 실행부터 바로) 네트워크를 연다.
#[tauri::command]
async fn start_network(app: AppHandle, ack: bool) -> Result<NetStatus, String> {
    if ack {
        app.state::<App>().update_ui(|u| u.notice_ack = true);
    }
    engine::ensure_endpoint(&app).await?;
    Ok(app.state::<App>().net.lock().expect("net").clone())
}

#[tauri::command]
async fn pick_files(app: AppHandle) -> Vec<String> {
    let (tx, rx) = oneshot::channel();
    let mut dlg = app.dialog().file().set_title("보낼 파일 고르기");
    if let Some(w) = app.get_webview_window("main") {
        dlg = dlg.set_parent(&w);
    }
    dlg.pick_files(move |r| {
        let _ = tx.send(r);
    });
    rx.await
        .ok()
        .flatten()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|p| p.into_path().ok())
        .map(|p| p.display().to_string())
        .collect()
}

#[tauri::command]
async fn pick_folder(app: AppHandle, start: Option<String>) -> Result<Option<String>, String> {
    let (tx, rx) = oneshot::channel();
    let mut dlg = app.dialog().file().set_title("받은 파일을 저장할 폴더");
    if let Some(s) = start.filter(|s| std::path::Path::new(s).is_dir()) {
        dlg = dlg.set_directory(s);
    }
    if let Some(w) = app.get_webview_window("main") {
        dlg = dlg.set_parent(&w);
    }
    dlg.pick_folder(move |r| {
        let _ = tx.send(r);
    });
    let Some(picked) = rx.await.ok().flatten().and_then(|p| p.into_path().ok()) else { return Ok(None) };
    set_out_dir(app, picked.display().to_string()).map(Some)
}

/// 저장 폴더 바꾸기. 앱이 있는 폴더면 저장하지 않고 이유를 돌려준다 (v0.7.0).
#[tauri::command]
fn set_out_dir(app: AppHandle, dir: String) -> Result<String, String> {
    if folder::is_app_dir(std::path::Path::new(&dir)) {
        return Err(folder::NOT_HERE.into());
    }
    app.state::<App>().update_ui(|u| u.out_dir = Some(dir.clone()));
    Ok(dir)
}

fn to_paths(paths: &[String]) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    for p in paths {
        let p = PathBuf::from(p);
        if !out.contains(&p) {
            out.push(p);
        }
    }
    out
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SendStarted {
    id: u64,
    files: Vec<FileItem>,
}

#[tauri::command]
async fn send_start(app: AppHandle, paths: Vec<String>, resend_of: Option<u64>) -> Result<SendStarted, String> {
    let paths = to_paths(&paths);
    let files = session::file_items(&paths)?;
    let ep = engine::ensure_endpoint(&app).await?;
    let st = app.state::<App>();
    let (id, cancel) = st.begin(Role::Send, paths)?;
    let (tx, rx) = mpsc::channel(1);
    *st.inbox.lock().expect("inbox") = Some(tx);
    let (ptx, prx) = mpsc::channel(1);
    let log = SessionLog::open(&st.log_dir(), "send");
    let log_path = log.path().map(|p| p.display().to_string());
    st.with(id, |s| {
        s.draft.log = log_path;
        s.draft.resend_of = resend_of;
        s.push = Some(ptx);
    });
    session::log_header(&app, &log, Role::Send);
    let body = session::send_body(app.clone(), id, ep.clone(), rx, prx, log.clone());
    session::spawn_session(app.clone(), id, Role::Send, cancel, ep, log, body);
    Ok(SendStarted { id, files })
}

/// 받는 PC를 허용하기 전까지는 보낼 파일을 바꿀 수 있다 (티켓은 그대로).
#[tauri::command]
fn send_set_files(app: AppHandle, id: u64, paths: Vec<String>) -> Result<Vec<FileItem>, String> {
    let paths = to_paths(&paths);
    let files = session::file_items(&paths)?;
    let st = app.state::<App>();
    st.with(id, |s| {
        if s.busy {
            Err("이미 보내기 시작해서 파일을 바꿀 수 없어요.".to_string())
        } else {
            s.files = paths;
            Ok(())
        }
    })
    .ok_or_else(|| "이 전송은 이미 끝났어요.".to_string())??;
    Ok(files)
}

#[tauri::command]
fn approve_answer(app: AppHandle, id: u64, yes: bool) {
    if let Some(Some(tx)) = app.state::<App>().with(id, |s| s.approve.take()) {
        let _ = tx.send(yes);
    }
}

#[tauri::command]
async fn receive_start(app: AppHandle, ticket: String, out_dir: String) -> Result<u64, String> {
    let ep = engine::ensure_endpoint(&app).await?;
    let addr = session::parse_ticket_text(&ticket, ep.id())?;
    let out = PathBuf::from(out_dir.trim());
    if out.as_os_str().is_empty() {
        return Err("저장할 폴더를 골라 주세요.".into());
    }
    let st = app.state::<App>();
    let (id, cancel) = st.begin(Role::Receive, Vec::new())?;
    let out = folder::for_receive(&app, Some(out));
    let log = SessionLog::open(&st.log_dir(), "receive");
    let log_path = log.path().map(|p| p.display().to_string());
    st.with(id, |s| s.draft.log = log_path);
    session::log_header(&app, &log, Role::Receive);
    let body = session::receive_body(app.clone(), id, ep.clone(), addr, out, log.clone());
    session::spawn_session(app.clone(), id, Role::Receive, cancel, ep, log, body);
    Ok(id)
}

/// 확인 코드 화면의 [저장 위치 바꾸기]: 고른 폴더로 이번 받기를 옮기고 남은 공간을 다시 본다 (v0.7.0).
#[tauri::command]
fn offer_move(app: AppHandle, id: u64, dir: String) -> Result<session::OfferPlace, String> {
    session::move_offer(&app, id, std::path::Path::new(&dir))
}

/// 클립보드에 받을 티켓이 있으면 그 티켓만 (v0.7.0, UI-10). 받기 아이콘을 눌렀을 때 한 번만 부른다.
/// 티켓이 아니거나 이 PC가 만든 티켓이면 None이고, 내용은 버린다(로그에도 안 남긴다).
#[tauri::command]
async fn clipboard_ticket(app: AppHandle) -> Option<String> {
    let text = tokio::task::spawn_blocking(sys::clipboard_text).await.ok()??;
    let me = app.state::<App>().key.public();
    session::parse_ticket_text(&text, me).ok()?;
    session::extract_ticket(&text).map(str::to_string)
}

#[tauri::command]
fn offer_answer(app: AppHandle, id: u64, yes: bool) {
    if let Some(Some(tx)) = app.state::<App>().with(id, |s| s.offer.take()) {
        let _ = tx.send(yes);
    }
}

#[tauri::command]
fn cancel(app: AppHandle, id: u64) -> bool {
    let st = app.state::<App>();
    match st.current() {
        Some((cur, _, _)) if cur == id => st.cancel_current(),
        _ => false,
    }
}

#[tauri::command]
async fn open_path(path: String, select: bool) -> Result<(), String> {
    // v0.5.5: 받는 쪽은 완료 화면을 먼저 띄우고 파일 핸들을 뒤에서 닫는다. 닫기(= 백신 내용 검사 시작)가 끝나기 전에
    // 방금 받은 파일을 열지 않게 잠깐 기다린다(보통 1초 안쪽, 최대 10초).
    let _ = tokio::task::spawn_blocking(|| p2ps_core::transfer::wait_background_closes(std::time::Duration::from_secs(10))).await;
    let p = std::path::Path::new(&path);
    // v0.5.3: 받은 파일이 없으면(백신이 격리했거나 사용자가 옮김) 탐색기 대신 이유를 알린다.
    if !p.exists() {
        return Err(if select {
            "파일이 없어요. 백신이 막았다면 Windows 보안의 보호 기록에 있어요.".into()
        } else {
            "폴더가 없어요. 옮기거나 지웠는지 확인해 주세요.".into()
        });
    }
    sys::open_in_explorer(p, select).map_err(|e| format!("탐색기를 열지 못했어요: {e}"))
}

#[tauri::command]
fn open_logs(app: AppHandle) -> Result<(), String> {
    let dir = app.state::<App>().log_dir();
    let _ = std::fs::create_dir_all(&dir);
    sys::open_in_explorer(&dir, false).map_err(|e| format!("탐색기를 열지 못했어요: {e}"))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RecordLists {
    records_ok: Vec<Record>,
    records_fail: Vec<Record>,
}

fn record_lists(st: &App) -> RecordLists {
    let u = st.ui.lock().expect("ui");
    RecordLists { records_ok: u.records_ok.clone(), records_fail: u.records_fail.clone() }
}

#[tauri::command]
fn get_records(app: AppHandle) -> RecordLists {
    record_lists(&app.state::<App>())
}

#[tauri::command]
fn remove_record(app: AppHandle, id: u64) -> RecordLists {
    let st = app.state::<App>();
    st.remove_record(id);
    record_lists(&st)
}

/// which: "ok" | "fail" | "all"
#[tauri::command]
fn clear_records(app: AppHandle, which: String) -> RecordLists {
    let st = app.state::<App>();
    st.update_ui(|u| {
        if which == "ok" || which == "all" {
            u.records_ok.clear();
        }
        if which == "fail" || which == "all" {
            u.records_fail.clear();
        }
    });
    record_lists(&st)
}

/// 실패한 "보낸" 기록을 다시 보낼 파일 목록. 일부 실패면 실패한 파일만, 아니면 전부.
/// 없어진 파일이 있으면 알려 준다.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ResendPlan {
    paths: Vec<String>,
    missing: Vec<String>,
}

#[tauri::command]
fn resend_plan(app: AppHandle, id: u64) -> Result<ResendPlan, String> {
    let r = app.state::<App>().find_record(id).ok_or("기록을 찾지 못했어요.")?;
    if r.role != Role::Send {
        return Err("보내는 PC에서 다시 보내야 해요".into());
    }
    if r.legacy || r.files.iter().all(|f| f.src.is_none()) {
        return Err("원래 파일이 어디 있는지 몰라요. 파일을 다시 골라 주세요.".into());
    }
    let some_ok = r.files.iter().any(|f| f.ok);
    let mut paths = Vec::new();
    let mut missing = Vec::new();
    for f in r.files.iter().filter(|f| !some_ok || !f.ok) {
        if let Some(src) = &f.src {
            if std::path::Path::new(src).is_file() {
                paths.push(src.clone());
            } else {
                missing.push(src.clone());
            }
        }
    }
    Ok(ResendPlan { paths, missing })
}

/// 보내기 화면에서 받는 기기를 골랐다 (주변 기기·신뢰하는 기기).
#[tauri::command]
fn send_push(app: AppHandle, id: u64, target: String) -> Result<(), String> {
    let st = app.state::<App>();
    let tx = st
        .with(id, |s| {
            if s.busy || s.pushing {
                Err("이미 받는 PC와 연결하는 중이에요.".to_string())
            } else {
                s.push.clone().ok_or_else(|| "이 전송은 이미 끝났어요.".to_string())
            }
        })
        .ok_or_else(|| "이 전송은 이미 끝났어요.".to_string())??;
    tx.try_send(target).map_err(|_| "이미 받는 PC와 연결하는 중이에요.".to_string())
}

#[tauri::command]
fn get_nearby(app: AppHandle) -> Vec<nearby::NearbyDevice> {
    nearby::list(&app)
}

/// "주변에 이 PC 보이기": off | ten-minutes | while-open
#[tauri::command]
async fn set_discover(app: AppHandle, mode: nearby::DiscoverMode) -> Result<nearby::ModeInfo, String> {
    let ep = if mode == nearby::DiscoverMode::Off { None } else { Some(engine::ensure_endpoint(&app).await?) };
    nearby::set_mode(&app, ep.as_ref(), mode)
}

#[tauri::command]
fn get_trusted(app: AppHandle) -> Vec<trust::TrustEntry> {
    app.state::<App>().ui.lock().expect("ui").trusted.clone()
}

/// 신뢰 신청 보내기. 상대가 답할 때까지 기다린다(최대 약 2분). `ticket`이 있으면 그 티켓의 기기로 (v0.7.0).
#[tauri::command]
async fn trust_request(app: AppHandle, peer: Option<String>, name: Option<String>, ticket: Option<String>) -> Result<trust::TrustResult, String> {
    let ep = engine::ensure_endpoint(&app).await?;
    match (ticket, peer) {
        (Some(t), _) => trust::request_by_ticket(&app, &ep, &t).await,
        (None, Some(p)) => trust::request(&app, &ep, &p, name.as_deref().unwrap_or(""), None).await,
        (None, None) => Err("신청할 기기를 고르세요.".into()),
    }
}

/// 신뢰 티켓 만들기 (v0.7.0). 앞에 만든 티켓은 무효가 된다.
#[tauri::command]
async fn trust_ticket_new(app: AppHandle) -> Result<trust::TicketInfo, String> {
    let ep = engine::ensure_endpoint(&app).await?;
    trust::make_ticket(&app, &ep).await
}

/// 아직 살아 있는 내 신뢰 티켓 (창을 닫았다가 다시 열 때).
#[tauri::command]
fn trust_ticket_mine(app: AppHandle) -> Option<trust::TicketInfo> {
    app.state::<App>().trust.my_ticket()
}

/// 붙여 넣은 신뢰 티켓이 누구 것인지. 연결은 하지 않는다.
#[tauri::command]
fn trust_ticket_read(app: AppHandle, text: String) -> Result<trust::TicketPeer, String> {
    trust::read_ticket(&app, &text)
}

#[tauri::command]
fn trust_answer(app: AppHandle, rid: u64, yes: bool) {
    trust::answer(&app, rid, yes);
}

#[tauri::command]
fn trust_remove(app: AppHandle, peer: String) {
    let ep = app.state::<App>().ep.get().cloned();
    trust::remove(&app, ep, &peer);
}

#[tauri::command]
fn trust_set_auto(app: AppHandle, peer: String, auto: bool) -> Vec<trust::TrustEntry> {
    let st = app.state::<App>();
    st.trust_set_auto(&peer, auto);
    st.ui.lock().expect("ui").trusted.clone()
}

/// 설정을 앱에 적용한다 (저장은 따로).
pub(crate) fn apply_prefs(app: &AppHandle, p: &prefs::Prefs) -> Result<(), String> {
    prefs::apply_xfer(&p.xfer);
    apply_theme(app, p.theme);
    shell::set_tray(app, p.tray)
}

/// 설정에 적힌 단축키를 등록한다. 켤 때와 초기화했을 때.
pub(crate) fn apply_hotkey(app: &AppHandle, p: &hotkey::HotkeyPref) -> Result<(), String> {
    hotkey::set(app, p.on.then_some(p.keys.as_str()))
}

/// 창 테마(제목 표시줄, 화면의 `prefers-color-scheme`)와 창 아이콘 (v0.7.0).
fn apply_theme(app: &AppHandle, theme: prefs::ThemePref) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.set_theme(theme.window());
        if let Some(img) = w.theme().ok().and_then(theme_icon) {
            let _ = w.set_icon(img);
        }
    }
}

/// 설정 저장 (신뢰 기본값·테마·색·트레이·알림·전송 방식·메인 화면). 정리한 값을 돌려준다.
#[tauri::command]
fn set_prefs(app: AppHandle, prefs: prefs::Prefs) -> Result<prefs::Prefs, String> {
    let mut p = prefs::sanitize(prefs);
    let old = prefs::get(&app);
    // 시작할 때 켜기와 단축키는 Windows에 등록해야 하므로 따로 바꾼다 (`set_startup`, `set_hotkey`).
    (p.startup, p.hotkey) = (old.startup, old.hotkey);
    // 트레이가 없으면 창 없이 시작할 수 없다.
    if p.startup && !p.tray {
        startup::set(false)?;
        p.startup = false;
    }
    app.state::<App>().update_ui(|u| u.prefs = p.clone());
    apply_prefs(&app, &p)?;
    if p.me != old.me {
        profile::apply(&app, &p.me);
    }
    Ok(p)
}

/// Windows에 로그인하면 트레이로 시작 (v0.7.1). 켜면 "창을 닫아도 계속 실행"도 같이 켜진다.
#[tauri::command]
fn set_startup(app: AppHandle, on: bool) -> Result<prefs::Prefs, String> {
    if !app.state::<App>().temp_key {
        startup::set(on)?;
        if on {
            startup::unblock();
        }
    }
    app.state::<App>().update_ui(|u| {
        u.prefs.startup = on;
        u.prefs.tray |= on;
    });
    let p = prefs::get(&app);
    shell::set_tray(&app, p.tray)?;
    Ok(p)
}

/// 단축키 켜기·끄기·바꾸기 (v0.7.1). 등록하지 못하면 전에 쓰던 것으로 되돌리고 이유를 돌려준다.
#[tauri::command]
fn set_hotkey(app: AppHandle, on: bool, keys: String) -> Result<prefs::Prefs, String> {
    let new = hotkey::HotkeyPref { on, keys };
    if hotkey::parse(&new.keys).is_none() {
        return Err("Ctrl이나 Alt를 넣어 세 개를 같이 눌러 주세요. 예: Ctrl+Shift+P".into());
    }
    if let Err(e) = apply_hotkey(&app, &new) {
        let _ = apply_hotkey(&app, &prefs::get(&app).hotkey);
        return Err(e);
    }
    app.state::<App>().update_ui(|u| u.prefs.hotkey = new);
    Ok(prefs::get(&app))
}

/// 설정에서 새 단축키를 누르는 동안 잠깐 멈춘다 (지금 단축키를 눌러도 창이 숨지 않게). 등록되어 있으면 true.
#[tauri::command]
fn hotkey_pause(app: AppHandle, pause: bool) -> bool {
    if pause {
        let _ = hotkey::set(&app, None);
    } else {
        let _ = apply_hotkey(&app, &prefs::get(&app).hotkey);
    }
    hotkey::active()
}

/// 설정 초기화 (v0.7.0). 이 PC 이름·기록·신뢰하는 기기는 그대로.
#[tauri::command]
fn reset_settings(app: AppHandle) -> Result<reset::SettingsReset, String> {
    reset::settings(&app)
}

/// 완전 초기화 (v0.7.0). 끝나면 앱이 다시 시작한다. `new_key`: 기기 키도 새로 만들기.
#[tauri::command]
async fn reset_all(app: AppHandle, new_key: bool) -> Result<(), String> {
    reset::all(app, new_key).await
}

/// 신뢰 기간 바꾸기: 1·7·30일 또는 0(무제한). 지금부터 그 기간.
#[tauri::command]
fn trust_set_days(app: AppHandle, peer: String, days: u32) -> Result<Vec<trust::TrustEntry>, String> {
    if !prefs::TRUST_DAY_CHOICES.contains(&days) {
        return Err("기간은 1일·7일·30일·무제한 중에서 골라 주세요.".into());
    }
    let st = app.state::<App>();
    st.trust_set_days(&peer, days);
    let list = st.ui.lock().expect("ui").trusted.clone();
    let _ = app.emit("trust:changed", list.clone());
    Ok(list)
}

/// 속도 시험: 고른 기기에 `bytes`만큼(또는 `secs`초 동안) 무작위 데이터를 보내고 잰다.
#[tauri::command]
async fn bench_run(app: AppHandle, target: String, bytes: u64, secs: u64, cc: Option<prefs::Cc>) -> Result<bench::BenchResult, String> {
    let ep = engine::ensure_endpoint(&app).await?;
    bench::run(&app, &ep, &target, bytes, secs, cc).await
}

/// 알림 시험. 그 종류의 예시를 창이 앞에 있어도 띄운다. 연달아 누르면 2초에 한 번만, 안 띄웠으면 false.
#[tauri::command]
fn notify_test(app: AppHandle, kind: shell::Kind) -> bool {
    shell::notify_test(&app, kind)
}

#[tauri::command]
fn bench_cancel() {
    bench::cancel();
}

#[tauri::command]
fn bench_clear(app: AppHandle) {
    app.state::<App>().update_ui(|u| u.bench.clear());
}

/// 방화벽 고치기·지우기가 진행 중인지 (관리자 확인 창은 한 번에 하나).
static FIREWALL_BUSY: AtomicBool = AtomicBool::new(false);

/// 이 앱으로 들어오는 연결이 Windows 방화벽에 막혀 있는지 (v0.7.0). 읽기만 한다.
#[tauri::command]
async fn firewall_status() -> firewall::Status {
    tokio::task::spawn_blocking(firewall::status).await.expect("firewall")
}

/// [고치기] / [지우기]. 관리자 확인 창이 뜬다. 결과는 다시 읽은 상태와 함께.
#[tauri::command]
async fn firewall_fix(app: AppHandle) -> Result<firewall::Changed, String> {
    firewall_change(app, "고치기", firewall::fix).await
}

#[tauri::command]
async fn firewall_remove(app: AppHandle) -> Result<firewall::Changed, String> {
    firewall_change(app, "지우기", firewall::remove).await
}

async fn firewall_change(app: AppHandle, what: &str, f: fn() -> firewall::Changed) -> Result<firewall::Changed, String> {
    if FIREWALL_BUSY.swap(true, Ordering::AcqRel) {
        return Err("Windows 확인 창에 먼저 답해 주세요.".into());
    }
    let r = tokio::task::spawn_blocking(f).await;
    FIREWALL_BUSY.store(false, Ordering::Release);
    let r = r.map_err(|e| format!("방화벽 설정을 바꾸지 못했어요: {e}"))?;
    app.state::<App>().nearby.log(&format!("방화벽 {what}: {:?} → {}", r.outcome, r.status.line()));
    Ok(r)
}

/// 별명 바꾸기. 정리한 별명과 새 핸들을 돌려준다.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct NameResult {
    nickname: String,
    handle: String,
}

#[tauri::command]
fn set_nickname(app: AppHandle, name: String) -> NameResult {
    let st = app.state::<App>();
    let clean = p2ps_core::sanitize::sanitize_display_name(&name);
    st.update_ui(|u| u.nickname = clean.clone());
    p2ps_core::transfer::set_local_identity("p2ps-desktop", &clean);
    // 주변 기기로 알리는 중이면 새 별명으로 다시 알린다.
    if let Some(ep) = st.ep.get() {
        nearby::publish(&app, ep);
    }
    NameResult { handle: state::handle(&clean, &st.key.public().to_string()), nickname: clean }
}

/// 튜토리얼을 끝까지 봤거나 건너뛰었다 (v0.7.0). 완전 초기화를 하면 다시 나온다.
#[tauri::command]
fn tutorial_done(app: AppHandle) {
    app.state::<App>().update_ui(|u| u.tutorial_seen = true);
}

/// 작은 창으로 / 큰 창으로 (v0.7.1).
#[tauri::command]
async fn set_mini(app: AppHandle, on: bool) -> Result<mini::Mini, String> {
    mini::set(&app, on)
}

/// 작은 창을 맨 위에 고정 / 풀기.
#[tauri::command]
async fn set_pin(app: AppHandle, pin: bool) -> Result<mini::Mini, String> {
    mini::set_pin(&app, pin)
}

/// 제목 표시줄이 없는 작은 창을 마우스로 끌기 시작.
#[tauri::command]
fn mini_drag(window: tauri::WebviewWindow) {
    let _ = window.start_dragging();
}

/// 작은 창의 [닫기]. 큰 창의 닫기와 같은 길(`CloseRequested`)로 간다.
#[tauri::command]
async fn close_window(window: tauri::WebviewWindow) {
    let _ = window.close();
}

/// "닫을까요?"에 "계속하기"를 눌렀다. 다음 닫기 때 다시 묻는다.
#[tauri::command]
fn keep_open() {
    CLOSE_ASKED.store(false, Ordering::Relaxed);
}

/// 연결 방식을 바꾼 뒤 다시 켜기 (v0.6.3-1). 주고받는 중이면 거절한다.
#[tauri::command]
fn restart_app(app: AppHandle) -> Result<(), String> {
    if app.state::<App>().current().is_some() || bench::busy() {
        return Err("전송이 끝난 뒤에 해 주세요".into());
    }
    tauri::async_runtime::spawn(engine::restart(app));
    Ok(())
}

#[tauri::command]
fn quit_app(app: AppHandle) {
    tauri::async_runtime::spawn(engine::shutdown(app));
}

// ───────────────────────── 시작 ─────────────────────────

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct DragEv {
    kind: &'static str,
    paths: Vec<String>,
}

/// 기기 키: CLI(`device.key`)와 따로 `desktop.key`를 쓴다. 한 PC에서 앱과 CLI를 같이 켜고
/// 시험해도 기기 ID가 겹치지 않게. `--temp-key`로 켜면 이번 실행만 쓰는 임시 키.
fn load_key(temp: bool) -> (SecretKey, PathBuf, Option<String>) {
    let data_dir = device_key::default_key_path()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| std::env::temp_dir().join("P2PS"));
    if temp {
        return (SecretKey::generate(), data_dir, None);
    }
    match device_key::load_or_create(&data_dir.join("desktop.key")) {
        Ok((key, _created)) => (key, data_dir, None),
        Err(e) => (SecretKey::generate(), data_dir, Some(format!("기기 키를 읽지 못해 이번만 임시 키를 써요: {e:#}"))),
    }
}

fn main() {
    let temp_key = std::env::args().any(|a| a == "--temp-key");
    // 개발·시험용: 인터넷(중계 서버) 없이 같은 네트워크만. CLI의 --local-only와 같다.
    let test_local = std::env::args().any(|a| a == "--local-only");
    let (key, data_dir, key_note) = load_key(temp_key);

    let mut builder = tauri::Builder::default();
    // 아이콘을 두 번 눌러도 창 하나만 (같은 기기 키로 둘이 뜨면 연결이 엉킨다). 임시 키로 켠 시험용 창은 예외.
    if !temp_key {
        builder = builder.plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
            // 시작할 때 저절로 켜진 것이면 이미 켜져 있는 창을 앞으로 부르지 않는다.
            if !startup::wants_tray(&args) {
                shell::show_main(app);
            }
        }));
    }
    builder
        .plugin(tauri_plugin_dialog::init())
        .manage(App::new(key, temp_key, test_local, data_dir))
        .manage(KeyNote(key_note))
        .invoke_handler(tauri::generate_handler![
            app_info,
            start_network,
            pick_files,
            pick_folder,
            set_out_dir,
            send_start,
            send_set_files,
            approve_answer,
            receive_start,
            offer_answer,
            offer_move,
            clipboard_ticket,
            cancel,
            open_path,
            open_logs,
            get_records,
            remove_record,
            clear_records,
            resend_plan,
            set_nickname,
            send_push,
            get_nearby,
            set_discover,
            get_trusted,
            trust_request,
            trust_ticket_new,
            trust_ticket_mine,
            trust_ticket_read,
            trust_answer,
            trust_remove,
            trust_set_auto,
            trust_set_days,
            set_prefs,
            set_startup,
            set_hotkey,
            hotkey_pause,
            reset_settings,
            reset_all,
            bench_run,
            bench_cancel,
            bench_clear,
            notify_test,
            tutorial_done,
            set_mini,
            set_pin,
            mini_drag,
            close_window,
            keep_open,
            quit_app,
            restart_app,
            firewall_status,
            firewall_fix,
            firewall_remove,
        ])
        .setup(move |app| {
            // HELLO로 알릴 앱 이름·별명
            let nick = app.state::<App>().nickname();
            p2ps_core::transfer::set_local_identity("p2ps-desktop", &nick);
            // 전송 방식(속도 상한), 테마와 창 아이콘, 트레이
            let p = prefs::get(app.handle());
            if let Err(e) = apply_prefs(app.handle(), &p) {
                eprintln!("{e}");
            }
            if (temp_key || test_local) && let Some(w) = app.get_webview_window("main") {
                let _ = w.set_title("P2PS (시험용 실행)");
            }
            // 지난번에 작은 창으로 쓰고 있었으면 작게 (보이기 전에).
            mini::restore(app.handle());
            // (v0.6.4) [지금 다시 시작]으로 켜졌으면 창을 맨 앞으로.
            let restarted = shell::take_restarted(&app.state::<App>().data_dir);
            if restarted {
                shell::bring_to_front(app.handle());
            }
            // 창은 숨긴 채 만들어진다. Windows에 로그인할 때 트레이로 시작한 것이 아니면 여기서 보인다 (v0.7.1).
            let quiet = p.tray && !restarted && startup::wants_tray(&std::env::args().collect::<Vec<_>>());
            if !quiet {
                shell::show_main(app.handle());
            }
            let h = app.handle().clone();
            p2ps_core::transfer::on_peer_look(move |id, look| profile::remember(&h, id, profile::Look::parse(look)));
            p2ps_core::transfer::set_local_look(&p.me.wire());
            if !temp_key && !test_local {
                startup::refresh(p.startup);
            }
            if let Err(e) = apply_hotkey(app.handle(), &p.hotkey) {
                eprintln!("단축키: {e}");
            }
            Ok(())
        })
        .on_window_event(|window, event| match event {
            WindowEvent::ThemeChanged(theme) => {
                if let Some(img) = theme_icon(*theme) {
                    let _ = window.set_icon(img);
                }
            }
            WindowEvent::Moved(at) => mini::moved(window.app_handle(), *at),
            WindowEvent::DragDrop(ev) => {
                let payload = match ev {
                    DragDropEvent::Enter { paths, .. } => Some(("enter", paths.clone())),
                    DragDropEvent::Drop { paths, .. } => Some(("drop", paths.clone())),
                    DragDropEvent::Leave => Some(("leave", Vec::new())),
                    _ => None,
                };
                if let Some((kind, paths)) = payload {
                    let paths = paths.iter().map(|p| p.display().to_string()).collect();
                    let _ = window.emit("drag", DragEv { kind, paths });
                }
            }
            WindowEvent::CloseRequested { api, .. } => {
                api.prevent_close();
                let app = window.app_handle().clone();
                // "창을 닫으면 트레이로"가 켜져 있으면 숨기기만 한다 (전송도 계속).
                if shell::hide_to_tray(&app) {
                    return;
                }
                let busy = matches!(app.state::<App>().current(), Some((_, _, true)));
                // 주고받는 중이면 화면에서 한 번 묻는다. 화면이 답하지 못하는 경우를 위해 두 번째 닫기는 그냥 닫는다.
                if busy && !CLOSE_ASKED.swap(true, Ordering::Relaxed) {
                    let _ = app.emit("confirm-close", ());
                } else {
                    tauri::async_runtime::spawn(engine::shutdown(app));
                }
            }
            _ => {}
        })
        .run(tauri::generate_context!())
        .expect("P2PS 앱을 시작하지 못했어요");
}
