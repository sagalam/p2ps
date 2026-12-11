//! P2PS 데스크톱 앱 (Tauri 2).
//!
//! 화면(ui/)은 그림만 그리고, 연결·전송은 전부 p2ps-core로 한다. CLI와 같은 프로토콜이라
//! 앱 ↔ CLI끼리도 주고받을 수 있다.

// 배포 빌드에서는 검은 콘솔 창을 띄우지 않는다.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod engine;
mod session;
mod slog;
mod state;
mod sys;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

use iroh::SecretKey;
use p2ps_core::device_key;
use p2ps_core::net::NetMode;
use serde::Serialize;
use tauri::image::Image;
use tauri::{AppHandle, DragDropEvent, Emitter, Manager, Theme, WindowEvent};
use tauri_plugin_dialog::DialogExt;
use tokio::sync::{mpsc, oneshot};

use crate::session::FileItem;
use crate::slog::SessionLog;
use crate::state::{App, NetStatus, RecentItem, Role};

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
    device: String,
    first_run: bool,
    temp_key: bool,
    key_note: Option<String>,
    recent: Vec<RecentItem>,
    out_dir: String,
    log_dir: String,
    net: NetStatus,
}

struct KeyNote(Option<String>);

/// "전송 중이에요, 닫을까요?"를 이미 물어봤는지.
static CLOSE_ASKED: AtomicBool = AtomicBool::new(false);

fn default_out_dir(app: &AppHandle) -> PathBuf {
    app.path()
        .download_dir()
        .map(|d| d.join("P2PS"))
        .unwrap_or_else(|_| std::env::temp_dir().join("P2PS"))
}

#[tauri::command]
fn app_info(app: AppHandle) -> AppInfo {
    let st = app.state::<App>();
    let ui = st.ui.lock().expect("ui").clone();
    AppInfo {
        version: p2ps_core::VERSION,
        device: st.key.public().fmt_short().to_string(),
        first_run: !ui.notice_ack,
        temp_key: st.temp_key,
        key_note: app.state::<KeyNote>().0.clone(),
        recent: ui.recent,
        out_dir: ui.out_dir.unwrap_or_else(|| default_out_dir(&app).display().to_string()),
        log_dir: st.log_dir().display().to_string(),
        net: st.net.lock().expect("net").clone(),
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
async fn pick_folder(app: AppHandle, start: Option<String>) -> Option<String> {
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
    let picked = rx.await.ok().flatten()?.into_path().ok()?;
    let s = picked.display().to_string();
    app.state::<App>().update_ui(|u| u.out_dir = Some(s.clone()));
    Some(s)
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
async fn send_start(app: AppHandle, paths: Vec<String>) -> Result<SendStarted, String> {
    let paths = to_paths(&paths);
    let files = session::file_items(&paths)?;
    let ep = engine::ensure_endpoint(&app).await?;
    let st = app.state::<App>();
    let (id, cancel) = st.begin(Role::Send, paths)?;
    let (tx, rx) = mpsc::channel(1);
    *st.inbox.lock().expect("inbox") = Some(tx);
    let log = SessionLog::open(&st.log_dir(), "send");
    session::log_header(&app, &log, Role::Send);
    let body = session::send_body(app.clone(), id, ep.clone(), rx, log.clone());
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
    let log = SessionLog::open(&st.log_dir(), "receive");
    session::log_header(&app, &log, Role::Receive);
    let body = session::receive_body(app.clone(), id, ep.clone(), addr, out, log.clone());
    session::spawn_session(app.clone(), id, Role::Receive, cancel, ep, log, body);
    Ok(id)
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
fn open_path(path: String, select: bool) -> Result<(), String> {
    sys::open_in_explorer(std::path::Path::new(&path), select).map_err(|e| format!("탐색기를 열지 못했어요: {e}"))
}

#[tauri::command]
fn open_logs(app: AppHandle) -> Result<(), String> {
    let dir = app.state::<App>().log_dir();
    let _ = std::fs::create_dir_all(&dir);
    sys::open_in_explorer(&dir, false).map_err(|e| format!("탐색기를 열지 못했어요: {e}"))
}

#[tauri::command]
fn remove_recent(app: AppHandle, id: u64) -> Vec<RecentItem> {
    let st = app.state::<App>();
    st.remove_recent(id);
    st.ui.lock().expect("ui").recent.clone()
}

#[tauri::command]
fn clear_recent(app: AppHandle) {
    app.state::<App>().update_ui(|u| u.recent.clear());
}

/// "닫을까요?"에 "계속하기"를 눌렀다. 다음 닫기 때 다시 묻는다.
#[tauri::command]
fn keep_open() {
    CLOSE_ASKED.store(false, Ordering::Relaxed);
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
    let mode = if std::env::args().any(|a| a == "--local-only") { NetMode::LocalOnly } else { NetMode::Normal };
    let (key, data_dir, key_note) = load_key(temp_key);

    let mut builder = tauri::Builder::default();
    // 아이콘을 두 번 눌러도 창 하나만 (같은 기기 키로 둘이 뜨면 연결이 엉킨다). 임시 키로 켠 시험용 창은 예외.
    if !temp_key {
        builder = builder.plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            if let Some(w) = app.get_webview_window("main") {
                let _ = w.unminimize();
                let _ = w.show();
                let _ = w.set_focus();
            }
        }));
    }
    builder
        .plugin(tauri_plugin_dialog::init())
        .manage(App::new(key, temp_key, mode, data_dir))
        .manage(KeyNote(key_note))
        .invoke_handler(tauri::generate_handler![
            app_info,
            start_network,
            pick_files,
            pick_folder,
            send_start,
            send_set_files,
            approve_answer,
            receive_start,
            offer_answer,
            cancel,
            open_path,
            open_logs,
            remove_recent,
            clear_recent,
            keep_open,
            quit_app,
        ])
        .setup(move |app| {
            if let Some(w) = app.get_webview_window("main") {
                if temp_key || mode == NetMode::LocalOnly {
                    let _ = w.set_title("P2PS (시험용 실행)");
                }
                if let Some(img) = w.theme().ok().and_then(theme_icon) {
                    let _ = w.set_icon(img);
                }
            }
            Ok(())
        })
        .on_window_event(|window, event| match event {
            WindowEvent::ThemeChanged(theme) => {
                if let Some(img) = theme_icon(*theme) {
                    let _ = window.set_icon(img);
                }
            }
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
